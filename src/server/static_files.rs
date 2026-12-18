//! Static file dispatch, representation negotiation and output path validation.
use super::policy::{api_path, finalize_cache, has_identity};
use super::responses::{custom_404, runtime_image_response, runtime_response, with_query};
use crate::build::{Builder, PublishedSite};
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
};
use std::{
    convert::Infallible,
    io::ErrorKind,
    path::{Component, Path},
    sync::Arc,
};
use tower::ServiceExt;
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};

#[derive(Clone)]
struct EntityConditions(HeaderMap);

#[derive(Clone)]
struct SiteFileFallback;

/// Open only the checked JSON artifact from the request's pinned publication.
pub(crate) async fn serve_static_json(mut request: Request<Body>, asset: &str) -> Response {
    let Some(output) = request
        .extensions()
        .get::<Arc<PublishedSite>>()
        .and_then(|site| site.files.output())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !static_path_safe(output, &format!("/{asset}")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let file = output.join(asset);
    // These API responses are no-store. A file timestamp can collide across
    // builds, so it must not turn a fetch for new JSON into a 304.
    for header in [
        header::IF_MATCH,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
        header::IF_UNMODIFIED_SINCE,
    ] {
        request.headers_mut().remove(header);
    }
    let mut response = ServeFile::new(file).oneshot(request).await.into_response();
    response.headers_mut().remove(header::ETAG);
    response.headers_mut().remove(header::LAST_MODIFIED);
    response
}

/// Serve a build directory as the fallback for an application router.
/// Explicit Rust routes take precedence over static files.
pub fn with_static_files(router: Router, output: impl AsRef<Path>) -> Router {
    let output = output.as_ref().to_owned();
    router
        .fallback_service(tower::service_fn(move |mut request: Request<Body>| {
            let output = output.clone();
            async move {
                let Ok((output, _lease)) = crate::build::publication::pin_output(&output) else {
                    return Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response());
                };
                if !static_path_safe(&output, request.uri().path()) {
                    return Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response());
                }
                // This helper has no publication digest index. Preserve its
                // original date-only file validation instead of exposing
                // Tower HTTP's new metadata ETags.
                request.headers_mut().remove(header::IF_MATCH);
                request.headers_mut().remove(header::IF_NONE_MATCH);
                let service = ServeDir::new(&output).append_index_html_on_directories(true);
                let mut response = service.oneshot(request).await?.into_response();
                response.headers_mut().remove(header::ETAG);
                Ok(response)
            }
        }))
        .layer(middleware::from_fn(|request: Request<Body>, next: Next| async move {
            let api = api_path(request.uri().path());
            let method = request.method().clone();
            let identity = has_identity(request.headers());
            let mut response = next.run(request).await;
            finalize_cache(&mut response, api, &method, identity);
            response
        }))
        .layer(TraceLayer::new_for_http().on_failure(()).make_span_with(|request: &Request<Body>| tracing::debug_span!("http.request", method = %request.method())))
}

