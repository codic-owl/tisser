#![cfg(feature = "css")]
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderValue, Request, StatusCode, header},
};
use std::{fs, path::Path};
use tisser::{
    build::{BuildMode, Builder},
    server::with_site,
};
use tower::ServiceExt;
fn write(root: &Path, name: &str, value: &str) {
    let p = root.join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, value).unwrap();
}
fn url(root: &Path, page: &str) -> String {
    let html = fs::read_to_string(root.join("dist").join(page)).unwrap();
    let (_, rest) = html.split_once("href=\"").unwrap();
    rest.split('"').next().unwrap().to_owned()
}
fn output(root: &Path, path: &str) -> String {
    fs::read_to_string(root.join("dist").join(path.trim_start_matches('/'))).unwrap()
}
const CONFIG: &str = r#"
[cache]
enabled = true
fingerprint_assets = false
retain_immutable_seconds = 0
[css]
enabled = true
[css.targets]
safari = "13.1"
[css.entries]
"assets/main.css" = "main.css"
"other.css" = "other.css"
"#;

#[tokio::test]
async fn stable_css_revalidates_without_rebuilding_referring_html() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config = r#"
[cache]
enabled = true
[compression]
enabled = true
[css]
enabled = true
source_dir = "public"
[css.entries]
"main.css" = "main.css"
"other.css" = "other.css"
"#;
    write(root, "tisser.toml", config);
    write(
        root,
        "app/page.html",
        r#"<link rel="stylesheet" href="/main.css">"#,
    );
    write(
        root,
        "app/other/page.html",
        r#"<link rel="stylesheet" href="/other.css">"#,
    );
    let css = |color| {
        format!(
            ".main {{ --theme: {color}; --sample: '{}'; }}",
            "repeat".repeat(100)
        )
    };
    write(root, "public/main.css", &css("red"));
    write(root, "public/other.css", ".other { color: green; }");

    let builder = Builder::new(root);
    builder.build(BuildMode::Incremental).unwrap();
    assert!(url(root, "index.html").starts_with("/main.__nr_"));
    let other_url = url(root, "other/index.html");
    assert!(other_url.starts_with("/other.__nr_"));

    let stable_config =
        config.replace("[css.entries]", "stable_urls = ['main.css']\n[css.entries]");
    write(root, "tisser.toml", &stable_config);
    let switched = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(switched.pages.built, 1);
    assert_eq!(switched.css_compiled, 0);
    assert_eq!(url(root, "index.html"), "/main.css");
    let page = output(root, "index.html");
    let read_sidecar = |ext| fs::read(root.join("dist").join(format!("main.css.{ext}"))).unwrap();
    let old_gzip = read_sidecar("gz");
    let old_brotli = read_sidecar("br");

    let app = with_site(Router::new(), builder.clone());
    let get = |path: &str, etag: Option<&HeaderValue>| {
        let mut request = Request::builder().uri(path);
        if let Some(tag) = etag {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        app.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    let original = get("/main.css", None).await.unwrap();
    assert_eq!(original.status(), StatusCode::OK);
    assert_eq!(
        original.headers()[header::CACHE_CONTROL],
        "public, max-age=0, must-revalidate"
    );
    let old_etag = original.headers()[header::ETAG].clone();

    write(root, "public/main.css", &css("blue"));
    let changed = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!((changed.pages.built, changed.pages.reused), (0, 2));
    assert_eq!(changed.css_compiled, 1);
    assert_eq!(output(root, "index.html"), page);
    assert_eq!(url(root, "other/index.html"), other_url);
    assert_ne!(read_sidecar("gz"), old_gzip);
    assert_ne!(read_sidecar("br"), old_brotli);

    let updated = get("/main.css", Some(&old_etag)).await.unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let new_etag = updated.headers()[header::ETAG].clone();
    assert_ne!(new_etag, old_etag);
    let body = to_bytes(updated.into_body(), 16_384).await.unwrap();
    assert_eq!(body.as_ref(), output(root, "main.css").as_bytes());
    assert!(String::from_utf8_lossy(&body).contains("blue"));
    assert_eq!(
        get("/main.css", Some(&new_etag)).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );

    write(root, "tisser.toml", config);
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        1
    );
    assert!(url(root, "index.html").starts_with("/main.__nr_"));
}

