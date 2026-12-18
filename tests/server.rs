use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Html,
    routing::get,
};
use std::fs;
use tisser::{
    build::{BuildMode, Builder, Renderer},
    server::with_static_files,
};
use tower::ServiceExt;

async fn request(app: &Router, path: &str) -> (StatusCode, String, String) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|h| h.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    (status, content_type, body)
}

#[tokio::test]
async fn content_validators_are_not_advertised_without_publication_cache() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("app")).unwrap();
    fs::write(dir.path().join("app/page.html"), "<h1>Home</h1>").unwrap();
    fs::write(dir.path().join("tisser.toml"), "[cache]\nenabled=false\n").unwrap();
    let builder = Builder::new(dir.path());
    builder.build(BuildMode::Incremental).unwrap();
    for app in [
        tisser::server::with_site(Router::new(), builder.clone()),
        with_static_files(Router::new(), builder.output_dir()),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::ETAG));
        let conditional = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::IF_MATCH, "\"client-tag\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conditional.status(), StatusCode::OK);
        assert!(!conditional.headers().contains_key(header::ETAG));
    }
}

#[tokio::test]
async fn static_pages_fragments_assets_and_rust_routes_share_server() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("app/about")).unwrap();
    fs::create_dir_all(dir.path().join("public")).unwrap();
    fs::write(dir.path().join("app/page.html"), "<h1>Home</h1>").unwrap();
    fs::write(dir.path().join("app/about/page.html"), "<h1>About</h1>").unwrap();
    fs::write(
        dir.path().join("app/about/fragment.html"),
        "<b>Fragment</b>",
    )
    .unwrap();
    fs::write(dir.path().join("public/style.css"), "body{}").unwrap();
    let builder = Builder::new(dir.path());
    builder.build(BuildMode::Incremental).unwrap();
    fs::create_dir_all(dir.path().join("app/_components")).unwrap();
    fs::write(
        dir.path().join("app/_components/status.html"),
        "<b>{{ data.message }}</b>",
    )
    .unwrap();
    let renderer = Renderer::load(dir.path()).unwrap();
    let app = with_static_files(
        Router::new().route(
            "/api/status",
            get(move || {
                let renderer = renderer.clone();
                async move {
                    Html(
                        renderer
                            .fragment(
                                "_components/status.html",
                                serde_json::json!({"message":"Dynamic"}),
                            )
                            .unwrap(),
                    )
                }
            }),
        ),
        builder.output_dir(),
    );
    let (status, mime, body) = request(&app, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(mime.starts_with("text/html"));
    assert_eq!(body, "<h1>Home</h1>");
    let (status, _, body) = request(&app, "/about/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<h1>About</h1>");
    let (status, _, body) = request(&app, "/about/fragment.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<b>Fragment</b>");
    let (status, mime, body) = request(&app, "/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(mime.starts_with("text/css"));
    assert_eq!(body, "body{}");
    let (status, mime, body) = request(&app, "/api/status").await;
    assert_eq!(status, StatusCode::OK);
    assert!(mime.starts_with("text/html"));
    assert_eq!(body, "<b>Dynamic</b>");
    assert_eq!(
        request(&app, "/_components/status.html").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(request(&app, "/not-found").await.0, StatusCode::NOT_FOUND);
    // A running server immediately serves newly built files without restarting.
    fs::write(dir.path().join("app/about/page.html"), "<h1>Updated</h1>").unwrap();
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        1
    );
    assert_eq!(request(&app, "/about/").await.2, "<h1>Updated</h1>");
}

#[tokio::test]
async fn slashless_canonical_pages_keep_static_outputs_and_cache_validators() {
    use tisser::server::with_site;
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("app/about")).unwrap();
    fs::create_dir_all(dir.path().join("app/blog/[id]")).unwrap();
    fs::write(
        dir.path().join("app/about/page.html"),
        "<h1>{{ route }}</h1>",
    )
    .unwrap();
    fs::write(
        dir.path().join("app/blog/[id]/page.html"),
        "<p>{{ route }} {{ params.id }}</p>",
    )
    .unwrap();
    fs::write(dir.path().join("next-rust.toml"), "[site]\nbase_url='https://example.test'\n[routing]\ntrailing_slash=false\nruntime=true\n[cache]\nenabled=true\n[sitemap]\nenabled=true\n[metadata]\nenabled=true\n[prefetch]\nenabled=true\n").unwrap();
    fs::write(dir.path().join("sitemap.toml"), "mode='opt-out'\n").unwrap();
    let builder = Builder::new(dir.path());
    builder.build(BuildMode::Incremental).unwrap();
    let body = fs::read_to_string(dir.path().join("dist/about/index.html")).unwrap();
    assert!(
        html_escape::decode_html_entities(&body).contains("<h1>/about</h1>"),
        "{body}"
    );
    assert!(
        fs::read_to_string(dir.path().join("dist/sitemap.xml"))
            .unwrap()
            .contains("https://example.test/about</loc>")
    );
    let allowed = fs::read_to_string(dir.path().join("dist/_next-rust/prefetch.json")).unwrap();
    assert!(allowed.contains("\"/about\""));
    let app = with_site(Router::new(), builder.clone());
    let get = |uri: &str| {
        app.clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
    };
    let response = get("/about?x=1").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let revision =
        fs::read_to_string(dir.path().join("dist/_next-rust/prefetch-version.txt")).unwrap();
    assert_eq!(
        response.headers()["x-tisser-prefetch-version"],
        revision.as_str()
    );
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=0, must-revalidate"
    );
    let script_response = get("/_next-rust/prefetch.js?v=example").await.unwrap();
    assert_eq!(script_response.headers()[header::CACHE_CONTROL], "no-store");
    let version_response = get("/_next-rust/prefetch-version.txt").await.unwrap();
    assert_eq!(
        version_response.headers()[header::CACHE_CONTROL],
        "no-store"
    );
    assert!(
        !version_response
            .headers()
            .contains_key("x-tisser-prefetch-version")
    );
    let etag = response.headers()[header::ETAG].clone();
    assert_eq!(
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
        body
    );
    let redirect = get("/about/?x=1").await.unwrap();
    assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(redirect.headers()[header::LOCATION], "/about?x=1");
    let conditional = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/about")
                .header(header::IF_NONE_MATCH, etag.clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        conditional.headers()["x-tisser-prefetch-version"],
        revision.as_str()
    );
    assert_eq!(
        get("/missing").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let runtime = get("/blog/hello").await.unwrap();
    assert_eq!(runtime.status(), StatusCode::OK);
    assert_eq!(runtime.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!runtime.headers().contains_key("x-tisser-prefetch-version"));
    // A different public page changes the publication token without changing
    // the ETag of /about. Conditional HTML responses refresh that token.
    fs::create_dir_all(dir.path().join("app/another")).unwrap();
    fs::write(dir.path().join("app/another/page.html"), "<h1>Another</h1>").unwrap();
    builder.build(BuildMode::Incremental).unwrap();
    let new_revision =
        fs::read_to_string(dir.path().join("dist/_next-rust/prefetch-version.txt")).unwrap();
    assert_ne!(new_revision, revision);
    let conditional = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/about")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        conditional.headers()["x-tisser-prefetch-version"],
        new_revision.as_str()
    );
    assert_eq!(
        get("/blog/hello/").await.unwrap().headers()[header::LOCATION],
        "/blog/hello"
    );
    // Serve a prebuilt slashless page with the HTTP cache disabled too.
    fs::write(
        dir.path().join("next-rust.toml"),
        "[routing]\ntrailing_slash=false\nruntime=true\n",
    )
    .unwrap();
    builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(get("/about").await.unwrap().status(), StatusCode::OK);
}
