//! Axum integration. Mount application routes alongside static and runtime HTML.
use crate::{
    build::{Builder, PublishedSite},
    config::ImageFormat,
    security::requests::RuntimePolicy,
};
use axum::{
    Router,
    body::Body,
    extract::{Extension, Query, rejection::QueryRejection},
    http::{Request, StatusCode},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use std::{net::SocketAddr, sync::Arc};
use tower_http::trace::TraceLayer;

mod policy;
mod responses;
mod static_files;
pub(crate) use responses::cache_allowed;
pub(crate) use static_files::serve_static_json;
pub use static_files::with_static_files;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageQuery {
    src: String,
    width: u32,
    format: ImageFormat,
}

async fn image_variant(
    Extension(published): Extension<Arc<PublishedSite>>,
    query: Result<Query<ImageQuery>, QueryRejection>,
) -> Response {
    if !published.image_runtime_enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let query = match query {
        Ok(Query(q)) => q,
        Err(error) => return error.into_response(),
    };
    published
        .image_variant(&query.src, query.width, query.format)
        .map_or_else(
            || StatusCode::NOT_FOUND.into_response(),
            |url| Redirect::temporary(&url).into_response(),
        )
}

/// Static output takes precedence; enabled dynamic app routes are the fallback.
/// Request-time HTML is never cached as a public static artifact.
pub fn with_site(router: Router, builder: Builder) -> Router {
    let builder = Arc::new(builder);
    let file_builder = builder.clone();
    let routes = router
        .route("/_next-rust/image", get(image_variant))
        .fallback_service(tower::service_fn(move |request| {
            static_files::serve_site_file(file_builder.clone(), request)
        }));
    let router = if builder.middleware_rewrites() {
        Router::new().fallback_service(routes.layer(middleware::from_fn(policy::observe_route)))
    } else {
        routes
    };
    let request_policy = Arc::new(RuntimePolicy::default());
    router.layer(middleware::from_fn(move |request, next| policy::request(builder.clone(), request_policy.clone(), request, next)))
        .layer(TraceLayer::new_for_http().on_failure(()).make_span_with(|request: &Request<Body>| tracing::debug_span!("http.request", method = %request.method())))
}

fn low_latency_listener(
    listener: tokio::net::TcpListener,
) -> axum::serve::TapIo<
    tokio::net::TcpListener,
    impl FnMut(&mut tokio::net::TcpStream) + Send + 'static,
> {
    use axum::serve::ListenerExt;
    // Static responses can write HTTP headers and the body separately. Disable
    // Nagle on every accepted connection to avoid a delayed-ACK round trip on
    // persistent HTTP connections, not only on the listening socket.
    listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::warn!(%error, "failed to enable TCP_NODELAY on accepted connection");
        }
    })
}

pub async fn serve(router: Router, bind: SocketAddr) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    println!("Listening on http://{}", listener.local_addr()?);
    axum::serve(
        low_latency_listener(listener),
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tcp_tests {
    use super::*;
    use axum::serve::Listener;

    #[tokio::test]
    async fn every_accepted_tcp_connection_disables_nagle() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut listener = low_latency_listener(listener);
        // Assert the actual accepted socket option rather than using a flaky
        // wall-clock delay threshold.
        for _ in 0..2 {
            let (client, (stream, _peer)) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let _client = client.unwrap();
            assert!(stream.nodelay().unwrap());
        }
    }
}