#[test]
fn background_previews_are_explicit_and_track_only_their_image_dependencies() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    let config = format!(
        "{CONFIG}\n[images]\nenabled=true\nmode='on-demand'\nplaceholder=true\nwidths=[16]\n"
    );
    write(p, "tisser.toml", &config);
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/assets/main.css"><div class="hero"></div>"#,
    );
    write(
        p,
        "app/other/page.html",
        r#"<link rel="stylesheet" href="/other.css">"#,
    );
    write(p, "styles/main.css", r#"@import "nested/background.css";"#);
    let source = r#"
.hero { background-image: url("../hero.png"), tiss-placeholder("../hero.png"); background-size: cover; background-position: center; }
.transparent { background-image: url("/transparent.png"), tiss-placeholder("/transparent.png"); }
.unselected { background-image: url("/absent.png"), tiss-placeholder("/absent.png"); }
.ordinary { background-image: url("/hero.png"); }
.with-gradient { background-image: linear-gradient(transparent, black), url("/hero.png"), tiss-placeholder("/hero.png"); }
.shorthand { background: url("/hero.png") center/cover no-repeat, tiss-placeholder("/hero.png") center/cover no-repeat; }
.literal::before { content: 'tiss-placeholder("/hero.png")'; }
"#;
    write(p, "styles/nested/background.css", source);
    write(p, "styles/other.css", ".other { color: green; }");
    fs::create_dir_all(p.join("public")).unwrap();
    let image = |color| {
        image::RgbImage::from_pixel(64, 40, image::Rgb(color))
            .save(p.join("public/hero.png"))
            .unwrap();
    };
    image([240, 20, 10]);
    image::RgbaImage::from_pixel(64, 40, image::Rgba([0, 0, 255, 128]))
        .save(p.join("public/transparent.png"))
        .unwrap();
    let builder = Builder::new(p);
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        2
    );
    let manifest = || {
        serde_json::from_slice::<serde_json::Value>(
            &fs::read(p.join(".next-rust/manifest.json")).unwrap(),
        )
        .unwrap()
    };
    let first = manifest();
    let preview = first["image_catalog"]["hero.png"]["placeholder"]["path"]
        .as_str()
        .unwrap();
    assert!(p.join("dist").join(preview).is_file());
    assert!(first["image_catalog"]["transparent.png"]["placeholder"].is_null());
    let main_url = url(p, "index.html");
    let other_url = url(p, "other/index.html");
    let css = output(p, &main_url);
    assert!(css.contains(preview), "{css}");
    assert!(
        css.contains("/hero.png")
            && css.contains("/transparent.png")
            && css.contains("/absent.png")
    );
    assert!(
        css.contains("linear-gradient") && css.matches(preview).count() >= 3,
        "{css}"
    );
    // The literal text is preserved; all actual compiler functions resolved.
    assert_eq!(css.matches("tiss-placeholder").count(), 1, "{css}");
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        0
    );
    image([10, 240, 20]);
    let changed = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.css_compiled, 1);
    assert_eq!(changed.pages.built, 1);
    let new_url = url(p, "index.html");
    assert_ne!(new_url, main_url);
    assert_eq!(url(p, "other/index.html"), other_url);
    assert!(!output(p, &new_url).contains(preview));
    assert!(!p.join("dist").join(preview).exists());

    // A previously missing source is also a dependency, without any asset
    // fingerprinting. Adding/removing it must update only the referring CSS.
    image::RgbImage::from_pixel(64, 40, image::Rgb([100u8, 120, 140]))
        .save(p.join("public/absent.png"))
        .unwrap();
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        1
    );
    let added = manifest()["image_catalog"]["absent.png"]["placeholder"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(output(p, "assets/main.css").contains(&added));
    fs::remove_file(p.join("public/absent.png")).unwrap();
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        1
    );
    assert!(!output(p, "assets/main.css").contains(&added));
    assert!(!p.join("dist").join(&added).exists());
    assert_eq!(url(p, "other/index.html"), other_url);

    // Disabled previews still produce a valid background declaration.
    write(
        p,
        "tisser.toml",
        &config.replace("placeholder=true", "placeholder=false"),
    );
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        1
    );
    let disabled = url(p, "index.html");
    let css = output(p, &disabled);
    assert!(css.contains("/hero.png"));
    assert!(!css.contains("_next-rust/images/"));
    assert_eq!(css.matches("tiss-placeholder").count(), 1);
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        0
    );
    write(p, "tisser.toml", &config);
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().css_compiled,
        1
    );
    let good = url(p, "index.html");
    let good_css = output(p, &good);
    for bad in [
        "tiss-placeholder()",
        "tiss-placeholder(\"/hero.png\", \"/transparent.png\")",
        "tiss-placeholder(\"https://example.invalid/image.png\")",
        "tiss-placeholder(\"//example.invalid/image.png\")",
        "tiss-placeholder(\"/hero.png?size=10\")",
    ] {
        write(
            p,
            "styles/nested/background.css",
            &format!(".hero {{ background-image: url('/hero.png'), {bad}; }}"),
        );
        assert!(builder.build(BuildMode::Incremental).is_err(), "{bad}");
        assert_eq!(url(p, "index.html"), good);
        assert_eq!(output(p, &good), good_css);
    }
}

