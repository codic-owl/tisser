//! Stage and commit a complete, verified publication.
use super::super::{
    MANIFEST_VERSION,
    builder::Builder,
    collection_cache,
    discovery::{has_status_templates, path_conflicts},
    evaluation::Outcome,
    filesystem::{prune_derived_cache, remove_output, verify_existing},
    manifest::{Entry, Kind, Manifest, Plans},
    publication,
    reports::{BuildContext, BuildReport, PublicationTimings},
    runtime::{PrivatePublication, RuntimeSite},
};
use super::{EvaluatedBuild, PreparedAssets, PreparedBuild};
use crate::{
    config::Config,
    file_index::{self, Stamp},
    http_cache,
};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::Arc,
    time::Instant,
};

struct CollectedEntries {
    entries: BTreeMap<String, Entry>,
    built: BTreeSet<String>,
}

impl EvaluatedBuild {
    fn summarize(&mut self) -> Result<(BuildReport, CollectedEntries, CollectedEntries)> {
        let prepare = &self.prepared;
        let mut warnings = self.warnings.clone();
        warnings.extend(prepare.resolved_redirects.warnings.clone());
        let mut report = BuildReport {
            warnings,
            collections: prepare.collection_counts.clone(),
            indexed_assets: prepare.assets.indexed_assets,
            javascript_compiled: prepare.assets.javascript_compiled,
            css_compiled: prepare.assets.css_compiled,
            deferred_images: prepare
                .assets
                .image_catalog
                .values()
                .flat_map(|info| &info.variants)
                .filter(|v| v.deferred)
                .map(|v| v.path.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
            indexed_outputs: self.indexed_outputs,
            indexed_directories: prepare.indexed_directories,
            checked_pages: self.checked_pages,
            test_rendered: prepare.test_rendered,
            ..Default::default()
        };
        let entries = collect_entries(
            &prepare.previous_output,
            &prepare.old.entries,
            &prepare.plans,
            std::mem::take(&mut self.outcomes),
            &prepare.config,
            prepare.fast_index,
            &mut report,
        )?;
        let mut private_report = BuildReport::default();
        let private_entries = collect_entries(
            &prepare.previous_private,
            &prepare.old.private_entries,
            &prepare.private_plans,
            std::mem::take(&mut self.private_outcomes),
            &prepare.config,
            prepare.fast_index,
            &mut private_report,
        )?;
        report.private_pages = private_report.pages;
        report.private_fragments = private_report.fragments;
        for (reason, count) in private_report.rebuild_reasons {
            *report.rebuild_reasons.entry(reason).or_default() += count;
        }
        Ok((report, entries, private_entries))
    }

    pub(super) fn validation_report(mut self) -> Result<BuildReport> {
        let (mut report, _, _) = self.summarize()?;
        report.validation_only = true;
        Ok(report)
    }

    pub(super) fn publish(
        mut self,
        builder: &Builder,
        lifecycle: &BuildContext,
    ) -> Result<BuildReport> {
        let (
            mut report,
            CollectedEntries { entries, built },
            CollectedEntries {
                entries: private_entries,
                built: private_built,
            },
        ) = self.summarize()?;
        let Self {
            prepared,
            spool,
            outcomes: _,
            private_outcomes: _,
            warnings: _,
            checked_pages: _,
            indexed_outputs: _,
            details: _,
            template_loads: _,
        } = self;
        let PreparedBuild {
            previous_output,
            previous_private,
            collections,
            collection_counts: _,
            old,
            config,
            fast_index,
            public_env,
            sources,
            runtime_routes,
            assets,
            resolved_redirects,
            inventories,
            plans,
            private_plans,
            ..
        } = prepared;
        // Evaluation has finished. Only the new entries and output paths
        // are needed during staging, not the render plans or source payloads.
        drop(plans);
        drop(private_plans);
        let PreparedAssets {
            input_index,
            indexed_assets: _,
            app_lock,
            image_catalog,
            asset_catalog,
            js_graph,
            css_graph,
            ..
        } = assets;
        let mut manifest = Manifest {
            version: MANIFEST_VERSION,
            entries,
            private_entries,
            guard_scopes: builder.hooks.guards.keys().cloned().collect(),
            approved_script_hashes: config.security.approved_script_hashes.clone(),
            image_catalog: (*image_catalog).clone(),
            asset_catalog: (*asset_catalog).clone(),
            redirects: resolved_redirects.rules,
            asset_inputs: input_index,
            inventories: if config.cache.incremental_index {
                inventories
            } else {
                BTreeMap::new()
            },
            public_env: (*public_env).clone(),
            javascript: js_graph,
            css: css_graph,
            collections,
        };
        let unchanged = previous_output != lifecycle.output_dir
            && !old
                .entries
                .values()
                .chain(old.private_entries.values())
                .any(|entry| entry.legacy_link_facts)
            && built.is_empty()
            && private_built.is_empty()
            && manifest_digest(&old)? == manifest_digest(&manifest)?;
        let (output, lease) = if unchanged {
            drop(old);
            let lease = publication::lease(&previous_output)?;
            (previous_output, lease)
        } else {
            let stage_start = Instant::now();
            let replaced: BTreeSet<_> = built
                .iter()
                .map(String::as_str)
                .chain(
                    old.entries
                        .keys()
                        .filter(|path| !manifest.entries.contains_key(*path))
                        .map(String::as_str),
                )
                .collect();
            let stage = publication::Stage::new(
                &lifecycle.root,
                &previous_output,
                &replaced,
                fast_index.then_some(&manifest.entries),
                config.cache.generation_snapshots,
            )?;
            for path in old
                .entries
                .keys()
                .filter(|path| !manifest.entries.contains_key(*path))
            {
                remove_output(stage.output(), path)?;
            }
            for path in built {
                let target = stage.output().join(&path);
                fs::create_dir_all(target.parent().context("staged output parent")?)?;
                publication::stage_file(&spool.path().join("public").join(&path), &target)
                    .with_context(|| format!("stage output {path}"))?;
            }
            if !manifest.private_entries.is_empty() {
                let private = stage.create_private_output()?;
                for (path, entry) in &mut manifest.private_entries {
                    let target = private.join(path);
                    fs::create_dir_all(target.parent().context("private output parent")?)?;
                    if private_built.contains(path) {
                        fs::rename(spool.path().join("private").join(path), &target)?;
                    } else {
                        fs::copy(previous_private.join(path), &target)?;
                    }
                    ensure!(
                        verify_existing(&target, entry, false)?.is_some(),
                        "private output changed while staging"
                    );
                    entry.output_stamp = Stamp::read(&target);
                }
            }
            let mut timings = PublicationTimings {
                stage: stage_start.elapsed(),
                snapshot: stage.used_snapshot(),
                ..Default::default()
            };
            let verify_start = Instant::now();
            manifest
                .entries
                .par_iter_mut()
                .try_for_each(|(path, entry)| -> Result<()> {
                    let staged_path = stage.output().join(path);
                    // The public output may have been edited during staging. Never
                    // promote a manifest that describes different file contents.
                    entry.output_stamp = match stage.verified_copy(path) {
                        Some(stamp) => Some(stamp),
                        None => {
                            verify_existing(&staged_path, entry, false)?
                                .with_context(|| format!("output changed while staging: {path}"))?
                                .0
                        }
                    };
                    Ok(())
                })?;
            if config.cache.incremental_index {
                let (inventory, _) = file_index::Inventory::read(stage.output(), None, true)?;
                manifest.inventories.insert("dist".into(), inventory);
            }
            let lease = publication::lease(stage.output())?;
            timings.verify = verify_start.elapsed();
            let output = stage.commit(
                &lifecycle.root,
                &previous_output,
                old,
                &manifest,
                &mut timings,
                &lifecycle.resources,
            )?;
            report.publication = Some(timings);
            (output, lease)
        };
        drop(spool);
        // Runtime images are a derived cache, recoverable on the next build.
        // The static publication is already complete.
        let inventory = match builder.runtime_images.configure(
            &lifecycle.root,
            &output,
            &config.images,
            &config.cache,
            &manifest.image_catalog,
            &app_lock,
        ) {
            Ok((removed, inventory)) => {
                report.runtime_images_removed = removed;
                inventory
            }
            Err(error) => {
                builder.runtime_images.disable();
                report
                    .warnings
                    .push(format!("runtime image cache unavailable: {error:#}"));
                Arc::default()
            }
        };
        let files = Builder::prepare_cache(&config, &output, lease, &manifest, false);
        let runtime_enabled = config.routing.runtime
            || config.images.runtime_enabled()
            || has_status_templates(&sources);
        builder.publish_site(
            files,
            runtime_enabled.then(|| {
                RuntimeSite::new(
                    sources,
                    image_catalog,
                    asset_catalog,
                    config,
                    runtime_routes,
                    Arc::clone(&builder.hooks),
                    public_env,
                )
                .with_private(PrivatePublication::from_entries(
                    &output,
                    &manifest.private_entries,
                ))
            }),
            inventory,
        );
        drop(manifest);
        if let Err(error) = publication::maintain(&lifecycle.root, &output)
            .and_then(|()| collection_cache::prune(&lifecycle.root))
            .and_then(|()| prune_derived_cache(&lifecycle.root, "font-cache", &["woff2", "sha"]))
            .and_then(|()| prune_derived_cache(&lifecycle.root, "social-cache", &["png", "json"]))
        {
            report
                .warnings
                .push(format!("publication maintenance: {error:#}"));
        }
        Ok(report)
    }
}

fn collect_entries(
    dist: &Path,
    old: &BTreeMap<String, Entry>,
    plans: &Plans,
    outcomes: Vec<(String, Outcome)>,
    config: &Config,
    fast_index: bool,
    report: &mut BuildReport,
) -> Result<CollectedEntries> {
    // Remove ONLY outputs owned by the previous manifest. Never remove the
    // whole output directory or a directory recursively.
    let mut entries = BTreeMap::new();
    let mut built = BTreeSet::new();
    let now = http_cache::now_seconds();
    for (path, entry) in old {
        if !plans.contains_key(path) {
            let retired_at = entry.retired_at.unwrap_or(now);

            if config.cache.enabled
                && config.cache.retain_immutable_seconds > 0
                && entry.kind == Kind::Versioned
                && now.saturating_sub(retired_at) < config.cache.retain_immutable_seconds
                && !path_conflicts(plans, path)
                && let Ok(Some((stamp, _))) = verify_existing(&dist.join(path), entry, fast_index)
            {
                let mut entry = entry.clone();
                entry.retired_at = Some(retired_at);
                entry.output_stamp = stamp;
                entries.insert(path.clone(), entry);
                report.retained_assets += 1;
                continue;
            }
            report.counts(entry.kind).removed += 1;
        }
    }
    for (path, outcome) in outcomes {
        let mut entry = match outcome {
            Outcome::Reused(entry) => {
                report.counts(entry.kind).reused += 1;
                entry
            }
            Outcome::Built(entry, reason) => {
                report.counts(entry.kind).built += 1;
                *report.rebuild_reasons.entry(reason).or_default() += 1;
                built.insert(path.clone());
                entry
            }
        };
        entry.retired_at = None;
        entries.insert(path, entry);
    }
    Ok(CollectedEntries { entries, built })
}

// Compare manifests without allocating two complete serialized copies.
fn manifest_digest(manifest: &Manifest) -> Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(&mut hash, manifest)?;
    Ok(hash.finalize())
}
