//! Internal build phases. No files are published until all planned outputs
//! and derived artifacts have been successfully evaluated.
#[path = "pipeline/assets.rs"]
mod asset_preparation;
mod publish;
use self::asset_preparation::{PreparedAssets, prepare_framework_assets};
use super::{
    builder::{Builder, Hooks},
    checks, collection_cache,
    discovery::{
        Discovery, content_base, discover_pages, insert_generated, insert_plan, path_conflicts,
        read_indexed_templates, validate_output_paths, validate_route_data,
    },
    evaluation::{Evaluation, Outcome},
    filesystem::{digest, ensure_directory, reject_symlink, verify_existing},
    manifest::{Input, Kind, Manifest, Plan, Plans, RouteMetadata, Sources},
    publication, render_tests,
    reports::{BuildContext, BuildMode, BuildReport, BuildTimings, CollectionCounts},
    runtime::{RuntimeRoute, RuntimeSite, validate_runtime_output},
};
use crate::{
    config::Config,
    env::PublicEnv,
    file_index::{self, AssetData},
    navigation, prefetch, redirects,
    routing::canonical_page,
    sitemap,
};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

pub(super) fn run(
    builder: &Builder,
    lifecycle: &BuildContext,
    runtime: Option<&tokio::runtime::Handle>,
) -> Result<BuildReport> {
    let start = Instant::now();
    let prepared = PreparedBuild::prepare(lifecycle, &builder.hooks, runtime)?;
    let prepare = start.elapsed();
    let start = Instant::now();
    let evaluated = prepared.evaluate(lifecycle)?;
    let render = start.elapsed();
    let start = Instant::now();
    let mut report = if lifecycle.options.publish {
        evaluated.publish(builder, lifecycle)?
    } else {
        evaluated.validation_report()?
    };
    report.timings = BuildTimings {
        prepare,
        render,
        publish: start.elapsed(),
    };
    Ok(report)
}

struct PreparedBuild {
    previous_output: PathBuf,
    previous_private: PathBuf,
    _empty_output: Option<tempfile::TempDir>,
    unmanaged: BTreeSet<String>,
    test_rendered: usize,
    collections: collection_cache::Checkpoints,
    collection_counts: CollectionCounts,
    old: Manifest,
    config: Config,
    public_env: Arc<PublicEnv>,
    base: url::Url,
    sitemap_policy: Option<sitemap::Policy>,
    sources: Arc<Sources>,
    plans: Plans,
    private_plans: Plans,
    route_metadata: RouteMetadata,
    runtime_routes: Vec<RuntimeRoute>,
    assets: PreparedAssets,
    navigation_script: Option<navigation::Script>,
    resolved_redirects: redirects::Resolved,
    fast_index: bool,
    inventories: BTreeMap<String, file_index::Inventory>,
    indexed_directories: usize,
}

