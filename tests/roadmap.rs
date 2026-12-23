use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    routing::get,
};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
use tisser::{
    build::{BuildMode, BuildOptions, Builder},
    config::Config,
    dev_reload::DevReload,
    server,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
fn read(root: &Path, name: &str) -> String {
    fs::read_to_string(root.join(name)).unwrap()
}
fn build(root: &Path) -> tisser::build::BuildReport {
    Builder::new(root).build(BuildMode::Incremental).unwrap()
}

#[test]
fn checks_warn_without_preventing_publication_and_skip_on_request() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<a href="/gone/">Gone</a><a href="/about/#missing">Anchor</a><img src="/missing.png"><button hx-get="/fragments/gone/fragment.html">Fragment</button><a href="/api/live">API</a><a href="/old/">Redirect</a><a href="https://external.example/">External</a>"#,
    );
    write(p, "app/about/page.html", r#"<a id="present">About</a>"#);
    write(
        p,
        "redirects.toml",
        "[[redirects]]\nfrom='/old/'\nto='/about/'\n",
    );
    let first = build(p);
    assert_eq!(first.checked_pages, 2);
    for warning in [
        "broken link",
        "missing anchor",
        "missing asset",
        "missing HTMX fragment",
    ] {
        assert!(
            first.warnings.iter().any(|w| w.contains(warning)),
            "{warning}: {:?}",
            first.warnings
        );
    }
    assert_eq!(first.warnings.len(), 4);
    assert!(p.join("dist/index.html").exists());
    let warm = build(p);
    assert_eq!(warm.pages.built, 0);
    assert_eq!(warm.warnings, first.warnings);
    let skip = Builder::new(p)
        .build_with(BuildOptions {
            check: false,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(skip.checked_pages, 0);
    assert!(skip.warnings.is_empty());
    write(p, "app/about/page.html", r#"<a id="missing">About</a>"#);
    let check = Builder::new(p)
        .build_with(BuildOptions {
            publish: false,
            ..Default::default()
        })
        .unwrap();
    assert!(check.validation_only);
    assert_eq!(check.warnings.len(), 3);
    assert!(read(p, "dist/about/index.html").contains("present"));
}

#[test]
fn test_render_uses_fixtures_not_live_providers_or_publication() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/page.html", "normal");
    build(p);
    let previous = fs::canonicalize(p.join("dist")).unwrap();
    let manifest = fs::read(p.join(".next-rust/manifest.json")).unwrap();
    write(p, "app/page.html", "changed");
    write(
        p,
        "app/shop/[slug]/page.html",
        "{# use static #}\n{{ data.title }}",
    );
    write(
        p,
        "app/shop/[slug]/test-render.json",
        r#"[{"params":{"slug":"example"},"data":{"title":"fixture"}}]"#,
    );
    write(
        p,
        "app/session/[id]/page.html",
        "{# use server #}\n{{ data.message }}",
    );
    write(
        p,
        "app/session/[id]/page.test.json",
        r#"[{"params":{"id":"demo"},"data":{"message":"fixture"}}]"#,
    );
    write(
        p,
        "app/live/fragment.html",
        "{# use incremental revalidate=60 #}\n{{ data.count }}",
    );
    write(
        p,
        "app/live/fragment.test.json",
        r#"[{"data":{"count":1}}]"#,
    );
    let builder = Builder::new(p)
        .before_build(|_| panic!("live before-build hook called"))
        .after_build(|_, _| panic!("live after-build hook called"))
        .with_static_params(|_| panic!("live static provider called"))
        .with_runtime_data(|_, _| panic!("live runtime provider called"));
    let opts = BuildOptions {
        test_render: true,
        ..Default::default()
    };
    let report = builder.build_with(opts).unwrap();
    assert!(report.validation_only);
    assert_eq!(report.test_rendered, 2);
    assert_eq!(report.pages.built, 2);
    assert_eq!(fs::canonicalize(p.join("dist")).unwrap(), previous);
    assert_eq!(
        fs::read(p.join(".next-rust/manifest.json")).unwrap(),
        manifest
    );
    assert_eq!(read(p, "dist/index.html"), "normal");
    fs::remove_file(p.join("app/session/[id]/page.test.json")).unwrap();
    assert!(
        format!("{:#}", builder.build_with(opts).unwrap_err())
            .contains("missing test-render fixtures")
    );
    assert_eq!(fs::canonicalize(p.join("dist")).unwrap(), previous);
}

#[tokio::test]
async fn security_and_development_reload_are_applied_to_responses_not_production_artifacts() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[security]\nenabled=true\nexport_headers=true\n[htmx]\nmode='always'\n",
    );
    write(
        p,
        "app/page.html",
        r#"<!doctype html><html><head><meta name="htmx-config" content='{"allowEval":true,"historyCacheSize":20}'></head><body><button hx-get="/api/status">Status</button></body></html>"#,
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let html = read(p, "dist/index.html");
    let decoded = html_escape::decode_html_entities(&html);
    assert!(
        decoded.contains("\"allowEval\":false")
            && decoded.contains("\"allowScriptTags\":false")
            && decoded.contains("\"selfRequestsOnly\":true")
            && decoded.contains("\"historyCacheSize\":0"),
        "{html}"
    );
    assert!(!html.contains("/dev/reload.js"));
    assert!(read(p, "dist/_headers").contains("content-security-policy"));
    let app = server::with_site(
        Router::new().route(
            "/api/status",
            get(|| async {
                (
                    [(header::CONTENT_SECURITY_POLICY, "default-src 'none'")],
                    "ok",
                )
            }),
        ),
        b,
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.headers()[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'"
    );
    assert_eq!(
        response.headers()[header::X_CONTENT_TYPE_OPTIONS],
        "nosniff"
    );
    let reload = DevReload::default();
    let old = reload.version();
    let dev = reload.router(app);
    let response = dev
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        response
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains(&format!("reload.js?v={old}")));
    reload.changed();
    let response = dev
        .oneshot(
            Request::builder()
                .uri("/_next-rust/dev/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(body, reload.version().as_bytes());
    assert_ne!(reload.version(), old);
}

#[tokio::test]
async fn prefetch_revision_includes_same_size_edits_and_runtime_route_removal() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[prefetch]\nenabled=true\n[cache]\nenabled=false\n",
    );
    write(p, "app/page.html", r#"<a href="/about/">About</a>"#);
    write(p, "app/about/page.html", "One");
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let version = || read(p, "dist/_next-rust/prefetch-version.txt");
    let first = version();
    write(p, "app/about/page.html", "Two");
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.pages.built, 1);
    assert_eq!(changed.generated.built, 2);
    let next = version();
    assert_ne!(next, first);
    assert_eq!(b.build(BuildMode::Incremental).unwrap().generated.built, 0);
    write(p, "app/about/page.html", "{# use server #}\nPrivate");
    b.build(BuildMode::Incremental).unwrap();
    assert_ne!(next, version());
    let manifest: Value = serde_json::from_str(&read(p, "dist/_next-rust/prefetch.json")).unwrap();
    assert_eq!(manifest["version"], json!(version()));
    assert!(
        !manifest["routes"]
            .as_array()
            .unwrap()
            .contains(&json!("/about/"))
    );
    let app = server::with_site(Router::new(), b);
    for path in [
        "/_next-rust/prefetch-version.txt",
        "/_next-rust/prefetch.json",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}

#[cfg(unix)]
#[test]
fn directory_identity_index_handles_new_removed_and_replaced_files() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "tisser.toml", "[cache]\nincremental_index=true\n");
    write(p, "app/page.html", "One");
    write(p, "public/static/a.txt", "a");
    build(p);
    let active = fs::canonicalize(p.join("dist")).unwrap();
    let warm = build(p);
    assert!(warm.indexed_directories >= 3, "{warm}");
    assert_eq!(fs::canonicalize(p.join("dist")).unwrap(), active);
    write(p, "app/page.html", "Two");
    write(p, "app/new/page.html", "New");
    fs::remove_file(p.join("public/static/a.txt")).unwrap();
    write(p, "public/static/b.txt", "b");
    let updated = build(p);
    assert_eq!(updated.pages.built, 2);
    assert_eq!(updated.assets.removed, 1);
    assert_eq!(read(p, "dist/static/b.txt"), "b");
    assert_eq!(read(p, "dist/new/index.html"), "New");
    assert!(!p.join("dist/static/a.txt").exists());
    let verified = fs::canonicalize(p.join("dist")).unwrap();
    fs::remove_file(p.join("public/static/b.txt")).unwrap();
    std::os::unix::fs::symlink(p.join("app/page.html"), p.join("public/static/b.txt")).unwrap();
    assert!(Builder::new(p).build(BuildMode::Incremental).is_err());
    assert_eq!(fs::canonicalize(p.join("dist")).unwrap(), verified);
}

