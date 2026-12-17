//! Asset catalogs and compiler preparation.
use super::super::{
    discovery::{discover_assets, insert_generated, insert_plan},
    filesystem::{application_lock, digest},
    fonts,
    manifest::{Input, Kind, Manifest, Plan, Plans, Sources},
    reports::BuildMode,
};
use crate::{
    assets::{self, AssetCatalog},
    config::Config,
    env::PublicEnv,
    file_index::{self, AssetData, InputIndex},
    htmx,
    images::{self, ImageCatalog},
    javascript, navigation,
};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, path::Path, sync::Arc};

pub(super) struct PreparedAssets {
    pub(super) input_index: InputIndex,
    pub(super) indexed_assets: usize,
    pub(super) app_lock: String,
    pub(super) asset_hashes: BTreeMap<String, String>,
    pub(super) image_catalog: Arc<ImageCatalog>,
    pub(super) asset_catalog: Arc<AssetCatalog>,
    pub(super) js_graph: javascript::Graph,
    pub(super) css_graph: crate::css::Graph,
    pub(super) javascript_compiled: bool,
    pub(super) css_compiled: usize,
}

impl PreparedAssets {
    pub(super) fn prepare(
        root: &Path,
        mode: BuildMode,
        old: &Manifest,
        config: &Config,
        public_env: &Arc<PublicEnv>,
        plans: &mut Plans,
        inventory: &file_index::Inventory,
    ) -> Result<Self> {
        let fast_index = config.cache.incremental_index && mode == BuildMode::Incremental;
        let (input_index, indexed_assets) = discover_assets(
            &root.join("public"),
            inventory,
            plans,
            &config.images,
            &old.asset_inputs,
            fast_index,
        )?;
        fonts::prepare(root, config, plans)?;
        for (path, bytes) in
            crate::tooling::prepare(root, &root.join(".next-rust"), &config.tooling)?
        {
            let key = digest(&bytes);
            insert_plan(
                plans,
                path,
                Plan {
                    kind: Kind::Asset,
                    key,
                    input: Input::Asset(AssetData::memory(bytes)),
                },
            )?;
        }
        // Existing public styles can be compiled in place, but only when the
        // requested logical name is exactly the authored source path.
        for logical in config.css.entries.keys() {
            if config.css.replaces_public(logical)
                && plans.get(logical).is_some_and(|p| p.kind == Kind::Asset)
            {
                plans.remove(logical);
            }
        }
        let app_lock = application_lock(root)?;
        let asset_hashes: BTreeMap<String, String> = plans
            .iter()
            .filter(|(_, plan)| plan.kind == Kind::Asset)
            .map(|(path, plan)| (path.clone(), plan.key.clone()))
            .collect();
        let asset_inputs = plans.iter().filter_map(|(path, plan)| match &plan.input {
            Input::Asset(bytes) => Some((path.clone(), Arc::clone(bytes), plan.key.clone())),
            _ => None,
        });
        let (image_catalog, variants) =
            images::prepare(&config.images, asset_inputs, &old.image_catalog, &app_lock)?;
        let image_catalog = Arc::new(image_catalog);
        for (path, bytes) in images::placeholder_styles(&image_catalog) {
            insert_generated(plans, path, bytes)?;
        }
        let (mut asset_catalog, versioned) = assets::prepare(
            &config.cache,
            plans.iter().filter_map(|(path, plan)| match &plan.input {
                Input::Asset(bytes) => Some((path.clone(), Arc::clone(bytes), plan.key.clone())),
                _ => None,
            }),
        );
        let (js_graph, js_artifacts, javascript_compiled) = javascript::prepare(
            root,
            &config.javascript,
            public_env,
            &old.javascript,
            mode == BuildMode::Full,
        )?;
        let (css_graph, css_artifacts, css_compiled) = crate::css::prepare(
            root,
            &config.css,
            &old.css,
            &asset_catalog,
            &image_catalog,
            mode == BuildMode::Full,
        )?;
        for (logical, info) in js_graph.catalog() {
            ensure!(
                asset_catalog
                    .insert(logical.clone(), info.clone())
                    .is_none(),
                "JavaScript entry conflicts with public asset: {logical}"
            );
        }
        for (logical, info) in css_graph.catalog() {
            ensure!(
                !asset_catalog.contains_key(&logical),
                "CSS entry conflicts with public asset: {logical}"
            );
            // The logical output is published below. Omitting its fingerprint
            // lets referring HTML be reused when only its contents change.
            if !config.css.stable_urls.contains(&logical) {
                asset_catalog.insert(logical, info);
            }
        }
        let asset_catalog = Arc::new(asset_catalog);
        for artifact in css_artifacts {
            if artifact.immutable
                && let Some(old_entry) = old.entries.get(&artifact.path)
            {
                ensure!(
                    old_entry.output_hash == artifact.hash,
                    "immutable CSS filename collision"
                );
            }
            insert_plan(
                plans,
                artifact.path,
                Plan {
                    kind: if artifact.immutable {
                        Kind::Versioned
                    } else {
                        Kind::Generated
                    },
                    key: artifact.hash,
                    input: Input::Asset(artifact.bytes),
                },
            )?;
        }
        for artifact in js_artifacts {
            if artifact.immutable
                && let Some(old_entry) = old.entries.get(&artifact.path)
            {
                ensure!(
                    old_entry.output_hash == artifact.hash,
                    "immutable JavaScript chunk filename collision"
                );
            }
            insert_plan(
                plans,
                artifact.path,
                Plan {
                    kind: if artifact.immutable {
                        Kind::Versioned
                    } else {
                        Kind::Generated
                    },
                    key: artifact.hash,
                    input: Input::Asset(artifact.bytes),
                },
            )?;
        }
        for (path, bytes, key) in versioned {
            insert_plan(
                plans,
                path,
                Plan {
                    kind: Kind::Versioned,
                    key,
                    input: Input::Asset(bytes),
                },
            )?;
        }
        for variant in variants {
            let path = variant.info.path.clone();
            let key = path.clone();
            // Identical source content shares one variant artifact across paths.
            if plans
                .get(&path)
                .is_some_and(|p| p.kind == Kind::Image && p.key == key)
            {
                continue;
            }
            insert_plan(
                plans,
                path,
                Plan {
                    kind: Kind::Image,
                    key,
                    input: Input::Image(variant),
                },
            )?;
        }
        Ok(Self {
            input_index,
            indexed_assets,
            app_lock,
            asset_hashes,
            image_catalog,
            asset_catalog,
            js_graph,
            css_graph,
            javascript_compiled,
            css_compiled,
        })
    }
}

