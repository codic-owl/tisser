//! Template/route discovery and output planning.
use super::{
    builder::{Hooks, RouteParams},
    collection_cache, directives,
    filesystem::{digest, engine_revision, hash_json, safe_relative},
    manifest::{Input, Kind, Plan, Plans, RenderPlan, RouteMetadata, Source, Sources, StaticRow},
    render_tests,
    runtime::RuntimeRoute,
    social,
};
use crate::{
    assets,
    config::Config,
    file_index::{self, AssetData, InputIndex},
    images,
    metadata::Metadata,
    routing::{RoutePattern, canonical_page},
    sitemap,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::Path,
    sync::Arc,
};

pub(super) fn read_templates(app: &Path) -> Result<Sources> {
    let (inventory, _) = file_index::Inventory::read(app, None, false)?;
    read_indexed_templates(app, &inventory)
}

pub(super) fn read_indexed_templates(
    app: &Path,
    inventory: &file_index::Inventory,
) -> Result<Sources> {
    let mut sources = BTreeMap::new();
    let scopes = crate::guard::scopes(&inventory.files)?;
    for name in &inventory.files {
        if Path::new(name).extension().is_some_and(|ext| ext == "html")
            || crate::api::is_json_source(name)
        {
            let path = app.join(name);
            ensure!(
                fs::symlink_metadata(&path)?.is_file(),
                "not a regular template: {name}"
            );
            let text = fs::read_to_string(path).with_context(|| format!("read {name}"))?;
            let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
            let guards = crate::guard::matching_scopes(&scopes, folder);
            let hash = if guards.is_empty() {
                digest(text.as_bytes())
            } else {
                hash_json(&(&text, &guards))?
            };
            sources.insert(
                name.clone(),
                Source {
                    hash,
                    text,
                    declaration: None,
                    guards,
                },
            );
        }
    }
    directives::apply(&mut sources)?;
    Ok(sources)
}

