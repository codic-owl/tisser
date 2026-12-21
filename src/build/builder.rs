//! Public Builder API, hook registration and lifecycle coordination.
use super::{
    directives,
    discovery::{
        Discovery, discover_pages, has_status_templates, read_indexed_templates,
        validate_route_data,
    },
    filesystem::{application_lock, ensure_directory, reject_symlink, relative_name},
    manifest::{Kind, Manifest, Sources},
    pipeline, publication,
    reports::{BuildContext, BuildMode, BuildOptions, BuildReport, PublishedBuildError},
    runtime::{PrivatePublication, PublishedSite, RuntimeSite, validate_runtime_output},
};
use crate::{
    assets::AssetCatalog, config::Config, env, file_index, http_cache, images::ImageCatalog, isr,
    metadata::Metadata, runtime_images,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, RwLock},
    time::Instant,
};
use walkdir::WalkDir;

/// A site root containing `app/`, optional `public/`, and generated `dist/`.
/// All builders for the same root share the same on-disk cache and build lock.
#[derive(Clone)]
pub struct Builder {
    pub(super) root: PathBuf,
    build_memory_limit: Option<u64>,
    pub(super) hooks: Arc<Hooks>,
    pub(super) published: Arc<RwLock<Arc<PublishedSite>>>,
    pub(super) runtime_images: Arc<runtime_images::RuntimeCache>,
    pub(super) rebuild_gate: Arc<tokio::sync::Mutex<()>>,
}

pub(super) type BeforeBuildHook = dyn Fn(&BuildContext) -> Result<()> + Send + Sync;
pub(super) type AfterBuildHook = dyn Fn(&BuildContext, &BuildReport) -> Result<()> + Send + Sync;
pub(super) type StaticParamsHook = dyn Fn(&str) -> Result<Option<Vec<Value>>> + Send + Sync;
pub(super) type RuntimeDataHook = dyn Fn(&str, &Value) -> Result<Option<Value>> + Send + Sync;
pub(super) type ProviderFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;
pub(super) type AsyncStaticParamsHook =
    dyn Fn(String) -> ProviderFuture<Option<Vec<Value>>> + Send + Sync;
pub(super) type AsyncRuntimeDataHook =
    dyn Fn(String, Value) -> ProviderFuture<Option<Value>> + Send + Sync;
#[derive(Clone)]
pub(super) enum RouteParams {
    Sync(Arc<dyn Fn() -> Result<Vec<Value>> + Send + Sync>),
    Async(Arc<dyn Fn() -> ProviderFuture<Vec<Value>> + Send + Sync>),
}
#[derive(Clone)]
pub(super) enum RouteData {
    Sync(Arc<dyn Fn(crate::data::Context) -> Result<Option<Value>> + Send + Sync>),
    Async(Arc<dyn Fn(crate::data::Context) -> ProviderFuture<Option<Value>> + Send + Sync>),
}
pub(super) type RuntimeCachePolicyHook = dyn Fn(&str, &Value, &Value) -> bool + Send + Sync;
pub(super) type MetadataHook = dyn Fn(&str, &Value, &Value) -> Result<Metadata> + Send + Sync;
#[derive(Clone, Default)]
pub(super) struct Hooks {
    pub(super) revision: Option<String>,
    pub(super) before: Vec<Arc<BeforeBuildHook>>,
    pub(super) after: Vec<Arc<AfterBuildHook>>,
    pub(super) static_params: Option<Arc<StaticParamsHook>>,
    pub(super) static_params_async: Option<Arc<AsyncStaticParamsHook>>,
    pub(super) route_params: BTreeMap<String, RouteParams>,
    pub(super) request_middleware: Option<Arc<crate::middleware::Hook>>,
    pub(super) middleware_rewrites: bool,
    pub(super) guards: crate::guard::Registry,
    pub(super) collections: BTreeMap<String, Arc<crate::StaticCollection>>,
    pub(super) route_data: BTreeMap<String, RouteData>,
    pub(super) data_cache: crate::data::Cache,
    pub(super) runtime_data: Option<Arc<RuntimeDataHook>>,
    pub(super) runtime_data_async: Option<Arc<AsyncRuntimeDataHook>>,
    pub(super) runtime_cache_policy: Option<Arc<RuntimeCachePolicyHook>>,
    pub(super) metadata: Option<Arc<MetadataHook>>,
    pub(super) social_images: BTreeMap<String, Arc<crate::social::Provider>>,
}

