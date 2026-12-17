//! Compile application-owned Rust route providers and request middleware.
use crate::{
    build::Builder,
    routing::{RoutePattern, is_endpoint_file, is_route_group},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, future::Future, path::Path};
use walkdir::WalkDir;

/// Call from the native application's build.rs. The existing api::generate()
/// remains available to applications using only the file-based API router.
pub fn generate() -> Result<()> {
    let root = std::env::var_os("CARGO_MANIFEST_DIR").context("missing CARGO_MANIFEST_DIR")?;
    let out = std::env::var_os("OUT_DIR").context("missing OUT_DIR")?;
    let root = Path::new(&root);
    println!("cargo:rerun-if-changed={}", root.join("app").display());
    generate_at(root, Path::new(&out))
}

/// Generate the application registrations in an existing output directory.
pub fn generate_at(root: &Path, out: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    crate::api::generate_app_at(&root, out)?;
    let app = root.join("app");
    let mut modules = String::from("{\n");
    let mut configure = String::new();
    let mut index = 0;
    if app.is_dir() {
        for entry in WalkDir::new(&app).sort_by_file_name() {
            let entry = entry?;
            ensure!(
                !entry.file_type().is_symlink(),
                "symlink in app: {}",
                entry.path().display()
            );
            if !entry.file_type().is_file()
                || !matches!(
                    entry.file_name().to_str(),
                    Some("params.rs" | "guard.rs" | "data.rs" | "opengraph-image.rs")
                )
            {
                continue;
            }
            let parent = entry.path().parent().context("params.rs parent")?;
            let parts = parent
                .strip_prefix(&app)?
                .components()
                .map(|part| {
                    part.as_os_str()
                        .to_str()
                        .context("params.rs path must be UTF-8")
                })
                .collect::<Result<Vec<_>>>()?;
            if parts
                .iter()
                .any(|part| part.starts_with('_') || part.starts_with('.'))
            {
                continue;
            }
            if entry.file_name() == "guard.rs" {
                let scope = parts.join("/");
                RoutePattern::parse(&scope)?;
                let path = entry
                    .path()
                    .to_str()
                    .context("guard.rs source path must be UTF-8")?;
                modules.push_str(&format!("#[path = {path:?}] mod __tisser_guard_{index};\n"));
                configure.push_str(&format!("builder = builder.with_route_guard({scope:?}, __tisser_guard_{index}::guard);\n"));
                index += 1;
                continue;
            }
            let has_template = fs::read_dir(parent)?.filter_map(Result::ok).any(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_file())
                    && entry.file_name().to_str().is_some_and(is_endpoint_file)
            });
            let has_json_params = entry.file_name() == "params.rs"
                && parent.join("response.json").is_file()
                && crate::api::is_json_source(&format!("{}/response.json", parts.join("/")));
            // API handlers can have ordinary Rust helper modules. Only
            // reserve params.rs as a provider for an actual HTML route here.
            if !has_template
                && !has_json_params
                && parts.iter().find(|part| !is_route_group(part)).copied() == Some("api")
            {
                continue;
            }
            let pattern = RoutePattern::parse(&parts.join("/"))?;
            if entry.file_name() == "opengraph-image.rs" {
                ensure!(
                    parent.join("page.html").is_file(),
                    "opengraph-image.rs requires page.html: {}",
                    pattern.name()
                );
                let path = entry
                    .path()
                    .to_str()
                    .context("opengraph-image.rs path must be UTF-8")?;
                let revision = crate::build::digest(&fs::read(entry.path())?);
                modules.push_str(&format!(
                    "#[path = {path:?}] mod __tisser_social_{index};\n"
                ));
                configure.push_str(&format!("builder = builder.with_social_image({:?}, {revision:?}, __tisser_social_{index}::image);\n", pattern.name()));
                index += 1;
                continue;
            }
            if entry.file_name() == "data.rs" {
                ensure!(
                    has_template,
                    "data.rs requires an HTML route: {}",
                    pattern.name()
                );
                let path = entry
                    .path()
                    .to_str()
                    .context("data.rs source path must be UTF-8")?;
                modules.push_str(&format!("#[path = {path:?}] mod __tisser_data_{index};\n"));
                configure.push_str(&format!("builder = ::tisser::app::register_data(builder, {:?}, __tisser_data_{index}::data);\n", pattern.name()));
                index += 1;
                continue;
            }
            ensure!(
                pattern.is_dynamic() && (has_template || has_json_params),
                "params.rs requires a dynamic page, fragment or JSON route: {}",
                pattern.name()
            );
            let path = entry
                .path()
                .to_str()
                .context("params.rs source path must be UTF-8")?;
            modules.push_str(&format!(
                "#[path = {path:?}] mod __tisser_params_{index};\n"
            ));
            configure.push_str(&format!(
                "builder = ::tisser::app::register_params(builder, {:?}, __tisser_params_{index}::params);\n",
                pattern.name(),
            ));
            index += 1;
        }
        let middleware = app.join("middleware.rs");
        if middleware.exists() {
            ensure!(middleware.is_file(), "app/middleware.rs must be a file");
            let path = middleware
                .to_str()
                .context("middleware source path must be UTF-8")?;
            modules.push_str(&format!("#[path = {path:?}] mod __tisser_middleware;\n"));
            configure.push_str(
                "builder = builder.with_request_middleware(__tisser_middleware::middleware);\n",
            );
        }
    }
    if configure.is_empty() {
        modules.push_str("|builder: ::tisser::build::Builder| builder\n}\n");
    } else {
        modules.push_str("|mut builder: ::tisser::build::Builder| {\n");
        modules.push_str(&configure);
        modules.push_str("builder\n}\n}\n");
    }
    fs::write(out.join("tisser_app.rs"), modules)
        .context("write generated application registrations")
}

