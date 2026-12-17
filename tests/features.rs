use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    routing::get,
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tisser::{
    build::{BuildMode, Builder, Counts},
    config::Config,
    metadata::Metadata,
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
        fs::create_dir(dir.path().join("app")).unwrap();
        let builder = Builder::new(dir.path());
        Self { dir, builder }
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }
    fn write(&self, p: &str, content: impl AsRef<[u8]>) {
        let p = self.path(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
    fn config(&self, s: &str) {
        self.write("next-rust.toml", s);
    }
    fn output(&self, p: &str) -> String {
        fs::read_to_string(self.path(&format!("dist/{p}"))).unwrap()
    }
    fn build(&self) -> tisser::build::BuildReport {
        self.builder.build(BuildMode::Incremental).unwrap()
    }
    fn image(&self, path: &str, color: u8) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::RgbImage::from_fn(80, 40, |x, y| {
            image::Rgb([color, (x * 3) as u8, (y * 5) as u8])
        })
        .save(path)
        .unwrap();
    }
    fn manifest(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path(".next-rust/manifest.json")).unwrap()).unwrap()
    }
}
fn counts(built: usize, reused: usize, removed: usize) -> Counts {
    Counts {
        built,
        reused,
        removed,
    }
}

#[test]
fn config_is_optional_and_validation_preserves_previous_build() {
    let site = Site::new();
    site.write("app/page.html", "<h1>Hello</h1>");
    let defaults = Config::load(site.dir.path()).unwrap();
    assert!(
        !defaults.images.enabled
            && !defaults.sitemap.enabled
            && !defaults.prefetch.enabled
            && !defaults.metadata.enabled
            && !defaults.routing.runtime
    );
    site.build();
    assert_eq!(site.output("index.html"), "<h1>Hello</h1>");
    assert!(!site.path("dist/sitemap.xml").exists());
    site.config("[sitemap]\nenabled=true\n");
    assert!(site.builder.build(BuildMode::Incremental).is_err());
    assert_eq!(site.output("index.html"), "<h1>Hello</h1>");
    site.config("[prefetch]\nenabledd=true\n");
    assert!(Config::load(site.dir.path()).is_err());
    site.config("[images]\nenabled=true\nmode='build-time'\nwidths=[0]\n");
    assert!(Config::load(site.dir.path()).is_err());
}

#[test]
fn catch_all_static_params_and_provider_incrementally_expand() {
    let site = Site::new();
    site.write(
        "app/docs/[...path]/page.html",
        "<h1>{{ params.path | join('/') }}</h1>",
    );
    site.write(
        "app/docs/[...path]/params.json",
        r#"[{"path":["rust"]},{"path":["rust","async"]}]"#,
    );
    site.write(
        "app/shop/[[...path]]/page.html",
        "{{ params.path | length }} segments",
    );
    site.write(
        "app/shop/[[...path]]/params.json",
        r#"[{}, {"path":["a","b"]}]"#,
    );
    site.write(
        "app/provider/[id]/page.html",
        "{{ data.title }}: {{ params.id }}",
    );
    let builder = site.builder.clone().with_static_params(|pattern| {
        Ok((pattern == "provider/[id]").then(|| vec![json!({"id":"one","title":"From Rust"})]))
    });
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages,
        counts(5, 0, 0)
    );
    assert!(
        site.output("docs/rust/async/index.html")
            .contains("rust&#x2f;async")
    );
    assert_eq!(site.output("shop/index.html"), "0 segments");
    assert_eq!(site.output("shop/a/b/index.html"), "2 segments");
    assert_eq!(site.output("provider/one/index.html"), "From Rust: one");
    site.write(
        "app/docs/[...path]/params.json",
        r#"[{"path":["rust"]},{"path":["rust","async"]},{"path":["new","deep"]}]"#,
    );
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages,
        counts(1, 5, 0)
    );
    assert!(site.path("dist/docs/new/deep/index.html").exists());
    site.write("app/docs/[...path]/params.json", r#"[{"path":[]}]"#);
    assert!(builder.build(BuildMode::Incremental).is_err());
}