pub(super) async fn serve_site_file(
    builder: Arc<Builder>,
    mut request: Request<Body>,
) -> Result<Response, Infallible> {
    let published = request
        .extensions()
        .get::<Arc<PublishedSite>>()
        .cloned()
        .unwrap_or_else(|| builder.published_snapshot());
    let output = published
        .files
        .output()
        .map(Path::to_owned)
        .unwrap_or_else(|| builder.output_dir());
    let snapshot = &published.files;
    let fallback = tower::service_fn({
        let published = published.clone();
        let builder = builder.clone();
        move |mut request: Request<Body>| {
            let builder = builder.clone();
            let published = published.clone();
            async move {
                // Preserve app/runtime validators when ServeDir falls back.
                if let Some(EntityConditions(headers)) = request.extensions_mut().remove() {
                    request.headers_mut().extend(headers);
                }
                let mut response = if matches!(*request.method(), Method::GET | Method::HEAD)
                    && request.uri().path().starts_with("/_next-rust/images/")
                {
                    let delivery = builder
                        .request_image(&published, request.uri().path())
                        .await;
                    runtime_image_response(
                        delivery,
                        request.method() == Method::HEAD,
                        request.headers(),
                    )
                } else {
                    runtime_response(&published, crate::middleware::Request::from_http(&request))
                        .await
                };
                response.extensions_mut().insert(SiteFileFallback);
                Ok::<_, Infallible>(response)
            }
        }
    });
    let (output, _lease) = if snapshot.output().is_none() {
        let Ok(pinned) = crate::build::publication::pin_output(&output) else {
            return Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response());
        };
        pinned
    } else {
        (output, None)
    };
    let not_found_path = output.join("404.html");
    let mut service = ServeDir::new(&output)
        .append_index_html_on_directories(true)
        .fallback(fallback);
    let cacheable_method = matches!(*request.method(), Method::GET | Method::HEAD);
    let head = request.method() == Method::HEAD;
    let original_path = request.uri().path().to_owned();
    if !static_path_safe(&output, &original_path) {
        return Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response());
    }
    // A guarded runtime endpoint never consults public files,
    // static validators or declarative redirects before its guard.
    if published.guarded_runtime(&original_path) {
        return Ok(
            runtime_response(&published, crate::middleware::Request::from_http(&request)).await,
        );
    }
    if cacheable_method && let Some(asset) = snapshot.static_json_asset(&original_path, None) {
        return Ok(serve_static_json(request, &asset).await);
    }
    if cacheable_method {
        if snapshot.custom_not_found
            && crate::redirects::key(&original_path).as_deref() == Some("/404.html")
            && static_path_safe(&output, "/404.html")
        {
            return Ok::<_, Infallible>(custom_404(&not_found_path, head).await);
        }
        if let Some(rule) = snapshot.redirect(&original_path) {
            // Explicit Rust routes are already handled by Axum.
            // A runtime page that actually exists wins over an old move.
            if snapshot.runtime_enabled {
                let response =
                    runtime_response(&published, crate::middleware::Request::from_http(&request))
                        .await;
                if response.status() != StatusCode::NOT_FOUND {
                    return Ok(response);
                }
            }
            let target = with_query(
                &rule.to,
                if rule.preserve_query {
                    request.uri().query()
                } else {
                    None
                },
            );
            if let Ok(location) = header::HeaderValue::from_str(&target) {
                let mut response = StatusCode::from_u16(rule.status)
                    .expect("validated redirect status")
                    .into_response();
                response.headers_mut().insert(header::LOCATION, location);
                // Restoring the original route must not be masked by a
                // framework-issued cached redirect after a rebuild.
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("no-cache"),
                );
                return Ok(response);
            }
        }
    }

    if cacheable_method && let Some(canonical) = snapshot.slashless_page(request.uri().path()) {
        let query = request.uri().query();
        if canonical != request.uri().path() {
            return Ok::<_, Infallible>(
                Redirect::permanent(&with_query(&canonical, query)).into_response(),
            );
        }
        // Serve the actual prebuilt document without a redirect.
        let target = with_query(&format!("{canonical}/index.html"), query);
        *request.uri_mut() = target.parse().expect("validated static page URI");
    }
    let representations = if cacheable_method {
        snapshot.representations(request.uri().path())
    } else {
        Default::default()
    };
    let br = representations.br.is_some();
    let gzip = representations.gzip.is_some();
    let varies = br || gzip;
    if br {
        service = service.precompressed_br();
    }
    if gzip {
        service = service.precompressed_gzip();
    }
    let conditional = (varies && snapshot.enabled).then(|| request.headers().clone());
    if let Some(headers) = &conditional
        && headers.contains_key(header::RANGE)
        && (headers.contains_key(header::IF_MATCH) || headers.contains_key(header::IF_NONE_MATCH))
    {
        // Ask the same static service to choose the representation
        // without processing Range. Preconditions precede range
        // handling, including when the requested range is unsatisfiable.
        let mut probe = Request::new(Body::empty());
        *probe.method_mut() = Method::HEAD;
        *probe.uri_mut() = request.uri().clone();
        *probe.headers_mut() = request.headers().clone();
        for name in [
            header::RANGE,
            header::IF_RANGE,
            header::IF_MODIFIED_SINCE,
            header::IF_UNMODIFIED_SINCE,
            header::IF_MATCH,
            header::IF_NONE_MATCH,
        ] {
            probe.headers_mut().remove(name);
        }
        let selected = service.clone().oneshot(probe).await?.into_response();
        if selected.status() == StatusCode::OK
            && let Some(entry) = representations.selected(encoding_suffix(selected.headers()))
            && let Some(status) = entry.precondition(headers)
        {
            let mut response = encoded_precondition(status, entry, selected.headers());
            tag_static_prefetch(snapshot, &representations, &mut response);
            return Ok::<_, Infallible>(response);
        }
    }
    let entry = if snapshot.enabled && cacheable_method && !varies {
        representations.raw
    } else {
        None
    };
    if let Some(entry) = &entry
        && let Some(status) = entry.precondition(request.headers())
        && entry.current()
    {
        let mut response = status.into_response();
        entry.apply(response.headers_mut());
        if status == StatusCode::PRECONDITION_FAILED {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
        }
        tag_static_prefetch(snapshot, &representations, &mut response);
        return Ok::<_, Infallible>(response);
    }
    if cacheable_method {
        // Tower HTTP 0.7 has its own metadata-derived ETags. For Tisser's
        // verified publication, only the content digest is authoritative;
        // when caching is disabled, do not introduce metadata ETags either.
        // Retain original conditions for a possible runtime/image fallback.
        let mut conditions = HeaderMap::new();
        for name in [header::IF_MATCH, header::IF_NONE_MATCH] {
            for value in request.headers().get_all(&name) {
                conditions.append(name.clone(), value.clone());
            }
            request.headers_mut().remove(name);
        }
        if !conditions.is_empty() {
            request
                .extensions_mut()
                .insert(EntityConditions(conditions));
        }
    }
    if snapshot.enabled && cacheable_method {
        // ETag-only validators: file timestamps can collide for rapid edits;
        // do not advertise/evaluate Last-Modified when using content ETags.
        request.headers_mut().remove(header::IF_MODIFIED_SINCE);
        request.headers_mut().remove(header::IF_UNMODIFIED_SINCE);
        if request.headers().contains_key(header::IF_RANGE) {
            // Conservatively serve the full representation.
            request.headers_mut().remove(header::RANGE);
        }
    }
    let wants_html = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|s| s.contains("text/html"))
        || original_path
            .rsplit('/')
            .next()
            .is_some_and(|part| !part.contains('.'));
    let mut response = service.oneshot(request).await?.into_response();
    let from_fallback = response
        .extensions_mut()
        .remove::<SiteFileFallback>()
        .is_some();
    if cacheable_method && !from_fallback {
        // Do not attach a metadata-derived validator to unverified/static
        // files. Verified representations receive their content ETag below.
        response.headers_mut().remove(header::ETAG);
    }
    if cacheable_method
        && snapshot.custom_not_found
        && wants_html
        && response.status() == StatusCode::NOT_FOUND
        && !response.headers().contains_key("x-tisser-route-fallback")
        && static_path_safe(&output, "/404.html")
        && !original_path.starts_with("/_next-rust/")
        && !original_path.starts_with("/api/")
    {
        return Ok(custom_404(&not_found_path, head).await);
    }

    if varies
        && matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        response.headers_mut().append(
            header::VARY,
            header::HeaderValue::from_static("Accept-Encoding"),
        );
        if let Some(headers) = conditional.as_ref()
            && let Some(entry) = representations.selected(encoding_suffix(response.headers()))
        {
            if let Some(status) = entry.precondition(headers) {
                response = encoded_precondition(status, entry, response.headers());
            } else {
                entry.apply(response.headers_mut());
            }
        }
    }
    if snapshot.enabled && cacheable_method {
        response.headers_mut().remove(header::LAST_MODIFIED);
    }
    if snapshot.enabled
        && cacheable_method
        && matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        )
        && !response.headers().contains_key(header::CACHE_CONTROL)
    {
        if let Some(entry) = entry.filter(|entry| entry.current()) {
            entry.apply(response.headers_mut());
        } else {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
        }
    }
    if !from_fallback && cacheable_method {
        tag_static_prefetch(snapshot, &representations, &mut response);
    }
    Ok(response)
}

