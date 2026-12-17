//! Regression coverage for the QA cleanup contracts.
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::json;
use std::{
    fs,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tisser::{
    build::{BuildMode, Builder},
    data, server,
};
use tower::ServiceExt;

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn read(root: &Path, path: &str) -> String {
    fs::read_to_string(root.join(path)).unwrap()
}
fn cli(root: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_tiss"))
        .arg("--site")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn generated_project_has_one_lean_toolchain_and_build_matched_nginx_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let backend = tmp.path().join("native");
    cli(
        tmp.path(),
        &[
            "init",
            backend.to_str().unwrap(),
            "--yes",
            "--backend=true",
            "--docker=true",
            "--git=false",
            "--skip-install",
        ],
    );
    let manifest: toml::Value = toml::from_str(&read(&backend, "Cargo.toml")).unwrap();
    assert_eq!(manifest["package"]["rust-version"].as_str(), Some("1.100"));
    assert_eq!(
        manifest["profile"]["dev"]["debug"].as_str(),
        Some("line-tables-only")
    );
    assert_eq!(
        manifest["profile"]["dev"]["incremental"].as_bool(),
        Some(false)
    );
    assert_eq!(
        manifest["profile"]["release"]["codegen-units"].as_integer(),
        Some(1)
    );
    assert_eq!(
        manifest["profile"]["release"]["strip"].as_str(),
        Some("symbols")
    );
    assert_eq!(
        read(&backend, "rust-toolchain.toml"),
        include_str!("../rust-toolchain.toml")
    );
    let docker = read(&backend, "Dockerfile");
    for expected in [
        "rust:1.100.1-bookworm",
        "cargo build --locked --release",
        "Cargo.lock dist /deploy/",
        "COPY --from=tisser [\"/LICENSE-MIT\"",
        "COPY --from=tisser [\"/LICENSE-APACHE\"",
        "USER 10001:10001",
        "cp -a \"$generation\" /deploy/.next-rust/generations/",
    ] {
        assert!(docker.contains(expected), "missing {expected}");
    }
    for copy in docker
        .lines()
        .filter_map(|line| line.strip_prefix("COPY --from=tisser "))
    {
        let [source, _]: [String; 2] = serde_json::from_str(copy).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(source.trim_start_matches('/'));
        assert!(
            source.exists(),
            "missing Docker build context source {source:?}"
        );
    }
    assert!(
        read(&backend, ".dockerignore")
            .lines()
            .any(|line| line == "!.env.public")
    );
    assert!(!docker.contains(".next-rust dist /deploy/"));

    let static_site = tmp.path().join("static-site");
    cli(
        tmp.path(),
        &[
            "init",
            static_site.to_str().unwrap(),
            "--yes",
            "--backend=false",
            "--docker=true",
            "--git=false",
            "--skip-install",
        ],
    );
    assert!(!static_site.join("Cargo.toml").exists());
    assert!(!static_site.join("rust-toolchain.toml").exists());
    let config = "[security]\nenabled=true\nexport_headers=true\nhsts=true\npermissions_policy='camera=(self)'\n";
    write(&static_site, "tisser.toml", config);
    write(
        &static_site,
        "app/page.html",
        "<script data-tisser-csp='hash'>document.title='QA';</script>",
    );
    cli(&static_site, &["build", "--nocheck"]);
    let nginx = cli(&static_site, &["nginx-headers"]);
    let export = read(&static_site, "dist/_headers");
    let policy = export
        .lines()
        .find_map(|l| l.trim().strip_prefix("content-security-policy: "))
        .unwrap();
    assert!(policy.contains("'sha256-"));
    assert!(nginx.contains(&format!(
        "add_header content-security-policy \"{policy}\" always;"
    )));
    assert!(nginx.contains("strict-transport-security"));
    assert!(nginx.contains("camera=(self)"));
    assert!(read(&static_site, "Dockerfile").contains("tiss nginx-headers > /tisser-headers.conf"));
    assert!(read(&static_site, "nginx.conf").contains("include /etc/nginx/tisser-headers.conf;"));
    assert!(!static_site.join("target").exists());
}

#[tokio::test]
async fn ordinary_slow_providers_recover_after_their_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "tisser.toml",
        "[routing]\nmax_concurrent=1\nprovider_timeout_seconds=1\n",
    );
    write(
        root,
        "app/slow/page.html",
        "{# use server #}\n{{ data.title }}",
    );
    write(
        root,
        "app/shared/page.html",
        "{# use incremental #}\n{{ data.title }}",
    );
    for route in ["slow", "shared"] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let builder = Builder::new(root).with_runtime_data_async(move |_, _| {
            let count = count.clone();
            async move {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Ok(Some(json!({"title":"ready"})))
            }
        });
        builder.rebuild(BuildMode::Incremental).await.unwrap();
        let router = server::with_site(Router::new(), builder.clone());
        let send = || {
            router.clone().oneshot(
                Request::builder()
                    .uri(format!("/{route}/"))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let response = send().await.unwrap();
        assert!(response.status().is_server_error());
        assert_eq!(builder.isr_stats().in_flight, 0);
        assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    }
    let cache = data::Cache::new_with_timeout(
        data::Limits {
            max_concurrent: 1,
            ..Default::default()
        },
        1,
    )
    .unwrap();
    let first = cache
        .get_or_load_shared("example", &0, data::Policy::ttl(60), || async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(1u32)
        })
        .await;
    assert!(first.is_err());
    assert_eq!(cache.stats().in_flight, 0);
    assert_eq!(
        cache
            .get_or_load_shared("example", &0, data::Policy::ttl(60), || async { Ok(7u32) })
            .await
            .unwrap(),
        7
    );
}

#[test]
fn navigation_remains_native_for_sites_with_document_security_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "app/page.html",
        "<html data-next-rust-shell='test'><head><title>QA</title></head><body><main data-next-rust-outlet='main'>QA</main></body></html>",
    );
    write(
        root,
        "tisser.toml",
        "[security]\nenabled=true\n[navigation]\nenabled=true\n",
    );
    let builder = Builder::new(root);
    builder.build(BuildMode::Incremental).unwrap();
    assert!(!read(root, "dist/index.html").contains("/_next-rust/navigation-"));
    write(root, "tisser.toml", "[navigation]\nenabled=true\n");
    builder.build(BuildMode::Incremental).unwrap();
    assert!(read(root, "dist/index.html").contains("/_next-rust/navigation-"));
}
