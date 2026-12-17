//! Published runtime snapshots, request-time dispatch and rendering.
mod fallbacks;
mod routes;
use super::{
    builder::{Hooks, RouteData},
    discovery::{content_base, has_status_templates, metadata_needed, resolve_metadata},
    filesystem::{hash_json, safe_relative},
    manifest::{Dependencies, Kind, RenderPlan, Sources, StaticRow, dependency_hash},
    renderer::render_page,
};
use super::{
    decoration::{Decoration, Surface},
    directives,
};
use crate::{
    assets::{AssetCatalog, AssetDeps},
    config::Config,
    env::{self, EnvDeps, PublicEnv},
    http_cache,
    images::{self, ImageCatalog},
    isr, navigation, runtime_images, sitemap,
};
use anyhow::{Context, Result, ensure};
pub(super) use routes::{PrivatePublication, RuntimeRoute, validate_runtime_output};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[derive(Default)]
pub(crate) struct PublishedSite {
    pub(crate) files: http_cache::Snapshot,
    pub(super) runtime: Option<Arc<RuntimeSite>>,
    pub(super) inventory: Arc<runtime_images::Inventory>,
}
impl PublishedSite {
    pub(crate) fn guarded_runtime(&self, path: &str) -> bool {
        self.runtime.as_ref().is_some_and(|site| site.guarded(path))
    }
    /// Resolve only an exact variant registered by the build, without arbitrary source resolution.
    pub(crate) fn image_runtime_enabled(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|site| site.config.images.runtime_enabled())
    }
    pub(crate) fn image_variant(
        &self,
        src: &str,
        width: u32,
        format: crate::config::ImageFormat,
    ) -> Option<String> {
        let site = self
            .runtime
            .as_ref()
            .filter(|site| site.config.images.runtime_enabled())?;
        let path = src.strip_prefix('/')?;
        if !safe_relative(path) {
            return None;
        }
        let variant = site
            .images
            .get(path)?
            .variants
            .iter()
            .find(|v| v.width == width && v.format == format)?;
        // Cache records are local generated data; only redirect to a safe framework artifact.
        let filename = variant.path.strip_prefix("_next-rust/images/")?;
        let (hash, ext) = filename.rsplit_once('.')?;
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || ext != format.extension()
        {
            return None;
        }
        Some(format!("/{}", variant.path))
    }

    pub(crate) fn runtime_pattern(&self, path: &str) -> Option<&str> {
        self.runtime
            .as_ref()?
            .match_route(path)
            .map(|(route, _)| route.pattern.name())
    }
    pub(crate) async fn status_html(&self, path: &str, status: u16) -> Option<String> {
        let site = self
            .runtime
            .clone()
            .filter(|site| site.has_status_templates)?;
        // Fallback templates share the runtime rendering budget. Under load
        // prefer the original status with a minimal body to unbounded work.
        let permit = site.slots.clone().try_acquire_owned().ok()?;
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            site.status_html(&path, status)
        })
        .await
        .ok()?
        .ok()
        .flatten()
    }

    pub(crate) async fn runtime_request(
        &self,
        request: crate::middleware::Request,
    ) -> Result<RuntimeResponse> {
        let path = request.path().to_owned();
        let snapshot = self.runtime.clone();
        let Some(site) = snapshot.filter(|site| site.config.routing.runtime) else {
            return Ok(RuntimeResponse::NotFound);
        };
        let Some((route, _)) = site.match_route(&path) else {
            return Ok(RuntimeResponse::NotFound);
        };
        let guarded = !route.guards.is_empty();
        if guarded && let Some(response) = crate::guard::check(&route.guards, request.clone()).await
        {
            return Ok(RuntimeResponse::GuardDenied(response));
        }
        if !matches!(
            *request.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        ) {
            return Ok(RuntimeResponse::MethodNotAllowed);
        }
        if route.private_static {
            let canonical = route.canonical(&path, site.config.routing.trailing_slash);
            return Ok(site
                .private
                .read(route, &canonical)
                .await?
                .map_or(RuntimeResponse::NotFound, RuntimeResponse::PrivateStatic));
        }
        let allow_cache = crate::server::cache_allowed(request.headers(), request.uri(), guarded);
        let policy = route.policy.clone().filter(|_| allow_cache);
        let canonical = route.canonical(&path, site.config.routing.trailing_slash);
        if let Some(policy) = policy {
            let lookup = site.isr.request(&canonical, &policy, &site.slots);
            match lookup {
                isr::Lookup::Hit(value) => {
                    Ok(RuntimeResponse::Found(value.html.clone(), isr::Status::Hit))
                }
                isr::Lookup::Stale(value, refresh) => {
                    if let Some(start) = refresh {
                        RuntimeSite::start_regeneration(site, canonical, start);
                    }
                    Ok(RuntimeResponse::Found(
                        value.html.clone(),
                        isr::Status::Stale,
                    ))
                }
                isr::Lookup::Start(start) => {
                    let flight = start.flight.clone();
                    RuntimeSite::start_regeneration(site, canonical, start);
                    RuntimeSite::completed(flight.wait().await)
                }
                isr::Lookup::Wait(flight) => {
                    let completed = flight.wait().await;
                    // A row-level privacy policy may reject the generated
                    // representation. Only its initiating request receives it.
                    if matches!(&completed,isr::Completed::Ready(Some(value)) if !value.cacheable) {
                        RuntimeSite::render_uncached(site, canonical, Some(request)).await
                    } else {
                        RuntimeSite::completed(completed)
                    }
                }
                isr::Lookup::Busy => Ok(RuntimeResponse::Busy),
            }
        } else {
            RuntimeSite::render_uncached(site, canonical, Some(request)).await
        }
    }
}

