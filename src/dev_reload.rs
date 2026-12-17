//! Development-only browser reload. Production artifacts remain untouched.
use axum::{
    Router,
    body::{Body, HttpBody, to_bytes},
    http::{HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

const SCRIPT_PATH: &str = "/_next-rust/dev/reload.js";
const VERSION_PATH: &str = "/_next-rust/dev/version";
const SCRIPT: &str = r#"(() => {
  const initial = new URL(document.currentScript.src).searchParams.get('v');
  let checking = false;
  async function check() {
    if (checking || document.visibilityState === 'hidden') return;
    checking = true;
    try {
      const response = await fetch('/_next-rust/dev/version', { cache: 'no-store' });
      if (response.ok && (await response.text()) !== initial) location.reload();
    } catch (_) { /* The backend may be recompiling. Retry when it returns. */ }
    finally { checking = false; }
  }
  setInterval(check, 750);
  document.addEventListener('visibilitychange', check);
})();"#;

#[derive(Clone)]
pub struct DevReload {
    process: Arc<String>,
    revision: Arc<AtomicU64>,
}
impl Default for DevReload {
    fn default() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            process: Arc::new(format!("{}-{time}", std::process::id())),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }
}
impl DevReload {
    pub fn changed(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }
    pub fn version(&self) -> String {
        format!("{}-{}", self.process, self.revision.load(Ordering::Relaxed))
    }
    pub fn router(&self, router: Router) -> Router {
        let version = self.clone();
        let injection = self.clone();
        router
            .route(
                SCRIPT_PATH,
                get(|| async { response(SCRIPT.to_owned(), "text/javascript; charset=utf-8") }),
            )
            .route(
                VERSION_PATH,
                get(move || {
                    let version = version.clone();
                    async move { response(version.version(), "text/plain; charset=utf-8") }
                }),
            )
            .layer(middleware::from_fn(
                move |request: Request<Body>, next: Next| {
                    let reload = injection.clone();
                    async move { inject(request, next, reload).await }
                },
            ))
    }
}
fn response(text: String, content_type: &'static str) -> Response {
    let mut response = text.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
async fn inject(mut request: Request<Body>, next: Next, reload: DevReload) -> Response {
    let path = request.uri().path();
    let page = request.method() == Method::GET
        && !path.starts_with("/_next-rust/")
        && !path.starts_with("/api/")
        && !path
            .rsplit('/')
            .next()
            .is_some_and(crate::routing::is_fragment_file)
        && !request.headers().contains_key("hx-request")
        && (path.ends_with('/')
            || path.ends_with(".html")
            || path
                .rsplit('/')
                .next()
                .is_some_and(|name| !name.contains('.')));
    if !page {
        return next.run(request).await;
    }
    let version = reload.version();
    for header in [
        header::ACCEPT_ENCODING,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
        header::IF_MATCH,
        header::IF_UNMODIFIED_SINCE,
        header::RANGE,
        header::IF_RANGE,
    ] {
        request.headers_mut().remove(header);
    }
    let response = next.run(request).await;
    if response.status() != StatusCode::OK
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"))
        || response.headers().contains_key(header::CONTENT_ENCODING)
    {
        return response;
    }
    const MAX_HTML: u64 = 16 * 1024 * 1024;
    let length = response.body().size_hint().upper().or_else(|| {
        response
            .headers()
            .get(header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse::<u64>()
            .ok()
    });
    if length.is_none_or(|size| size > MAX_HTML) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_HTML as usize).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut html) = String::from_utf8(bytes.to_vec()) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let script = format!("<script src=\"{SCRIPT_PATH}?v={version}\" defer></script>");
    if let Some(end) = html.to_ascii_lowercase().rfind("</body>") {
        html.insert_str(end, &script);
    } else {
        html.push_str(&script);
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::ETAG);
    parts.headers.remove(header::LAST_MODIFIED);
    parts
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Response::from_parts(parts, Body::from(html))
}
