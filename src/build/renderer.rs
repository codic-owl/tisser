//! Template evaluation and application-owned fragment renderer.
use super::{
    decoration::{Decoration, Surface},
    directives,
};
use super::{
    discovery::{content_base, read_templates},
    filesystem::{ensure_directory, safe_relative},
    manifest::{Dependencies, RenderPlan, Sources, StaticRow, dependency_hash},
    publication,
};
use crate::{
    assets::{self, AssetCatalog},
    config::Config,
    env::{EnvDeps, PublicEnv},
    images::{self, ImageCatalog},
    sitemap,
};
use anyhow::{Result, ensure};
use minijinja::{
    Environment, TemplateSource, UndefinedBehavior, context, value::Value as TemplateValue,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

/// A snapshot of application templates for request-time HTML fragments.
/// The same MiniJinja renderer is used by the static builder. Load once at
/// server startup; construct a new snapshot when templates change.
#[derive(Clone)]
pub struct Renderer {
    pub(super) sources: Arc<Sources>,
    pub(super) images: Arc<ImageCatalog>,
    pub(super) assets: Arc<AssetCatalog>,
    pub(super) base: url::Url,
    config: Config,
    pub(super) public_env: Arc<PublicEnv>,
}

impl Renderer {
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let app = root.join("app");
        ensure_directory(&app, false)?;
        let mut config = Config::load(root)?;
        let output = publication::resolve_output(&root.join("dist"))?;
        let _lease = publication::lease(&output)?;
        let manifest_path = publication::manifest_path(root, &output)?;
        let manifest = publication::load_manifest(root, &output)?;
        let public_env = if manifest_path.is_some() {
            manifest.public_env.clone()
        } else {
            PublicEnv::load(root, &config.env)?
        };
        let sources = Arc::new(read_templates(&app)?);
        let hashes = crate::security::collect_hashes(
            sources
                .iter()
                .map(|(name, source)| (name.as_str(), source.text.as_str())),
        )?;
        if manifest_path.is_some() {
            ensure!(
                hashes == manifest.approved_script_hashes,
                "approved scripts changed since publication; rebuild site"
            );
        }
        config.security.approve_scripts(hashes)?;
        Ok(Self {
            sources,
            images: Arc::new(if config.images.any_enabled() {
                manifest.image_catalog
            } else {
                ImageCatalog::new()
            }),
            assets: Arc::new(
                if (config.cache.enabled && config.cache.fingerprint_assets)
                    || config.javascript.enabled
                    || config.css.enabled
                {
                    manifest.asset_catalog
                } else {
                    AssetCatalog::new()
                },
            ),
            base: content_base(&config)?,
            config,
            public_env: Arc::new(public_env),
        })
    }

    /// Render a trusted app-relative template, without page layouts, using
    /// request-specific data. Only HTML should be returned to an HTMX target.
    pub fn fragment(&self, template: &str, data: Value) -> Result<String> {
        ensure!(safe_relative(template), "invalid template name: {template}");
        ensure!(data.is_object(), "fragment data must be an object");
        ensure!(
            self.sources
                .get(template)
                .is_none_or(|source| source.guards.is_empty()),
            "guarded templates require native route dispatch"
        );
        let plan = RenderPlan {
            source: template.to_owned(),
            layouts: Vec::new(),
            route: String::new(),
            params: Value::Object(Map::new()),
            data: StaticRow::Memory(Arc::new(data)),
            metadata: None,
        };
        let html = render_page(
            &plan,
            &self.sources,
            &self.images,
            &self.public_env,
            false,
            directives::Access::Server,
        )?
        .html;
        Ok(
            Decoration::new(&self.config, &self.base, &self.images, &self.assets, None)
                .apply(html, &plan, Surface::PublicFragment)?
                .html,
        )
    }
}