#[test]
fn critical_background_preload_reuses_the_exact_fingerprinted_css_url() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    let config = CONFIG.replace("fingerprint_assets = false", "fingerprint_assets = true");
    write(p, "tisser.toml", &config);
    write(
        p,
        "app/page.html",
        r#"<head><link rel="stylesheet" href="/assets/main.css">{{ image_preload('/images/My%20Hero.png') }}</head><div class="hero"></div>"#,
    );
    write(
        p,
        "app/other/page.html",
        r#"<link rel="stylesheet" href="/other.css">"#,
    );
    write(
        p,
        "styles/main.css",
        r#".hero { background-image: url("/images/My%20Hero.png"), tiss-placeholder("/images/My%20Hero.png"); }"#,
    );
    write(p, "styles/other.css", ".other { color: green; }");
    fs::create_dir_all(p.join("public/images")).unwrap();
    let image = |color| {
        image::RgbImage::from_pixel(64, 40, image::Rgb(color))
            .save(p.join("public/images/My Hero.png"))
            .unwrap();
    };
    image([240, 20, 10]);
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    let preload = || {
        let html = output(p, "index.html");
        assert!(html.contains(r#"rel="preload" as="image""#));
        assert!(html.contains(r#"fetchpriority="high""#));
        let href = html
            .split_once(r#"as="image" href=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned();
        assert!(output(p, &url(p, "index.html")).contains(&href));
        href
    };
    let first = preload();
    assert!(first.starts_with("/images/My%20Hero.__nr_"));
    let other = output(p, "other/index.html");
    assert!(!other.contains("preload"));
    image([20, 240, 10]);
    let changed = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.css_compiled, 1);
    assert_eq!(changed.pages.built, 1);
    assert_ne!(preload(), first);
    assert_eq!(output(p, "other/index.html"), other);
    let prior = output(p, "index.html");
    for invalid in [
        "https://example.invalid/hero.png",
        "//example.invalid/hero.png",
        "/hero.png?x=1",
        "/hero.txt",
    ] {
        write(
            p,
            "app/page.html",
            &format!("{{{{ image_preload('{invalid}') }}}}"),
        );
        assert!(builder.build(BuildMode::Incremental).is_err(), "{invalid}");
        assert_eq!(output(p, "index.html"), prior);
    }
}
#[test]
fn bundle_targets_url_rebasing_and_incremental_entries() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "next-rust.toml", CONFIG);
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/assets/main.css"><h1>Home</h1>"#,
    );
    write(
        p,
        "app/other/page.html",
        r#"<link rel="stylesheet" href="/other.css">"#,
    );
    write(p, "app/independent/page.html", "<h1>Independent</h1>");
    write(
        p,
        "styles/main.css",
        r#"
@import "https://example.invalid/remote.css";
@import "nested/base.css" screen;
/* Remove this comment. */
.main { user-select: none; background-image: url("same.png?x=1#p"); margin: 0px 0px 0px 0px; }
.resolution { background-image: image-set(url("one.png") 1x, "two.png" 2x); }
"#,
    );
    write(
        p,
        "styles/nested/base.css",
        r#".base { background-image: url("same.png?x=1#p"); color: red; } .i { mask: url(#vector); }"#,
    );
    write(p, "styles/other.css", ".other { color: green; }");
    write(p, "styles/unused.css", ".unused { color: red; }");
    let b = Builder::new(p);
    let first = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(first.css_compiled, 2);
    let main = url(p, "index.html");
    let other = url(p, "other/index.html");
    assert!(main.starts_with("/assets/main.__nr_"));
    assert!(other.starts_with("/other.__nr_"));
    let code = output(p, &main);
    assert_eq!(code, output(p, "assets/main.css"));
    assert!(
        code.contains("-webkit-user-select:none") && code.contains("user-select:none"),
        "{code}"
    );
    assert!(
        code.contains("@media screen")
            && code.contains(".base")
            && code.contains("/nested/same.png?x=1#p")
            && code.contains("/same.png?x=1#p"),
        "{code}"
    );
    assert!(
        code.contains("https://example.invalid/remote.css")
            && code.contains("url(#vector)")
            && !code.contains("Remove this comment"),
        "{code}"
    );
    assert!(!code.contains("nested/base.css"));
    assert!(
        code.contains("/one.png") && code.contains("/two.png"),
        "{code}"
    );
    let warm = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(warm.css_compiled, 0);
    assert_eq!(warm.pages.built, 0);
    write(p, "styles/unused.css", ".unused { color: blue; }");
    assert_eq!(b.build(BuildMode::Incremental).unwrap().css_compiled, 0);
    write(p, "styles/nested/base.css", ".base { color: blue; }");
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.css_compiled, 1);
    assert_eq!(changed.pages.built, 1);
    assert_ne!(url(p, "index.html"), main);
    assert_eq!(url(p, "other/index.html"), other);
    assert!(!p.join("dist").join(main.trim_start_matches('/')).exists());
    fs::remove_file(p.join("dist/other.css")).unwrap();
    let repaired = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(repaired.css_compiled, 1);
    assert_eq!(repaired.pages.built, 0);
    assert_eq!(url(p, "other/index.html"), other);
    assert_eq!(b.build(BuildMode::Full).unwrap().css_compiled, 2);
}
#[test]
fn public_styles_can_be_optimized_in_place_and_disabled() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/style.css">"#,
    );
    let raw = "/* comment */\nbody { margin: 0px; color: #ffffff; }\n";
    write(p, "public/style.css", raw);
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let original = url(p, "index.html");
    write(
        p,
        "next-rust.toml",
        "[css]\nenabled=true\nsource_dir='public'\n[css.entries]\n'style.css'='style.css'\n[compression]\nenabled=true\nmin_bytes=0",
    );
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.css_compiled, 1);
    assert_eq!(r.pages.built, 1);
    let optimized = url(p, "index.html");
    assert_ne!(optimized, original);
    assert!(output(p, &optimized).len() < raw.len());
    assert_eq!(output(p, "style.css"), output(p, &optimized));
    assert!(p.join("dist/style.css.br").exists());
    assert_eq!(fs::read_to_string(p.join("public/style.css")).unwrap(), raw);
    write(p, "next-rust.toml", "[css]\nenabled=false");
    b.build(BuildMode::Incremental).unwrap();
    assert_eq!(url(p, "index.html"), original);
    assert_eq!(output(p, "style.css"), raw);
}
#[test]
fn invalid_imports_and_collisions_leave_previous_successful_outputs() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/style.css">"#,
    );
    write(
        p,
        "next-rust.toml",
        "[css]\nenabled=true\n[css.entries]\n'style.css'='main.css'",
    );
    write(p, "styles/main.css", ".safe { color: red; }");
    write(p, "private.css", ".private { content: 'private marker'; }");
    write(
        p,
        "styles/.env.css",
        ".private { content: 'private marker'; }",
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let original = url(p, "index.html");
    let code = output(p, &original);
    for bad in [
        "../private.css",
        "/%2e%2e/private.css",
        ".env.css",
        "file:///etc/no.css",
        "missing.css",
    ] {
        write(p, "styles/main.css", &format!("@import \"{bad}\";"));
        assert!(b.build(BuildMode::Incremental).is_err(), "{bad}");
        assert_eq!(url(p, "index.html"), original);
        assert_eq!(output(p, &original), code);
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(p.join("private.css"), p.join("styles/link.css")).unwrap();
        write(p, "styles/main.css", "@import 'link.css';");
        assert!(b.build(BuildMode::Incremental).is_err());
    }
    write(p, "styles/main.css", ".safe { color: blue; }");
    write(p, "public/style.css", ".collision { color: green; }");
    assert!(b.build(BuildMode::Incremental).is_err());
    assert_eq!(url(p, "index.html"), original);
}
#[test]
fn optional_minification_changes_format_and_invalid_targets_are_rejected() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/style.css">"#,
    );
    write(
        p,
        "styles/main.css",
        ".example { margin: 0px 0px 0px 0px; color: rgb(255, 0, 0); }",
    );
    let config = "[css]\nenabled=true\nminify=false\n[css.entries]\n'style.css'='main.css'";
    write(p, "next-rust.toml", config);
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let unminified = output(p, "style.css");
    write(
        p,
        "next-rust.toml",
        &config.replace("minify=false", "minify=true"),
    );
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.css_compiled, 1);
    assert_eq!(r.pages.built, 1);
    assert!(output(p, "style.css").len() < unminified.len());
    write(
        p,
        "next-rust.toml",
        &format!("{config}\n[css.targets]\nsafari='bogus'"),
    );
    assert!(b.build(BuildMode::Incremental).is_err());
}

