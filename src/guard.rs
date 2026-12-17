//! Inherited authorization decisions for compiled application routes.
//! The application supplies the policy; Tisser enforces dispatch and cache boundaries.
pub use crate::middleware::Request;
use anyhow::{Result, ensure};
use axum::{
    extract::Request as HttpRequest,
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::MethodRouter,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
};

pub enum Decision {
    Allow,
    Deny(Response),
}
impl Decision {
    pub fn deny(response: impl IntoResponse) -> Self {
        Self::Deny(response.into_response())
    }
}

pub(crate) type Hook =
    dyn Fn(Request) -> Pin<Box<dyn Future<Output = Decision> + Send>> + Send + Sync;
pub(crate) type Registry = BTreeMap<String, Arc<Hook>>;
pub(crate) type Chain = Vec<Arc<Hook>>;

/// A guard always scopes to the physical app folder, not a raw URL prefix.
pub(crate) fn scope_for_file(path: &str) -> Option<&str> {
    let scope = if path == "guard.rs" {
        ""
    } else {
        path.strip_suffix("/guard.rs")?
    };
    (!scope
        .split('/')
        .any(|part| part.starts_with('_') || part.starts_with('.')))
    .then_some(scope)
}
pub(crate) fn contains(scope: &str, pattern: &str) -> bool {
    scope.is_empty()
        || scope == pattern
        || pattern
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}
pub(crate) fn scopes(files: &[String]) -> Result<BTreeSet<String>> {
    files
        .iter()
        .filter_map(|path| scope_for_file(path))
        .map(|scope| {
            crate::routing::RoutePattern::parse(scope)?;
            Ok(scope.to_owned())
        })
        .collect()
}
pub(crate) fn validate(files: &[String], registry: &Registry) -> Result<()> {
    let expected = scopes(files)?;
    ensure!(
        expected.iter().eq(registry.keys()),
        "guard.rs registrations differ from app sources; compile the native application using tisser::app::generate() and tisser::app!(builder), then rebuild"
    );
    Ok(())
}
pub(crate) fn matching_scopes(scopes: &BTreeSet<String>, pattern: &str) -> Vec<String> {
    scopes
        .iter()
        .filter(|scope| contains(scope, pattern))
        .cloned()
        .collect()
}
pub(crate) fn chain(registry: &Registry, pattern: &str) -> Chain {
    registry
        .iter()
        .filter(|(scope, _)| contains(scope, pattern))
        .map(|(_, hook)| hook.clone())
        .collect()
}
pub(crate) async fn check(chain: &[Arc<Hook>], request: Request) -> Option<Response> {
    // Matching ancestors sort before their descendants in the registry.
    for hook in chain {
        if let Decision::Deny(response) = hook(request.clone()).await {
            return Some(response);
        }
    }
    None
}
pub(crate) fn private(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .append("x-robots-tag", HeaderValue::from_static("noindex"));
    response
}
pub(crate) fn wrap_api(route: MethodRouter, chain: Chain) -> MethodRouter {
    assert!(!chain.is_empty(), "guarded API route has no compiled guard");
    let chain = Arc::new(chain);
    route.layer(middleware::from_fn(
        move |request: HttpRequest, next: Next| {
            let chain = chain.clone();
            async move {
                if let Some(response) = check(&chain, Request::from_http(&request)).await {
                    return private(response);
                }
                private(next.run(request).await)
            }
        },
    ))
}
