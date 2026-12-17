//! Compile-time discovery of Rust API handlers under app/api/.
//!
//! Call generate() from an application's build.rs, then merge the router
//! returned by tisser::api_routes!() into the application's Axum router.
use crate::routing::{RoutePattern, is_route_group};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

/// Generate the API route registration module for a Cargo application.
pub fn generate() -> Result<()> {
    let root = std::env::var_os("CARGO_MANIFEST_DIR").context("missing CARGO_MANIFEST_DIR")?;
    let out = std::env::var_os("OUT_DIR").context("missing OUT_DIR")?;
    let root = Path::new(&root);
    // Watch the parent even if the first API directory does not exist yet.
    println!("cargo:rerun-if-changed={}", root.join("app").display());
    generate_at(root, &Path::new(&out).join("tisser_api.rs"))
}

/// Generate registrations without requiring Cargo environment variables.
pub fn generate_at(root: &Path, output: &Path) -> Result<()> {
    let (files, guards) = discover(root)?;
    ensure!(
        guards.is_empty(),
        "guard.rs requires tisser::app::generate() and tisser::app!(builder)"
    );
    fs::write(output, source(&files, &guards, false)?).context("write generated API routes")
}

pub(crate) fn generate_app_at(root: &Path, out: &Path) -> Result<()> {
    let (files, guards) = discover(root)?;
    let legacy = if guards.is_empty() {
        source(&files, &guards, false)?
    } else {
        "{ compile_error!(\"guard.rs requires tisser::app!(builder), not api_routes!()\"); }\n"
            .into()
    };
    fs::write(out.join("tisser_api.rs"), legacy)?;
    fs::write(
        out.join("tisser_app_api.rs"),
        source(&files, &guards, true)?,
    )
    .context("write guarded API registrations")
}

pub(crate) type ApiFiles = Vec<(PathBuf, RoutePattern)>;

pub(crate) fn is_json_source(path: &str) -> bool {
    let Some(folder) = path.strip_suffix("/response.json") else {
        return false;
    };
    let mut parts = folder.split('/');
    parts.find(|part| !is_route_group(part)) == Some("api")
        && !folder.split('/').any(|part| part.starts_with(['_', '.']))
}

pub(crate) fn discover(root: &Path) -> Result<(ApiFiles, BTreeSet<String>)> {
    let root = root.canonicalize()?;
    let api = root.join("app");
    let mut files = Vec::new();
    let mut guards = BTreeSet::new();
    if api.exists() {
        ensure!(api.is_dir(), "app must be a directory");
        for entry in WalkDir::new(&api).sort_by_file_name() {
            let entry = entry?;
            ensure!(
                !entry.file_type().is_symlink(),
                "symlink in app: {}",
                entry.path().display()
            );
            if entry.file_type().is_file() && entry.file_name() == "guard.rs" {
                let relative = crate::build::relative_name(&api, entry.path())?;
                if let Some(scope) = crate::guard::scope_for_file(&relative) {
                    RoutePattern::parse(scope)?;
                    guards.insert(scope.to_owned());
                }
            }
            if entry.file_type().is_file() && entry.file_name() == "route.rs" {
                let parent = entry.path().parent().context("API route parent")?;
                let relative = parent.strip_prefix(root.join("app"))?;
                let parts = relative
                    .components()
                    .map(|s| {
                        s.as_os_str()
                            .to_str()
                            .context("API route path must be UTF-8")
                    })
                    .collect::<Result<Vec<_>>>()?;
                if parts
                    .iter()
                    .any(|s| s.starts_with('_') || s.starts_with('.'))
                {
                    continue;
                }
                if parts.iter().find(|part| !is_route_group(part)).copied() != Some("api") {
                    continue;
                }
                let pattern = RoutePattern::parse(&parts.join("/"))?;
                files.push((entry.path().to_owned(), pattern));
            }
        }
    }
    Ok((files, guards))
}

fn source(
    files: &[(PathBuf, RoutePattern)],
    guards: &BTreeSet<String>,
    with_builder: bool,
) -> Result<String> {
    let mut registrations = BTreeMap::new();
    let mut shapes = BTreeSet::new();
    let mut result = String::from("{\n");
    for (index, (path, pattern)) in files.iter().enumerate() {
        let path = path.to_str().context("API source path must be UTF-8")?;
        result.push_str(&format!("#[path = {path:?}] mod __tisser_api_{index};\n"));
        for (route, shape) in pattern.axum_paths() {
            ensure!(shapes.insert(shape.clone()), "ambiguous API route: {route}");
            registrations.insert(route, index);
        }
    }
    if with_builder {
        let guarded = files.iter().any(|(_, pattern)| {
            guards
                .iter()
                .any(|scope| crate::guard::contains(scope, pattern.name()))
        });
        let name = if guarded { "builder" } else { "_builder" };
        result.push_str(&format!("|{name}: &::tisser::build::Builder| {{\n"));
    }
    result.push_str("::tisser::axum::Router::new()\n");
    for (route, index) in registrations {
        let pattern = files[index].1.name();
        if with_builder
            && guards
                .iter()
                .any(|scope| crate::guard::contains(scope, pattern))
        {
            result.push_str(&format!(
                ".route({route:?}, builder.guard_api({pattern:?}, __tisser_api_{index}::route()))\n"
            ));
        } else if with_builder {
            result.push_str(&format!(
                ".route({route:?}, ::tisser::api::with_static_json({pattern:?}, __tisser_api_{index}::route()))\n"
            ));
        } else {
            result.push_str(&format!(
                ".route({route:?}, __tisser_api_{index}::route())\n"
            ));
        }
    }
    if with_builder {
        result.push_str("}\n");
    }
    result.push_str("}\n");
    Ok(result)
}

