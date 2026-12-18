//! Native request policy, dispatch and response finalization.
use super::responses::{FrameworkFallback, head_response};
use crate::{
    build::{Builder, PublishedSite},
    security::{
        RequestId,
        requests::{Admission, RuntimePolicy, hold_response},
    },
};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone)]
struct ObservedRoute(String);

pub(super) async fn observe_route(request: Request<Body>, next: Next) -> Response {
    let label = request
        .extensions()
        .get::<Arc<PublishedSite>>()
        .filter(|site| site.files.observability.request_logs || site.files.observability.tracing)
        .and_then(|site| {
            request
                .extensions()
                .get::<axum::extract::MatchedPath>()
                .map(|p| p.as_str())
                .or_else(|| site.runtime_pattern(request.uri().path()))
        })
        .map(str::to_owned);
    let mut response = next.run(request).await;
    if let Some(label) = label {
        response.extensions_mut().insert(ObservedRoute(label));
    }
    response
}

pub(super) async fn request(
    builder: Arc<Builder>,
    policy: Arc<RuntimePolicy>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let published = builder.published_snapshot();
    let observability = published.files.observability;
    let start = observability.enabled().then(Instant::now);
    let mut label = (observability.request_logs || observability.tracing).then(|| {
        request
            .extensions()
            .get::<axum::extract::MatchedPath>()
            .map(|path| path.as_str())
            .or_else(|| published.runtime_pattern(request.uri().path()))
            .unwrap_or("static-or-unmatched")
            .to_owned()
    });
    let request_middleware = builder.request_middleware();
    request.extensions_mut().insert(published.clone());
    let revalidate_prefetch = matches!(
        request.uri().path().trim_start_matches('/'),
        crate::prefetch::VERSION_PATH
            | crate::prefetch::MANIFEST_PATH
            | crate::prefetch::SCRIPT_PATH
    );
    let security = &published.files.security;
    let method = request.method().clone();
    let api = api_path(request.uri().path());
    let identity = has_identity(request.headers());
    let mut id = security.request_ids.then(RequestId::generate).flatten();
    if let Some(id) = &id {
        request.extensions_mut().insert(id.clone());
    }
    let (mut response, rewritten, permit) =
        match policy.prepare(security, &published.files.allowed_hosts, &mut request) {
            Err(response) => (response, false, None),
            Ok(mut admission) => {
                if security.enabled || security.request_ids {
                    request.headers_mut().remove("x-request-id");
                }
                let permit = admission.permit.take();
                let timeout = admission.timeout;
                let dispatch = dispatch(
                    &published,
                    &policy,
                    &admission,
                    request_middleware,
                    request,
                    next,
                );
                let (response, rewritten) = if let Some(timeout) = timeout {
                    tokio::time::timeout(timeout, dispatch)
                        .await
                        .unwrap_or_else(|_| (StatusCode::GATEWAY_TIMEOUT.into_response(), false))
                } else {
                    dispatch.await
                };
                (response, rewritten, permit)
            }
        };
    if rewritten {
        no_store(&mut response);
        response.headers_mut().remove(header::ETAG);
        response.headers_mut().remove(header::LAST_MODIFIED);
    }
    if revalidate_prefetch {
        no_store(&mut response);
    }
    finalize_cache(&mut response, api, &method, identity);
    if response.status().is_server_error() && security.enabled {
        no_store(&mut response);
        if !security.detailed_errors && response.extensions().get::<FrameworkFallback>().is_none() {
            redact_error(&mut response, &method);
        }
        if id.is_none() {
            id = RequestId::generate();
        }
        let correlation = id.as_ref().map(RequestId::as_str).unwrap_or("unavailable");
        if !observability.request_logs {
            eprintln!(
                "Request failed: status={} request_id={correlation}",
                response.status().as_u16()
            );
        }
        tracing::warn!(
            status = response.status().as_u16(),
            request_id = correlation,
            "request failed"
        );
    }
    if let Some(id) = &id {
        response.headers_mut().insert(
            "x-request-id",
            header::HeaderValue::from_str(id.as_str()).expect("generated request ID"),
        );
        response.extensions_mut().insert(id.clone());
    }
    published.files.apply_security(response.headers_mut());
    if let Some(observed) = response.extensions_mut().remove::<ObservedRoute>() {
        label = Some(observed.0);
    }
    if let Some(start) = start {
        observability.record(
            &method,
            label.as_deref().unwrap_or("unknown"),
            start,
            &mut response,
            rewritten,
        );
    }
    hold_response(response, permit)
}