pub(super) struct Rendered {
    pub(super) html: String,
    pub(super) dependencies: Dependencies,
    pub(super) env_dependencies: EnvDeps,
    pub(super) image_dependencies: Dependencies,
    pub(super) sitemap_content: Option<sitemap::ContentRecord>,
}
/// Environments are checked out exclusively for one render, then reused by the
/// build. MiniJinja's cached-template checks still run on every lookup, including
/// dynamic includes, to enforce the current route's access and dependencies.
pub(super) struct TemplateCache {
    sources: Arc<Sources>,
    idle: Mutex<Vec<RenderEnvironment>>,
    loads: Arc<AtomicUsize>,
    bytes_per_environment: u64,
}
impl TemplateCache {
    pub(super) fn new(sources: &Arc<Sources>, bytes_per_environment: u64) -> Self {
        Self {
            sources: Arc::clone(sources),
            idle: Mutex::new(Vec::new()),
            loads: Arc::new(AtomicUsize::new(0)),
            bytes_per_environment,
        }
    }
    pub(super) fn release_idle(&self) {
        self.idle.lock().expect("template environment pool").clear();
    }
    pub(super) fn loads(&self) -> usize {
        self.loads.load(Ordering::Relaxed)
    }
    pub(super) fn render(
        &self,
        plan: &RenderPlan,
        images: &Arc<ImageCatalog>,
        public_env: &Arc<PublicEnv>,
        capture_content: bool,
        access: directives::Access,
    ) -> Result<Rendered> {
        let cached = self.idle.lock().expect("template environment pool").pop();
        let mut cached = match cached {
            Some(cached) => cached,
            None => RenderEnvironment::new(&self.sources, Arc::clone(&self.loads))?,
        };
        let result = render_in(
            &mut cached,
            plan,
            &self.sources,
            images,
            public_env,
            capture_content,
            access,
        );
        // Discard failed environments so errors cannot leave partially loaded
        // templates or render-specific state in the reusable pool.
        if result.is_ok() {
            // Large sites with unique templates must not accumulate every
            // compiled template in every worker for the entire build.
            if cached.estimated_bytes.load(Ordering::Relaxed) > self.bytes_per_environment {
                cached.env.clear_templates();
                cached.estimated_bytes.store(0, Ordering::Relaxed);
            }
            cached.env.remove_global("defer_fragment");
            cached.env.remove_global("image");
            cached.env.remove_global("public_env");
            self.idle
                .lock()
                .expect("template environment pool")
                .push(cached);
        }
        result
    }
}

struct TemplateAccess {
    allowed_guards: Vec<String>,
    access: directives::Access,
    used: Arc<Mutex<BTreeSet<String>>>,
}

fn template_source<'a>(
    state: &Mutex<TemplateAccess>,
    sources: &'a Sources,
    name: &str,
) -> Result<Option<&'a super::manifest::Source>, minijinja::Error> {
    let state = state.lock().expect("template access lock");
    state
        .used
        .lock()
        .expect("template dependency lock")
        .insert(name.to_owned());
    let Some(source) = sources.get(name) else {
        return Ok(None);
    };
    if source
        .guards
        .iter()
        .any(|scope| !state.allowed_guards.contains(scope))
    {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!("cannot inline app/{name} across a guarded route boundary"),
        ));
    }
    if let Some(declaration) = &source.declaration
        && !state.access.allows(declaration.mode)
        && !(matches!(declaration.mode, directives::Mode::Incremental { .. })
            && name.rsplit('/').next() == Some("layout.html"))
    {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "cannot inline app/{name} into this rendering mode; declared at app/{}:1",
                declaration.source
            ),
        ));
    }
    Ok(Some(source))
}

struct RenderEnvironment {
    env: Environment<'static>,
    state: Arc<Mutex<TemplateAccess>>,
    estimated_bytes: Arc<AtomicU64>,
}
impl RenderEnvironment {
    fn new(sources: &Arc<Sources>, loads: Arc<AtomicUsize>) -> Result<Self> {
        let state = Arc::new(Mutex::new(TemplateAccess {
            allowed_guards: Vec::new(),
            access: directives::Access::Static,
            used: Arc::new(Mutex::new(BTreeSet::new())),
        }));
        let estimated_bytes = Arc::new(AtomicU64::new(0));
        let loader_bytes = Arc::clone(&estimated_bytes);
        let loader_state = Arc::clone(&state);
        let loader_sources = Arc::clone(sources);
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Strict);
        env.set_syntax(
            minijinja::syntax::SyntaxConfig::builder()
                .keep_trailing_newline(true)
                .build()?,
        );
        env.set_auto_reload(true);
        env.set_loader(move |name| {
            let Some(source) = template_source(&loader_state, &loader_sources, name)? else {
                return Ok(None);
            };
            loads.fetch_add(1, Ordering::Relaxed);
            loader_bytes.fetch_add(
                (source.text.len() as u64)
                    .saturating_mul(8)
                    .saturating_add(4096),
                Ordering::Relaxed,
            );
            let check_state = Arc::clone(&loader_state);
            let check_sources = Arc::clone(&loader_sources);
            let name = name.to_owned();
            Ok(Some(
                TemplateSource::new(source.text.clone()).with_uptodate_check(move || {
                    // Returning false invokes the loader, which reports the same
                    // access error as an uncached lookup. The source snapshot itself
                    // is immutable for the life of the build.
                    template_source(&check_state, &check_sources, &name)
                        .is_ok_and(|source| source.is_some())
                }),
            ))
        });
        env.add_function("font_preload", assets::font_preload);
        env.add_function("font", crate::fonts::helper);
        env.add_function("image_preload", assets::image_preload);
        Ok(Self {
            env,
            state,
            estimated_bytes,
        })
    }
}

