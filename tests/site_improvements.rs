use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    routing::get,
};
use std::fs;
use tempfile::TempDir;
use tisser::{
    build::{BuildMode, Builder},
    server::with_site,
};
use tower::ServiceExt;

struct Site {
    dir: TempDir,
    builder: Builder,
}
impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let builder = Builder::new(dir.path());
        Self { dir, builder }
    }
    fn path(&self, p: &str) -> std::path::PathBuf {
        self.dir.path().join(p)
    }
    fn write(&self, p: &str, bytes: impl AsRef<[u8]>) {
        let path = self.path(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    fn output(&self, p: &str) -> String {
        fs::read_to_string(self.path(&format!("dist/{p}"))).unwrap()
    }
    fn build(&self) -> tisser::build::BuildReport {
        self.builder.build(BuildMode::Incremental).unwrap()
    }
    fn image(&self, p: &str, color: u8) {
        let path = self.path(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::RgbImage::from_pixel(80, 40, image::Rgb([color, 20, 30]))
            .save(path)
            .unwrap();
    }
}
async fn request(app: &Router, path: &str, method: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .method(method)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn redirects_custom_404_respect_inventory_and_no_build() {
    let site = Site::new();
    site.write("app/page.html", "<h1>Home</h1>");
    site.write("app/new/page.html", "<p>New</p>");
    site.write("app/existing/page.html", "<p>Existing</p>");
    site.write("public/docs/index.html", "<p>Public docs</p>");
    site.write("public/café #1/index.html", "<p>Encoded public docs</p>");
    site.write(
        "app/layout.html",
        "<!doctype html><html><head><title>Default</title></head><body>{{ content }}</body></html>",
    );
    site.write("app/not-found.html", "<h1>Custom missing</h1>");
    site.write("next-rust.toml","[site]\nbase_url='https://example.test'\n[routing]\ntrailing_slash=false\n[sitemap]\nenabled=true\n[cache]\nenabled=true\n");
    site.write("sitemap.toml", "mode='opt-out'\n");
    site.write(
        "redirects.toml",
        r#"
[[redirects]]
from="/old"
to="/new/"
[[redirects]]
from="/missing-target"
to="/absent"
[[redirects]]
from="/existing"
to="/new"
[[redirects]]
from="/api/status"
to="/new"
[[redirects]]
from="/docs"
to="/new"
[[redirects]]
from="/docs-old"
to="/docs"
[[redirects]]
from="/encoded-docs-old"
to="/caf%C3%A9%20%231"
[[redirects]]
from="/temporary"
to="/new"
status=307
preserve_query=false
"#,
    );
    let report = site.build();
    assert_eq!(report.pages.built, 3);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("1 redirects with missing targets"))
    );
    assert!(site.output("404.html").contains("noindex"));
    assert!(!site.output("sitemap.xml").contains("404.html"));
    let app = with_site(
        Router::new().route("/api/status", get(|| async { "API" })),
        site.builder.clone(),
    );
    for method in ["GET", "HEAD"] {
        let r = request(&app, "/old/?a=1", method).await;
        assert_eq!(r.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(r.headers()[header::LOCATION], "/new?a=1");
        let r = request(&app, "/missing-target", method).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(r.headers()["x-robots-tag"], "noindex");
        let body = to_bytes(r.into_body(), 4096).await.unwrap();
        if method == "GET" {
            assert!(String::from_utf8_lossy(&body).contains("Custom missing"))
        } else {
            assert!(body.is_empty());
        }
    }
    assert_eq!(
        request(&app, "/api/status", "GET").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        request(&app, "/existing", "GET").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        request(&app, "/404.html", "GET").await.status(),
        StatusCode::NOT_FOUND
    );
    let temporary = request(&app, "/temporary?a=1", "GET").await;
    assert_eq!(temporary.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(temporary.headers()[header::LOCATION], "/new");
    let docs = request(&app, "/docs", "GET").await;
    assert_eq!(docs.headers()[header::LOCATION], "/docs/");
    let docs_old = request(&app, "/docs-old", "GET").await;
    assert_eq!(docs_old.headers()[header::LOCATION], "/docs/");
    let encoded = request(&app, "/encoded-docs-old", "GET").await;
    assert_eq!(encoded.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(encoded.headers()[header::LOCATION], "/caf%C3%A9%20%231/");
    assert_eq!(
        request(&app, "/caf%C3%A9%20%231/", "GET").await.status(),
        StatusCode::OK
    );
    // Even an independently restored unmanaged output takes precedence.
    site.write("dist/old", "Restored on disk");
    assert_eq!(request(&app, "/old", "GET").await.status(), StatusCode::OK);
    fs::remove_file(site.path("dist/old")).unwrap();
    let no_build = Builder::new(site.dir.path());
    no_build.load_runtime().unwrap();
    let reloaded = with_site(Router::new(), no_build);
    assert_eq!(
        request(&reloaded, "/old", "GET").await.status(),
        StatusCode::MOVED_PERMANENTLY
    );
    fs::remove_file(site.path("dist/new/index.html")).unwrap();
    assert_eq!(
        request(&reloaded, "/old", "GET").await.status(),
        StatusCode::NOT_FOUND
    );
    // Restored source wins after build; redirect removal doesn't render other pages.
    site.write("app/old/page.html", "<p>Restored</p>");
    let r = site.build();
    assert_eq!(r.pages.built, 2); // restored source and repaired missing target
    assert_eq!(request(&app, "/old", "GET").await.status(), StatusCode::OK);
    site.write(
        "redirects.toml",
        "[[redirects]]\nfrom='/invalid'\nto='https://external.invalid/'\n",
    );
    assert!(site.builder.build(BuildMode::Incremental).is_err());
    assert!(site.output("old/index.html").contains("Restored"));
    fs::remove_file(site.path("redirects.toml")).unwrap();
    fs::remove_file(site.path("app/not-found.html")).unwrap();
    assert_eq!(site.build().pages.built, 0);
    assert!(!site.path("dist/404.html").exists());
}
#[tokio::test]
async fn existing_runtime_route_wins_over_declarative_redirect() {
    let site = Site::new();
    site.write("app/new/page.html", "New");
    site.write("app/(content)/[slug]/page.html", "{{ data.title }}");
    site.write(
        "next-rust.toml",
        "[routing]\nruntime=true\ntrailing_slash=false\n",
    );
    site.write(
        "redirects.toml",
        "[[redirects]]\nfrom='/existing'\nto='/new'\n[[redirects]]\nfrom='/gone'\nto='/new'\n",
    );
    let b = site.builder.clone().with_runtime_data(|pattern, params| {
        assert_eq!(pattern, "(content)/[slug]");
        Ok((params["slug"] == "existing").then(|| serde_json::json!({"title":"Runtime"})))
    });
    b.build(BuildMode::Incremental).unwrap();
    let app = with_site(Router::new(), b);
    let response = request(&app, "/existing", "GET").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        "Runtime"
    );
    assert_eq!(
        request(&app, "/gone", "GET").await.headers()[header::LOCATION],
        "/new"
    );
}

#[test]
fn automatic_images_preserve_author_markup_and_track_dependencies() {
    let site = Site::new();
    site.image("public/a.png", 1);
    site.image("public/b.png", 2);
    site.write("app/page.html",r#"<img src="/a.png" alt="A" width="40" class="hero" fetchpriority="high"><img src="/a.png" data-no-optimize><picture><source srcset="/b.png"><img src="/b.png" alt="Existing"></picture><img src="https://example.invalid/a.png"><img src="/b.png" srcset="/b.png 2x">"#);
    site.write(
        "app/about/page.html",
        r#"<img src="/b.png" alt="B" loading="eager">"#,
    );
    site.write("app/text/page.html", "Text");
    site.write(
        "next-rust.toml",
        "[images]\nenabled=true\nwidths=[20,40]\nconvert=false\n",
    );
    site.build();
    site.write(
        "next-rust.toml",
        "[images]\nenabled=true\nauto=true\nwidths=[20,40]\nconvert=false\n",
    );
    let r = site.build();
    assert_eq!((r.pages.built, r.pages.reused), (2, 1));
    let html = site.output("index.html");
    assert_eq!(html.matches("<picture>").count(), 2, "{html}");
    assert!(
        html.contains(
            "width=\"40\" class=\"hero\" fetchpriority=\"high\" height=\"20\" loading=\"eager\""
        ),
        "{html}"
    );
    assert!(html.contains("type=\"image/png\""));
    assert!(html.contains(r#"<img src="/a.png" data-no-optimize>"#));
    assert!(html.contains(r#"<img src="/b.png" alt="Existing">"#));
    assert!(html.contains(r#"<img src="/b.png" srcset="/b.png 2x">"#));
    let untouched = site.output("about/index.html");
    site.image("public/a.png", 3);
    let r = site.build();
    assert_eq!((r.pages.built, r.pages.reused), (1, 2));
    assert_eq!(site.output("about/index.html"), untouched);
    site.write("next-rust.toml","[images]\nenabled=true\nauto=true\nwidths=[20,40]\nconvert=false\n[images.overrides.'a.png']\nenabled=false\n");
    let r = site.build();
    assert_eq!(r.pages.built, 1);
    assert_eq!(site.output("index.html").matches("<picture>").count(), 1);
}
#[test]
fn indexed_builds_detect_edits_repair_outputs_and_support_strict_verification() {
    let site = Site::new();
    site.write(
        "app/page.html",
        r#"<link rel="stylesheet" href="/a.css"><p>Home</p>"#,
    );
    site.write("app/about/page.html", "<p>Other</p>");
    site.write("public/a.css", "body{color:red}");
    site.write("public/large.bin", vec![42; 1024 * 1024]);
    site.write(
        "next-rust.toml",
        "[cache]\nenabled=true\nincremental_index=true\n",
    );
    site.build();
    let warm = site.build();
    assert_eq!(warm.pages.built, 0);
    #[cfg(unix)]
    {
        assert_eq!(warm.indexed_assets, 2);
        assert!(warm.indexed_outputs >= 4);
    }
    let old = site.output("index.html");
    let mtime = fs::metadata(site.path("public/a.css"))
        .unwrap()
        .modified()
        .unwrap();
    site.write("public/a.css", "body{color:tan}");
    fs::File::open(site.path("public/a.css"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(site.build().pages.built, 1);
    assert_ne!(old, site.output("index.html"));
    let old = site.output("about/index.html");
    let modified = fs::metadata(site.path("dist/about/index.html"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(site.path("dist/about/index.html"), "<p>Wrong</p>").unwrap();
    fs::File::open(site.path("dist/about/index.html"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(site.build().pages.built, 1);
    assert_eq!(site.output("about/index.html"), old);
    fs::remove_file(site.path("dist/large.bin")).unwrap();
    let r = site.build();
    assert_eq!(r.assets.built, 1);
    assert_eq!(r.pages.built, 0);
    assert_eq!(
        fs::read(site.path("dist/large.bin")).unwrap(),
        vec![42; 1024 * 1024]
    );
    site.write(
        "next-rust.toml",
        "[cache]\nenabled=true\nincremental_index=false\n",
    );
    let strict = site.build();
    assert_eq!((strict.indexed_assets, strict.indexed_outputs), (0, 0));
    assert_eq!(strict.pages.built, 0);
    site.write("Cargo.lock", "application revision A");
    assert_eq!(site.build().pages.built, 2);
    let rev = site
        .builder
        .clone()
        .with_build_revision("new application renderer");
    assert_eq!(rev.build(BuildMode::Incremental).unwrap().pages.built, 2);
}
