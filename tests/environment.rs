use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use std::{fs, path::Path};
use tisser::{
    build::{BuildMode, Builder, Renderer},
    server,
};
use tower::ServiceExt;

fn put(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn public_env_only_invalidates_observed_keys_and_never_exports_private_files() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let secret = "unique-private-test-canary";
    put(
        root,
        ".env",
        &format!("DATABASE_URL={secret}\nPUBLIC_NOT_DECLARED={secret}\n"),
    );
    put(root, ".env.local", "DATABASE_URL=server-local");
    put(
        root,
        ".env.public",
        "PUBLIC_TITLE=First\nPUBLIC_COLOR=blue\n",
    );
    put(
        root,
        "app/page.html",
        "<h1>{{ public_env.PUBLIC_TITLE }}</h1>",
    );
    put(
        root,
        "app/color/page.html",
        "<p>{{ public_env.PUBLIC_COLOR }}</p>",
    );
    put(root, "app/plain/page.html", "<p>Independent</p>");
    put(
        root,
        "app/list/page.html",
        "{% for key in public_env %}<p>{{ key }}</p>{% endfor %}",
    );
    put(
        root,
        "app/frag/fragment.html",
        "{{ public_env.PUBLIC_COLOR }}",
    );
    let builder = Builder::new(root);
    assert_eq!(
        builder
            .backend_env()
            .unwrap()
            .require("DATABASE_URL")
            .unwrap(),
        "server-local"
    );
    let r = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.pages.built, 4);
    assert!(!root.join("dist/.env").exists());
    assert!(
        fs::read_to_string(root.join("dist/index.html"))
            .unwrap()
            .contains("First")
    );
    assert!(
        !fs::read_to_string(root.join(".next-rust/manifest.json"))
            .unwrap()
            .contains(secret)
    );
    for item in walkdir::WalkDir::new(root.join("dist"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|i| i.file_type().is_file())
    {
        assert!(
            !fs::read_to_string(item.path())
                .unwrap_or_default()
                .contains(secret)
        );
    }
    let stamp = fs::metadata(root.join("dist/color/index.html"))
        .unwrap()
        .modified()
        .unwrap();
    put(
        root,
        ".env.public",
        "PUBLIC_TITLE=Second\nPUBLIC_COLOR=blue\n",
    );
    let r = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.pages.built, 2); // title and enumeration, not unrelated color/plain
    assert_eq!(r.fragments.built, 0);
    assert_eq!(
        fs::metadata(root.join("dist/color/index.html"))
            .unwrap()
            .modified()
            .unwrap(),
        stamp
    );
    assert!(
        fs::read_to_string(root.join("dist/index.html"))
            .unwrap()
            .contains("Second")
    );
    put(root, ".env", "DATABASE_URL=rotated-privately");
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        0
    );
    // Runtime fragments use the same published public snapshot until a build.
    put(
        root,
        ".env.public",
        "PUBLIC_TITLE=Second\nPUBLIC_COLOR=green\n",
    );
    assert_eq!(
        Renderer::load(root)
            .unwrap()
            .fragment("frag/fragment.html", serde_json::json!({}))
            .unwrap(),
        "blue"
    );
    let r = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.pages.built, 2);
    assert_eq!(r.fragments.built, 1);
    assert_eq!(
        Renderer::load(root)
            .unwrap()
            .fragment("frag/fragment.html", serde_json::json!({}))
            .unwrap(),
        "green"
    );
}

#[tokio::test]
async fn reject_env_export_and_protect_existing_static_outputs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let b = Builder::new(root);
    put(root, "app/page.html", "Hello");
    put(root, "public/nested/.env.public", "PUBLIC_TEST=fixture");
    assert!(b.build(BuildMode::Incremental).is_err());
    assert!(!root.join("dist/nested/.env.public").exists());
    fs::remove_file(root.join("public/nested/.env.public")).unwrap();
    b.build(BuildMode::Incremental).unwrap();
    put(root, "dist/nested/.env.local", "private-test-only");
    assert!(b.build(BuildMode::Incremental).is_err());
    for app in [
        server::with_site(Router::new(), b),
        server::with_static_files(Router::new(), root.join("dist")),
    ] {
        for path in ["/nested/.env.local", "/nested/%2Eenv.local"] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND);
        }
    }
}

#[test]
fn invalid_public_file_and_undeclared_template_variable_fail_without_secret_values() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let b = Builder::new(root);
    put(root, ".env", "PUBLIC_PRIVATE=private-test");
    put(root, "app/page.html", "{{ public_env.PUBLIC_PRIVATE }}");
    assert!(b.build(BuildMode::Incremental).is_err());
    put(root, "app/page.html", "safe");
    put(root, ".env.public", "PUBLIC_A=$PRIVATE_VALUE");
    let error = b.build(BuildMode::Incremental).unwrap_err();
    assert!(!format!("{error:#}").contains("PRIVATE_VALUE"));
    assert!(!root.join("dist/index.html").exists());
}