pub(super) fn render_page(
    plan: &RenderPlan,
    sources: &Arc<Sources>,
    images: &Arc<ImageCatalog>,
    public_env: &Arc<PublicEnv>,
    capture_content: bool,
    access: directives::Access,
) -> Result<Rendered> {
    let mut cached = RenderEnvironment::new(sources, Arc::new(AtomicUsize::new(0)))?;
    render_in(
        &mut cached,
        plan,
        sources,
        images,
        public_env,
        capture_content,
        access,
    )
}

fn render_in(
    cached: &mut RenderEnvironment,
    plan: &RenderPlan,
    sources: &Arc<Sources>,
    images: &Arc<ImageCatalog>,
    public_env: &Arc<PublicEnv>,
    capture_content: bool,
    access: directives::Access,
) -> Result<Rendered> {
    let used = Arc::new(Mutex::new(BTreeSet::new()));
    *cached.state.lock().expect("template access lock") = TemplateAccess {
        allowed_guards: sources
            .get(&plan.source)
            .map(|source| source.guards.clone())
            .unwrap_or_default(),
        access,
        used: Arc::clone(&used),
    };
    let image_used = Arc::new(Mutex::new(BTreeSet::new()));
    let helper_used = Arc::clone(&image_used);
    let helper_images = Arc::clone(images);
    let (public, env_used) = public_env.template();
    let env = &mut cached.env;
    env.add_global("public_env", public);
    env.add_function(
        "image",
        move |src: String, alt: String, kwargs: minijinja::value::Kwargs| {
            helper_used
                .lock()
                .expect("image dependency lock")
                .insert(src.trim_start_matches('/').to_owned());
            images::render_image(&src, &alt, kwargs, &helper_images)
        },
    );
    // A reused environment may previously have rendered a page shell.
    env.remove_global("defer_fragment");
    // Only page shells can declare independently fetched route fragments.
    if plan.source.rsplit('/').next() == Some("page.html") {
        let folder = plan
            .source
            .rsplit_once('/')
            .map_or("", |(folder, _)| folder)
            .to_owned();
        let route = plan.route.clone();
        let deferred_sources = Arc::clone(sources);
        let deferred_used = Arc::clone(&used);
        env.add_function("defer_fragment", move |state: &minijinja::State, name: Option<String>| -> Result<TemplateValue, minijinja::Error> {
            let invalid = |message: &'static str| minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, message);
            if state.name().ends_with("loading.html") || state.name().ends_with("error.html") {
                return Err(invalid("fallback templates cannot defer more fragments"));
            }
            let filename = match name {
                Some(name) if crate::routing::valid_segment(&name) => format!("fragment.{name}.html"),
                Some(_) => return Err(invalid("invalid named fragment")),
                None => "fragment.html".to_owned(),
            };
            let join = |filename: &str| if folder.is_empty() { filename.to_owned() } else { format!("{folder}/{filename}") };
            let source = join(&filename);
            if !deferred_sources.contains_key(&source) { return Err(invalid("deferred fragment is missing in this route folder")); }
            deferred_used.lock().expect("template dependency lock").insert(format!("@deferred:{source}"));
            let render_fallback = |suffix: &str| -> Result<Option<String>, minijinja::Error> {
                let specific = join(&format!("{}.{suffix}.html", filename.trim_end_matches(".html")));
                let mut candidates = vec![specific];
                let mut parent = folder.as_str();
                loop {
                    candidates.push(if parent.is_empty() { format!("{suffix}.html") } else { format!("{parent}/{suffix}.html") });
                    if parent.is_empty() { break; }
                    parent = parent.rsplit_once('/').map_or("", |(parent, _)| parent);
                }
                for candidate in candidates {
                    deferred_used.lock().expect("template dependency lock").insert(candidate.clone());
                    if deferred_sources.contains_key(&candidate) {
                        let mut data = state.lookup("data").unwrap_or_default();
                        if suffix == "error" {
                            let mut fields = BTreeMap::new();
                            for key in data.try_iter()? {
                                if let Some(key) = key.as_str() { fields.insert(key.to_owned(), data.get_attr(key)?); }
                            }
                            fields.insert("status".to_owned(), TemplateValue::from(500));
                            data = TemplateValue::from(fields);
                        }
                        return Ok(Some(state.env().get_template(&candidate)?.render(context!(
                            route=>state.lookup("route"), params=>state.lookup("params"),
                            data=>data, metadata=>state.lookup("metadata")
                        ))?));
                    }
                }
                Ok(None)
            };
            let loading = render_fallback("loading")?.unwrap_or_else(|| "<span>Loading…</span>".into());
            let error = render_fallback("error")?.unwrap_or_else(|| "<span>Unable to load this section.</span>".into());
            let target = format!("{}/{}", route.trim_end_matches('/'), filename);
            Ok(TemplateValue::from_safe_string(format!("<div data-tisser-deferred=\"{}\" aria-busy=\"true\">{loading}<template data-tisser-error>{error}</template></div>", crate::metadata::escape(&target))))
        });
    }
    // Rolldown enables serde_json/arbitrary_precision through Cargo feature
    // unification. Converting JSON explicitly prevents its private Number
    // serialization marker from appearing as a MiniJinja map instead of a number.
    let params = json_template_value(&plan.params);
    let data = json_template_value(plan.data.data()?.as_ref());
    let metadata = json_template_value(&serde_json::to_value(&plan.metadata)?);
    let mut html = env
        .get_template(&plan.source)?
        .render(context!(route=>&plan.route,params=>&params,data=>&data,metadata=>&metadata))?;
    let sitemap_content = if capture_content {
        Some(sitemap::capture(&html, plan.metadata.as_deref())?)
    } else {
        None
    };
    for layout in plan.layouts.iter().rev() {
        html=env.get_template(layout)?.render(context!(route=>&plan.route,params=>&params,data=>&data,metadata=>&metadata,content=>TemplateValue::from_safe_string(html)))?;
    }
    if plan.source.rsplit('/').next() == Some("page.html") {
        html = crate::deferred::decorate(html)?;
    }
    let dependencies = used
        .lock()
        .expect("template dependency lock")
        .iter()
        .map(|name| {
            (
                name.clone(),
                dependency_hash(sources, name).map(str::to_owned),
            )
        })
        .collect();
    let image_dependencies = image_used
        .lock()
        .expect("image dependency lock")
        .iter()
        .map(|name| {
            (
                name.clone(),
                images.get(name).map(|info| info.fingerprint.clone()),
            )
        })
        .collect();
    Ok(Rendered {
        html,
        dependencies,
        env_dependencies: public_env.dependencies(&env_used),
        image_dependencies,
        sitemap_content,
    })
}

