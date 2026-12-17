use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    routing::get,
};
use std::{fs, path::Path};
use tisser::{
    build::{BuildMode, Builder},
    server::with_site,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}
fn html(root: &Path, name: &str) -> String {
    fs::read_to_string(root.join("dist").join(name)).unwrap()
}
fn asset_url(html: &str, attr: &str) -> String {
    html.split_once(&format!("{attr}=\""))
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .to_owned()
}

#[tokio::test]
async fn fingerprinted_assets_only_invalidate_dependents_and_etags_are_per_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "next-rust.toml", "[cache]\nenabled=true\n");
    write(
        root,
        "app/page.html",
        r#"<link rel="stylesheet" href="/a.css"><a href="/a.css">source</a><h1>Home</h1>"#,
    );
    write(
        root,
        "app/about/page.html",
        r#"<script src="/b.js"></script><h1>About</h1>"#,
    );
    write(root, "public/a.css", "body { color: red; }");
    write(root, "public/b.js", "console.log('b');");
    let builder = Builder::new(root);
    let first = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(first.pages.built, 2);
    assert_eq!(first.versioned_assets.built, 2);
    let first_html = html(root, "index.html");
    let first_a = asset_url(&first_html, "href");
    assert!(first_a.contains(".__nr_"));
    assert!(first_html.contains(r#"href="/a.css">source"#));
    let first_b = html(root, "about/index.html");
    let app = with_site(
        Router::new().route("/api/status", get(|| async { "ok" })),
        builder.clone(),
    );
    let get = |url: &str, etag: Option<&str>| {
        let mut req = Request::builder().uri(url);
        if let Some(etag) = etag {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    let a = get("/", None).await.unwrap();
    let a_tag = a.headers()[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(
        a.headers()[header::CACHE_CONTROL],
        "public, max-age=0, must-revalidate"
    );
    assert!(!a.headers().contains_key(header::LAST_MODIFIED));
    let conditional = |if_match: &str, if_none_match: Option<&str>| {
        let mut req = Request::builder()
            .uri("/")
            .header(header::IF_MATCH, if_match);
        if let Some(tag) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    assert_eq!(
        conditional("\"stale\"", None).await.unwrap().status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        conditional(&format!("W/{a_tag}"), None)
            .await
            .unwrap()
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        conditional(&a_tag, None).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        conditional(&a_tag, Some(&a_tag)).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        conditional("\"stale\"", Some(&a_tag))
            .await
            .unwrap()
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        get("/", Some(&format!("\"another,opaque,tag\", W/{a_tag}")))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        get("/missing/", None).await.unwrap().headers()[header::CACHE_CONTROL],
        "no-store"
    );
    let b = get("/about/", None).await.unwrap();
    let b_tag = b.headers()[header::ETAG].to_str().unwrap().to_owned();
    let version = get(&first_a, None).await.unwrap();
    assert_eq!(
        version.headers()[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    let version_tag = version.headers()[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(
        get("/", Some(&a_tag)).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        get(&first_a, Some(&format!("W/{version_tag}")))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert!(
        get("/api/status", None)
            .await
            .unwrap()
            .headers()
            .get(header::ETAG)
            .is_none()
    );
    write(root, "public/a.css", "body { color: blue; }");
    let report = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!((report.pages.built, report.pages.reused), (1, 1));
    assert_eq!(
        (
            report.versioned_assets.built,
            report.versioned_assets.reused
        ),
        (1, 1)
    );
    assert_eq!(report.retained_assets, 1);
    let new_a = asset_url(&html(root, "index.html"), "href");
    assert_ne!(first_a, new_a);
    assert_eq!(first_b, html(root, "about/index.html"));
    assert_eq!(
        get("/about/", Some(&b_tag)).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
    let changed = get("/", Some(&a_tag)).await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    assert_ne!(changed.headers()[header::ETAG], a_tag);
    let old_asset = get(&first_a, None).await.unwrap();
    assert_eq!(
        to_bytes(old_asset.into_body(), 1024).await.unwrap(),
        "body { color: red; }"
    );
    let head = app
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(&new_a)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert!(head.headers().contains_key(header::ETAG));
    assert!(to_bytes(head.into_body(), 1024).await.unwrap().is_empty());
    // Existing builds can be served without rebuilding; an externally changed
    // output cannot inherit an old manifest validator.
    write(root, "dist/about/index.html", "<p>edited externally</p>");
    let reloaded = Builder::new(root);
    reloaded.load_runtime().unwrap();
    let res = with_site(Router::new(), reloaded)
        .oneshot(
            Request::builder()
                .uri("/about/")
                .header(header::IF_NONE_MATCH, &b_tag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(!res.headers().contains_key(header::ETAG));
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    write(
        root,
        "next-rust.toml",
        "[cache]\nenabled=true\nretain_immutable_seconds=0\n",
    );
    builder.build(BuildMode::Incremental).unwrap();
    assert!(
        !root
            .join("dist")
            .join(first_a.trim_start_matches('/'))
            .exists()
    );
    assert!(root.join("dist/a.css").exists());
}

#[test]
fn adding_missing_assets_and_disabling_fingerprints_only_rerender_dependents() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "app/page.html", r#"<img src="/missing.png">"#);
    write(root, "app/about/page.html", "<p>About</p>");
    let builder = Builder::new(root);
    builder.build(BuildMode::Incremental).unwrap();
    write(root, "next-rust.toml", "[cache]\nenabled=true\n");
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        0
    );
    write(root, "public/missing.png", "test");
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        1
    );
    assert!(html(root, "index.html").contains(".__nr_"));
    write(
        root,
        "next-rust.toml",
        "[cache]\nenabled=true\nfingerprint_assets=false\n",
    );
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        1
    );
    assert_eq!(html(root, "index.html"), r#"<img src="/missing.png">"#);
}

#[test]
fn standalone_starters_are_non_destructive_and_htmx_is_explicit() {
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("plain");
    tisser::scaffold::init(&plain, false, None).unwrap();
    assert!(
        std::fs::read_to_string(plain.join(".gitignore"))
            .unwrap()
            .lines()
            .any(|line| line == "/dist")
    );
    assert!(tisser::scaffold::init(&plain, true, None).is_err());
    Builder::new(&plain).build(BuildMode::Incremental).unwrap();
    assert!(!html(&plain, "index.html").contains("htmx.min.js"));
    let htmx = temp.path().join("htmx");
    tisser::scaffold::init(&htmx, true, None).unwrap();
    let report = Builder::new(&htmx).build(BuildMode::Incremental).unwrap();
    assert_eq!(report.fragments.built, 1);
    assert!(html(&htmx, "index.html").contains("hx-get"));
    assert!(htmx.join("dist/vendor/htmx.LICENSE").exists());
}

#[test]
fn backend_starter_inherits_release_compiler_settings() {
    let temp = tempfile::tempdir().unwrap();
    let backend = temp.path().join("backend");
    let framework = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    tisser::scaffold::init(&backend, true, Some(framework)).unwrap();
    let manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(backend.join("Cargo.toml")).unwrap()).unwrap();
    let framework_manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(framework.join("Cargo.toml")).unwrap()).unwrap();
    assert_eq!(
        manifest["profile"]["release"],
        framework_manifest["profile"]["release"]
    );
    assert_eq!(manifest["profile"]["release"]["lto"].as_str(), Some("thin"));
    assert_eq!(
        manifest["profile"]["release"]["overflow-checks"].as_bool(),
        Some(true)
    );
}

#[test]
fn font_preloads_are_local_versioned_and_scoped_to_their_layout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(
        root,
        "tisser.toml",
        "[cache]\nenabled=true\nfingerprint_assets=true",
    );
    write(
        root,
        "app/(main)/layout.html",
        r#"<head>{{ font_preload('/fonts/My%20Font.woff2') }}</head>{{ content }}"#,
    );
    write(root, "app/(main)/page.html", "<h1>Home</h1>");
    write(root, "app/plain/page.html", "<h1>Plain</h1>");
    write(root, "public/fonts/My Font.woff2", "original");
    let b = Builder::new(root);
    b.build(BuildMode::Incremental).unwrap();
    let home = html(root, "index.html");
    let first = asset_url(&home, "href");
    assert!(first.starts_with("/fonts/My%20Font.__nr_"));
    assert!(first.ends_with(".woff2"));
    assert!(home.contains(r#"rel="preload" as="font" type="font/woff2""#));
    assert!(home.contains(r#"crossorigin="anonymous""#));
    assert!(!html(root, "plain/index.html").contains("preload"));
    write(root, "public/fonts/My Font.woff2", "updated");
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.pages.built, 1);
    assert_ne!(asset_url(&html(root, "index.html"), "href"), first);
    write(
        root,
        "tisser.toml",
        "[cache]\nenabled=true\nfingerprint_assets=false",
    );
    b.build(BuildMode::Incremental).unwrap();
    assert_eq!(
        asset_url(&html(root, "index.html"), "href"),
        "/fonts/My%20Font.woff2"
    );
    let prior = html(root, "index.html");
    write(
        root,
        "app/(main)/layout.html",
        "{{ font_preload('/fonts/not-a-font.txt') }}",
    );
    assert!(b.build(BuildMode::Incremental).is_err());
    assert_eq!(html(root, "index.html"), prior);
}