/// Prefer a published JSON artifact for the GET/HEAD of its own compiled route.
#[doc(hidden)]
pub fn with_static_json<S: Clone + Send + Sync + 'static>(
    pattern: &'static str,
    route: axum::routing::MethodRouter<S>,
) -> axum::routing::MethodRouter<S> {
    use axum::{
        extract::Request,
        http::Method,
        middleware::{self, Next},
    };
    let source = format!("{pattern}/response.json");
    route.layer(middleware::from_fn(move |request: Request, next: Next| {
        let asset = matches!(*request.method(), Method::GET | Method::HEAD)
            .then(|| {
                request
                    .extensions()
                    .get::<std::sync::Arc<crate::build::PublishedSite>>()
            })
            .flatten()
            .and_then(|site| {
                site.files
                    .static_json_asset(request.uri().path(), Some(&source))
            });
        async move {
            if let Some(asset) = asset {
                return crate::server::serve_static_json(request, &asset).await;
            }
            next.run(request).await
        }
    }))
}

/// Include the registrations created by api::generate() in build.rs.
/// Each route.rs exports pub fn route() -> axum::routing::MethodRouter.
#[macro_export]
macro_rules! api_routes {
    () => {
        include!(concat!(env!("OUT_DIR"), "/tisser_api.rs"))
    };
}

/// Explicitly opt a genuinely public, identity-independent response into caching.
/// Tisser still forces no-store for authenticated requests, cookies, guards,
/// rewrites, errors and non-GET/HEAD requests.
pub fn public_cache(
    response: impl axum::response::IntoResponse,
    max_age_seconds: u32,
) -> axum::response::Response {
    use axum::http::{HeaderValue, header};
    let mut response = response.into_response();
    let value = HeaderValue::from_str(&format!("public, max-age={max_age_seconds}"))
        .expect("numeric cache lifetime");
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, value.clone());
    response.extensions_mut().insert(PublicCache(value));
    response
}

#[derive(Clone)]
pub(crate) struct PublicCache(pub(crate) axum::http::HeaderValue);

/// Optional same-origin check for browser mutations. Configure the trusted
/// application origin explicitly; never derive it from client-provided Host
/// or forwarding headers. This is defense in depth, not authentication.
pub fn protect_forms(
    route: crate::axum::routing::MethodRouter,
    trusted_origin: &str,
    max_body_bytes: usize,
) -> Result<crate::axum::routing::MethodRouter> {
    use crate::axum::{
        extract::{DefaultBodyLimit, Request},
        http::{Method, StatusCode, header},
        middleware::{self, Next},
        response::IntoResponse,
    };
    let origin = url::Url::parse(trusted_origin)?;
    ensure!(
        matches!(origin.scheme(), "http" | "https")
            && origin.host().is_some()
            && origin.path() == "/"
            && origin.query().is_none()
            && origin.fragment().is_none()
            && origin.username().is_empty()
            && origin.password().is_none(),
        "trusted origin must be an HTTP(S) origin"
    );
    ensure!(
        (1..=64 * 1024 * 1024).contains(&max_body_bytes),
        "invalid form body limit"
    );
    let origin = origin.origin().ascii_serialization();
    Ok(route
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let origin = origin.clone();
            async move {
                if !matches!(
                    *request.method(),
                    Method::GET | Method::HEAD | Method::OPTIONS
                ) && (request.headers().get_all(header::ORIGIN).iter().count() != 1
                    || request
                        .headers()
                        .get(header::ORIGIN)
                        .and_then(|value| value.to_str().ok())
                        .is_none_or(|value| value != origin))
                {
                    let mut response = StatusCode::FORBIDDEN.into_response();
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        header::HeaderValue::from_static("no-store"),
                    );
                    return response;
                }
                next.run(request).await
            }
        })))
}

/// Application-owned semantic validation for a deserialized form.
pub trait ValidateForm {
    fn validate(&self) -> std::result::Result<(), String>;
}
/// Typed HTML form extractor. Invalid fields never invoke the handler.
pub struct ValidatedForm<T>(pub T);
impl<S, T> crate::axum::extract::FromRequest<S> for ValidatedForm<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned + ValidateForm + Send,
{
    type Rejection = crate::axum::response::Response;
    async fn from_request(
        request: crate::axum::extract::Request,
        state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        use crate::axum::{Form, http::StatusCode, response::IntoResponse};
        let Form(value) = Form::<T>::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        value
            .validate()
            .map_err(|message| (StatusCode::UNPROCESSABLE_ENTITY, message).into_response())?;
        Ok(Self(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovers_static_and_parameterized_routes_and_rejects_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["status", "items/[id]", "docs/[[...path]]", "_private"] {
            let path = root.join("app/api").join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("route.rs"), "").unwrap();
        }
        fs::create_dir_all(root.join("app/(group)/api/health")).unwrap();
        fs::write(root.join("app/(group)/api/health/route.rs"), "").unwrap();
        let output = root.join("api.rs");
        generate_at(root, &output).unwrap();
        let source = fs::read_to_string(&output).unwrap();
        for route in [
            "/api/health",
            "/api/status",
            "/api/items/{id}",
            "/api/docs",
            "/api/docs/{*path}",
        ] {
            assert!(source.contains(&format!(".route({route:?}")));
        }
        assert!(!source.contains("_private"));
        fs::create_dir_all(root.join("app/api/items/[other]")).unwrap();
        fs::write(root.join("app/api/items/[other]/route.rs"), "").unwrap();
        assert!(generate_at(root, &output).is_err());
    }
}