pub(super) fn prepare_framework_assets(
    plans: &mut Plans,
    config: &Config,
    sources: &Sources,
) -> Result<Option<navigation::Script>> {
    if sources.iter().any(|(name, source)| {
        name.ends_with(".html")
            && (source.text.contains("defer_fragment")
                || source.text.contains("data-tisser-deferred"))
    }) {
        insert_plan(
            plans,
            crate::deferred::path(),
            Plan {
                kind: Kind::Versioned,
                key: digest(crate::deferred::SCRIPT),
                input: Input::Asset(AssetData::memory(crate::deferred::SCRIPT.to_vec())),
            },
        )?;
    }
    if matches!(
        config.htmx.mode,
        htmx::HtmxMode::Auto | htmx::HtmxMode::Always
    ) {
        insert_plan(
            plans,
            htmx::path(),
            Plan {
                kind: Kind::Versioned,
                key: digest(htmx::SCRIPT),
                input: Input::Asset(AssetData::memory(htmx::SCRIPT.to_vec())),
            },
        )?;
        insert_generated(
            plans,
            "_next-rust/htmx.LICENSE".into(),
            htmx::LICENSE.to_vec(),
        )?;
    }
    if let Some(headers) = config.security.export(config.prefetch.enabled) {
        insert_generated(plans, "_headers".into(), headers)?;
    }
    let navigation_script = navigation::script(&config.navigation, &config.security)?;
    if let Some(script) = &navigation_script {
        insert_plan(
            plans,
            script.path.clone(),
            Plan {
                kind: Kind::Versioned,
                key: digest(&script.bytes),
                input: Input::Asset(AssetData::memory(script.bytes.as_ref().clone())),
            },
        )?;
    }
    Ok(navigation_script)
}