pub(super) fn json_template_value(value: &Value) -> TemplateValue {
    match value {
        Value::Null => TemplateValue::from(()),
        Value::Bool(b) => TemplateValue::from(*b),
        Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                TemplateValue::from(v)
            } else if let Some(v) = n.as_u64() {
                TemplateValue::from(v)
            } else if let Some(v) = n.as_f64() {
                TemplateValue::from(v)
            } else {
                TemplateValue::from(n.to_string())
            }
        }
        Value::String(s) => TemplateValue::from(s.as_str()),
        Value::Array(a) => a.iter().map(json_template_value).collect(),
        // MiniJinja 3 collects iterators into sequences, including tuples.
        // Construct a map explicitly so JSON objects retain attribute lookup.
        Value::Object(o) => TemplateValue::from(
            o.iter()
                .map(|(k, v)| (k.clone(), json_template_value(v)))
                .collect::<BTreeMap<_, _>>(),
        ),
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::build::manifest::Source;

    fn source(text: &str, guards: &[&str], declaration: Option<directives::Declaration>) -> Source {
        Source {
            text: text.into(),
            hash: crate::build::digest(text.as_bytes()),
            guards: guards.iter().map(|s| s.to_string()).collect(),
            declaration,
        }
    }
    fn plan(source: &str, choice: &str) -> RenderPlan {
        RenderPlan {
            source: source.into(),
            layouts: vec![],
            route: "/example/".into(),
            params: serde_json::json!({}),
            data: StaticRow::Memory(Arc::new(serde_json::json!({"choice":choice}))),
            metadata: None,
        }
    }
    #[test]
    fn cached_templates_track_only_current_dependencies_and_enforce_guards() {
        let sources = Arc::new(BTreeMap::from([
            (
                "page.html".into(),
                source("{% include data.choice %}", &[], None),
            ),
            (
                "guarded/page.html".into(),
                source("{% include data.choice %}", &["guarded"], None),
            ),
            (
                "missing-page.html".into(),
                source("{% include data.choice ignore missing %}", &[], None),
            ),
            (
                "env.html".into(),
                source("{{ public_env[data.choice] }}", &[], None),
            ),
            ("a.html".into(), source("alpha", &[], None)),
            ("b.html".into(), source("beta", &[], None)),
            ("secret.html".into(), source("secret", &["guarded"], None)),
            (
                "server.html".into(),
                source(
                    "server",
                    &[],
                    Some(directives::Declaration {
                        mode: directives::Mode::Server,
                        source: "server.html".into(),
                    }),
                ),
            ),
        ]));
        let cache = TemplateCache::new(&sources, 8 * super::super::resources::MIB);
        let images = Arc::new(ImageCatalog::new());
        let public = Arc::new(serde_json::from_value::<PublicEnv>(serde_json::json!({"declared":["PUBLIC_ONE","PUBLIC_TWO"], "values":{"PUBLIC_ONE":"one", "PUBLIC_TWO":"two"}})).unwrap());
        let render = |name, choice, access| {
            cache.render(&plan(name, choice), &images, &public, false, access)
        };
        let first = render("page.html", "a.html", directives::Access::Static).unwrap();
        assert_eq!(first.html, "alpha");
        assert_eq!(cache.loads(), 2);
        let second = render("page.html", "b.html", directives::Access::Static).unwrap();
        assert_eq!(second.html, "beta");
        assert_eq!(cache.loads(), 3);
        assert!(second.dependencies.contains_key("b.html"));
        assert!(!second.dependencies.contains_key("a.html"));
        assert_eq!(
            render("page.html", "a.html", directives::Access::Static)
                .unwrap()
                .html,
            "alpha"
        );
        assert_eq!(cache.loads(), 3);
        let missing = render(
            "missing-page.html",
            "missing.html",
            directives::Access::Static,
        )
        .unwrap();
        assert!(missing.html.is_empty());
        assert_eq!(missing.dependencies.get("missing.html"), Some(&None));
        let one = render("env.html", "PUBLIC_ONE", directives::Access::Static).unwrap();
        let two = render("env.html", "PUBLIC_TWO", directives::Access::Static).unwrap();
        assert_eq!(one.html, "one");
        assert_eq!(two.html, "two");
        assert!(one.env_dependencies.contains_key("PUBLIC_ONE"));
        assert!(!two.env_dependencies.contains_key("PUBLIC_ONE"));
        assert!(two.env_dependencies.contains_key("PUBLIC_TWO"));
        assert_eq!(
            render(
                "guarded/page.html",
                "secret.html",
                directives::Access::Static
            )
            .unwrap()
            .html,
            "secret"
        );
        assert!(render("page.html", "secret.html", directives::Access::Static).is_err());
        assert_eq!(
            render("page.html", "server.html", directives::Access::Server)
                .unwrap()
                .html,
            "server"
        );
        assert!(render("page.html", "server.html", directives::Access::Static).is_err());
        let bounded = TemplateCache::new(&sources, 1);
        for _ in 0..2 {
            assert_eq!(
                bounded
                    .render(
                        &plan("page.html", "a.html"),
                        &images,
                        &public,
                        false,
                        directives::Access::Static
                    )
                    .unwrap()
                    .html,
                "alpha"
            );
        }
        assert_eq!(bounded.loads(), 4);
    }
}
