//! Explicit native HTML, image and fallback responses.
use crate::build::{PublishedSite, RuntimeResponse};
use axum::{
    body::Body,
    http::{Method, StatusCode, header},
    response::{Html, IntoResponse, Redirect},
};
use std::path::Path;
#[derive(Clone)]
pub(super) struct FrameworkFallback;

// Public ISR bypasses identity-bearing requests. Guarded ISR is explicitly
// shared only behind a per-request guard; its HTTP response remains no-store.
pub(crate) fn cache_allowed(
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
    guarded: bool,
) -> bool {
    uri.query().is_none()
        && (guarded
            || (!headers.contains_key(header::COOKIE)
                && !headers.contains_key(header::AUTHORIZATION)))
        && !headers.contains_key("hx-request")
        && !headers.contains_key("hx-boosted")
        && !headers.contains_key(header::RANGE)
        && !headers
            .get_all(header::CACHE_CONTROL)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| {
                v.split(',').any(|s| {
                    s.trim().eq_ignore_ascii_case("no-cache")
                        || s.trim().eq_ignore_ascii_case("no-store")
                })
            })
}
pub(super) fn runtime_image_response(
    delivery: crate::runtime_images::Delivery,
    head: bool,
    headers: &axum::http::HeaderMap,
) -> axum::response::Response {
    use crate::runtime_images::Delivery;
    match delivery {
        Delivery::Missing => StatusCode::NOT_FOUND.into_response(),
        Delivery::Original(url) => {
            let mut r = Redirect::temporary(&url).into_response();
            r.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            r.headers_mut().insert(
                "x-next-rust-image-cache",
                header::HeaderValue::from_static("BYPASS"),
            );
            r
        }
        Delivery::Ready(payload, cached, max_age) => {
            let etag = header::HeaderValue::from_str(&format!("\"{}\"", payload.hash))
                .expect("image digest");
            let status =
                crate::http_cache::etag_precondition(&etag, headers).unwrap_or(StatusCode::OK);
            let size = payload.bytes.len();
            let mut r = if status == StatusCode::OK && !head {
                payload.bytes.into_response()
            } else {
                status.into_response()
            };
            let h = r.headers_mut();
            h.insert(header::ETAG, etag);
            h.insert(
                header::CACHE_CONTROL,
                if status == StatusCode::PRECONDITION_FAILED || max_age.is_none() {
                    header::HeaderValue::from_static("no-store")
                } else {
                    header::HeaderValue::from_str(&format!(
                        "public, max-age={}, immutable",
                        max_age.unwrap_or_default()
                    ))
                    .expect("cache age")
                },
            );
            h.insert(
                "x-next-rust-image-cache",
                header::HeaderValue::from_static(if cached { "HIT" } else { "MISS" }),
            );
            if status == StatusCode::OK {
                h.insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static(payload.format.mime_type()),
                );
                h.insert(
                    header::CONTENT_LENGTH,
                    header::HeaderValue::from_str(&size.to_string()).expect("image size"),
                );
            }
            r
        }
    }
}
pub(super) async fn runtime_response(
    site: &PublishedSite,
    request: crate::middleware::Request,
) -> axum::response::Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let head = method == Method::HEAD;
    let guarded = site.guarded_runtime(uri.path());
    if !guarded && !matches!(method, Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let path = uri.path().to_owned();
    let render = |html: String, cache: &'static str| {
        let canonical = if path
            .rsplit('/')
            .next()
            .is_some_and(crate::routing::is_fragment_file)
        {
            path.clone()
        } else {
            crate::routing::canonical_page(path.trim_matches('/'), site.files.trailing_slash)
        };
        if path != canonical {
            Redirect::permanent(&with_query(&canonical, uri.query())).into_response()
        } else {
            let mut response = Html(html).into_response();
            response
                .headers_mut()
                .insert("x-next-rust-cache", header::HeaderValue::from_static(cache));
            response
        }
    };
    let mut response = match site.runtime_request(request).await {
        Ok(RuntimeResponse::Found(html, cache)) => render(html, cache.as_str()),
        Ok(RuntimeResponse::PrivateStatic(html)) => render(html, "PRIVATE_STATIC"),
        Ok(RuntimeResponse::GuardDenied(response)) => response,
        Ok(RuntimeResponse::MethodNotAllowed) => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        Ok(RuntimeResponse::NotFound) => route_status(site, &path, StatusCode::NOT_FOUND).await,
        Ok(RuntimeResponse::Busy) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(error) => {
            if site.files.security.detailed_errors {
                eprintln!("Runtime render: {error:#}");
            } else {
                tracing::warn!("runtime render failed");
            }
            route_status(site, &path, StatusCode::INTERNAL_SERVER_ERROR).await
        }
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if guarded {
        response = crate::guard::private(response);
    }
    if head {
        response = head_response(response);
    }
    response
}
async fn route_status(
    site: &PublishedSite,
    path: &str,
    status: StatusCode,
) -> axum::response::Response {
    if let Some(html) = site.status_html(path, status.as_u16()).await {
        let mut response = (status, Html(html)).into_response();
        response.extensions_mut().insert(FrameworkFallback);
        response.headers_mut().insert(
            "x-tisser-route-fallback",
            header::HeaderValue::from_static("1"),
        );
        response
            .headers_mut()
            .insert("x-robots-tag", header::HeaderValue::from_static("noindex"));
        if path
            .rsplit('/')
            .next()
            .is_some_and(crate::routing::is_fragment_file)
        {
            response.headers_mut().insert(
                "x-tisser-fragment-fallback",
                header::HeaderValue::from_static("1"),
            );
        }
        response
    } else {
        status.into_response()
    }
}
// Fallback services need explicit HEAD handling. Preserve the representation
// length before discarding a body, unlike simply replacing it with empty.
pub(super) fn head_response(mut response: axum::response::Response) -> axum::response::Response {
    use axum::body::HttpBody;
    if !response.headers().contains_key(header::CONTENT_LENGTH)
        && let Some(length) = response.body().size_hint().exact()
        && let Ok(value) = header::HeaderValue::from_str(&length.to_string())
    {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    *response.body_mut() = Body::empty();
    response
}
pub(super) async fn custom_404(path: &Path, head: bool) -> axum::response::Response {
    let mut response = match tokio::fs::read_to_string(path).await {
        Ok(html) => (StatusCode::NOT_FOUND, Html(html)).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    };
    if head {
        *response.body_mut() = Body::empty();
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
        .headers_mut()
        .insert("x-robots-tag", header::HeaderValue::from_static("noindex"));
    response
}

pub(super) fn with_query(path: &str, query: Option<&str>) -> String {
    query.map_or_else(|| path.to_owned(), |q| format!("{path}?{q}"))
}
