//! Compile-time discovery of Rust API handlers under app/api/.
//!
//! Call generate() from an application's build.rs, then merge the router
//! returned by tisser::api_routes!() into the application's Axum router.
use anyhow::{Result, ensure};
pub(crate) use tisser_codegen::api::{discover, is_json_source};

pub use tisser_codegen::api::{generate, generate_at, generate_ungrouped};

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
    use std::fs;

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
