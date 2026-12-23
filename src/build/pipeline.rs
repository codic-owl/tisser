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
    evaluation::{Decision, Evaluation, Outcome},
    filesystem::{
        copy_verified_atomic, ensure_directory, reject_symlink, verify_existing,
        write_compressed_atomic,
    },
    manifest::{Entry, Input, Kind, Manifest, Plan, Plans, RouteMetadata, Sources},
    publication, render_tests,
    renderer::TemplateCache,
    reports::{BuildContext, BuildMode, BuildReport, BuildTimings, CollectionCounts},
    resources::MIB,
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
    lifecycle
        .resources
        .require_memory(1, "evaluate prepared build")?;
    let prepare = start.elapsed();
    let start = Instant::now();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(lifecycle.resources.workers())
        .build()?;
    let evaluated = prepared.evaluate(lifecycle, &pool)?;
    let details = evaluated.details.clone();
    let template_loads = evaluated.template_loads;
    let render = start.elapsed();
    let start = Instant::now();
    let mut report = if lifecycle.options.publish {
        lifecycle
            .resources
            .require_memory(1, "publish evaluated build")?;
        pool.install(|| evaluated.publish(builder, lifecycle))?
    } else {
        evaluated.validation_report()?
    };
    report.timings = BuildTimings {
        prepare,
        render,
        publish: start.elapsed(),
        ..details
    };
    report.template_loads = template_loads;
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
        if let Some(path) = publication::manifest_path(root, &dist)? {
            let bytes = fs::metadata(path)?.len();
            lifecycle
                .resources
                .require_memory(bytes.saturating_mul(3), "read previous build manifest")?;
        }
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
        let mut collections = collection_cache::BuildCollections::new(
            &lifecycle.cache_dir,
            &old.collections,
            mode,
            fast_index,
            &lifecycle.resources,
        );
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

    fn evaluate(
        mut self,
        lifecycle: &BuildContext,
        pool: &rayon::ThreadPool,
    ) -> Result<EvaluatedBuild> {
        let template_budget = (lifecycle.resources.available_memory_bytes()
            / lifecycle.resources.workers() as u64
            / 16)
            .clamp(256 * 1024, 32 * MIB);
        let templates = TemplateCache::new(&self.sources, template_budget);
        let mut details = BuildTimings::default();
        let indexed_outputs = AtomicUsize::new(0);
        let spool = publication::render_spool(&lifecycle.cache_dir)?;
        let public_spool = spool.path().join("public");
        let private_spool = spool.path().join("private");
        fs::create_dir(&public_spool)?;
        fs::create_dir(&private_spool)?;
        let evaluation = BuildEvaluation {
            context: Evaluation {
                sources: &self.sources,
                templates: &templates,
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
            resources: &lifecycle.resources,
            old: &self.old,
            config: &self.config,
            route_metadata: &self.route_metadata,
            runtime_routes: &self.runtime_routes,
            sitemap_policy: self.sitemap_policy.as_ref(),
            asset_hashes: &self.assets.asset_hashes,
        };

        // Evaluate before writing. A template error leaves the previous build intact.
        let started = Instant::now();
        let image_outcomes = evaluation.evaluate_images(&self.plans)?;
        details.images = started.elapsed();
        let started = Instant::now();
        let mut outcomes =
            evaluation.evaluate_non_images(&self.plans, &evaluation.context, &self.old.entries)?;
        outcomes.extend(image_outcomes);
        let disabled_prefetch = crate::config::PrefetchConfig::default();
        let private_context = Evaluation {
            dist: &self.previous_private,
            spool: &private_spool,
            prefetch: &disabled_prefetch,
            navigation: None,
            private: true,
            ..evaluation.context
        };
        let private_outcomes = evaluation.evaluate_non_images(
            &self.private_plans,
            &private_context,
            &self.old.private_entries,
        )?;
        details.pages = started.elapsed();
        templates.release_idle();
        let started = Instant::now();
        let mut warnings = evaluation.add_route_artifacts(&mut self.plans, &mut outcomes)?;
        let (checked_pages, validated_pages) = if lifecycle.options.check {
            let (count, validated, check_warnings) = checks::validate(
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
                &outcomes,
                pool,
                &lifecycle.resources,
                &lifecycle.cache_dir.join("checks-public.sqlite"),
                lifecycle.mode == BuildMode::Full,
            )?;
            warnings.extend(check_warnings);
            if private_outcomes.is_empty() {
                (count, validated)
            } else {
                let mut known_public = self.unmanaged.clone();
                known_public.extend(self.plans.keys().cloned());
                let (private_count, private_validated, private_warnings) = checks::validate(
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
                    &private_outcomes,
                    pool,
                    &lifecycle.resources,
                    &lifecycle.cache_dir.join("checks-private.sqlite"),
                    lifecycle.mode == BuildMode::Full,
                )?;
                warnings.extend(private_warnings);
                (count + private_count, validated + private_validated)
            }
        } else {
            (0, 0)
        };
        details.checks = started.elapsed();
        details.link_pages_validated = validated_pages;
        let started = Instant::now();
        let (encoded, shared) = evaluation.add_compression(&mut self.plans, &mut outcomes)?;
        details.compression_encoded = encoded;
        details.compression_shared = shared;
        details.compression = started.elapsed();
        validate_output_paths(&self.plans)?;
        Ok(EvaluatedBuild {
            prepared: self,
            spool,
            outcomes,
            private_outcomes,
            warnings,
            checked_pages,
            details,
            template_loads: templates.loads(),
            indexed_outputs: indexed_outputs.load(Ordering::Relaxed),
        })
    }
}

