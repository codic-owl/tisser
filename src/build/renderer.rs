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
use minijinja::{Environment, UndefinedBehavior, context, value::Value as TemplateValue};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex},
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
pub(super) fn render_page(
    plan: &RenderPlan,
    sources: &Arc<Sources>,
    images: &Arc<ImageCatalog>,
    public_env: &Arc<PublicEnv>,
    capture_content: bool,
    access: directives::Access,
) -> Result<Rendered> {
    let used = Arc::new(Mutex::new(BTreeSet::new()));
    let loader_used = Arc::clone(&used);
    let loader_sources = Arc::clone(sources);
    let allowed_guards = sources
        .get(&plan.source)
        .map(|source| source.guards.clone())
        .unwrap_or_default();
    let image_used = Arc::new(Mutex::new(BTreeSet::new()));
    let helper_used = Arc::clone(&image_used);
    let helper_images = Arc::clone(images);
    let (public, env_used) = public_env.template();
    let mut env = Environment::new();
    env.add_global("public_env", public);
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.set_syntax(
        minijinja::syntax::SyntaxConfig::builder()
            .keep_trailing_newline(true)
            .build()?,
    );
    env.set_loader(move |name| {
        loader_used
            .lock()
            .expect("template dependency lock")
            .insert(name.to_owned());
        if let Some(source) = loader_sources.get(name) {
            if source
                .guards
                .iter()
                .any(|scope| !allowed_guards.contains(scope))
            {
                return Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    format!("cannot inline app/{name} across a guarded route boundary"),
                ));
            }
            if let Some(declaration) = &source.declaration
                && !access.allows(declaration.mode)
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
            Ok(Some(source.text.clone()))
        } else {
            Ok(None)
        }
    });
    env.add_function("font_preload", assets::font_preload);
    env.add_function("font", crate::fonts::helper);
    env.add_function("image_preload", assets::image_preload);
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