// Distinct marker types make sync and async function items inferable without
// parsing authored Rust or choosing an executor for synchronous providers.
#[doc(hidden)]
pub struct SyncParams;
#[doc(hidden)]
pub struct AsyncParams;
#[doc(hidden)]
pub trait ParamsProvider<Mode> {
    fn install(self, builder: Builder, pattern: &str) -> Builder;
}
impl<F> ParamsProvider<SyncParams> for F
where
    F: Fn() -> Result<Vec<Value>> + Send + Sync + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_static_route_params(pattern, self)
    }
}
impl<F, Fut> ParamsProvider<AsyncParams> for F
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_static_route_params_async(pattern, self)
    }
}
#[doc(hidden)]
pub fn register_params<P, Mode>(builder: Builder, pattern: &str, provider: P) -> Builder
where
    P: ParamsProvider<Mode>,
{
    provider.install(builder, pattern)
}

#[doc(hidden)]
pub trait DataProvider<Mode> {
    fn install(self, builder: Builder, pattern: &str) -> Builder;
}
impl<F> DataProvider<SyncParams> for F
where
    F: Fn(crate::data::Context) -> Result<Option<Value>> + Send + Sync + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_runtime_route_data(pattern, self)
    }
}
impl<F, Fut> DataProvider<AsyncParams> for F
where
    F: Fn(crate::data::Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_runtime_route_data_async(pattern, self)
    }
}
#[doc(hidden)]
pub fn register_data<P, Mode>(builder: Builder, pattern: &str, provider: P) -> Builder
where
    P: DataProvider<Mode>,
{
    provider.install(builder, pattern)
}

/// Configure a Builder with colocated providers and optional middleware, and
/// return it together with the auto-discovered API router.
#[macro_export]
macro_rules! app {
    ($builder:expr) => {{
        let configure = include!(concat!(env!("OUT_DIR"), "/tisser_app.rs"));
        let builder = configure($builder);
        let configure_api = include!(concat!(env!("OUT_DIR"), "/tisser_app_api.rs"));
        let router = configure_api(&builder);
        (builder, router)
    }};
}