#[test]
fn ambiguous_import_order_and_cycles_are_rejected_without_publishing() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/style.css">"#,
    );
    write(
        p,
        "next-rust.toml",
        "[css]\nenabled=true\n[css.entries]\n'style.css'='main.css'",
    );
    write(p, "styles/main.css", "@import 'base.css';");
    write(p, "styles/base.css", ".base{color:red}");
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let old = url(p, "index.html");
    for (main, base) in [
        (
            "@import 'base.css' screen;",
            "@import 'https://example.invalid/remote.css';",
        ),
        (
            "@import 'base.css' screen; @import 'base.css' print;",
            ".base{color:blue}",
        ),
        ("@import 'base.css';", "@import 'main.css';"),
        (
            "@import 'base.css'; @import 'https://example.invalid/remote.css';",
            ".base{color:blue}",
        ),
    ] {
        write(p, "styles/main.css", main);
        write(p, "styles/base.css", base);
        assert!(b.build(BuildMode::Incremental).is_err(), "{main} / {base}");
        assert_eq!(url(p, "index.html"), old);
    }
}

#[test]
fn css_and_html_share_public_asset_versions_and_track_changes() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    let config = CONFIG
        .replace("fingerprint_assets = false", "fingerprint_assets = true")
        .replace(
            "retain_immutable_seconds = 0",
            "retain_immutable_seconds = 604800",
        );
    write(p, "next-rust.toml", &config);
    write(
        p,
        "app/page.html",
        r#"<link rel="stylesheet" href="/assets/main.css"><img data-no-optimize src="/art/sky.svg"><h1>Home</h1>"#,
    );
    write(
        p,
        "app/other/page.html",
        r#"<link rel="stylesheet" href="/other.css">"#,
    );
    write(
        p,
        "styles/main.css",
        r#"@import "nested/base.css"; .main { background: image-set(url("/art/sky.svg") 1x, "/art/sky.svg?x=1&y=2#s" 2x); }"#,
    );
    write(
        p,
        "styles/nested/base.css",
        r#".base { mask: url("../art/sky.svg#shape"); background-image: url("/art/missing.svg"); } .ext { background: url("https://example.invalid/sky.svg"); }"#,
    );
    write(p, "styles/other.css", ".other { color: green; }");
    write(p, "public/art/sky.svg", "<svg>first</svg>");
    let b = Builder::new(p);
    let first = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(first.css_compiled, 2);
    let other = url(p, "other/index.html");
    let old_css = url(p, "index.html");
    let html = output(p, "index.html");
    let image = html
        .split_once("src=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert!(image.starts_with("/art/sky.__nr_"));
    let code = output(p, &old_css);
    assert!(code.contains(&format!("{image}#shape")), "{code}");
    assert!(code.contains(&format!("{image}?x=1&y=2#s")), "{code}");
    assert!(code.contains("/art/missing.svg"));
    assert!(code.contains("https://example.invalid/sky.svg"));
    assert_eq!(b.build(BuildMode::Incremental).unwrap().css_compiled, 0);
    write(p, "public/art/unrelated.svg", "<svg>other</svg>");
    assert_eq!(b.build(BuildMode::Incremental).unwrap().css_compiled, 0);
    write(p, "public/art/sky.svg", "<svg>second</svg>");
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.css_compiled, 1);
    assert_eq!(changed.pages.built, 1);
    assert_ne!(url(p, "index.html"), old_css);
    assert_eq!(url(p, "other/index.html"), other);
    assert_eq!(output(p, &old_css), code);
    assert_eq!(output(p, image), "<svg>first</svg>");
    write(p, "public/art/missing.svg", "<svg>new</svg>");
    assert_eq!(b.build(BuildMode::Incremental).unwrap().css_compiled, 1);
    assert!(output(p, "assets/main.css").contains("/art/missing.__nr_"));
    fs::remove_file(p.join("public/art/missing.svg")).unwrap();
    assert_eq!(b.build(BuildMode::Incremental).unwrap().css_compiled, 1);
    assert!(output(p, "assets/main.css").contains("/art/missing.svg"));
    write(
        p,
        "next-rust.toml",
        &config.replace("fingerprint_assets = true", "fingerprint_assets = false"),
    );
    assert_eq!(b.build(BuildMode::Incremental).unwrap().css_compiled, 1);
    assert!(output(p, "assets/main.css").contains("/art/sky.svg#shape"));
    assert!(!output(p, "assets/main.css").contains(".__nr_"));
}