// Only verified static HTML from the pinned publication can receive this
// token. A 304 also carries the current token so the browser can update its
// cached response when another page changed but this page's ETag did not.
fn tag_static_prefetch(
    snapshot: &crate::http_cache::Snapshot,
    representations: &crate::http_cache::Representations<'_>,
    response: &mut Response,
) {
    if matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
        && representations
            .raw
            .is_some_and(|entry| entry.html && entry.current())
        && representations
            .selected(encoding_suffix(response.headers()))
            .is_some()
        && let Some(version) = snapshot.prefetch_version()
    {
        response
            .headers_mut()
            .insert("x-tisser-prefetch-version", version.clone());
    }
}

// Build output directories are owned by the trusted application, never by
// arbitrary clients. Independently reject symlinks on the served path (including
// directory indexes) when serving a previously built or externally supplied tree.
pub(super) fn static_path_safe(root: &Path, uri: &str) -> bool {
    let Ok(decoded) = percent_encoding::percent_decode_str(uri).decode_utf8() else {
        return false;
    };
    if crate::env::protected_path(&decoded) || decoded.contains(['\\', '\0']) {
        return false;
    }
    let mut current = root.to_owned();
    match std::fs::symlink_metadata(&current) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return true,
        _ => return false,
    }
    let mut is_dir = true;
    for part in Path::new(decoded.trim_start_matches('/')).components() {
        let Component::Normal(part) = part else {
            return false;
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if !meta.file_type().is_symlink() => is_dir = meta.is_dir(),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return true;
            }
            _ => return false,
        }
    }
    if is_dir {
        match std::fs::symlink_metadata(current.join("index.html")) {
            Ok(meta) => !meta.file_type().is_symlink(),
            Err(e) => e.kind() == ErrorKind::NotFound,
        }
    } else {
        true
    }
}

fn encoding_suffix(headers: &axum::http::HeaderMap) -> Option<&'static str> {
    match headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
    {
        Some("br") => Some("br"),
        Some("gzip") => Some("gz"),
        _ => None,
    }
}
fn encoded_precondition(
    status: StatusCode,
    entry: &crate::http_cache::CacheEntry,
    selected: &axum::http::HeaderMap,
) -> axum::response::Response {
    let mut response = status.into_response();
    entry.apply(response.headers_mut());
    response.headers_mut().insert(
        header::VARY,
        header::HeaderValue::from_static("Accept-Encoding"),
    );
    if status == StatusCode::NOT_MODIFIED
        && let Some(encoding) = selected.get(header::CONTENT_ENCODING)
    {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, encoding.clone());
    }
    if status == StatusCode::PRECONDITION_FAILED {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
    response
}