#[test]
fn cli_init_flags_override_toml_and_starters_build() {
    let t = tempfile::tempdir().unwrap();
    let config = t.path().join("init.toml");
    write(
        t.path(),
        "init.toml",
        "starter='blog'\nhtmx=true\nscripts='javascript'\npackage_manager='none'\ndocker=true\n",
    );
    let bin = env!("CARGO_BIN_EXE_tiss");
    let blog = t.path().join("blog");
    let output = Command::new(bin)
        .args(["new", "--yes", "--skip-install", "--htmx=false", "--config"])
        .arg(&config)
        .arg(&blog)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let c = Config::load(&blog).unwrap();
    assert!(c.images.enabled && c.css.enabled && c.security.enabled);
    assert!(blog.join("AGENTS.md").is_file());
    assert!(read(&blog, "AGENTS.md").contains("docs/tisser-agent-guide.md"));
    assert_eq!(
        read(&blog, "docs/tisser-agent-guide.md"),
        include_str!("../docs/agents.md")
    );
    assert!(blog.join("Dockerfile").is_file() && blog.join("nginx.conf").is_file());
    assert!(read(&blog, "Dockerfile").contains("docs/agents.md"));
    assert!(
        !blog.join("public/vendor/htmx.min.js").exists() && !blog.join("package.json").exists()
    );
    assert!(blog.join("public/app.js").is_file());
    build(&blog);
    assert!(read(&blog, "dist/blog/hello/index.html").contains("Hello Tisser"));
    assert!(!blog.join("dist/AGENTS.md").exists());
    assert!(!blog.join("dist/docs/tisser-agent-guide.md").exists());
    let rejected = Command::new(bin)
        .args(["init", "--yes"])
        .arg(&blog)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(
        read(&blog, "docs/tisser-agent-guide.md"),
        include_str!("../docs/agents.md")
    );
    let no_agents = t.path().join("no-agents");
    let output = Command::new(bin)
        .args([
            "init",
            "--yes",
            "--agents=false",
            "--git=false",
            "--skip-install",
        ])
        .arg(&no_agents)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!no_agents.join("AGENTS.md").exists());
    assert!(!no_agents.join("docs/tisser-agent-guide.md").exists());
    for starter in ["empty", "documentation", "htmx-app"] {
        let root = t.path().join(starter);
        let output = Command::new(bin)
            .args(["init", "--yes", "--starter", starter, "--skip-install"])
            .arg(&root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = build(&root);
        assert!(report.pages.built > 0);
    }
    let api = t.path().join("api");
    let output = Command::new(bin)
        .args([
            "init",
            "--yes",
            "--starter",
            "api-only",
            "--orm",
            "diesel",
            "--docker",
            "--skip-install",
        ])
        .arg(&api)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(api.join("src/data.rs").exists() && api.join("app/api/status/route.rs").exists());
    assert!(read(&api, "AGENTS.md").contains("cargo test"));
    assert!(read(&api, "build.rs").contains("tisser_codegen::app::generate()"));
    assert!(read(&api, "src/main.rs").contains("tisser::app!(builder)"));
    assert_eq!(
        read(&api, "docs/tisser-agent-guide.md"),
        include_str!("../docs/agents.md")
    );
    assert!(
        !api.join("app/page.html").exists() && !api.join("app/database/[slug]/page.html").exists()
    );
    assert!(read(&api, "src/data.rs").contains("/api/database"));
    let manifest = read(&api, "Cargo.toml");
    assert!(manifest.contains("diesel-async") && manifest.contains("[package.metadata.tisser]"));
    assert!(manifest.contains("~2.4.1") && manifest.contains("0.10.1"));
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    let build = manifest["build-dependencies"].as_table().unwrap();
    assert!(build.contains_key("tisser-codegen") && !build.contains_key("tisser"));
    assert!(read(&api, "Dockerfile").contains("COPY --from=tisser [\"/route-codegen/\","));
}