async fn dispatch(
    published: &PublishedSite,
    policy: &RuntimePolicy,
    admission: &Admission,
    hook: Option<Arc<crate::middleware::Hook>>,
    mut request: Request<Body>,
    next: Next,
) -> (Response, bool) {
    use crate::middleware::Decision;
    let method = request.method().clone();
    let decision = if let Some(hook) = hook {
        hook(crate::middleware::Request::from_http(&request)).await
    } else {
        Decision::Continue
    };
    match decision {
        Decision::Continue => (next.run(request).await, false),
        Decision::Respond(mut response) => {
            no_store(&mut response);
            (
                if method == Method::HEAD {
                    head_response(response)
                } else {
                    response
                },
                false,
            )
        }
        Decision::Rewrite(uri) => {
            // A guarded entry point cannot bypass its guard by rewriting.
            if !matches!(method, Method::GET | Method::HEAD)
                || !crate::middleware::valid_rewrite(&uri)
                || !crate::middleware::valid_rewrite(request.uri())
                || published.guarded_runtime(request.uri().path())
            {
                return (StatusCode::FORBIDDEN.into_response(), true);
            }
            let timeout =
                match policy.rewrite(&published.files.security, &mut request, &uri, admission) {
                    Err(response) => return (response, true),
                    Ok(timeout) => timeout,
                };
            *request.uri_mut() = uri;
            for name in [
                header::IF_MATCH,
                header::IF_NONE_MATCH,
                header::IF_MODIFIED_SINCE,
                header::IF_UNMODIFIED_SINCE,
                header::IF_RANGE,
                header::RANGE,
            ] {
                request.headers_mut().remove(name);
            }
            (run_with_timeout(next, request, timeout).await, true)
        }
    }
}
async fn run_with_timeout(
    next: Next,
    request: Request<Body>,
    timeout: Option<Duration>,
) -> Response {
    let run = next.run(request);
    if let Some(timeout) = timeout {
        tokio::time::timeout(timeout, run)
            .await
            .unwrap_or_else(|_| StatusCode::GATEWAY_TIMEOUT.into_response())
    } else {
        run.await
    }
}

pub(super) fn api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}
pub(super) fn has_identity(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key(header::COOKIE) || headers.contains_key(header::AUTHORIZATION)
}
fn no_store(response: &mut axum::response::Response) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}
pub(super) fn finalize_cache(
    response: &mut axum::response::Response,
    api: bool,
    method: &Method,
    identity: bool,
) {
    if response.headers().contains_key(header::SET_COOKIE) {
        no_store(response);
        return;
    }
    if !api {
        return;
    }
    let public = !identity
        && matches!(*method, Method::GET | Method::HEAD)
        && response.status() == StatusCode::OK
        && response
            .extensions()
            .get::<crate::api::PublicCache>()
            .is_some_and(|policy| {
                let mut values = response.headers().get_all(header::CACHE_CONTROL).iter();
                values.next() == Some(&policy.0) && values.next().is_none()
            })
        && response
            .headers()
            .get_all(header::VARY)
            .iter()
            .all(|value| {
                value.to_str().is_ok_and(|value| {
                    !value.split(',').any(|name| {
                        ["*", "cookie", "authorization"]
                            .iter()
                            .any(|denied| name.trim().eq_ignore_ascii_case(denied))
                    })
                })
            });
    if !public {
        no_store(response);
    }
}
fn redact_error(response: &mut axum::response::Response, method: &Method) {
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::CONTENT_RANGE,
        header::ETAG,
        header::LAST_MODIFIED,
    ] {
        response.headers_mut().remove(name);
    }
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    *response.body_mut() = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(
            response
                .status()
                .canonical_reason()
                .unwrap_or("Server error"),
        )
    };
}