struct BuildEvaluation<'a> {
    context: Evaluation<'a>,
    pool: &'a rayon::ThreadPool,
    resources: &'a super::BuildResources,
    old: &'a Manifest,
    config: &'a Config,
    route_metadata: &'a RouteMetadata,
    runtime_routes: &'a [RuntimeRoute],
    sitemap_policy: Option<&'a sitemap::Policy>,
    asset_hashes: &'a BTreeMap<String, String>,
}

impl BuildEvaluation<'_> {
    fn evaluate_images(&self, plans: &Plans) -> Result<Vec<(String, Outcome)>> {
        // Image variants of one source share a decode. Admit independent source
        // groups by estimated peak memory before evaluating pages.
        let mut groups: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for (path, plan) in plans {
            if let Input::Image(variant) = &plan.input {
                let decision = self
                    .context
                    .decision(path, plan, self.old.entries.get(path))?;
                groups
                    .entry(&variant.source_path)
                    .or_default()
                    .push((path, plan, decision));
            }
        }
        let jobs = groups.into_iter().map(|(source, group)| {
            let estimate = group
                .iter()
                .filter_map(|(_, plan, decision)| {
                    if matches!(decision, Decision::Build(_))
                        && let Input::Image(variant) = &plan.input
                    {
                        let pixels = self
                            .context
                            .images
                            .get(source)
                            .map_or(variant.generation.max_pixels, |info| {
                                u64::from(info.width) * u64::from(info.height)
                            });
                        let output = u64::from(variant.info.width) * u64::from(variant.info.height);
                        // Decoder scratch, decoded source, resize/encoding workspace,
                        // compressed input and fixed encoder overhead.
                        Some(
                            pixels
                                .saturating_mul(12)
                                .saturating_add(output.saturating_mul(16))
                                .saturating_add(variant.source_bytes())
                                .saturating_add(16 * MIB),
                        )
                    } else {
                        None
                    }
                })
                .max()
                .unwrap_or(0);
            (group, estimate)
        });
        Ok(self
            .resources
            .map(self.pool, jobs, "decode/encode image source", |group| {
                let mut decoded = None;
                group
                    .into_iter()
                    .map(|(path, plan, decision)| {
                        let result = match decision {
                            Decision::Reused(entry) => Outcome::Reused(*entry),
                            Decision::Build(reason) => self
                                .context
                                .build_dirty(path, plan, reason, &mut decoded)
                                .with_context(|| format!("build image {path}"))?,
                        };
                        Ok((path.clone(), result))
                    })
                    .collect::<Result<Vec<_>>>()
            })?
            .into_iter()
            .flatten()
            .collect())
    }

    fn evaluate_non_images(
        &self,
        plans: &Plans,
        context: &Evaluation<'_>,
        old: &BTreeMap<String, Entry>,
    ) -> Result<Vec<(String, Outcome)>> {
        let decisions = self.pool.install(|| {
            plans
                .par_iter()
                .filter(|(_, plan)| plan.kind != Kind::Image)
                .map(|(path, plan)| {
                    let previous = old.get(path);
                    let decision = context
                        .decision(path, plan, previous)
                        .with_context(|| format!("check {path}"))?;
                    let bytes = match (&decision, &plan.input) {
                        (Decision::Build(_), Input::Render(render)) => {
                            let previous_size = previous
                                .and_then(|entry| entry.output_stamp)
                                .map_or(0, |stamp| stamp.size);
                            (2 * MIB)
                                .saturating_add(render.data.estimated_bytes().saturating_mul(8))
                                .saturating_add(previous_size.saturating_mul(4))
                        }
                        (Decision::Build(_), _) => MIB,
                        _ => 0,
                    };
                    Ok(((path, plan, decision), bytes))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        self.resources.map(
            self.pool,
            decisions,
            "render output",
            |(path, plan, decision)| {
                let outcome = match decision {
                    Decision::Reused(entry) => Outcome::Reused(*entry),
                    Decision::Build(reason) => context
                        .build_dirty(path, plan, reason, &mut None)
                        .with_context(|| format!("build {path}"))?,
                };
                Ok((path.clone(), outcome))
            },
        )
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
    ) -> Result<(usize, usize)> {
        let encoded = AtomicUsize::new(0);
        let shared = AtomicUsize::new(0);
        if self.config.compression.enabled {
            let candidates = self.pool.install(|| {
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
                        let mut jobs = Vec::new();
                        for encoding in self.config.compression.encodings() {
                            let name = format!("{path}.{encoding}");
                            ensure!(
                                !path_conflicts(plans, &name),
                                "compression output collision: {name}"
                            );
                            let plan = Plan {
                                kind: Kind::Compressed,
                                key: self.config.compression.key(&entry.output_hash, encoding),
                                input: Input::Asset(AssetData::memory(Vec::new())),
                            };
                            let decision =
                                self.context
                                    .decision(&name, &plan, self.old.entries.get(&name))?;
                            let memory = if matches!(decision, Decision::Build(_)) {
                                self.config.compression.estimated_memory(size, encoding)
                            } else {
                                0
                            };
                            jobs.push((
                                (
                                    name,
                                    plan,
                                    decision,
                                    source_path.clone(),
                                    entry.output_hash.as_str(),
                                    encoding,
                                ),
                                memory,
                            ));
                        }
                        Ok(jobs)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            // A compression key describes the input bytes, encoder and settings.
            // Process aliases together so only one encoder allocation is needed.
            let mut groups = BTreeMap::<_, (Vec<_>, u64)>::new();
            for (job, weight) in candidates.into_iter().flatten() {
                let group = groups.entry(job.1.key.clone()).or_default();
                group.0.push(job);
                group.1 = group.1.max(weight);
            }
            let mut previous = BTreeMap::<&str, Vec<_>>::new();
            if self.context.mode != BuildMode::Full {
                for (path, entry) in &self.old.entries {
                    if entry.kind == Kind::Compressed {
                        previous.entry(&entry.key).or_default().push((path, entry));
                    }
                }
            }
            let compressed = self.resources.map(
                self.pool,
                groups.into_values(),
                "compress output",
                |group| {
                    let mut representative =
                        group.iter().find_map(|(name, _, decision, _, _, _)| {
                            if let Decision::Reused(entry) = decision {
                                Some((self.context.dist.join(name), entry.output_hash.clone()))
                            } else {
                                None
                            }
                        });
                    if representative.is_none()
                        && let Some(old) = previous.get(group[0].1.key.as_str())
                    {
                        for (path, entry) in old {
                            let source = self.context.dist.join(path);
                            if verify_existing(&source, entry, false)?.is_some() {
                                representative = Some((source, entry.output_hash.clone()));
                                break;
                            }
                        }
                    }
                    let mut results = Vec::with_capacity(group.len());
                    for (name, plan, decision, source, expected, encoding) in group {
                        let outcome = match decision {
                            Decision::Reused(entry) => Outcome::Reused(*entry),
                            Decision::Build(reason) => {
                                let target = self.context.spool.join(&name);
                                let hash = if let Some((artifact, hash)) = &representative {
                                    ensure!(
                                        file_index::digest_file(&source)? == expected,
                                        "output changed during compression: {}",
                                        source.display()
                                    );
                                    copy_verified_atomic(&target, artifact, hash)?;
                                    shared.fetch_add(1, Ordering::Relaxed);
                                    hash.clone()
                                } else {
                                    let hash = write_compressed_atomic(
                                        &target,
                                        &source,
                                        expected,
                                        &self.config.compression,
                                        encoding,
                                    )?;
                                    representative = Some((target, hash.clone()));
                                    encoded.fetch_add(1, Ordering::Relaxed);
                                    hash
                                };
                                self.context.compressed_outcome(&plan, reason, hash)
                            }
                        };
                        results.push((name, plan, outcome));
                    }
                    Ok(results)
                },
            )?;
            for (name, plan, outcome) in compressed.into_iter().flatten() {
                insert_plan(plans, name.clone(), plan)?;
                outcomes.push((name, outcome));
            }
        }
        Ok((
            encoded.load(Ordering::Relaxed),
            shared.load(Ordering::Relaxed),
        ))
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
    details: BuildTimings,
    template_loads: usize,
}
