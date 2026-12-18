use std::{fs, path::Path};
use tisser::build::{BuildMode, Builder};
fn write(root: &Path, name: &str, value: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}
fn output(root: &Path, name: &str) -> String {
    fs::read_to_string(root.join("dist").join(name)).unwrap()
}
fn shell_hash(html: &str) -> &str {
    html.split("data-next-rust-shell-hash=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
}
#[test]
fn navigation_injects_only_marked_pages_and_hashes_compatible_shells() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/(main)/layout.html",
        r#"<!doctype html><html data-next-rust-shell="site"><head><title>{{ data.title }}</title></head><body><header>Shared</header><main data-next-rust-outlet="content">{{ content }}</main><aside data-next-rust-outlet="secondary">{{ data.title }}</aside></body></html>"#,
    );
    write(p, "app/(main)/page.html", "<h1>Home</h1>");
    write(p, "app/(main)/data.json", r#"{"title":"Home"}"#);
    write(p, "app/(main)/other/page.html", "<h1>Other</h1>");
    write(p, "app/(main)/other/data.json", r#"{"title":"Other"}"#);
    write(p, "app/plain/page.html", "<h1>Plain</h1>");
    write(
        p,
        "app/fragment/fragment.html",
        r#"<div data-next-rust-outlet="unused">Fragment</div>"#,
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    assert!(!output(p, "index.html").contains("/_next-rust/navigation-"));
    write(p, "next-rust.toml", "[navigation]\nenabled=true");
    let report = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(report.pages.built, 2);
    assert_eq!(report.pages.reused, 1);
    let home = output(p, "index.html");
    let other = output(p, "other/index.html");
    assert!(home.contains("/_next-rust/navigation-"));
    assert_eq!(shell_hash(&home), shell_hash(&other));
    assert!(!output(p, "plain/index.html").contains("/_next-rust/navigation-"));
    assert!(!output(p, "fragment/fragment.html").contains("/_next-rust/navigation-"));
    let old = home.clone();
    write(
        p,
        "app/(main)/layout.html",
        r#"<!doctype html><html data-next-rust-shell="site"><head><title>{{ data.title }}</title></head><body><header>New shared</header><main data-next-rust-outlet="content">{{ content }}</main><aside data-next-rust-outlet="secondary">{{ data.title }}</aside></body></html>"#,
    );
    b.build(BuildMode::Incremental).unwrap();
    assert_ne!(shell_hash(&old), shell_hash(&output(p, "index.html")));
    write(
        p,
        "next-rust.toml",
        "[navigation]\nenabled=true\nmode='opt-in'",
    );
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 2);
    write(p, "next-rust.toml", "[navigation]\nenabled=false");
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 2);
    assert!(!output(p, "index.html").contains("/_next-rust/navigation-"));
}
#[test]
fn invalid_outlet_topology_preserves_previous_build() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "next-rust.toml", "[navigation]\nenabled=true");
    write(
        p,
        "app/page.html",
        r#"<html data-next-rust-shell="site"><head></head><body><main data-next-rust-outlet="a">Good</main></body></html>"#,
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let good = output(p, "index.html");
    write(
        p,
        "app/page.html",
        r#"<html data-next-rust-shell="site"><head></head><body><main data-next-rust-outlet="a"><section data-next-rust-outlet="b">Nested</section></main></body></html>"#,
    );
    assert!(b.build(BuildMode::Incremental).is_err());
    assert_eq!(output(p, "index.html"), good);
}

#[test]
fn relative_persistent_media_is_not_reused_between_routes() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "next-rust.toml",
        "[navigation]\nenabled=true\n[cache]\nfingerprint_assets=false",
    );
    write(
        p,
        "app/layout.html",
        r#"<html data-next-rust-shell="site"><head></head><body><header><img src="relative.png"></header><main data-next-rust-outlet="content">{{ content }}</main></body></html>"#,
    );
    write(p, "app/page.html", "Home");
    write(p, "app/nested/page.html", "Nested");
    Builder::new(p).build(BuildMode::Incremental).unwrap();
    assert_ne!(
        shell_hash(&output(p, "index.html")),
        shell_hash(&output(p, "nested/index.html"))
    );
}

#[test]
fn developer_controls_reduced_motion_policy_for_view_transitions() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<html data-next-rust-shell="site"><head></head><body><main data-next-rust-outlet="main">Home</main></body></html>"#,
    );
    let b = Builder::new(p);
    let script = |html: &str| -> String {
        html.split("src=\"")
            .filter_map(|part| part.split('"').next())
            .find(|src| src.starts_with("/_next-rust/navigation-"))
            .unwrap()
            .to_owned()
    };
    write(
        p,
        "tisser.toml",
        "[navigation]\nenabled=true\nview_transitions=true",
    );
    b.build(BuildMode::Incremental).unwrap();
    let default_script = script(&output(p, "index.html"));
    let code = output(p, default_script.trim_start_matches('/'));
    assert!(code.contains(r#""view_transitions":true"#));
    assert!(code.contains(r#""respect_reduced_motion":false"#));

    write(
        p,
        "tisser.toml",
        "[navigation]\nenabled=true\nview_transitions=true\nrespect_reduced_motion=true",
    );
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 1);
    let opted_in = script(&output(p, "index.html"));
    assert_ne!(default_script, opted_in);
    assert!(
        output(p, opted_in.trim_start_matches('/')).contains(r#""respect_reduced_motion":true"#)
    );

    write(
        p,
        "tisser.toml",
        "[navigation]\nenabled=true\nview_transitions=true\nrespect_reduced_motion=false",
    );
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 1);
    assert_eq!(script(&output(p, "index.html")), default_script);
}

#[test]
fn generated_blur_styles_live_in_head_without_changing_the_shell() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[navigation]\nenabled=true\n[images]\nenabled=true\nauto=true\nmode='build-time'\nwidths=[40]\nplaceholder=true\n",
    );
    write(
        p,
        "app/layout.html",
        r#"<!doctype html><html data-next-rust-shell="site"><head><title>Test</title></head><body><main data-next-rust-outlet="body">{{ content }}</main></body></html>"#,
    );
    write(p, "app/page.html", "<h1>Home</h1>");
    write(
        p,
        "app/next/page.html",
        r#"<h1>Article</h1><img src="/sample.png" alt="Image">{{ image("/sample.png", "Repeated") }}"#,
    );
    fs::create_dir_all(p.join("public")).unwrap();
    fs::copy("public/demo/banner.png", p.join("public/sample.png")).unwrap();
    Builder::new(p).build(BuildMode::Full).unwrap();
    let home = output(p, "index.html");
    let article = output(p, "next/index.html");
    let (head, body) = article.split_once("</head>").unwrap();
    assert_eq!(head.matches("data-tisser-image-placeholder").count(), 1);
    assert!(!body.contains("data-tisser-image-placeholder"));
    assert_eq!(shell_hash(&home), shell_hash(&article));
    assert!(body.contains("tiss-blur-"));
}