async fn request(
    app: &Router,
    method: Method,
    path: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    (status, headers, body)
}
#[tokio::test]
async fn runtime_routes_precedence_metadata_not_found_and_static_first() {
    let site = Site::new();
    site.config("[routing]\nruntime=true\n[metadata]\nenabled=true\n[site]\nbase_url='https://example.test'\n");
    site.write(
        "app/layout.html",
        "<html><head><title>Fallback</title></head><body>{{ content }}</body></html>",
    );
    site.write("app/learn/page.html", "literal static");
    site.write("app/learn/[topic]/page.html", "named {{ params.topic }}");
    site.write(
        "app/learn/[...path]/page.html",
        "catch {{ params.path | join('-') }}",
    );
    site.write(
        "app/help/[[...path]]/page.html",
        "help {{ params.path | length }}",
    );
    site.write("app/posts/[slug]/page.html", "post {{ data.title }}");
    site.write(
        "app/posts/[slug]/params.json",
        r#"[{"slug":"published","title":"Published"}]"#,
    );
    site.write("app/articles/[id]/page.html", "article {{ data.title }}");
    let builder = site
        .builder
        .clone()
        .with_runtime_data(|pattern, params| {
            if pattern == "articles/[id]" {
                return Ok((params["id"] == "one").then(|| json!({"title":"Specific"})));
            }
            if pattern == "posts/[slug]" {
                return Ok(None);
            }
            Ok(Some(params.clone()))
        })
        .with_metadata(|route, _, _| {
            Ok(Metadata {
                title: Some(format!("Route {route}")),
                ..Default::default()
            })
        });
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        2
    );
    let app = with_site(
        Router::new().route("/learn/api", get(|| async { "explicit" })),
        builder.clone(),
    );
    let (status, _, body) = request(&app, Method::GET, "/learn/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("literal static"));
    let (status, headers, body) = request(&app, Method::GET, "/learn/rust/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(body.contains("named rust"));
    assert!(body.contains("<title>Route /learn/rust/</title>"));
    assert!(body.contains("https://example.test/learn/rust/"));
    assert!(
        request(&app, Method::GET, "/learn/rust/async/")
            .await
            .2
            .contains("catch rust-async")
    );
    assert!(
        request(&app, Method::GET, "/help/")
            .await
            .2
            .contains("help 0")
    );
    assert!(
        request(&app, Method::GET, "/help/faq/one/")
            .await
            .2
            .contains("help 2")
    );
    assert!(
        request(&app, Method::GET, "/posts/published/")
            .await
            .2
            .contains("post Published")
    );
    assert_eq!(
        request(&app, Method::GET, "/posts/missing/").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&app, Method::GET, "/articles/missing/").await.0,
        StatusCode::NOT_FOUND
    );
    assert!(
        request(&app, Method::GET, "/articles/one/")
            .await
            .2
            .contains("article Specific")
    );
    assert_eq!(request(&app, Method::GET, "/learn/api").await.2, "explicit");
    let (status, headers, _) = request(&app, Method::GET, "/learn/rust?q=1").await;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers[header::LOCATION], "/learn/rust/?q=1");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(request(&app, Method::HEAD, "/learn/rust/").await.2, "");
    assert_eq!(
        request(&app, Method::POST, "/learn/rust/").await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        request(&app, Method::GET, "/random/").await.0,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn runtime_route_without_provider_uses_path_params_and_defaults() {
    let site = Site::new();
    site.config("[routing]\nruntime=true\n");
    site.write(
        "app/items/[id]/page.html",
        "{{ data.prefix }}: {{ params.id }}",
    );
    site.write("app/items/[id]/data.json", r#"{"prefix":"Item"}"#);
    assert_eq!(site.build().pages.built, 0);
    assert_eq!(
        site.builder.runtime_page("/items/abc/").unwrap().unwrap(),
        "Item: abc"
    );
    assert!(
        site.builder
            .runtime_page("/items/not valid/")
            .unwrap()
            .is_none()
    );
    let other = Builder::new(site.dir.path());
    other.load_runtime().unwrap();
    assert_eq!(
        other.runtime_page("/items/abc/").unwrap().unwrap(),
        "Item: abc"
    );
    site.write("app/items/[other]/page.html", "duplicate shape");
    assert!(site.builder.build(BuildMode::Incremental).is_err());
}

const SEO_CONFIG: &str = "[site]\nbase_url='https://example.test'\n[metadata]\nenabled=true\n[sitemap]\nenabled=true\nmax_urls=2\nrobots=true\n[metadata.defaults]\ntitle='Root'\ntitle_template='%s | Example'\ndescription='Default description'\n";
#[test]
fn metadata_inheritance_and_sitemap_partitioning_incrementally() {
    let site = Site::new();
    site.config(SEO_CONFIG);
    site.write("sitemap.toml", "mode=\"opt-out\"\n");
    site.write("app/layout.html","<!doctype html><html><head><title>old title</title><meta name=\"description\" content=\"old\"><meta property=\"og:locale\" content=\"en_US\"><meta name=\"twitter:site\" content=\"@example\"><meta property=\"og:title\" content=\"old og title\"></head><body>{{ content }}</body></html>");
    site.write("app/page.html", "Home");
    site.write("app/docs/layout.html", "<main>{{ content }}</main>");
    site.write("app/docs/metadata.json",r#"{"description":"Docs & examples","open_graph":{"kind":"website","image":"/share.png"},"twitter":{"card":"summary"}}"#);
    site.write("app/docs/[slug]/page.html", "<h1>{{ data.title }}</h1>");
    site.write("app/docs/[slug]/params.json",r#"[{"slug":"first","title":"First","metadata":{"last_modified":"2026-12-07","structured_data":{"name":"A < B"}}},{"slug":"second","title":"Second"}]"#);
    site.write("app/private/page.html", "Not indexed");
    site.write(
        "app/private/metadata.json",
        r#"{"robots":"index,\tnoindex\nnofollow"}"#,
    );
    site.write("app/ext/page.html", "Canonical elsewhere");
    site.write(
        "app/ext/metadata.json",
        r#"{"canonical":"https://elsewhere.test/item"}"#,
    );
    site.write("app/docs/fragment.html", "Fragment");
    let initial = site.build();
    assert_eq!(initial.pages.built, 5);
    assert_eq!(initial.generated.built, 4);
    let html = site.output("docs/first/index.html");
    assert_eq!(html.matches("<title>").count(), 1);
    assert!(html.contains("<title>First | Example</title>"));
    assert!(!html.contains("old title"));
    assert!(html.contains("Docs &amp; examples"));
    assert!(html.contains("https://example.test/docs/first/"));
    assert!(html.contains("og:image"));
    assert!(html.contains("og:locale"));
    assert!(html.contains("twitter:site"));
    assert!(!html.contains("old og title"));
    assert!(html.contains("https://example.test/share.png"));
    assert!(html.contains("twitter:card"));
    assert!(html.contains(r#"A \u003c B"#));
    let index = site.output("sitemap.xml");
    assert!(index.contains("<sitemapindex"));
    assert!(index.contains("sitemap-1.xml"));
    assert!(index.contains("sitemap-2.xml"));
    let maps = format!(
        "{}{}",
        site.output("sitemap-1.xml"),
        site.output("sitemap-2.xml")
    );
    assert!(maps.contains("https://example.test/docs/first/"));
    assert!(maps.contains("<lastmod>2026-12-07</lastmod>"));
    assert!(!maps.contains("private") && !maps.contains("elsewhere") && !maps.contains("fragment"));
    assert!(
        site.output("robots.txt")
            .contains("Sitemap: https://example.test/sitemap.xml")
    );
    assert_eq!(site.build().pages, counts(0, 5, 0));
    site.write("app/docs/[slug]/params.json",r#"[{"slug":"first","title":"Changed","metadata":{"last_modified":"2026-12-08"}},{"slug":"second","title":"Second"}]"#);
    let edit = site.build();
    assert_eq!(edit.pages, counts(1, 4, 0));
    assert_eq!(edit.generated.built, 1);
    site.write("app/other/page.html", "New page");
    let add = site.build();
    assert_eq!(add.pages, counts(1, 5, 0));
    assert!(add.generated.built >= 1);
    site.config("[metadata]\nenabled=true\n");
    let disabled = site.build();
    assert_eq!(disabled.generated.removed, 4);
    assert!(!site.path("dist/sitemap.xml").exists());
}

#[test]
fn open_graph_image_alt_inheritance_and_replacement() {
    let site = Site::new();
    site.config("[site]\nbase_url='https://example.test'\n[metadata]\nenabled=true\n");
    site.write("app/layout.html", r#"<html><head><meta property="og:image:alt" content="old caption"></head><body>{{ content }}</body></html>"#);
    site.write(
        "app/metadata.json",
        r#"{"open_graph":{"image":"/share.png","image_alt":"A & B < \"C\""}} "#,
    );
    site.write("app/page.html", "Home");
    site.write("app/inherit/page.html", "Inherit");
    site.write("app/replaced/page.html", "Replacement");
    site.write(
        "app/replaced/metadata.json",
        r#"{"open_graph":{"image":"/new.png"}}"#,
    );
    site.write("app/override/page.html", "Override");
    site.write(
        "app/override/metadata.json",
        r#"{"open_graph":{"image_alt":"New caption"}}"#,
    );
    site.build();
    for path in ["index.html", "inherit/index.html"] {
        let html = site.output(path);
        assert_eq!(html.matches("og:image:alt").count(), 1);
        assert!(html.contains("A &amp; B &lt; &quot;C&quot;"), "{html}");
        assert!(!html.contains("old caption"), "{html}");
    }
    let replacement = site.output("replaced/index.html");
    assert!(replacement.contains("https://example.test/new.png"));
    assert!(!replacement.contains("og:image:alt"));
    let changed = site.output("override/index.html");
    assert!(changed.contains("https://example.test/share.png"));
    assert!(changed.contains("New caption"));
    assert_eq!(changed.matches("og:image:alt").count(), 1);
}

#[test]
fn image_variants_cache_and_page_dependency_invalidation() {
    let site = Site::new();
    site.image("public/one.png", 1);
    site.image("public/two.png", 2);
    site.write(
        "app/page.html",
        r#"{{ image('/one.png','A & B',sizes='50vw',priority=true) }}"#,
    );
    site.write("app/second/page.html", r#"{{ image('/two.png','Two') }}"#);
    site.write("app/plain/page.html", "No image");
    assert_eq!(site.build().pages.built, 3);
    assert!(site.output("index.html").contains("<img src=\"/one.png\""));
    assert!(!site.output("index.html").contains("<picture>"));
    site.config(
        "[images]\nenabled=true\nmode='build-time'\nwidths=[20,40,160]\nformats=['webp','avif']\navif_speed=10\n",
    );
    let enabled = site.build();
    assert_eq!(enabled.pages, counts(2, 1, 0));
    assert_eq!(enabled.images.built, 12);
    let html = site.output("index.html");
    assert!(html.contains("<picture>"));
    assert!(html.contains("image/avif"));
    assert!(html.contains("image/webp"));
    assert!(html.contains("width=\"80\" height=\"40\""));
    assert!(html.contains("A &amp; B"));
    assert!(html.contains("fetchpriority=\"high\""));
    assert!(!html.contains("160w"));
    assert!(
        site.output("second/index.html")
            .contains("loading=\"lazy\"")
    );
    let manifest = site.manifest();
    let variants = manifest["image_catalog"]["one.png"]["variants"]
        .as_array()
        .unwrap();
    for variant in variants {
        let file = site.path(&format!("dist/{}", variant["path"].as_str().unwrap()));
        if variant["format"] == "webp" {
            let img = image::open(file).unwrap();
            assert_eq!(u64::from(img.width()), variant["width"].as_u64().unwrap());
            assert_eq!(u64::from(img.height()), variant["height"].as_u64().unwrap());
        } else {
            let bytes = fs::read(file).unwrap();
            assert!(bytes.windows(4).any(|b| b == b"avif"));
        }
    }
    let warm = site.build();
    assert_eq!(warm.pages, counts(0, 3, 0));
    assert_eq!(warm.images, counts(0, 12, 0));
    let second = site.output("second/index.html");
    site.image("public/one.png", 3);
    let dirty = site.build();
    assert_eq!(dirty.pages, counts(1, 2, 0));
    assert_eq!(dirty.images, counts(6, 6, 6));
    assert_eq!(site.output("second/index.html"), second);
    site.config(
        "[images]\nenabled=true\nmode='build-time'\nwidths=[20,40,60,160]\nformats=['webp','avif']\navif_speed=10\n",
    );
    let widths = site.build();
    assert_eq!(widths.pages, counts(2, 1, 0));
    assert_eq!(widths.images, counts(4, 12, 0));
    fs::remove_file(site.path("next-rust.toml")).unwrap();
    let disabled = site.build();
    assert_eq!(disabled.pages, counts(2, 1, 0));
    assert_eq!(disabled.images.removed, 16);
    assert!(!site.output("index.html").contains("<picture>"));
}

#[tokio::test]
async fn image_runtime_only_resolves_configured_prebuilt_variants() {
    let site = Site::new();
    site.image("public/a.png", 1);
    site.write("app/page.html", "home");
    site.config("[images]\nenabled=true\nmode='build-time'\nruntime=true\nwidths=[40]\n");
    site.build();
    let app = with_site(Router::new(), site.builder.clone());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/_next-rust/image?src=%2Fa.png&width=40&format=webp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(location.starts_with("/_next-rust/images/"));
    assert!(site.path(&format!("dist{location}")).is_file());
    assert_eq!(
        request(
            &app,
            Method::GET,
            "/_next-rust/image?src=%2Fa.png&width=20&format=webp"
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    site.config("[images]\nenabled=true\nmode='build-time'\nwidths=[40]\n");
    site.build();
    assert_eq!(
        request(
            &app,
            Method::GET,
            "/_next-rust/image?src=%2Fa.png&width=40&format=webp"
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn prefetch_opt_in_assets_and_config_invalidate_only_required_outputs() {
    let site = Site::new();
    site.write(
        "app/page.html",
        r#"<a href="/about/" data-prefetch>About</a><a href="/private/" data-prefetch>Private</a>"#,
    );
    site.write("app/about/page.html", "About");
    site.write("app/private/page.html", "Private");
    site.write("app/private/metadata.json", r#"{"prefetch":false}"#);
    site.write(
        "app/about/metadata.json",
        r#"{"robots":"index,\tnoindex\nnofollow"}"#,
    );
    site.write(
        "app/no/page.html",
        r#"<a href="/about/" data-prefetch="false">No prefetch</a>"#,
    );
    assert_eq!(site.build().pages.built, 4);
    assert!(!site.output("index.html").contains("prefetch.js"));
    site.config("[prefetch]\nenabled=true\n");
    let enabled = site.build();
    assert_eq!(enabled.pages, counts(1, 3, 0));
    assert_eq!(enabled.generated.built, 3);
    assert!(
        site.output("index.html")
            .contains("/_next-rust/prefetch.js")
    );
    assert!(!site.output("no/index.html").contains("prefetch.js"));
    let manifest: Value = serde_json::from_str(&site.output("_next-rust/prefetch.json")).unwrap();
    assert!(
        manifest["routes"]
            .as_array()
            .unwrap()
            .contains(&json!("/no/"))
    );
    assert!(
        !manifest["routes"]
            .as_array()
            .unwrap()
            .contains(&json!("/about/"))
    );
    assert!(
        !manifest["routes"]
            .as_array()
            .unwrap()
            .contains(&json!("/private/"))
    );
    site.config("[prefetch]\nenabled=true\nviewport=true\nttl_seconds=20\n");
    let settings = site.build();
    assert_eq!(settings.pages, counts(0, 4, 0));
    assert_eq!(settings.generated, counts(3, 0, 0));
    site.write("app/new/page.html", "new");
    let added = site.build();
    assert_eq!(added.pages, counts(1, 4, 0));
    assert_eq!(added.generated.built, 2);
    fs::remove_file(site.path("next-rust.toml")).unwrap();
    let disabled = site.build();
    assert_eq!(disabled.pages, counts(1, 4, 0));
    assert_eq!(disabled.generated.removed, 3);
    assert!(!site.output("index.html").contains("prefetch.js"));
}

#[test]
fn ten_thousand_feature_enabled_pages_only_render_one_new_page() {
    let site = Site::new();
    site.write("sitemap.toml", "mode=\"opt-out\"\n");
    site.config("[site]\nbase_url='https://example.test'\n[metadata]\nenabled=true\n[sitemap]\nenabled=true\n[prefetch]\nenabled=true\n[images]\nenabled=true\nmode='build-time'\nwidths=[40]\n");
    site.image("public/shared.png", 1);
    site.write(
        "app/layout.html",
        "<!doctype html><html><head></head><body>{{ content }}</body></html>",
    );
    site.write("app/posts/[slug]/page.html", r#"<h1>{{ data.title }}</h1>{{ image('/shared.png','Shared') }}<a href="/posts/post-0/" data-prefetch>First post</a>"#);
    let mut rows: Vec<_> = (0..10_000)
        .map(|i| json!({"slug":format!("post-{i}"),"title":format!("Post {i}")}))
        .collect();
    site.write(
        "app/posts/[slug]/params.json",
        serde_json::to_vec(&rows).unwrap(),
    );
    let initial = site.build();
    println!("10K with metadata/sitemap/images/prefetch: {initial}");
    assert_eq!(initial.pages, counts(10_000, 0, 0));
    assert_eq!(initial.images, counts(1, 0, 0));
    assert_eq!(initial.generated, counts(4, 0, 0));
    let stable = fs::metadata(site.path("dist/posts/post-9999/index.html"))
        .unwrap()
        .modified()
        .unwrap();
    rows.push(json!({"slug":"post-10000","title":"New"}));
    site.write(
        "app/posts/[slug]/params.json",
        serde_json::to_vec(&rows).unwrap(),
    );
    let added = site.build();
    println!("10K feature-enabled add one: {added}");
    assert_eq!(added.pages, counts(1, 10_000, 0));
    assert_eq!(added.images, counts(0, 1, 0));
    assert_eq!(added.generated, counts(3, 1, 0));
    assert_eq!(
        fs::metadata(site.path("dist/posts/post-9999/index.html"))
            .unwrap()
            .modified()
            .unwrap(),
        stable
    );
    assert!(
        site.output("posts/post-10000/index.html")
            .contains("<title>New</title>")
    );
    assert!(
        site.output("sitemap.xml")
            .contains("https://example.test/posts/post-10000/")
    );
    site.write(
        "sitemap.toml",
        "mode='opt-in'\ninclude=['/posts/post-10000/']\n",
    );
    let policy = site.build();
    println!("10K sitemap-only policy edit: {policy}");
    assert_eq!(policy.pages, counts(0, 10_001, 0));
    assert_eq!(policy.images, counts(0, 1, 0));
    assert_eq!(policy.generated, counts(1, 3, 0));
    assert_eq!(site.output("sitemap.xml").matches("<url>").count(), 1);
}

#[test]
fn selected_image_source_is_rejected_before_unbounded_read() {
    let site = Site::new();
    site.write("app/page.html", "home");
    site.image("public/a.png", 1);
    site.build();
    site.config("[images]\nenabled=true\nmax_source_bytes=8\n");
    let error = site.builder.build(BuildMode::Incremental).unwrap_err();
    assert!(format!("{error:#}").contains("image exceeds max_source_bytes: a.png"));
    assert_eq!(site.output("index.html"), "home");
    assert!(!site.path("dist/_next-rust/images").exists());
}

#[test]
fn prefetch_link_and_target_policies_are_project_controlled() {
    let site = Site::new();
    site.write("app/page.html", r#"<a href="/about">Ordinary link</a>"#);
    site.write(
        "app/annotated/page.html",
        r#"<a href="/about/" data-prefetch>Opt in</a>"#,
    );
    site.write(
        "app/disabled/page.html",
        r#"<a href="/about/" data-prefetch="false">Never</a>"#,
    );
    site.write("app/about/page.html", "About");
    site.write(
        "app/noindex/page.html",
        r#"<head><meta name="robots" content="noindex"></head>Unindexed"#,
    );
    site.write("app/private/page.html", "Private example");
    site.write("app/private/metadata.json", r#"{"prefetch":false}"#);
    site.write("app/explicit/page.html", "Explicit page");
    site.write("app/explicit/metadata.json", r#"{"prefetch":true}"#);
    site.write("app/big/page.html", "A".repeat(4096));
    site.config("[prefetch]\nenabled=true\nmax_document_bytes=2048\n");
    assert_eq!(site.build().pages.built, 8);
    assert!(site.output("index.html").contains("prefetch.js"));
    assert!(site.output("annotated/index.html").contains("prefetch.js"));
    assert!(!site.output("disabled/index.html").contains("prefetch.js"));
    let manifest: Value = serde_json::from_str(&site.output("_next-rust/prefetch.json")).unwrap();
    let routes = manifest["routes"].as_array().unwrap();
    assert!(routes.contains(&json!("/about/")));
    assert!(
        !routes.contains(&json!("/private/"))
            && !routes.contains(&json!("/noindex/"))
            && !routes.contains(&json!("/big/"))
    );
    assert!(manifest["sizes"]["/about/"].as_u64().is_some());
    site.config("[prefetch]\nenabled=true\nmode='opt-in'\nroute_mode='opt-in'\ninclude=['/about','/noindex','/private']\nexclude=['/about/']\nexclude_noindex=false\nhover_delay_ms=300\nmax_total_bytes=10000\n");
    let next = site.build();
    assert_eq!(next.pages, counts(1, 7, 0));
    assert!(!site.output("index.html").contains("prefetch.js"));
    assert!(site.output("annotated/index.html").contains("prefetch.js"));
    let manifest: Value = serde_json::from_str(&site.output("_next-rust/prefetch.json")).unwrap();
    assert_eq!(manifest["routes"], json!(["/explicit/", "/noindex/"]));
    assert_eq!(manifest["hover_delay_ms"], 300);
    assert_eq!(manifest["mode"], "opt-in");
    // Control trigger settings independently, without rerendering any HTML
    // if an eligible trigger remains enabled.
    site.config("[prefetch]\nenabled=true\nmode='opt-in'\nroute_mode='opt-in'\ninclude=['/noindex']\nexclude_noindex=false\nhover=false\nfocus=true\nrespect_save_data=false\nskip_slow_connections=false\n");
    let settings = site.build();
    assert_eq!(settings.pages, counts(0, 8, 0));
    assert_eq!(settings.generated.built, 3);
    assert!(
        !site
            .output("_next-rust/prefetch.js")
            .contains("/*__PREFETCH_SETTINGS__*/")
    );
}

#[test]
fn per_image_overrides_and_native_format_optimization_are_independent() {
    let site = Site::new();
    site.image("public/a.png", 10);
    site.image("public/b.jpg", 20);
    site.write("app/page.html", r#"{{ image('/a.png','A') }}"#);
    site.write("app/b/page.html", r#"{{ image('/b.jpg','B') }}"#);
    site.config("[images]\nenabled=true\nmode='build-time'\nconvert=false\nwidths=[20,40]\nquality=75\n[images.overrides.\"a.png\"]\nwidths=[25]\npng_compression='best'\n");
    let initial = site.build();
    assert_eq!(initial.images.built, 3);
    assert!(site.output("index.html").contains("type=\"image/png\""));
    assert!(site.output("b/index.html").contains("type=\"image/jpeg\""));
    let manifest = site.manifest();
    for (name, format) in [("a.png", "png"), ("b.jpg", "jpeg")] {
        for variant in manifest["image_catalog"][name]["variants"]
            .as_array()
            .unwrap()
        {
            assert_eq!(variant["format"], format);
            let path = site.path(&format!("dist/{}", variant["path"].as_str().unwrap()));
            let decoded = image::open(path).unwrap();
            assert_eq!(
                u64::from(decoded.width()),
                variant["width"].as_u64().unwrap()
            );
        }
    }
    let original_b = site.output("b/index.html");
    site.config("[images]\nenabled=true\nmode='build-time'\nconvert=false\nwidths=[20,40]\nquality=75\n[images.overrides.\"a.png\"]\nconvert=true\nformats=['webp']\nwidths=[30]\n");
    let edit = site.build();
    assert_eq!(edit.pages, counts(1, 1, 0));
    assert_eq!(edit.images, counts(1, 2, 1));
    assert!(site.output("index.html").contains("type=\"image/webp\""));
    assert_eq!(site.output("b/index.html"), original_b);
    site.config("[images]\nenabled=false\nmode='build-time'\n[images.overrides.\"b.jpg\"]\nenabled=true\nconvert=false\nwidths=[40]\nquality=60\n");
    let selected = site.build();
    assert_eq!(selected.pages.built, 2);
    assert_eq!(selected.images.built, 1);
    assert!(!site.output("index.html").contains("<picture>"));
    assert!(site.output("b/index.html").contains("image/jpeg"));
    let m = site.manifest();
    assert!(m["image_catalog"]["a.png"].is_null());
    assert!(m["image_catalog"]["b.jpg"].is_object());
    site.config(
        "[images]\nenabled=false\nmode='build-time'\n[images.overrides.\"b.jpg\"]\nenabled=true\nmax_source_bytes=8\n",
    );
    assert!(site.builder.build(BuildMode::Incremental).is_err());
}

#[test]
fn native_png_preserves_16bit_samples_and_animation_is_not_flattened() {
    let site = Site::new();
    let original = image::ImageBuffer::from_fn(4, 4, |x, y| {
        image::Rgb([((x + 1) * 1234) as u16, ((y + 1) * 5678) as u16, 43210u16])
    });
    fs::create_dir_all(site.path("public")).unwrap();
    original.save(site.path("public/16bit.png")).unwrap();
    site.write(
        "public/animated.png",
        include_bytes!("fixtures/animated.png"),
    );
    site.write(
        "public/animated.webp",
        include_bytes!("fixtures/animated.webp"),
    );
    site.write("app/page.html", r#"{{ image('/16bit.png','High precision') }}{{ image('/animated.png','Animated PNG') }}{{ image('/animated.webp','Animated WebP') }}"#);
    site.config("[images]\nenabled=true\nmode='build-time'\nconvert=false\nwidths=[4]\n");
    assert_eq!(site.build().images.built, 1);
    let manifest = site.manifest();
    let variant = manifest["image_catalog"]["16bit.png"]["variants"][0]["path"]
        .as_str()
        .unwrap();
    let decoded = image::open(site.path(&format!("dist/{variant}"))).unwrap();
    assert_eq!(decoded.color(), image::ColorType::Rgb16);
    assert_eq!(decoded.to_rgb16(), original);
    for ext in ["png", "webp"] {
        let filename = format!("animated.{ext}");
        assert_eq!(manifest["image_catalog"][&filename]["animated"], true);
        assert!(
            manifest["image_catalog"][&filename]["variants"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fs::read(site.path(&format!("dist/{filename}"))).unwrap(),
            fs::read(site.path(&format!("public/{filename}"))).unwrap()
        );
    }
    assert_eq!(site.output("index.html").matches("<picture>").count(), 1);
    assert_eq!(site.build().images.reused, 1);
}