#[test]
fn typescript_starters_respect_linter_version_compatibility() {
    let temp = tempfile::tempdir().unwrap();
    for (linter, version) in [
        ("none", "^7.0.2"),
        ("biome", "^7.0.2"),
        ("eslint", "~6.0.3"),
    ] {
        let root = temp.path().join(linter);
        let result = Command::new(env!("CARGO_BIN_EXE_tiss"))
            .args([
                "init",
                "--yes",
                "--backend=false",
                "--scripts",
                "typescript",
                "--linter",
                linter,
                "--package-manager",
                "npm",
                "--typecheck=true",
                "--git=false",
                "--skip-install",
            ])
            .arg(if linter == "biome" {
                "--tailwind=true"
            } else {
                "--tailwind=false"
            })
            .arg(&root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let package: serde_json::Value =
            serde_json::from_str(&read(&root, "package.json")).unwrap();
        assert_eq!(package["devDependencies"]["typescript"], version);
        if linter == "eslint" {
            assert_eq!(package["devDependencies"]["typescript-eslint"], "^8.75.0");
        } else if linter == "biome" {
            let biome: serde_json::Value =
                serde_json::from_str(&read(&root, "biome.json")).unwrap();
            assert_eq!(biome["css"]["parser"]["tailwindDirectives"], true);
        }
    }
}

#[test]
fn actual_cli_check_skip_and_cold_fixture_render_do_not_publish() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/page.html", r#"<a href="/missing/">Missing</a>"#);
    write(
        p,
        "app/live/page.html",
        "{# use server #}\n{{ data.message }}",
    );
    write(
        p,
        "app/live/page.test.json",
        r#"[{"data":{"message":"fixture"}}]"#,
    );
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tiss"))
            .arg("--site")
            .arg(p)
            .args(args)
            .output()
            .unwrap()
    };
    let validation = invoke(&["build", "--test-render"]);
    assert!(
        validation.status.success(),
        "{}",
        String::from_utf8_lossy(&validation.stderr)
    );
    assert!(!p.join("dist").exists());
    assert!(!p.join(".next-rust/manifest.json").exists());
    let check = invoke(&["check"]);
    assert!(check.status.success());
    assert!(String::from_utf8_lossy(&check.stdout).contains("broken link"));
    assert!(!p.join("dist").exists());
    let build = invoke(&["build", "--nocheck"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(!String::from_utf8_lossy(&build.stdout).contains("broken link"));
    assert!(p.join("dist/index.html").exists());
    assert!(!p.join("dist/live/index.html").exists());
}

#[test]
fn build_memory_limit_cli_rejects_oversized_work_without_publication() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(root, "app/page.html", "previous");
    build(root);
    let previous = fs::canonicalize(root.join("dist")).unwrap();
    write(root, "app/page.html", "next");
    let run = |limit: &str| {
        Command::new(env!("CARGO_BIN_EXE_tiss"))
            .arg("--site")
            .arg(root)
            .args(["build", "--memory-limit", limit])
            .output()
            .unwrap()
    };
    let failed = run("1B");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("build memory budget"));
    assert_eq!(fs::canonicalize(root.join("dist")).unwrap(), previous);
    assert_eq!(read(root, "dist/index.html"), "previous");
    let success = run("256MiB");
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    let stdout = String::from_utf8_lossy(&success.stdout);
    let line = stdout
        .lines()
        .find(|line| line.starts_with("Resources "))
        .unwrap();
    let limit = line
        .split("workers, ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!((1..=256).contains(&limit));
    assert_eq!(read(root, "dist/index.html"), "next");
}