impl PreparedBuild {
    fn prepare(
        lifecycle: &BuildContext,
        hooks: &Hooks,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<Self> {
        let root = &lifecycle.root;
        let app = root.join("app");
        let mut dist = publication::resolve_output(&lifecycle.output_dir)?;
        let mode = lifecycle.mode;
        ensure_directory(&app, false)?;
        let empty_output = if !lifecycle.options.publish && !dist.exists() {
            let stage = tempfile::tempdir_in(&lifecycle.cache_dir)?;
            dist = stage.path().to_owned();
            Some(stage)
        } else {
            ensure_directory(&dist, true)?;
            None
        };
        let old = publication::load_manifest(root, &dist)?;
        ensure!(
            old.private_entries.is_empty() || publication::private_output(&dist).is_some(),
            "private artifacts require a managed publication"
        );
        // Never follow private output symlinks when reusing protected artifacts.
        let previous_private = publication::private_output(&dist)
            .unwrap_or_else(|| lifecycle.cache_dir.join("no-private-publication"));
        if !old.private_entries.is_empty() {
            reject_symlink(&previous_private)?;
            if previous_private.exists() {
                let _ = file_index::Inventory::read(&previous_private, None, true)?;
            }
        }
        let mut config = Config::load(root)?;
        let fast_index = config.cache.incremental_index && mode == BuildMode::Incremental;
        let mut inventories = BTreeMap::new();
        let mut indexed_directories = 0;
        for (name, path, protect_env) in [
            ("app", app.clone(), false),
            ("public", root.join("public"), true),
            ("dist", dist.clone(), true),
        ] {
            let (inventory, hits) = file_index::Inventory::read(
                &path,
                if fast_index {
                    old.inventories.get(name)
                } else {
                    None
                },
                protect_env,
            )?;
            indexed_directories += hits;
            inventories.insert(name.to_string(), inventory);
        }
        let unmanaged = inventories["dist"]
            .files
            .iter()
            .filter(|path| !old.entries.contains_key(*path))
            .cloned()
            .collect::<BTreeSet<_>>();
        let public_env = Arc::new(PublicEnv::load(root, &config.env)?);
        let base = content_base(&config)?;
        let sitemap_policy = if config.sitemap.enabled {
            Some(sitemap::Policy::load(root, &base)?)
        } else {
            None
        };
        crate::guard::validate(&inventories["app"].files, &hooks.guards)?;
        validate_route_data(&inventories["app"].files, hooks)?;
        let sources = Arc::new(read_indexed_templates(&app, &inventories["app"])?);
        config
            .security
            .approve_scripts(crate::security::collect_hashes(
                sources
                    .iter()
                    .filter(|(name, _)| name.ends_with(".html"))
                    .map(|(name, source)| (name.as_str(), source.text.as_str())),
            )?)?;
        let test_hooks;
        let hooks = if lifecycle.options.test_render {
            test_hooks = Hooks {
                metadata: None,
                runtime_cache_policy: None,
                ..hooks.clone()
            };
            &test_hooks
        } else {
            hooks
        };
        let mut collections =
            collection_cache::BuildCollections::new(&lifecycle.cache_dir, &old.collections, mode);
        let (mut plans, private_plans, route_metadata, runtime_routes) = discover_pages(
            &app,
            &sources,
            &config,
            hooks,
            runtime,
            Discovery {
                collection_build: Some(&mut collections),
                test_render: lifecycle.options.test_render,
                files: &inventories["app"].files,
            },
        )?;
        if !runtime_routes.is_empty() {
            config.routing.runtime = true;
            config.validate()?;
        }
        let assets = PreparedAssets::prepare(
            root,
            mode,
            &old,
            &config,
            &public_env,
            &mut plans,
            &inventories["public"],
        )?;
        let test_rendered = if lifecycle.options.test_render {
            let site = RuntimeSite::new(
                Arc::clone(&sources),
                Arc::clone(&assets.image_catalog),
                Arc::clone(&assets.asset_catalog),
                config.clone(),
                Vec::new(),
                Arc::new(hooks.clone()),
                Arc::clone(&public_env),
            );
            render_tests::validate_runtime(&app, &site, &runtime_routes)?
        } else {
            0
        };
        let navigation_script = prepare_framework_assets(&mut plans, &config, &sources)?;
        let resolved_redirects = redirects::load(
            root,
            config.routing.trailing_slash,
            plans
                .iter()
                .filter(|(_, p)| matches!(p.kind, Kind::Page | Kind::Asset | Kind::Fragment))
                .map(|(path, p)| (path.as_str(), p.kind == Kind::Page)),
            plans
                .iter()
                .filter(|(_, plan)| plan.kind == Kind::Json)
                .map(|(path, _)| path.as_str()),
        )?;
        if resolved_redirects.present {
            insert_generated(
                &mut plans,
                redirects::EXPORT_FILE.to_owned(),
                serde_json::to_vec(&resolved_redirects.rules)?,
            )?;
        }
        for (path, plan) in &plans {
            let source = match &plan.input {
                Input::Render(render) => Some(render.source.as_str()),
                _ => None,
            };
            validate_runtime_output(path, source, &runtime_routes)?;
        }
        if !runtime_routes.is_empty() {
            for path in unmanaged.iter().filter(|path| !plans.contains_key(*path)) {
                validate_runtime_output(path, None, &runtime_routes)?;
            }
        }
        validate_output_paths(&plans)?;
        validate_output_paths(&private_plans)?;
        ensure!(
            private_plans.keys().all(|path| !plans.contains_key(path)),
            "public and private routes produce the same output"
        );
        Ok(Self {
            previous_output: dist,
            previous_private,
            _empty_output: empty_output,
            unmanaged,
            test_rendered,
            collections: collections.next,
            collection_counts: collections.stats,
            old,
            config,
            public_env,
            base,
            sitemap_policy,
            sources,
            plans,
            private_plans,
            route_metadata,
            runtime_routes,
            assets,
            navigation_script,
            resolved_redirects,
            fast_index,
            inventories,
            indexed_directories,
        })
    }

    fn evaluate(mut self, lifecycle: &BuildContext) -> Result<EvaluatedBuild> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(std::thread::available_parallelism().map_or(1, |n| n.get().min(8)))
            .build()?;
        let indexed_outputs = AtomicUsize::new(0);
        let spool = publication::render_spool(&lifecycle.cache_dir)?;
        let public_spool = spool.path().join("public");
        let private_spool = spool.path().join("private");
        fs::create_dir(&public_spool)?;
        fs::create_dir(&private_spool)?;
        let evaluation = BuildEvaluation {
            context: Evaluation {
                sources: &self.sources,
                public_env: &self.public_env,
                images: &self.assets.image_catalog,
                assets: &self.assets.asset_catalog,
                base: &self.base,
                dist: &self.previous_output,
                spool: &public_spool,
                mode: lifecycle.mode,
                prefetch: &self.config.prefetch,
                htmx: &self.config.htmx,
                security: &self.config.security,
                navigation: self.navigation_script.as_ref(),
                auto_images: self.config.images.auto,
                fast_index: self.fast_index,
                indexed_outputs: &indexed_outputs,
                private: false,
            },
            pool,
            old: &self.old,
            config: &self.config,
            route_metadata: &self.route_metadata,
            runtime_routes: &self.runtime_routes,
            sitemap_policy: self.sitemap_policy.as_ref(),
            asset_hashes: &self.assets.asset_hashes,
        };

        // Evaluate before writing. A template error leaves the previous build intact.
        let mut outcomes = evaluation.evaluate_plans(&self.plans)?;
        let disabled_prefetch = crate::config::PrefetchConfig::default();
        let private_context = Evaluation {
            dist: &self.previous_private,
            spool: &private_spool,
            prefetch: &disabled_prefetch,
            navigation: None,
            private: true,
            ..evaluation.context
        };
        let mut private_outcomes = evaluation.pool.install(|| {
            self.private_plans
                .par_iter()
                .map(|(path, plan)| {
                    private_context
                        .evaluate(path, plan, self.old.private_entries.get(path), &mut None)
                        .map(|outcome| (path.clone(), outcome))
                        .with_context(|| format!("build private {path}"))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let mut warnings = evaluation.add_route_artifacts(&mut self.plans, &mut outcomes)?;
        let checked_pages = if lifecycle.options.check {
            let (count, check_warnings) = checks::validate(
                checks::CheckContext {
                    base: &self.base,
                    plans: &self.plans,
                    previous: &self.previous_output,
                    spool: &public_spool,
                    runtime: &self.runtime_routes,
                    redirects: &self.resolved_redirects.rules,
                    images: &self.assets.image_catalog,
                    unmanaged: &self.unmanaged,
                },
                &mut outcomes,
            )?;
            warnings.extend(check_warnings);
            if private_outcomes.is_empty() {
                count
            } else {
                let mut known_public = self.unmanaged.clone();
                known_public.extend(self.plans.keys().cloned());
                let (private_count, private_warnings) = checks::validate(
                    checks::CheckContext {
                        base: &self.base,
                        plans: &self.private_plans,
                        previous: &self.previous_private,
                        spool: &private_spool,
                        runtime: &self.runtime_routes,
                        redirects: &self.resolved_redirects.rules,
                        images: &self.assets.image_catalog,
                        unmanaged: &known_public,
                    },
                    &mut private_outcomes,
                )?;
                warnings.extend(private_warnings);
                count + private_count
            }
        } else {
            0
        };
        evaluation.add_compression(&mut self.plans, &mut outcomes)?;
        validate_output_paths(&self.plans)?;
        Ok(EvaluatedBuild {
            prepared: self,
            spool,
            outcomes,
            private_outcomes,
            warnings,
            checked_pages,
            indexed_outputs: indexed_outputs.load(Ordering::Relaxed),
        })
    }
}

struct BuildEvaluation<'a> {
    context: Evaluation<'a>,
    pool: rayon::ThreadPool,
    old: &'a Manifest,
    config: &'a Config,
    route_metadata: &'a RouteMetadata,
    runtime_routes: &'a [RuntimeRoute],
    sitemap_policy: Option<&'a sitemap::Policy>,
    asset_hashes: &'a BTreeMap<String, String>,
}

impl BuildEvaluation<'_> {
    fn evaluate_plans(&self, plans: &Plans) -> Result<Vec<(String, Outcome)>> {
        // Large image decoders need temporary pixel buffers. Finish image
        // groups before accumulating the page outcomes to reduce their peak.
        let mut image_outcomes = Vec::new();
        // Keep at most one decoded source in memory. Decode it only if a variant
        // misses the cache; all its other dirty widths share that decode.
        let mut image_groups: BTreeMap<&str, Vec<(&String, &Plan)>> = BTreeMap::new();
        for (path, plan) in plans {
            if let Input::Image(variant) = &plan.input {
                image_groups
                    .entry(&variant.source_path)
                    .or_default()
                    .push((path, plan));
            }
        }
        for group in image_groups.values() {
            let mut decoded = None;
            for (path, plan) in group {
                let outcome = self
                    .context
                    .evaluate(path, plan, self.old.entries.get(*path), &mut decoded)
                    .with_context(|| format!("build image {path}"))?;
                image_outcomes.push(((*path).clone(), outcome));
            }
        }

        let mut outcomes: Vec<(String, Outcome)> = self.pool.install(|| {
            plans
                .par_iter()
                .filter(|(_, plan)| plan.kind != Kind::Image)
                .map(|(path, plan)| {
                    self.context
                        .evaluate(path, plan, self.old.entries.get(path), &mut None)
                        .map(|result| (path.clone(), result))
                        .with_context(|| format!("build {path}"))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        outcomes.extend(image_outcomes);
        Ok(outcomes)
    }

    fn add_route_artifacts(
        &self,
        plans: &mut Plans,
        outcomes: &mut Vec<(String, Outcome)>,
    ) -> Result<Vec<String>> {
        // Sitemap generation consumes evaluated page facts. A policy edit can
        // change the XML without rerendering a single page.
        let had_pages = self
            .old
            .entries
            .values()
            .any(|entry| entry.kind == Kind::Page);
        let observed_at = sitemap::now()?;
        let identities = sitemap::PageIdentities::new(self.route_metadata);
        let observer = sitemap::Observer {
            base: self.context.base,
            assets: self.asset_hashes,
            observed_at: &observed_at,
        };
        let mut contents = BTreeMap::new();
        let mut revisions = BTreeMap::new();
        for (path, outcome) in outcomes.iter_mut() {
            let entry = match outcome {
                Outcome::Reused(entry) | Outcome::Built(entry, _) => entry,
            };
            if entry.kind != Kind::Page {
                continue;
            }
            let Some(content) = entry.sitemap_content.as_mut() else {
                continue;
            };
            let previous = self
                .old
                .entries
                .get(path)
                .filter(|entry| entry.kind == Kind::Page);
            let new_route = had_pages && previous.is_none();
            let Input::Render(render) = &plans.get(path).expect("page plan").input else {
                unreachable!("page render plan")
            };
            let route_meta = self.route_metadata.get(&render.route);
            let central_seed = self
                .sitemap_policy
                .map(|policy| {
                    policy.initial_date(&render.route, route_meta, self.context.base, &identities)
                })
                .transpose()?
                .flatten();
            observer.observe(
                content,
                previous.and_then(|entry| entry.sitemap_content.as_ref()),
                new_route,
                &render.route,
                route_meta
                    .and_then(|meta| meta.sitemap_initial_last_modified.as_deref())
                    .or(central_seed),
            )?;
            if self.sitemap_policy.is_some() || self.config.prefetch.enabled {
                contents.insert(render.route.clone(), content.clone());
                revisions.insert(render.route.clone(), entry.output_hash.clone());
            }
        }
        let mut sitemap_warnings = Vec::new();
        if let Some(policy) = self.sitemap_policy {
            let output_files: BTreeSet<String> =
                plans.keys().map(|path| sitemap::output_key(path)).collect();
            let generated = sitemap::generate(
                &self.config.sitemap,
                self.context.base,
                policy,
                self.route_metadata,
                &contents,
                &output_files,
                &|path| {
                    self.runtime_routes
                        .iter()
                        .find(|route| route.match_path(path).is_some())
                        .is_some_and(|route| route.server_only)
                        && !self.route_metadata.contains_key(&canonical_page(
                            path.trim_matches('/'),
                            self.config.routing.trailing_slash,
                        ))
                },
            )?;
            sitemap_warnings = generated.warnings;
            for (path, bytes) in generated.files {
                insert_generated(plans, path.clone(), bytes)?;
                let plan = plans.get(&path).expect("generated sitemap plan");
                let outcome = self
                    .context
                    .evaluate(&path, plan, self.old.entries.get(&path), &mut None)
                    .with_context(|| format!("build {path}"))?;
                outcomes.push((path, outcome));
            }
        }
        for (path, bytes) in prefetch::generate(
            &self.config.prefetch,
            self.config.routing.trailing_slash,
            self.context.base,
            self.route_metadata,
            &contents,
            &revisions,
        )? {
            insert_generated(plans, path.clone(), bytes)?;
            let plan = plans.get(&path).expect("prefetch output plan");
            let outcome = self
                .context
                .evaluate(&path, plan, self.old.entries.get(&path), &mut None)
                .with_context(|| format!("build {path}"))?;
            outcomes.push((path, outcome));
        }
        Ok(sitemap_warnings)
    }

    fn add_compression(
        &self,
        plans: &mut Plans,
        outcomes: &mut Vec<(String, Outcome)>,
    ) -> Result<()> {
        if self.config.compression.enabled {
            let compressed = self.pool.install(|| {
                outcomes
                    .par_iter()
                    .map(|(path, outcome)| -> Result<Vec<_>> {
                        let (entry, source_path) = match outcome {
                            Outcome::Built(entry, _) => (entry, self.context.spool.join(path)),
                            Outcome::Reused(entry) => (entry, self.context.dist.join(path)),
                        };
                        let size = fs::metadata(&source_path)?.len();
                        if !self.config.compression.eligible(path, size) {
                            return Ok(Vec::new());
                        }
                        let mut source = None;
                        let mut results = Vec::new();
                        for encoding in self.config.compression.encodings() {
                            let name = format!("{path}.{encoding}");
                            ensure!(
                                !path_conflicts(plans, &name),
                                "compression output collision: {name}"
                            );
                            let key = self.config.compression.key(&entry.output_hash, encoding);
                            if self.context.mode == BuildMode::Incremental
                                && let Some(previous) = self
                                    .old
                                    .entries
                                    .get(&name)
                                    .filter(|e| e.kind == Kind::Compressed && e.key == key)
                                && let Some((stamp, _)) = verify_existing(
                                    &self.context.dist.join(&name),
                                    previous,
                                    self.context.fast_index,
                                )?
                            {
                                let mut reused = previous.clone();
                                reused.output_stamp = stamp;
                                results.push((name, key, Outcome::Reused(reused)));
                                continue;
                            }
                            if source.is_none() {
                                let raw = fs::read(&source_path)?;
                                ensure!(
                                    digest(&raw) == entry.output_hash,
                                    "output changed during compression: {path}"
                                );
                                source = Some(raw);
                            }
                            let bytes = source.as_deref().expect("source bytes");
                            let encoded = self.config.compression.encode(bytes, encoding)?;
                            let plan = Plan {
                                kind: Kind::Compressed,
                                key: key.clone(),
                                input: Input::Asset(AssetData::memory(encoded)),
                            };
                            let outcome = self.context.evaluate(
                                &name,
                                &plan,
                                self.old.entries.get(&name),
                                &mut None,
                            )?;
                            results.push((name, key, outcome));
                        }
                        Ok(results)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            for (name, key, outcome) in compressed.into_iter().flatten() {
                // The representation is already evaluated; the plan reserves its path.
                insert_plan(
                    plans,
                    name.clone(),
                    Plan {
                        kind: Kind::Compressed,
                        key,
                        input: Input::Asset(AssetData::memory(Vec::new())),
                    },
                )?;
                outcomes.push((name, outcome));
            }
        }
        Ok(())
    }
}

struct EvaluatedBuild {
    prepared: PreparedBuild,
    spool: tempfile::TempDir,
    outcomes: Vec<(String, Outcome)>,
    private_outcomes: Vec<(String, Outcome)>,
    warnings: Vec<String>,
    checked_pages: usize,
    indexed_outputs: usize,
}