impl Builder {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            build_memory_limit: None,
            hooks: Arc::new(Hooks::default()),
            published: Default::default(),
            runtime_images: Arc::new(runtime_images::RuntimeCache::default()),
            rebuild_gate: Default::default(),
        }
    }

    /// Bound the build's automatic memory budget in bytes.
    pub fn with_build_memory_limit(mut self, bytes: u64) -> Self {
        self.build_memory_limit = Some(bytes);
        self
    }

    pub fn backend_env(&self) -> Result<env::BackendEnv> {
        env::BackendEnv::load(&self.root)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn output_dir(&self) -> PathBuf {
        self.root.join("dist")
    }

    /// Explicit application renderer revision for cached output invalidation.
    pub fn with_build_revision(mut self, revision: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.hooks).revision = Some(revision.into());
        self
    }
    /// Register a callback before input discovery, while the site build lock
    /// is held. A failure prevents publication. Callbacks run in registration order.
    pub fn before_build(
        mut self,
        hook: impl Fn(&BuildContext) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).before.push(Arc::new(hook));
        self
    }
    /// Register a callback after successful publication (including no-op builds).
    /// A failure is reported as an error, but does NOT roll back published files.
    /// Hooks must not start another build of the same site while the lock is held.
    pub fn after_build(
        mut self,
        hook: impl Fn(&BuildContext, &BuildReport) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).after.push(Arc::new(hook));
        self
    }
    /// Trigger a build from a Tokio backend without blocking the async executor.
    /// Clones of this builder serialize async builds; the disk lock protects
    /// independent builders. A started build finishes even if its caller cancels.
    pub async fn rebuild(&self, mode: BuildMode) -> Result<BuildReport> {
        self.rebuild_with(mode.into()).await
    }
    pub async fn rebuild_with(&self, options: BuildOptions) -> Result<BuildReport> {
        let permit = Arc::clone(&self.rebuild_gate).lock_owned().await;
        self.run_rebuild(options, permit).await
    }
    /// Like rebuild, but returns None immediately if this builder is busy.
    pub async fn try_rebuild(&self, mode: BuildMode) -> Result<Option<BuildReport>> {
        let Ok(permit) = Arc::clone(&self.rebuild_gate).try_lock_owned() else {
            return Ok(None);
        };
        self.run_rebuild(mode.into(), permit).await.map(Some)
    }
    pub(super) async fn run_rebuild(
        &self,
        options: BuildOptions,
        permit: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<BuildReport> {
        let builder = self.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            builder.build_inner(options, Some(&runtime))
        })
        .await
        .context("join backend rebuild")?
    }
    /// A provider may return concrete static parameter records for an app-relative
    /// dynamic route pattern. None falls back to that route's params.json.
    pub fn with_static_params(
        mut self,
        provider: impl Fn(&str) -> Result<Option<Vec<Value>>> + Send + Sync + 'static,
    ) -> Self {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.static_params = Some(Arc::new(provider));
        hooks.static_params_async = None;
        self
    }
    /// Async static data provider. Arguments are owned so futures can capture
    /// them and a cloned database pool. Use rebuild().await in async applications.
    pub fn with_static_params_async<F, Fut>(mut self, provider: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Vec<Value>>>> + Send + 'static,
    {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.static_params_async = Some(Arc::new(move |pattern| Box::pin(provider(pattern))));
        hooks.static_params = None;
        self
    }
    /// Register a concrete static-record provider for one physical route.
    /// Collections take precedence, then this provider, then the global
    /// provider and params.json.
    pub fn with_static_route_params(
        mut self,
        pattern: impl Into<String>,
        provider: impl Fn() -> Result<Vec<Value>> + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks)
            .route_params
            .insert(pattern.into(), RouteParams::Sync(Arc::new(provider)));
        self
    }
    /// Async counterpart to with_static_route_params.
    pub fn with_static_route_params_async<F, Fut>(
        mut self,
        pattern: impl Into<String>,
        provider: F,
    ) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        Arc::make_mut(&mut self.hooks).route_params.insert(
            pattern.into(),
            RouteParams::Async(Arc::new(move || Box::pin(provider()))),
        );
        self
    }
    /// Inspect incoming requests and optionally respond before native dispatch.
    /// None preserves the ordinary handler and cache path. A supplied response
    /// is private/no-store and receives the site's security defaults.
    pub fn with_request_middleware<F, Fut, O>(mut self, middleware: F) -> Self
    where
        F: Fn(crate::middleware::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: crate::middleware::Outcome + 'static,
    {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.middleware_rewrites = O::MAY_REWRITE;
        hooks.request_middleware = Some(Arc::new(move |request| {
            let future = middleware(request);
            Box::pin(async move { future.await.decision() })
        }));
        self
    }
    pub(crate) fn middleware_rewrites(&self) -> bool {
        self.hooks.middleware_rewrites
    }
    pub(crate) fn request_middleware(&self) -> Option<Arc<crate::middleware::Hook>> {
        self.hooks.request_middleware.clone()
    }
    /// Used by the generated app registrations for physical route scopes.
    #[doc(hidden)]
    pub fn with_route_guard<F, Fut>(mut self, scope: impl Into<String>, guard: F) -> Self
    where
        F: Fn(crate::guard::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::guard::Decision> + Send + 'static,
    {
        Arc::make_mut(&mut self.hooks).guards.insert(
            scope.into(),
            Arc::new(move |request| Box::pin(guard(request))),
        );
        self
    }
    /// Used by the generated API router; never silently mount an unguarded route.
    #[doc(hidden)]
    pub fn guard_api(
        &self,
        pattern: &str,
        route: axum::routing::MethodRouter,
    ) -> axum::routing::MethodRouter {
        crate::guard::wrap_api(route, crate::guard::chain(&self.hooks.guards, pattern))
    }
    /// Register an optional revision-indexed collection for an exact app-relative route.
    /// This collection takes precedence over the full static provider and params.json.
    pub fn with_static_collection(
        mut self,
        pattern: impl Into<String>,
        source: crate::StaticCollection,
    ) -> Self {
        Arc::make_mut(&mut self.hooks)
            .collections
            .insert(pattern.into(), Arc::new(source));
        self
    }
    /// Request-time data for a matched dynamic route. None means not found.
    pub fn with_runtime_data(
        mut self,
        provider: impl Fn(&str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
    ) -> Self {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.runtime_data = Some(Arc::new(provider));
        hooks.runtime_data_async = None;
        self
    }
    /// Async request-time data, also used by ISR regeneration.
    pub fn with_runtime_data_async<F, Fut>(mut self, provider: F) -> Self
    where
        F: Fn(String, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
    {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.runtime_data_async = Some(Arc::new(move |pattern, params| {
            Box::pin(provider(pattern, params))
        }));
        hooks.runtime_data = None;
        self
    }
    /// Register a request-time data provider for one physical HTML route.
    pub fn with_runtime_route_data(
        mut self,
        pattern: impl Into<String>,
        provider: impl Fn(crate::data::Context) -> Result<Option<Value>> + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks)
            .route_data
            .insert(pattern.into(), RouteData::Sync(Arc::new(provider)));
        self
    }
    /// Async counterpart; shared ISR never receives a request context.
    pub fn with_runtime_route_data_async<F, Fut>(
        mut self,
        pattern: impl Into<String>,
        provider: F,
    ) -> Self
    where
        F: Fn(crate::data::Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
    {
        Arc::make_mut(&mut self.hooks).route_data.insert(
            pattern.into(),
            RouteData::Async(Arc::new(move |context| Box::pin(provider(context)))),
        );
        self
    }
    pub fn with_data_cache(mut self, cache: crate::data::Cache) -> Self {
        Arc::make_mut(&mut self.hooks).data_cache = cache;
        self
    }
    pub fn data_cache(&self) -> crate::data::Cache {
        self.hooks.data_cache.clone()
    }
    /// Invalidate shared data and HTML ISR entries explicitly tagged alike.
    pub fn invalidate_data_tag(&self, tag: &str) -> usize {
        self.hooks.data_cache.invalidate_tag(tag) + self.invalidate_isr_tag(tag)
    }
    /// Further restrict caching on opted-in ISR routes for a particular row.
    /// Return false for personalized/private results. This cannot enable ISR
    /// on routes not explicitly configured as public.
    pub fn with_runtime_cache_policy(
        mut self,
        policy: impl Fn(&str, &Value, &Value) -> bool + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).runtime_cache_policy = Some(Arc::new(policy));
        self
    }
    /// Register an explicit build-time PNG card generator for one physical
    /// public static page route. Bump revision when generator inputs change.
    pub fn with_social_image(
        mut self,
        pattern: impl Into<String>,
        revision: impl Into<String>,
        provider: impl Fn(&Value, &Value) -> Result<crate::social::Image> + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).social_images.insert(
            pattern.into(),
            Arc::new(crate::social::Provider {
                revision: revision.into(),
                hook: Arc::new(provider),
            }),
        );
        self
    }
    /// Generate per-page metadata from its concrete URL, parameters and data.
    pub fn with_metadata(
        mut self,
        provider: impl Fn(&str, &Value, &Value) -> Result<Metadata> + Send + Sync + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).metadata = Some(Arc::new(provider));
        self
    }
    /// Initialize the runtime-only fallback for `serve --no-build`.
    pub fn load_runtime(&self) -> Result<()> {
        self.with_provider_runtime("load_runtime_async", |runtime| {
            self.load_runtime_inner(runtime)
        })
    }
    /// Async equivalent of load_runtime, including async static route enumeration.
    pub async fn load_runtime_async(&self) -> Result<()> {
        let builder = self.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || builder.load_runtime_inner(Some(&runtime))).await?
    }
    pub(super) fn load_runtime_inner(
        &self,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<()> {
        let mut config = Config::load(&self.root)?;
        let root = self.root.canonicalize()?;
        let _lock = open_build_lock(&root.join(".next-rust"), true)?;
        let output = publication::resolve_output(&root.join("dist"))?;
        let lease = publication::lease(&output)?;
        let manifest = publication::load_manifest(&root, &output)?;
        ensure!(
            manifest.guard_scopes.iter().eq(self.hooks.guards.keys()),
            "guard scopes changed since publication; rebuild site"
        );
        let app = self.root.join("app");
        let (sources, routes) =
            if config.routing.runtime || app.is_dir() || !self.hooks.guards.is_empty() {
                ensure_directory(&app, false)?;
                let (inventory, _) = file_index::Inventory::read(&app, None, false)?;
                crate::guard::validate(&inventory.files, &self.hooks.guards)?;
                validate_route_data(&inventory.files, &self.hooks)?;
                let sources = Arc::new(read_indexed_templates(&app, &inventory)?);
                let hashes = crate::security::collect_hashes(
                    sources
                        .iter()
                        .filter(|(name, _)| name.ends_with(".html"))
                        .map(|(name, source)| (name.as_str(), source.text.as_str())),
                )?;
                ensure!(
                    hashes == manifest.approved_script_hashes,
                    "approved scripts changed since publication; rebuild site"
                );
                let routes = if config.routing.runtime
                    || !self.hooks.guards.is_empty()
                    || sources.iter().any(|(name, source)| {
                        !crate::api::is_json_source(name)
                            && source
                                .declaration
                                .as_ref()
                                .is_some_and(|d| d.mode != directives::Mode::Static)
                    }) {
                    {
                        let (assets, _, _, routes) = discover_pages(
                            &app,
                            &sources,
                            &config,
                            &self.hooks,
                            runtime,
                            Discovery {
                                collection_build: None,
                                test_render: false,
                                files: &inventory.files,
                            },
                        )?;
                        for (path, plan) in assets {
                            ensure!(
                                manifest
                                    .entries
                                    .get(&path)
                                    .is_some_and(|entry| entry.output_hash == plan.key),
                                "metadata image changed since publication; rebuild site"
                            );
                        }
                        routes
                    }
                } else {
                    Vec::new()
                };
                (sources, routes)
            } else {
                (Arc::new(Sources::new()), Vec::new())
            };
        config
            .security
            .approve_scripts(manifest.approved_script_hashes.clone())?;
        if !routes.is_empty() {
            config.routing.runtime = true;
            config.validate()?;
            for (path, entry) in &manifest.entries {
                validate_runtime_output(path, entry.route_source.as_deref(), &routes)?;
            }
            for item in WalkDir::new(&output) {
                let item = item?;
                if item.file_type().is_file() {
                    let path = relative_name(&output, item.path())?;
                    if !manifest.entries.contains_key(&path) {
                        validate_runtime_output(&path, None, &routes)?;
                    }
                }
            }
        }
        let private = PrivatePublication::load(&output, &manifest.private_entries, &routes)?;
        let (_, inventory) = self
            .runtime_images
            .configure(
                &root,
                &output,
                &config.images,
                &config.cache,
                &manifest.image_catalog,
                &application_lock(&root)?,
            )
            .inspect_err(|_| self.runtime_images.disable())?;
        let static_files = Self::prepare_cache(&config, &output, lease, &manifest, true);
        if !config.routing.runtime
            && !config.images.runtime_enabled()
            && !has_status_templates(&sources)
        {
            self.publish_site(static_files, None, inventory);
            return Ok(());
        }
        let images = if config.images.any_enabled() {
            manifest.image_catalog
        } else {
            ImageCatalog::new()
        };
        self.publish_site(
            static_files,
            Some(
                RuntimeSite::new(
                    sources,
                    Arc::new(images),
                    Arc::new(
                        if (config.cache.enabled && config.cache.fingerprint_assets)
                            || config.javascript.enabled
                            || config.css.enabled
                        {
                            manifest.asset_catalog
                        } else {
                            AssetCatalog::new()
                        },
                    ),
                    config,
                    routes,
                    Arc::clone(&self.hooks),
                    Arc::new(manifest.public_env),
                )
                .with_private(private),
            ),
            inventory,
        );
        Ok(())
    }
    pub(crate) fn published_snapshot(&self) -> Arc<PublishedSite> {
        self.published
            .read()
            .expect("publication snapshot lock")
            .clone()
    }
    pub(super) fn prepare_cache(
        config: &Config,
        dist: &Path,
        lease: Option<fs::File>,
        manifest: &Manifest,
        verify_hash: bool,
    ) -> http_cache::Snapshot {
        let mut snapshot = http_cache::Snapshot::from_files(
            config,
            dist,
            lease,
            verify_hash,
            manifest.redirects.clone(),
            manifest
                .entries
                .get("404.html")
                .is_some_and(|e| e.kind == Kind::NotFound),
            manifest.entries.iter().map(|(path, entry)| {
                let source_kind = if entry.kind == Kind::Compressed {
                    path.rsplit_once('.')
                        .and_then(|(source, _)| manifest.entries.get(source))
                        .map_or(entry.kind, |source| source.kind)
                } else {
                    entry.kind
                };
                (
                    path.as_str(),
                    entry.output_hash.as_str(),
                    matches!(source_kind, Kind::Image | Kind::Versioned),
                    matches!(source_kind, Kind::Page | Kind::Fragment | Kind::NotFound),
                    entry.kind == Kind::Page,
                    entry.output_stamp,
                    entry.kind == Kind::Compressed,
                )
            }),
        );
        snapshot.static_json = manifest
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                if entry.kind != Kind::Json {
                    return None;
                }
                Some((path.clone(), entry.route_source.clone()?))
            })
            .collect();
        snapshot
    }
    pub(super) fn publish_site(
        &self,
        files: http_cache::Snapshot,
        runtime: Option<RuntimeSite>,
        inventory: Arc<runtime_images::Inventory>,
    ) {
        let mut guard = self.published.write().expect("publication snapshot lock");
        if let (Some(next), Some(old)) = (runtime.as_ref(), guard.runtime.as_ref())
            && Arc::ptr_eq(&next.hooks, &old.hooks)
        {
            next.isr
                .inherit(&old.isr, |key, value| next.valid_cached(key, value));
        }
        *guard = Arc::new(PublishedSite {
            files,
            runtime: runtime.map(Arc::new),
            inventory,
        });
    }
    /// Uncached synchronous rendering, useful for application-owned response policies.
    pub fn runtime_page(&self, path: &str) -> Result<Option<String>> {
        let snapshot = self.published_snapshot().runtime.clone();
        ensure!(
            snapshot.as_ref().is_none_or(|site| !site.guarded(path)),
            "guarded routes require native request dispatch"
        );
        if snapshot.as_ref().is_some_and(|site| {
            site.hooks.runtime_data_async.is_some()
                || site.match_route(path).is_some_and(|(route, _)| {
                    matches!(
                        site.hooks.route_data.get(route.pattern.name()),
                        Some(RouteData::Async(_))
                    )
                })
        }) {
            ensure!(
                tokio::runtime::Handle::try_current().is_err(),
                "use runtime_page_async().await with an async data provider"
            );
            return tokio::runtime::Runtime::new()?.block_on(self.runtime_page_async(path));
        }
        match snapshot {
            Some(site) if site.config.routing.runtime => {
                site.render(path, None).map(|v| v.map(|r| r.html))
            }
            _ => Ok(None),
        }
    }
    /// Uncached rendering using either kind of runtime provider.
    pub async fn runtime_page_async(&self, path: &str) -> Result<Option<String>> {
        let snapshot = self.published_snapshot().runtime.clone();
        let Some(site) = snapshot.filter(|site| site.config.routing.runtime) else {
            return Ok(None);
        };
        ensure!(
            !site.guarded(path),
            "guarded routes require native request dispatch"
        );
        let permit = site.slots.clone().acquire_owned().await?;
        Ok(tokio::spawn(RuntimeSite::render_async(
            site,
            path.to_owned(),
            permit,
            None,
        ))
        .await??
        .map(|value| value.html))
    }
    /// Invalidate a concrete canonical runtime path (slash aliases normalize).
    /// An in-flight generation is detached and cannot repopulate the cache.
    pub fn invalidate_isr_path(&self, path: &str) -> bool {
        let site = self.published.read().expect("publication snapshot lock");
        let guard = &site.runtime;
        guard.as_ref().is_some_and(|site| {
            site.match_route(path).is_some_and(|(route, _)| {
                site.isr
                    .invalidate_path(&route.canonical(path, site.config.routing.trailing_slash))
            })
        })
    }
    /// Invalidate all opted-in dynamic paths and in-flight renders carrying a tag.
    pub fn invalidate_isr_tag(&self, tag: &str) -> usize {
        let site = self.published.read().expect("publication snapshot lock");
        let guard = &site.runtime;
        guard
            .as_ref()
            .map_or(0, |site| site.isr.invalidate_tag(tag))
    }
    pub fn isr_stats(&self) -> isr::IsrStats {
        self.published_snapshot()
            .runtime
            .as_ref()
            .map_or_else(isr::IsrStats::default, |site| site.isr.stats())
    }
    /// Inspect the registered deferred inventory and the bounded runtime disk cache.
    pub fn image_cache_stats(&self) -> crate::ImageCacheStats {
        self.runtime_images.stats()
    }
    pub(crate) async fn request_image(
        &self,
        site: &PublishedSite,
        path: &str,
    ) -> runtime_images::Delivery {
        self.runtime_images.request(&site.inventory, path).await
    }

    /// Build changed pages, fragments and assets, or explicitly rebuild all.
    pub fn build(&self, mode: BuildMode) -> Result<BuildReport> {
        self.build_with(mode.into())
    }
    pub fn build_with(&self, options: BuildOptions) -> Result<BuildReport> {
        if options.test_render {
            return self.build_inner(options, None);
        }
        self.with_provider_runtime("rebuild_with", |runtime| self.build_inner(options, runtime))
    }

    pub(super) fn with_provider_runtime<T>(
        &self,
        async_method: &str,
        operation: impl FnOnce(Option<&tokio::runtime::Handle>) -> Result<T>,
    ) -> Result<T> {
        if self.hooks.static_params_async.is_none()
            && !self
                .hooks
                .route_params
                .values()
                .any(|provider| matches!(provider, RouteParams::Async(_)))
            && !self
                .hooks
                .collections
                .values()
                .any(|source| source.is_async())
        {
            return operation(None);
        }
        ensure!(
            tokio::runtime::Handle::try_current().is_err(),
            "use {async_method}().await with asynchronous static providers"
        );
        let runtime = tokio::runtime::Runtime::new()?;
        operation(Some(runtime.handle()))
    }

    pub(super) fn build_inner(
        &self,
        mut options: BuildOptions,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<BuildReport> {
        if options.test_render {
            options.mode = BuildMode::Full;
            options.publish = false;
        }
        let mode = options.mode;
        let start = Instant::now();
        let root = self.root.canonicalize().context("open site root")?;
        let dist = root.join("dist");
        let cache = root.join(".next-rust");
        let _lock = open_build_lock(&cache, false)?;
        let lifecycle = BuildContext {
            root,
            output_dir: dist,
            cache_dir: cache,
            mode,
            options,
            resources: super::BuildResources::detect(self.build_memory_limit)?,
        };
        lifecycle.resources.require_memory(1, "start build")?;
        if !options.test_render {
            for (index, hook) in self.hooks.before.iter().enumerate() {
                hook(&lifecycle)
                    .with_context(|| format!("before_build hook {} failed", index + 1))?;
            }
        }
        let mut report = pipeline::run(self, &lifecycle, runtime)?;
        report.resources = lifecycle.resources.usage();
        report.elapsed = start.elapsed();
        if !options.publish {
            return Ok(report);
        }
        for (index, hook) in self.hooks.after.iter().enumerate() {
            if let Err(error) = hook(&lifecycle, &report) {
                report.elapsed = start.elapsed();
                return Err(PublishedBuildError {
                    report,
                    hook_index: index + 1,
                    error,
                }
                .into());
            }
        }
        report.elapsed = start.elapsed();
        Ok(report)
    }
}

pub(super) struct BuildLock(fs::File);

impl Drop for BuildLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing the descriptor. On Unix a concurrent
        // fork may briefly retain a duplicate until exec, which must not extend
        // our lock beyond the completed build.
        let _ = self.0.unlock();
    }
}

pub(super) fn open_build_lock(cache: &Path, shared: bool) -> Result<BuildLock> {
    ensure_directory(cache, true)?;
    let lock_path = cache.join("build.lock");
    reject_symlink(&lock_path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .context("open build lock")?;
    if shared {
        file.try_lock_shared().context("site already being built")?;
    } else {
        file.try_lock().context("site already being built")?;
    }
    Ok(BuildLock(file))
}

#[cfg(all(test, unix))]
mod lock_tests {
    use super::*;

    #[test]
    fn finished_build_unlocks_even_if_a_duplicate_descriptor_is_alive() {
        let temp = tempfile::tempdir().unwrap();
        let lock = open_build_lock(temp.path(), false).unwrap();
        let duplicate = lock.0.try_clone().unwrap();
        assert!(open_build_lock(temp.path(), false).is_err());
        drop(lock);
        let next = open_build_lock(temp.path(), false).unwrap();
        drop(duplicate);
        drop(next);
    }
}
