//! Optional application request-time decisions before handler dispatch.
//!
//! The hook receives the request head, not the body. Returning None leaves
//! ordinary routing and caching intact; returning Some short-circuits with
//! the supplied response under Tisser's security/no-store policy.
use axum::{
    body::Body,
    http::{HeaderMap, Method, Uri},
    response::Response,
};
use std::{future::Future, pin::Pin};

#[derive(Clone)]
pub struct Request {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    client: crate::security::ClientInfo,
}
impl Request {
    pub fn method(&self) -> &Method {
        &self.method
    }
    pub fn uri(&self) -> &Uri {
        &self.uri
    }
    pub fn path(&self) -> &str {
        self.uri.path()
    }
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }
    pub fn client_info(&self) -> crate::security::ClientInfo {
        self.client
    }
    pub(crate) fn from_http(request: &axum::http::Request<Body>) -> Self {
        Self {
            method: request.method().clone(),
            uri: request.uri().clone(),
            headers: request.headers().clone(),
            client: request
                .extensions()
                .get::<crate::security::ClientInfo>()
                .copied()
                .unwrap_or_default(),
        }
    }
}

/// Explicit routing decisions; rewrite is a local read-only redispatch, never
/// a reverse proxy or an arbitrary outbound request.
pub enum Decision {
    Continue,
    Respond(Response),
    Rewrite(Uri),
}
impl Decision {
    pub fn respond(response: impl axum::response::IntoResponse) -> Self {
        Self::Respond(response.into_response())
    }
    pub fn rewrite(path: &str) -> anyhow::Result<Self> {
        let uri: Uri = path.parse()?;
        anyhow::ensure!(valid_rewrite(&uri), "rewrite requires a local HTML route");
        Ok(Self::Rewrite(uri))
    }
}
#[doc(hidden)]
pub trait Outcome {
    const MAY_REWRITE: bool;
    fn decision(self) -> Decision;
}
impl Outcome for Decision {
    const MAY_REWRITE: bool = true;
    fn decision(self) -> Decision {
        self
    }
}
impl Outcome for Option<Response> {
    const MAY_REWRITE: bool = false;
    fn decision(self) -> Decision {
        self.map_or(Decision::Continue, Decision::Respond)
    }
}
pub(crate) fn valid_rewrite(uri: &Uri) -> bool {
    let path = uri.path();
    uri.scheme().is_none()
        && uri.authority().is_none()
        && uri
            .path_and_query()
            .is_some_and(|p| p.as_str().len() <= 4096)
        && path.starts_with('/')
        && !path.contains("//")
        && path
            .trim_matches('/')
            .split('/')
            .enumerate()
            .all(|(i, part)| {
                if part.is_empty() {
                    return path == "/";
                }
                if i == 0 && matches!(part, "api" | "_next-rust") {
                    return false;
                }
                crate::routing::valid_segment(part)
                    || (path.ends_with(part) && crate::routing::is_fragment_file(part))
            })
        && !crate::env::protected_uri(path)
}
pub(crate) type Hook =
    dyn Fn(Request) -> Pin<Box<dyn Future<Output = Decision> + Send>> + Send + Sync;