pub(crate) enum RuntimeResponse {
    Found(String, isr::Status),
    PrivateStatic(String),
    GuardDenied(axum::response::Response),
    MethodNotAllowed,
    NotFound,
    Busy,
}
pub(super) struct RuntimeSite {
    pub(super) sources: Arc<Sources>,
    pub(super) images: Arc<ImageCatalog>,
    pub(super) assets: Arc<AssetCatalog>,
    pub(super) config: Config,
    base: url::Url,
    pub(super) navigation: Option<navigation::Script>,
    pub(super) routes: Vec<RuntimeRoute>,
    pub(super) hooks: Arc<Hooks>,
    pub(super) public_env: Arc<PublicEnv>,
    pub(super) slots: Arc<tokio::sync::Semaphore>,
    pub(super) isr: isr::Cache<RuntimeRendered>,
    pub(super) private: PrivatePublication,
    pub(super) has_status_templates: bool,
}
#[derive(Clone)]
pub(super) struct RuntimeRendered {
    pub(super) html: String,
    pub(super) cacheable: bool,
    pub(super) route_key: String,
    pub(super) seed_hash: Option<String>,
    pub(super) templates: Dependencies,
    pub(super) image_deps: Dependencies,
    pub(super) auto_deps: images::AutoDependencies,
    pub(super) asset_deps: AssetDeps,
    pub(super) env_deps: EnvDeps,
}
impl RuntimeRendered {
    pub(super) fn bytes(&self) -> usize {
        // Account for HTML, dependency keys/digests and bounded per-entry metadata.
        self.html.len()
            + self.route_key.len()
            + 512
            + self
                .templates
                .iter()
                .chain(&self.image_deps)
                .chain(&self.asset_deps)
                .chain(&self.env_deps)
                .map(|(k, v)| k.len() + v.as_ref().map_or(0, String::len) + 96)
                .sum::<usize>()
            + self
                .auto_deps
                .iter()
                .map(|(k, v)| k.len() + v.as_ref().map_or(0, String::len) + 96)
                .sum::<usize>()
    }
}
impl RuntimeSite {
    pub(super) fn new(
        sources: Arc<Sources>,
        images: Arc<ImageCatalog>,
        assets: Arc<AssetCatalog>,
        config: Config,
        routes: Vec<RuntimeRoute>,
        hooks: Arc<Hooks>,
        public_env: Arc<PublicEnv>,
    ) -> Self {
        let slots = Arc::new(tokio::sync::Semaphore::new(
            config.routing.max_concurrent.clamp(1, 32),
        ));
        let isr = isr::Cache::new(config.isr.clone());
        let navigation = navigation::script(&config.navigation, &config.security)
            .expect("validated navigation settings");
        let has_status_templates = has_status_templates(&sources);
        let base = content_base(&config).expect("validated site base");
        Self {
            sources,
            images,
            assets,
            config,
            base,
            navigation,
            routes,
            hooks,
            public_env,
            slots,
            isr,
            private: PrivatePublication::default(),
            has_status_templates,
        }
    }
    pub(super) fn with_private(mut self, private: PrivatePublication) -> Self {
        self.private = private;
        self
    }
    pub(super) fn match_route(&self, path: &str) -> Option<(&RuntimeRoute, Value)> {
        if path == "/_next-rust" || path.starts_with("/_next-rust/") || env::protected_uri(path) {
            return None;
        }
        let filename = path
            .rsplit('/')
            .next()
            .filter(|name| crate::routing::is_fragment_file(name));
        let parent = match filename {
            Some(name) => {
                let parent = path.strip_suffix(name)?.strip_suffix('/')?;
                if parent.ends_with('/') {
                    return None;
                }
                if parent.is_empty() { "/" } else { parent }
            }
            None => path,
        };
        let parts = crate::routing::request_segments(parent)?;
        self.routes.iter().find_map(|route| {
            let matching_kind = match filename {
                Some(name) => route.kind == Kind::Fragment && route.filename == name,
                None => route.kind == Kind::Page,
            };
            if matching_kind {
                route
                    .pattern
                    .match_segments(&parts)
                    .map(|params| (route, params))
            } else {
                None
            }
        })
    }
    pub(super) fn guarded(&self, path: &str) -> bool {
        !self.hooks.guards.is_empty()
            && self
                .match_route(path)
                .is_some_and(|(route, _)| !route.guards.is_empty())
    }
    pub(super) fn seed_hash(&self, route: &RuntimeRoute, path: &str) -> Option<String> {
        if self.hooks.route_data.contains_key(route.pattern.name())
            || self.hooks.runtime_data.is_some()
            || self.hooks.runtime_data_async.is_some()
        {
            return None;
        }
        route
            .seed_data
            .get(path)
            .and_then(|data| hash_json(data.as_ref()).ok())
    }
    pub(super) fn valid_cached(&self, path: &str, value: &RuntimeRendered) -> bool {
        let Some((route, _)) = self.match_route(path) else {
            return false;
        };
        route.policy.is_some()
            && route.key == value.route_key
            && self.seed_hash(route, path) == value.seed_hash
            && value
                .templates
                .iter()
                .all(|(name, hash)| dependency_hash(&self.sources, name) == hash.as_deref())
            && value
                .image_deps
                .iter()
                .all(|(name, hash)| self.images.get(name).map(|s| &s.fingerprint) == hash.as_ref())
            && value
                .auto_deps
                .iter()
                .all(|(name, hash)| self.images.get(name).map(|s| &s.fingerprint) == hash.as_ref())
            && value
                .asset_deps
                .iter()
                .all(|(name, hash)| self.assets.get(name).map(|a| &a.hash) == hash.as_ref())
            && self.public_env.matches(&value.env_deps)
    }
    pub(super) async fn render_uncached(
        site: Arc<Self>,
        path: String,
        request: Option<crate::middleware::Request>,
    ) -> Result<RuntimeResponse> {
        let Ok(permit) = site.slots.clone().try_acquire_owned() else {
            return Ok(RuntimeResponse::Busy);
        };
        // Preserve task panic isolation but cancel uncached async work when
        // the request future is dropped. Blocking renders keep their permit
        // until their non-cancellable worker finishes.
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let task = tokio::spawn(Self::render_async(site, path, permit, request));
        let _abort = AbortOnDrop(task.abort_handle());
        let rendered = task.await??;
        Ok(rendered.map_or(RuntimeResponse::NotFound, |r| {
            RuntimeResponse::Found(r.html, isr::Status::Bypass)
        }))
    }
    pub(super) fn context(
        &self,
        route: &RuntimeRoute,
        params: Value,
        request: Option<crate::middleware::Request>,
    ) -> crate::data::Context {
        crate::data::Context {
            pattern: route.pattern.name().to_owned(),
            endpoint: route.filename.clone(),
            cache: self.hooks.data_cache.clone(),
            params,
            request: if route.policy.is_some() {
                None
            } else {
                request
            },
        }
    }
    pub(super) async fn render_async(
        site: Arc<Self>,
        path: String,
        permit: tokio::sync::OwnedSemaphorePermit,
        request: Option<crate::middleware::Request>,
    ) -> Result<Option<RuntimeRendered>> {
        let Some((route, params)) = site.match_route(&path) else {
            return Ok(None);
        };
        let duration = Duration::from_secs(site.config.routing.provider_timeout_seconds);
        let data = match site.hooks.route_data.get(route.pattern.name()) {
            Some(RouteData::Async(provider)) => Some(
                tokio::time::timeout(duration, async {
                    provider(site.context(route, params, request.clone())).await
                })
                .await
                .context("async route provider deadline exceeded")??,
            ),
            Some(RouteData::Sync(_)) => None,
            None => match &site.hooks.runtime_data_async {
                Some(provider) => Some(
                    tokio::time::timeout(duration, async {
                        provider(route.pattern.name().to_owned(), params).await
                    })
                    .await
                    .context("async runtime provider deadline exceeded")??,
                ),
                None => None,
            },
        };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match data {
                Some(data) => site.render_with_data(&path, data),
                None => site.render(&path, request),
            }
        })
        .await?
    }
    pub(super) fn completed(result: isr::Completed<RuntimeRendered>) -> Result<RuntimeResponse> {
        match result {
            isr::Completed::Ready(Some(value)) => Ok(RuntimeResponse::Found(
                value.html.clone(),
                if value.cacheable {
                    isr::Status::Miss
                } else {
                    isr::Status::Bypass
                },
            )),
            isr::Completed::Ready(None) => Ok(RuntimeResponse::NotFound),
            isr::Completed::Failed => Err(anyhow::anyhow!("ISR render failed")),
        }
    }
    pub(super) fn start_regeneration(
        site: Arc<Self>,
        key: String,
        start: isr::Start<RuntimeRendered>,
    ) {
        // This independent task owns the permit and finishes even if the HTTP
        // caller disconnects. Invalidations detach the flight from storage.
        tokio::spawn(async move {
            let render_site = site.clone();
            let path = key.clone();
            let permit = start.permit;
            let rendered = tokio::spawn(Self::render_async(render_site, path, permit, None)).await;
            let (result, size) = match rendered {
                Ok(Ok(Some(value))) => {
                    let size = value.cacheable.then(|| value.bytes());
                    (isr::Completed::Ready(Some(Arc::new(value))), size)
                }
                Ok(Ok(None)) => (isr::Completed::Ready(None), None),
                _ => {
                    eprintln!("ISR generation failed");
                    (isr::Completed::Failed, None)
                }
            };
            site.isr.finish(&key, &start.flight, result, size);
        });
    }
    pub(super) fn render(
        &self,
        path: &str,
        request: Option<crate::middleware::Request>,
    ) -> Result<Option<RuntimeRendered>> {
        let Some((route, params)) = self.match_route(path) else {
            return Ok(None);
        };
        let canonical = route.canonical(path, self.config.routing.trailing_slash);
        let data = if let Some(RouteData::Sync(provider)) =
            self.hooks.route_data.get(route.pattern.name())
        {
            provider(self.context(route, params.clone(), request))?
        } else if let Some(provider) = &self.hooks.runtime_data {
            provider(route.pattern.name(), &params)?
        } else if let Some(seed) = route.seed_data.get(&canonical) {
            Some(seed.as_ref().clone())
        } else {
            route.default_data.as_ref().map(|defaults| {
                let mut data = defaults.as_object().cloned().unwrap_or_default();
                data.extend(params.as_object().expect("params object").clone());
                Value::Object(data)
            })
        };
        self.render_with_data(path, data)
    }
    pub(super) fn render_with_data(
        &self,
        path: &str,
        data: Option<Value>,
    ) -> Result<Option<RuntimeRendered>> {
        let Some((route, params)) = self.match_route(path) else {
            return Ok(None);
        };
        let canonical = route.canonical(path, self.config.routing.trailing_slash);
        self.render_route_with_data(route, canonical, params, data)
    }
    pub(super) fn render_route_with_data(
        &self,
        route: &RuntimeRoute,
        canonical: String,
        params: Value,
        data: Option<Value>,
    ) -> Result<Option<RuntimeRendered>> {
        let Some(mut data) = data else {
            return Ok(None);
        };
        data.sort_all_objects();
        ensure!(data.is_object(), "runtime page data must be an object");
        let cacheable = route.policy.is_some()
            && self
                .hooks
                .runtime_cache_policy
                .as_ref()
                .is_none_or(|p| p(route.pattern.name(), &params, &data));
        let metadata = if route.kind == Kind::Page && metadata_needed(&self.config) {
            Some(Box::new(resolve_metadata(
                &self.config,
                &self.hooks,
                route.inherited.clone(),
                &canonical,
                &params,
                &data,
            )?))
        } else {
            None
        };
        let plan = RenderPlan {
            source: route.source.clone(),
            layouts: route.layouts.clone(),
            route: canonical.clone(),
            params,
            data: StaticRow::Memory(Arc::new(data)),
            metadata,
        };
        let access = if route.policy.is_some() {
            directives::Access::Incremental
        } else {
            directives::Access::Server
        };
        let rendered = render_page(
            &plan,
            &self.sources,
            &self.images,
            &self.public_env,
            false,
            access,
        )?;
        let surface = match (route.kind == Kind::Page, route.server_only) {
            (true, false) => Surface::PublicPage,
            (true, true) => Surface::PrivatePage,
            (false, false) => Surface::PublicFragment,
            (false, true) => Surface::PrivateFragment,
        };
        let decorated = Decoration::new(
            &self.config,
            &self.base,
            &self.images,
            &self.assets,
            self.navigation.as_ref(),
        )
        .apply(rendered.html, &plan, surface)?;
        let html = decorated.html;
        let cacheable = cacheable
            && (route.policy.as_ref().is_some_and(|p| p.cache_noindex)
                || !sitemap::rendered_noindex(&html)?);
        Ok(Some(RuntimeRendered {
            html,
            cacheable,
            route_key: route.key.clone(),
            seed_hash: self.seed_hash(route, &canonical),
            templates: rendered.dependencies,
            image_deps: rendered.image_dependencies,
            auto_deps: decorated.auto_images,
            asset_deps: decorated.assets,
            env_deps: rendered.env_dependencies,
        }))
    }
}
