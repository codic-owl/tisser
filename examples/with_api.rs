//! A Rust backend can add dynamic HTMX endpoints alongside static pages.
use axum::{Router, extract::State, http::StatusCode, response::Html, routing::get};
use serde_json::json;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tisser::{
    build::{BuildMode, Builder, Renderer},
    server,
};

static REQUESTS: AtomicUsize = AtomicUsize::new(0);

async fn status(State(renderer): State<Renderer>) -> Result<Html<String>, StatusCode> {
    let count = REQUESTS.fetch_add(1, Ordering::Relaxed) + 1;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    renderer
        .fragment(
            "_components/status.html",
            json!({"count":count,"timestamp":timestamp}),
        )
        .map(Html)
        .map_err(|error| {
            eprintln!("Render status: {error:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let builder = Builder::new(".");
    println!("{}", builder.build(BuildMode::Incremental)?);
    let app = Router::new()
        .route("/api/status", get(status))
        .with_state(Renderer::load(".")?);
    server::serve(server::with_site(app, builder), "127.0.0.1:3000".parse()?).await
}