#[test]
fn incremental_checks_follow_target_changes_recover_cache_and_reconcile_rollback() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        r#"<a href="/target/#present">target</a><img src="/asset.png">"#,
    );
    write(p, "app/target/page.html", r#"<a id="present">target</a>"#);
    write(p, "app/unrelated/page.html", "unrelated");
    write(p, "public/asset.png", "not an image");
    let first = build(p);
    assert_eq!(first.timings.link_pages_validated, 3);
    assert!(first.warnings.is_empty());
    assert!(!read(p, ".next-rust/manifest.json").contains("link_facts"));
    let warm = build(p);
    assert_eq!(warm.timings.link_pages_validated, 0);
    assert_eq!(warm.warnings, first.warnings);

    write(
        p,
        "app/target/page.html",
        r#"<a id="present">changed body</a>"#,
    );
    assert_eq!(build(p).timings.link_pages_validated, 1);
    write(
        p,
        "app/target/page.html",
        r#"<a id="other">changed anchor</a>"#,
    );
    let changed = build(p);
    assert_eq!(changed.timings.link_pages_validated, 2);
    assert!(
        changed
            .warnings
            .iter()
            .any(|w| w.contains("missing anchor"))
    );

    // A validation-only run may change the derived cache without publication.
    write(p, "app/target/page.html", r#"<a id="present">restored</a>"#);
    let checked = Builder::new(p)
        .build_with(BuildOptions {
            publish: false,
            ..Default::default()
        })
        .unwrap();
    assert!(checked.warnings.is_empty());
    write(
        p,
        "app/target/page.html",
        r#"<a id="other">changed anchor</a>"#,
    );
    assert_eq!(build(p).warnings, changed.warnings);
    fs::remove_file(p.join("public/asset.png")).unwrap();
    let missing = build(p);
    assert_eq!(missing.timings.link_pages_validated, 1);
    assert!(missing.warnings.iter().any(|w| w.contains("missing asset")));

    fs::remove_file(p.join("app/target/page.html")).unwrap();
    let removed = build(p);
    assert_eq!(removed.timings.link_pages_validated, 1);
    assert!(removed.warnings.iter().any(|w| w.contains("broken link")));
    write(p, "app/target/page.html", r#"<a id="present">restored</a>"#);
    assert_eq!(build(p).warnings.len(), 1);
    fs::write(p.join(".next-rust/checks-public.sqlite"), "corrupt").unwrap();
    let recovered = build(p);
    assert_eq!(recovered.timings.link_pages_validated, 3);
    assert_eq!(recovered.warnings.len(), 1);
    let strict = Builder::new(p).build(BuildMode::Full).unwrap();
    assert_eq!(strict.timings.link_pages_validated, 3);
    assert_eq!(strict.warnings, recovered.warnings);

    // Legacy manifests are migrated even for a warm site, without retaining facts.
    let manifest = p.join(".next-rust/manifest.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    legacy["entries"]["index.html"]["link_facts"] = json!({"version":1,"anchors":[],"links":[]});
    fs::write(&manifest, serde_json::to_vec(&legacy).unwrap()).unwrap();
    build(p);
    assert!(!read(p, ".next-rust/manifest.json").contains("link_facts"));
}

#[test]
fn adding_and_removing_redirects_only_revalidates_incoming_links() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/page.html", r#"<a href="/legacy/">old route</a>"#);
    write(p, "app/target/page.html", "target");
    write(p, "app/unrelated/page.html", "unrelated");
    let initial = build(p);
    assert_eq!(initial.warnings.len(), 1);
    write(
        p,
        "redirects.toml",
        "[[redirects]]\nfrom='/legacy/'\nto='/target/'\n",
    );
    let added = build(p);
    assert_eq!(added.timings.link_pages_validated, 1);
    assert!(added.warnings.is_empty());
    fs::remove_file(p.join("redirects.toml")).unwrap();
    let removed = build(p);
    assert_eq!(removed.timings.link_pages_validated, 1);
    assert_eq!(removed.warnings, initial.warnings);
}
