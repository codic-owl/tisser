use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn write(root: &Path, name: &str, contents: &str) {
    let file = root.join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, contents).unwrap();
}
fn guards(root: &Path, json: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tiss"));
    command.arg("--site").arg(root).arg("guards");
    if json {
        command.arg("--json");
    }
    command.output().unwrap()
}
fn report(root: &Path) -> Value {
    let output = guards(root, true);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn reports_physical_inheritance_for_pages_fragments_and_generated_api_aliases_without_building() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    // An actual compiled backend would fail immediately. The inventory must
    // not compile it, evaluate templates, or call any data/guard providers.
    write(
        root,
        "Cargo.toml",
        "[package]\nname='uncompilable-fixture'\nversion='0.1.0'\n[package.metadata.tisser]\nbackend=true",
    );
    write(root, "build.rs", "compile_error!(\"must not compile\");");
    write(root, "app/(members)/guard.rs", "not valid rust");
    write(root, "app/(members)/admin/guard.rs", "not valid rust");
    write(root, "app/(members)/admin/page.html", "{{ invalid template");
    write(root, "app/(members)/admin/fragment.stats.html", "");
    write(root, "app/(members)/library/[slug]/page.html", "");
    write(
        root,
        "app/(members)/library/[slug]/params.rs",
        "not valid rust",
    );
    write(root, "app/(members)/library/[slug]/fragment.html", "");
    write(
        root,
        "app/(members)/api/logs/[[...path]]/route.rs",
        "not valid rust",
    );
    write(root, "app/(members)/api/logs/guard.rs", "not valid rust");
    write(root, "app/(members)/_internal/page.html", "");
    write(root, "app/(members)/.hidden/fragment.html", "");
    write(root, "app/(members)/not-api/route.rs", "");
    write(root, "app/(members)/api/_internal/route.rs", "");
    write(root, "app/(members)/layout.html", "");
    write(root, "app/(members)/admin/not-found.html", "");
    write(root, "app/(members)/admin/fragment.stats.error.html", "");
    write(root, "app/(members)/unused/guard.rs", "");
    write(root, "app/(members)/_internal/guard.rs", "");
    write(root, "app/(public)/about/page.html", "");
    write(root, "app/api/public/route.rs", "");
    let result = report(root);
    assert_eq!(result["coverage"], "source");
    assert_eq!(
        result["guard_files"],
        json!([
            "app/(members)/guard.rs",
            "app/(members)/admin/guard.rs",
            "app/(members)/api/logs/guard.rs",
            "app/(members)/unused/guard.rs"
        ])
    );
    assert_eq!(
        result["unused_guard_files"],
        json!(["app/(members)/unused/guard.rs"])
    );
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 5, "{routes:?}");
    for (kind, paths, source, scopes) in [
        (
            "page",
            json!(["/admin"]),
            "app/(members)/admin/page.html",
            json!(["app/(members)/guard.rs", "app/(members)/admin/guard.rs"]),
        ),
        (
            "fragment",
            json!(["/admin/fragment.stats.html"]),
            "app/(members)/admin/fragment.stats.html",
            json!(["app/(members)/guard.rs", "app/(members)/admin/guard.rs"]),
        ),
        (
            "api",
            json!(["/api/logs", "/api/logs/{*path}"]),
            "app/(members)/api/logs/[[...path]]/route.rs",
            json!(["app/(members)/guard.rs", "app/(members)/api/logs/guard.rs"]),
        ),
        (
            "page",
            json!(["/library/[slug]"]),
            "app/(members)/library/[slug]/page.html",
            json!(["app/(members)/guard.rs"]),
        ),
        (
            "fragment",
            json!(["/library/[slug]/fragment.html"]),
            "app/(members)/library/[slug]/fragment.html",
            json!(["app/(members)/guard.rs"]),
        ),
    ] {
        let route = routes
            .iter()
            .find(|route| route["source"] == source)
            .expect(source);
        assert_eq!(route["kind"], kind);
        assert_eq!(route["paths"], paths);
        assert_eq!(route["guards"], scopes);
    }
    let text = guards(root, false);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("5 guarded endpoints (4 guard files)"));
    assert!(text.contains("app/(members)/guard.rs -> app/(members)/admin/guard.rs"));
    assert!(text.contains("Source-declared coverage only"));
    for generated in ["dist", ".next-rust", "target", "Cargo.lock"] {
        assert!(!root.join(generated).exists(), "unexpected {generated}");
    }
}

#[test]
fn root_guard_covers_all_discovered_route_kinds_including_optional_html_patterns() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    write(root, "app/page.html", "");
    write(root, "app/fragment.html", "");
    write(root, "app/(main)/docs/[[...path]]/page.html", "");
    write(root, "app/(other)/api/[id]/route.rs", "");
    assert_eq!(report(root)["routes"], json!([]));
    write(root, "app/guard.rs", "");
    let result = report(root);
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 4);
    assert_eq!(result["guard_files"], json!(["app/guard.rs"]));
    assert_eq!(result["unused_guard_files"], json!([]));
    assert!(
        routes
            .iter()
            .all(|route| route["guards"] == json!(["app/guard.rs"]))
    );
    for path in ["/", "/fragment.html", "/docs/[[...path]]", "/api/{id}"] {
        assert!(
            routes.iter().any(|route| route["paths"] == json!([path])),
            "{path}"
        );
    }
    assert!(!root.join("dist").exists());
}

#[cfg(unix)]
#[test]
fn inventory_refuses_symlinked_app_sources() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    write(root, "app/guard.rs", "");
    write(root, "outside/page.html", "");
    std::os::unix::fs::symlink(root.join("outside"), root.join("app/linked")).unwrap();
    let output = guards(root, true);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("symlink"));
    assert!(output.stdout.is_empty());
}