pub(super) fn read_json(path: &Path) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(bytes) => {
            let mut value: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            // Cargo may unify serde_json's preserve_order feature (Rolldown).
            // Object key order is not part of the route data's identity.
            value.sort_all_objects();
            Ok(Some(value))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub(super) fn insert_plan(
    plans: &mut BTreeMap<String, Plan>,
    path: String,
    plan: Plan,
) -> Result<()> {
    ensure!(safe_relative(&path), "invalid output path: {path}");
    ensure!(
        !plans.contains_key(&path),
        "multiple routes/assets produce {path}"
    );
    plans.insert(path, plan);
    Ok(())
}

pub(super) fn content_base(config: &Config) -> Result<url::Url> {
    Ok(config.base_url()?.unwrap_or_else(|| {
        url::Url::parse("https://next-rust.invalid/").expect("internal content origin")
    }))
}
pub(super) fn metadata_needed(config: &Config) -> bool {
    config.metadata.enabled || config.sitemap.enabled || config.prefetch.enabled
}
pub(super) fn resolve_metadata(
    config: &Config,
    hooks: &Hooks,
    mut meta: Metadata,
    route: &str,
    params: &Value,
    data: &Value,
) -> Result<Metadata> {
    let mut sitemap_denied = meta.sitemap == Some(false);
    if config.metadata.data_title
        && let Some(title) = data.get("title").and_then(Value::as_str)
    {
        meta.title = Some(title.to_owned());
    }
    if let Some(value) = data.get("metadata") {
        let row: Metadata =
            serde_json::from_value(value.clone()).context("invalid page data.metadata")?;
        sitemap_denied |= row.sitemap == Some(false);
        meta.merge(row);
    }
    if let Some(provider) = &hooks.metadata {
        let provided = provider(route, params, data)?;
        sitemap_denied |= provided.sitemap == Some(false);
        meta.merge(provided);
    }
    if sitemap_denied {
        meta.sitemap = Some(false);
    }
    if let Some(data) = meta.structured_data.as_mut() {
        data.sort_all_objects();
    }
    meta.resolve(
        config.base_url()?.as_ref(),
        route,
        config.metadata.auto_canonical,
    )
}

pub(super) fn endpoint_path(filename: &str, path: &str, trailing_slash: bool) -> String {
    if crate::routing::is_fragment_file(filename) {
        if path.is_empty() {
            format!("/{filename}")
        } else {
            format!("/{path}/{filename}")
        }
    } else {
        canonical_page(path, trailing_slash)
    }
}

pub(super) fn normalize_rows(rows: Vec<Value>) -> Vec<StaticRow> {
    rows.into_iter()
        .map(|mut row| {
            row.sort_all_objects();
            StaticRow::Memory(Arc::new(row))
        })
        .collect()
}

pub(super) fn read_static_file_rows(
    directory: &Path,
    pattern: &RoutePattern,
) -> Result<Option<Vec<StaticRow>>> {
    if !pattern.is_dynamic() {
        return Ok(Some(normalize_rows(vec![
            read_json(&directory.join("data.json"))?.unwrap_or_else(|| Value::Object(Map::new())),
        ])));
    }
    read_json(&directory.join("params.json"))?
        .map(|value| {
            let Value::Array(rows) = value else {
                anyhow::bail!("{}/params.json must be an array of objects", pattern.name());
            };
            Ok(normalize_rows(rows))
        })
        .transpose()
}

pub(super) fn static_rows(
    directory: &Path,
    pattern: &RoutePattern,
    hooks: &Hooks,
    runtime: Option<&tokio::runtime::Handle>,
    test_render: bool,
) -> Result<(Vec<StaticRow>, bool)> {
    if test_render
        && pattern.is_dynamic()
        && let Some(rows) = render_tests::static_rows(directory)?
    {
        return Ok((rows, true));
    }
    if pattern.is_dynamic() && !test_render {
        if let Some(provider) = hooks.route_params.get(pattern.name()) {
            let rows = match provider {
                RouteParams::Sync(provider) => provider(),
                RouteParams::Async(provider) => runtime
                    .context("async route params provider requires a runtime")?
                    .block_on(async { provider().await }),
            }
            .with_context(|| format!("static params for {}", pattern.name()))?;
            return Ok((normalize_rows(rows), true));
        }
        let provided = if let Some(provider) = &hooks.static_params_async {
            runtime
                .context("async static provider requires a runtime")?
                .block_on(async { provider(pattern.name().to_owned()).await })
        } else {
            hooks
                .static_params
                .as_ref()
                .map(|provider| provider(pattern.name()))
                .transpose()
                .map(Option::flatten)
        }
        .with_context(|| format!("static data for {}", pattern.name()))?;
        if let Some(rows) = provided {
            return Ok((normalize_rows(rows), true));
        }
    }
    Ok(match read_static_file_rows(directory, pattern)? {
        Some(rows) => (rows, true),
        None => (Vec::new(), false),
    })
}

pub(super) fn has_status_templates(sources: &Sources) -> bool {
    sources.keys().any(|name| {
        let filename = name.rsplit('/').next().unwrap_or(name);
        filename == "error.html"
            || (filename == "not-found.html" && name.contains('/'))
            || (filename.starts_with("fragment.")
                && (filename.ends_with(".not-found.html") || filename.ends_with(".error.html")))
    })
}

pub(super) fn validate_route_data(files: &[String], hooks: &Hooks) -> Result<()> {
    let endpoints: BTreeSet<_> = files
        .iter()
        .filter_map(|file| {
            let (folder, filename) = file.rsplit_once('/').unwrap_or(("", file));
            crate::routing::is_endpoint_file(filename).then_some(folder)
        })
        .collect();
    for file in files {
        let (folder, filename) = file.rsplit_once('/').unwrap_or(("", file));
        if matches!(filename, "data.rs" | "opengraph-image.rs")
            && !folder
                .split('/')
                .any(|part| part.starts_with('_') || part.starts_with('.'))
            && endpoints.contains(folder)
        {
            ensure!(
                (if filename == "data.rs" {
                    hooks.route_data.contains_key(folder)
                } else {
                    hooks.social_images.contains_key(folder)
                }),
                "app/{file} requires compiled tisser::app! registrations"
            );
        }
    }
    Ok(())
}

pub(super) struct Discovery<'a, 'cache> {
    pub(super) collection_build: Option<&'a mut collection_cache::BuildCollections<'cache>>,
    pub(super) test_render: bool,
    pub(super) files: &'a [String],
}

pub(super) fn discover_pages(
    app: &Path,
    sources: &Sources,
    config: &Config,
    hooks: &Hooks,
    runtime: Option<&tokio::runtime::Handle>,
    discovery: Discovery<'_, '_>,
) -> Result<(Plans, Plans, RouteMetadata, Vec<RuntimeRoute>)> {
    let Discovery {
        mut collection_build,
        test_render,
        files,
    } = discovery;
    let metadata_files = social::index(files);
    let mut plans = Plans::new();
    let mut private_plans = Plans::new();
    let mut route_metadata = RouteMetadata::new();
    let mut runtime_routes = Vec::new();
    let mut runtime_shapes = BTreeSet::new();
    let mut isr_shapes = BTreeSet::new();
    let mut page_shapes = BTreeMap::<(String, String), usize>::new();
    let mut configured_isr = BTreeSet::new();
    let mut metadata_cache: BTreeMap<String, Metadata> = BTreeMap::new();
    let mut rows_cache: BTreeMap<(String, bool), (Vec<StaticRow>, bool)> = BTreeMap::new();
    let runtime_only = collection_build.is_none();
    let mut collection_routes = BTreeSet::new();
    let mut api_routes = None;
    let engine = engine_revision(
        app.parent().context("application root")?,
        hooks.revision.as_deref(),
    )?;
    for name in sources.keys() {
        let mut segments: Vec<&str> = name.split('/').collect();
        let filename = segments.pop().expect("source nonempty");
        let kind = match filename {
            "page.html" => Kind::Page,
            "response.json" if crate::api::is_json_source(name) => Kind::Json,
            name if crate::routing::is_fragment_file(name) => Kind::Fragment,
            _ => continue,
        };
        if segments
            .iter()
            .any(|s| s.starts_with('_') || s.starts_with('.'))
        {
            continue;
        }
        let pattern_name = segments.join("/");
        let pattern =
            RoutePattern::parse(&pattern_name).with_context(|| format!("route {name}"))?;
        let guards = crate::guard::chain(&hooks.guards, &pattern_name);
        let guarded = !guards.is_empty();
        let directory = app.join(&pattern_name);
        let declaration = sources[name].declaration.as_ref();
        let mode = declaration.map(|d| d.mode);
        let row_pattern = if kind == Kind::Json {
            ensure!(
                !matches!(mode, Some(directives::Mode::Incremental { .. })),
                "app/{name}:1: JSON routes support use static and use server"
            );
            if runtime_only
                || !mode.map_or(config.api.static_by_default, |mode| {
                    mode == directives::Mode::Static
                })
            {
                collection_routes.insert(
                    config
                        .api
                        .collections
                        .get(&pattern_name)
                        .unwrap_or(&pattern_name)
                        .clone(),
                );
                continue;
            }
            ensure!(
                !guarded && sources[name].guards.is_empty(),
                "app/{name}: guarded routes cannot publish static JSON"
            );
            if api_routes.is_none() {
                let (routes, _) = crate::api::discover(app.parent().context("application root")?)?;
                let mut patterns: Vec<_> = routes.into_iter().map(|(_, pattern)| pattern).collect();
                patterns.sort_by_cached_key(|pattern| std::cmp::Reverse(pattern.specificity()));
                api_routes = Some(patterns);
            }
            if let Some(collection) = config.api.collections.get(&pattern_name) {
                ensure!(
                    hooks.collections.contains_key(collection),
                    "app/{name}: unknown static collection {collection}"
                );
                let collection = RoutePattern::parse(collection)?;
                ensure!(
                    crate::guard::chain(&hooks.guards, collection.name()).is_empty(),
                    "app/{name}: cannot publish rows from a guarded collection"
                );
                collection
            } else {
                pattern.clone()
            }
        } else {
            pattern.clone()
        };
        let configured_policy = (kind == Kind::Page)
            .then(|| config.isr.policy(&pattern_name).cloned())
            .flatten();
        if configured_policy.is_some() {
            configured_isr.insert(pattern_name.clone());
        }
        let isr_policy = match mode {
            Some(directives::Mode::Incremental { revalidate }) => {
                let mut policy = configured_policy.unwrap_or_default();
                if let Some(seconds) = revalidate {
                    policy.ttl_seconds = seconds;
                }
                Some(policy)
            }
            Some(directives::Mode::Static | directives::Mode::Server) => {
                ensure!(
                    configured_policy.is_none(),
                    "app/{}:1: rendering directive conflicts with configured ISR for {pattern_name}",
                    declaration.expect("declared mode").source
                );
                None
            }
            None => configured_policy,
        };
        let explicit_runtime = matches!(
            mode,
            Some(directives::Mode::Server | directives::Mode::Incremental { .. })
        );
        let private_static = guarded && !explicit_runtime && isr_policy.is_none();
        if kind == Kind::Page && hooks.social_images.contains_key(&pattern_name) {
            ensure!(
                config.metadata.enabled && !guarded && !explicit_runtime && isr_policy.is_none(),
                "social image generator requires a public static page with metadata enabled: {pattern_name}"
            );
        }

        let shape = (filename.to_owned(), pattern.shape());
        *page_shapes.entry(shape.clone()).or_default() += 1;
        if explicit_runtime || isr_policy.is_some() || guarded {
            isr_shapes.insert(shape.clone());
        }
        let runtime_route = explicit_runtime
            || isr_policy.is_some()
            || guarded
            || (mode.is_none()
                && config.routing.runtime
                && kind == Kind::Page
                && pattern.is_dynamic());
        if runtime_only && !runtime_route {
            continue;
        }
        let explicit_rows;
        let (rows, enumerated) = if private_static && runtime_only {
            explicit_rows = Some(Vec::new());
            (explicit_rows.as_deref().unwrap_or_default(), true)
        } else if explicit_runtime {
            // Request-time routes do not call static providers during a build.
            // Optional filesystem seeds remain useful for public ISR fixtures.
            explicit_rows = if isr_policy.is_some()
                && hooks.runtime_data.is_none()
                && hooks.runtime_data_async.is_none()
                && !hooks.route_data.contains_key(&pattern_name)
            {
                read_static_file_rows(&directory, &pattern)?
            } else {
                None
            };
            (
                explicit_rows.as_deref().unwrap_or_default(),
                explicit_rows.is_some(),
            )
        } else {
            let collection = hooks
                .collections
                .get(row_pattern.name())
                .filter(|_| isr_policy.is_none());
            let cache_key = (row_pattern.name().to_owned(), collection.is_some());
            if !rows_cache.contains_key(&cache_key) {
                let records = if let Some(source) = collection {
                    collection_routes.insert(row_pattern.name().to_owned());
                    let directory = app.join(row_pattern.name());
                    let rows = if let Some(collections) = collection_build.as_deref_mut() {
                        if test_render {
                            if let Some(rows) = render_tests::static_rows(&directory)? {
                                rows
                            } else if let Some(rows) =
                                collections.cached_rows(&row_pattern, source)?
                            {
                                rows
                            } else {
                                read_static_file_rows(&directory, &row_pattern)?.with_context(|| format!("missing test-render fixtures or published collection checkpoint for {}", row_pattern.name()))?
                            }
                        } else {
                            collections
                                .rows(&row_pattern, source, runtime)
                                .with_context(|| {
                                    format!("static collection {}", row_pattern.name())
                                })?
                        }
                    } else {
                        Vec::new()
                    };
                    (rows, true)
                } else {
                    static_rows(&directory, &pattern, hooks, runtime, test_render)?
                };
                rows_cache.insert(cache_key.clone(), records);
            }
            let (rows, enumerated) = rows_cache.get(&cache_key).expect("route rows");
            ensure!(
                *enumerated
                    || (!guarded && config.routing.runtime && kind == Kind::Page && mode.is_none()),
                "dynamic route requires {pattern_name}/params.json or a static params provider"
            );
            (rows.as_slice(), *enumerated)
        };
        let local_sitemap = if config.sitemap.enabled && kind == Kind::Page {
            Some(sitemap::LocalPagePolicy::load(&directory)?)
        } else {
            None
        };
        let mut layouts = Vec::new();
        let mut inherited = Metadata::default();
        if kind == Kind::Page {
            if metadata_needed(config) {
                inherited = config.metadata.defaults.clone();
                inherited.clear_sitemap_entry_fields();
            }
            for depth in 0..=segments.len() {
                let prefix = segments[..depth].join("/");
                let layout = if prefix.is_empty() {
                    "layout.html".to_owned()
                } else {
                    format!("{prefix}/layout.html")
                };
                if sources.contains_key(&layout) {
                    layouts.push(layout);
                }
                if metadata_needed(config) {
                    if !metadata_cache.contains_key(&prefix) {
                        let path = app.join(&prefix).join("metadata.json");
                        let mut file_meta = if let Some(files) = metadata_files.get(prefix.as_str())
                        {
                            social::folder(&app.join(&prefix), &prefix, files, hooks, &mut plans)?
                        } else {
                            Metadata::default()
                        };
                        let meta = read_json(&path)?
                            .map(|v| {
                                serde_json::from_value(v)
                                    .with_context(|| format!("parse {}", path.display()))
                            })
                            .transpose()?
                            .unwrap_or_default();
                        file_meta.merge(meta);
                        metadata_cache.insert(prefix.clone(), file_meta);
                    }
                    let mut layer = metadata_cache
                        .get(&prefix)
                        .expect("metadata cached")
                        .clone();
                    if depth != segments.len() {
                        layer.clear_sitemap_entry_fields();
                    }
                    inherited.merge(layer);
                }
            }
        }
        if runtime_route {
            ensure!(
                runtime_shapes.insert(shape),
                "ambiguous runtime route pattern: {pattern_name}"
            );
            let default_data = if !enumerated {
                Some(
                    read_json(&directory.join("data.json"))?
                        .unwrap_or_else(|| Value::Object(Map::new())),
                )
            } else {
                None
            };
            if let Some(data) = &default_data {
                ensure!(
                    data.is_object(),
                    "runtime data.json must be an object: {pattern_name}"
                );
            }
            let mut seed_data = BTreeMap::new();
            if isr_policy.is_some() {
                for row in rows {
                    let data = row.data()?;
                    let (path, _) = pattern.expand(&data)?;
                    let path = endpoint_path(filename, &path, config.routing.trailing_slash);
                    ensure!(
                        seed_data.insert(path, data.clone()).is_none(),
                        "duplicate ISR parameter path"
                    );
                }
            }
            let key = hash_json(&(
                &engine,
                (
                    &pattern_name,
                    filename,
                    hooks.route_data.contains_key(&pattern_name),
                ),
                kind,
                &layouts,
                &inherited,
                &default_data,
                &isr_policy,
                mode,
                &sources[name].guards,
                &config.site,
                &config.metadata,
                &config.prefetch,
                (&config.htmx, config.security.htmx_policy()),
                (
                    &config.navigation,
                    config.navigation.enabled && !config.security.enabled,
                ),
                &config.images.auto,
                &config.routing.trailing_slash,
            ))?;
            runtime_routes.push(RuntimeRoute {
                filename: filename.to_owned(),
                pattern: pattern.clone(),
                kind,
                server_only: guarded || mode == Some(directives::Mode::Server),
                guards,
                private_static,
                source: name.clone(),
                layouts: layouts.clone(),
                inherited: inherited.clone(),
                default_data,
                seed_data,
                policy: isr_policy.clone(),
                key,
            });
        }
        if explicit_runtime || isr_policy.is_some() || runtime_only {
            continue;
        }
        for row in rows {
            let (path, params) = pattern
                .expand(row.route_data())
                .with_context(|| format!("route {name}"))?;
            ensure!(
                path.split('/').next() != Some("_next-rust"),
                "resolved route uses reserved framework namespace: {path}"
            );
            let filename = match kind {
                Kind::Page => "index.html",
                Kind::Json => "index.json",
                _ => filename,
            };
            let output = if path.is_empty() {
                filename.to_owned()
            } else {
                format!("{path}/{filename}")
            };
            let route = match kind {
                Kind::Page => canonical_page(&path, config.routing.trailing_slash),
                Kind::Json => format!("/{path}"),
                _ => format!("/{output}"),
            };
            if kind == Kind::Json
                && let Some(native) = api_routes.as_ref().and_then(|routes| {
                    routes
                        .iter()
                        .find(|native| native.match_path(&route).is_some())
                })
            {
                ensure!(
                    native.name() == pattern_name,
                    "app/{name}: static JSON URL {route} is handled by app/{}/route.rs; add a colocated Rust route or use a different URL",
                    native.name()
                );
            }
            let meta = if kind == Kind::Page && metadata_needed(config) {
                let data = row.data()?;
                let mut page_metadata = inherited.clone();
                if !test_render && let Some(provider) = hooks.social_images.get(&pattern_name) {
                    let generated = social::generated(
                        app,
                        provider,
                        &engine,
                        &pattern_name,
                        &params,
                        &data,
                        &mut plans,
                    )?;
                    page_metadata.merge(generated);
                }
                let meta = resolve_metadata(config, hooks, page_metadata, &route, &params, &data)?;
                let mut route_meta = meta.clone();
                if let Some(local) = &local_sitemap {
                    local.apply(&mut route_meta);
                }
                if !guarded {
                    route_metadata.insert(route.clone(), route_meta);
                }
                config.metadata.enabled.then(|| Box::new(meta))
            } else {
                None
            };
            let key = hash_json(&(
                &engine,
                kind,
                name,
                &layouts,
                &route,
                &params,
                row.key(),
                &meta,
            ))?;
            insert_plan(
                if private_static {
                    &mut private_plans
                } else {
                    &mut plans
                },
                output,
                Plan {
                    kind,
                    key,
                    input: Input::Render(RenderPlan {
                        source: name.clone(),
                        layouts: layouts.clone(),
                        route,
                        params,
                        data: row.clone(),
                        metadata: meta,
                    }),
                },
            )?;
        }
    }
    if !runtime_only {
        for pattern in hooks.collections.keys() {
            ensure!(
                collection_routes.contains(pattern),
                "static collection {pattern} requires a static dynamic page, fragment or JSON route"
            );
        }
    }
    if config.isr.enabled {
        ensure!(
            configured_isr.len() == config.isr.routes.len(),
            "configured ISR route does not have a page.html"
        );
    }
    ensure!(
        isr_shapes
            .iter()
            .all(|shape| page_shapes.get(shape) == Some(&1)),
        "request-time rendering directive or ISR route conflicts with another endpoint pattern"
    );
    if !runtime_only && sources.contains_key("not-found.html") {
        ensure!(
            sources["not-found.html"].guards.is_empty(),
            "root guard cannot publish a guarded not-found.html as public 404.html"
        );
        let source = "not-found.html".to_owned();
        let layouts = if sources.contains_key("layout.html") {
            vec!["layout.html".to_owned()]
        } else {
            vec![]
        };
        let data = read_json(&app.join("not-found.json"))?
            .unwrap_or_else(|| serde_json::json!({"title":"Page Not Found"}));
        ensure!(data.is_object(), "not-found.json must be an object");
        let metadata = Some(Box::new(Metadata {
            title: Some("Page Not Found".into()),
            robots: Some("noindex, nofollow".into()),
            ..Default::default()
        }));
        let key = digest(&serde_json::to_vec(&(
            &engine, &source, &layouts, &data, &metadata,
        ))?);
        insert_plan(
            &mut plans,
            "404.html".into(),
            Plan {
                kind: Kind::NotFound,
                key,
                input: Input::Render(RenderPlan {
                    source,
                    layouts,
                    route: "/404.html".into(),
                    params: Value::Object(Map::new()),
                    data: StaticRow::Memory(Arc::new(data)),
                    metadata,
                }),
            },
        )?;
    }
    // A concrete route/asset always wins at serving time; runtime patterns are sorted by specificity.
    runtime_routes.sort_by_key(|r| std::cmp::Reverse(r.pattern.specificity()));
    Ok((plans, private_plans, route_metadata, runtime_routes))
}

pub(super) fn discover_assets(
    public: &Path,
    inventory: &file_index::Inventory,
    plans: &mut Plans,
    config: &crate::config::ImageConfig,
    previous: &InputIndex,
    fast: bool,
) -> Result<(InputIndex, usize)> {
    let mut inputs = InputIndex::new();
    let mut hits = 0;
    for path in &inventory.files {
        ensure!(
            path != "_next-rust" && !path.starts_with("_next-rust/"),
            "public/_next-rust is reserved for generated framework assets"
        );
        ensure!(
            !assets::is_versioned_name(path),
            "reserved fingerprinted asset name: {path}"
        );
        let limit =
            images::selected_source(config, path)?.map(|settings| settings.max_source_bytes as u64);
        let (bytes, fingerprint, hit) =
            file_index::discover(&public.join(path), path, limit, previous.get(path), fast)?;
        let key = fingerprint.hash.clone();
        if hit {
            hits += 1;
        }
        inputs.insert(path.clone(), fingerprint);
        insert_plan(
            plans,
            path.clone(),
            Plan {
                kind: Kind::Asset,
                key,
                input: Input::Asset(bytes),
            },
        )?;
    }
    Ok((inputs, hits))
}
pub(super) fn insert_generated(plans: &mut Plans, path: String, bytes: Vec<u8>) -> Result<()> {
    let key = digest(&bytes);
    insert_plan(
        plans,
        path,
        Plan {
            kind: Kind::Generated,
            key,
            input: Input::Asset(AssetData::memory(bytes)),
        },
    )
}
pub(super) fn path_conflicts(plans: &Plans, path: &str) -> bool {
    if plans.contains_key(path) {
        return true;
    }
    let child = format!("{path}/");
    if plans
        .range(child.clone()..)
        .next()
        .is_some_and(|(key, _)| key.starts_with(&child))
    {
        return true;
    }
    let mut prefix = path;
    while let Some((parent, _)) = prefix.rsplit_once('/') {
        if plans.contains_key(parent) {
            return true;
        }
        prefix = parent;
    }
    false
}
pub(super) fn validate_output_paths(plans: &Plans) -> Result<()> {
    for path in plans.keys() {
        let mut prefix = path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            ensure!(
                !plans.contains_key(parent),
                "output file/directory collision: {parent} and {path}"
            );
            prefix = parent;
        }
    }
    Ok(())
}
