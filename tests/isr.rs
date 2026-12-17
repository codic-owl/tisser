use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tisser::{
    build::{BuildMode, Builder},
    server,
};
use tower::ServiceExt;
fn write(root: &Path, path: &str, text: &str) {
    let dest = root.join(path);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, text).unwrap();
}
async fn get(app: &Router, path: &str, headers: &[(&str, &str)]) -> (StatusCode, String, String) {
    let mut request = Request::builder().uri(path);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let r = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = r.status();
    let cache = r
        .headers()
        .get("x-next-rust-cache")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if status == StatusCode::OK {
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    }
    let text = String::from_utf8(
        to_bytes(r.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    (status, cache, text)
}
const SETTINGS: &str = r#"
[routing]
runtime=true
max_concurrent=4
[isr]
enabled=true
max_entries=4
max_bytes=1048576
max_entry_bytes=65536
[isr.routes."posts/[slug]"]
ttl_seconds=1
stale_seconds=3
tags=["posts"]
[isr.routes."other/[slug]"]
ttl_seconds=60
tags=["other"]
"#;

#[tokio::test]
async fn isr_navigation_policy_changes_with_security_configuration() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let settings = |enabled| {
        format!(
            "[routing]\nruntime=true\n[isr]\nenabled=true\n[isr.routes.\"other/[slug]\"]\nttl_seconds=60\n[navigation]\nenabled=true\n[security]\nenabled={enabled}\nhtmx_hardening=false\n"
        )
    };
    write(root, "tisser.toml", &settings(false));
    write(
        root,
        "app/other/[slug]/page.html",
        r#"<!doctype html><html data-next-rust-shell="site"><head><title>Item</title></head><body><main data-next-rust-outlet="content">{{ params.slug }}</main></body></html>"#,
    );
    let builder = Builder::new(root);
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let app = server::with_site(Router::new(), builder.clone());
    let path = "/other/item/";
    let initial = get(&app, path, &[]).await;
    assert_eq!(initial.0, StatusCode::OK);
    assert!(initial.2.contains("/_next-rust/navigation-"));
    assert_eq!(get(&app, path, &[]).await.1, "HIT");

    write(root, "tisser.toml", &settings(true));
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let secured = get(&app, path, &[]).await;
    assert_eq!(secured.0, StatusCode::OK);
    assert_eq!(secured.1, "MISS");
    assert!(!secured.2.contains("/_next-rust/navigation-"));
    assert_eq!(get(&app, path, &[]).await.1, "HIT");

    write(root, "tisser.toml", &settings(false));
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let restored = get(&app, path, &[]).await;
    assert_eq!(restored.0, StatusCode::OK);
    assert_eq!(restored.1, "MISS");
    assert!(restored.2.contains("/_next-rust/navigation-"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalidation_and_publication_preserve_the_latest_data() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(root, "next-rust.toml", SETTINGS);
    write(root, "app/posts/[slug]/page.html", "{{ data.version }}");
    write(root, "app/other/[slug]/page.html", "Other");
    let version = Arc::new(AtomicUsize::new(0));
    let data = version.clone();
    let builder = Builder::new(root).with_runtime_data(move |_, _| {
        Ok(Some(
            serde_json::json!({"version":data.load(Ordering::SeqCst)}),
        ))
    });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let app = server::with_site(Router::new(), builder.clone());
    for value in 1..=12 {
        assert_eq!(get(&app, "/posts/a/", &[]).await.2, (value - 1).to_string());
        version.store(value, Ordering::SeqCst);
        let invalidator = builder.clone();
        let invalidation = tokio::task::spawn_blocking(move || {
            if value % 2 == 0 {
                invalidator.invalidate_isr_path("/posts/a/");
            } else {
                invalidator.invalidate_isr_tag("posts");
            }
        });
        let (built, invalidated) =
            tokio::join!(builder.rebuild(BuildMode::Incremental), invalidation);
        built.unwrap();
        invalidated.unwrap();
        assert_eq!(get(&app, "/posts/a/", &[]).await.2, value.to_string());
    }
}

#[tokio::test]
async fn isr_single_flight_stale_refresh_invalidation_and_request_bypass() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(root, "next-rust.toml", SETTINGS);
    write(root, "app/page.html", "Root");
    write(
        root,
        "app/posts/[slug]/page.html",
        "{{ params.slug }}:{{ data.version }}",
    );
    write(
        root,
        "app/other/[slug]/page.html",
        "Other:{{ data.version }}",
    );
    write(root, "app/uncached/[slug]/page.html", "{{ data.version }}");
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let b = Builder::new(root).with_runtime_data(move |_, params| {
        if params["slug"] == "missing" {
            return Ok(None);
        }
        let v = count.fetch_add(1, Ordering::SeqCst) + 1;
        std::thread::sleep(Duration::from_millis(35));
        Ok(Some(serde_json::json!({"version":v})))
    });
    b.build(BuildMode::Incremental).unwrap();
    assert!(!root.join("dist/posts").exists());
    let app = server::with_site(Router::new(), b.clone());
    let (a, c, d) = tokio::join!(
        get(&app, "/posts/a/", &[]),
        get(&app, "/posts/a/", &[]),
        get(&app, "/posts/a/", &[])
    );
    assert_eq!(a.0, StatusCode::OK);
    assert_eq!(a.2, c.2);
    assert_eq!(a.2, d.2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(get(&app, "/posts/a/", &[]).await.1, "HIT");
    for h in [
        [("cookie", "session=fixture")],
        [("authorization", "Bearer fixture")],
        [("hx-request", "true")],
        [("cache-control", "no-cache")],
    ] {
        assert_eq!(get(&app, "/posts/a/", &h).await.1, "BYPASS");
    }
    assert_eq!(get(&app, "/posts/a/?q=1", &[]).await.1, "BYPASS");
    assert_eq!(get(&app, "/posts/a/", &[]).await.2, a.2);
    assert_eq!(get(&app, "/uncached/a/", &[]).await.1, "BYPASS");
    let other = get(&app, "/other/a/", &[]).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let stale = get(&app, "/posts/a/", &[]).await;
    assert_eq!(stale.1, "STALE");
    assert_eq!(stale.2, a.2);
    tokio::time::timeout(Duration::from_secs(3), async {
        while b.isr_stats().in_flight > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let fresh = get(&app, "/posts/a/", &[]).await;
    assert_eq!(fresh.1, "HIT");
    assert_ne!(fresh.2, a.2);
    assert!(b.invalidate_isr_path("/posts/a"));
    assert_eq!(get(&app, "/posts/a/", &[]).await.1, "MISS");
    assert_eq!(b.invalidate_isr_tag("posts"), 1);
    assert_eq!(get(&app, "/other/a/", &[]).await.2, other.2);
    assert_eq!(
        get(&app, "/posts/missing/", &[]).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&app, "/posts/missing/", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn isr_private_policy_noindex_and_bounded_storage() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(
        root,
        "next-rust.toml",
        &SETTINGS
            .replace("max_entries=4", "max_entries=2")
            .replace("ttl_seconds=1", "ttl_seconds=60"),
    );
    write(
        root,
        "app/posts/[slug]/page.html",
        "{% if params.slug == 'noindex' %}<head><meta name=\"robots\" content=\"noindex\"></head>{% endif %}{{ data.count }}",
    );
    write(root, "app/other/[slug]/page.html", "{{ data.count }}");
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let b = Builder::new(root)
        .with_runtime_data(move |_, _| {
            let v = c.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            Ok(Some(serde_json::json!({"count":v})))
        })
        .with_runtime_cache_policy(|_, params, _| params["slug"] != "private");
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    let (a, c) = tokio::join!(
        get(&app, "/posts/private/", &[]),
        get(&app, "/posts/private/", &[])
    );
    assert_eq!(a.1, "BYPASS");
    assert_eq!(c.1, "BYPASS");
    assert_ne!(a.2, c.2);
    assert_eq!(b.isr_stats().entries, 0);
    assert_eq!(get(&app, "/posts/noindex/", &[]).await.1, "BYPASS");
    assert_eq!(b.isr_stats().entries, 0);
    for path in ["/posts/1/", "/posts/2/", "/posts/3/"] {
        assert_eq!(get(&app, path, &[]).await.1, "MISS");
    }
    assert_eq!(b.isr_stats().entries, 2);
    assert_eq!(get(&app, "/posts/1/", &[]).await.1, "MISS");
}
#[tokio::test]
async fn isr_retains_only_dependency_compatible_runtime_entries_across_builds() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(
        root,
        "next-rust.toml",
        &SETTINGS.replace("ttl_seconds=1", "ttl_seconds=60"),
    );
    write(root, ".env.public", "PUBLIC_TITLE=one");
    write(root, "app/page.html", "Static");
    write(
        root,
        "app/posts/[slug]/page.html",
        "{{ public_env.PUBLIC_TITLE }} {{ data.version }}",
    );
    write(
        root,
        "app/other/[slug]/page.html",
        "Other {{ data.version }}",
    );
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let b = Builder::new(root).with_runtime_data(move |_, _| {
        Ok(Some(
            serde_json::json!({"version":c.fetch_add(1,Ordering::SeqCst)}),
        ))
    });
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    let a = get(&app, "/posts/a/", &[]).await;
    let other = get(&app, "/other/a/", &[]).await;
    write(root, "app/page.html", "Static edit");
    b.build(BuildMode::Incremental).unwrap();
    assert_eq!(get(&app, "/posts/a/", &[]).await.2, a.2);
    write(root, ".env.public", "PUBLIC_TITLE=two");
    b.build(BuildMode::Incremental).unwrap();
    assert_eq!(get(&app, "/other/a/", &[]).await.2, other.2);
    let next = get(&app, "/posts/a/", &[]).await;
    assert_eq!(next.1, "MISS");
    assert!(next.2.contains("two"));
}

#[tokio::test]
async fn invalidating_an_inflight_generation_prevents_late_publication() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(root, "next-rust.toml", SETTINGS);
    write(root, "app/posts/[slug]/page.html", "{{ data.version }}");
    write(root, "app/other/[slug]/page.html", "Other");
    let release = Arc::new(AtomicBool::new(false));
    let gate = release.clone();
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let notify = started.clone();
    let b = Builder::new(root).with_runtime_data(move |_, _| {
        let v = c.fetch_add(1, Ordering::SeqCst);
        if v == 0 {
            notify.notify_one();
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(Some(serde_json::json!({"version":v})))
    });
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    let copy = app.clone();
    let first = tokio::spawn(async move { get(&copy, "/posts/a/", &[]).await });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    assert!(b.invalidate_isr_path("/posts/a/"));
    let second = get(&app, "/posts/a/", &[]).await;
    release.store(true, Ordering::SeqCst);
    assert_eq!(second.2, "1");
    assert_eq!(first.await.unwrap().2, "0");
    assert_eq!(get(&app, "/posts/a/", &[]).await.2, "1");
}
#[tokio::test]
async fn explicitly_configured_literal_and_enumerated_routes_render_on_demand() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    write(
        root,
        "next-rust.toml",
        r#"
[routing]
runtime=true
[isr]
enabled=true
[isr.routes."news"]
ttl_seconds=60
[isr.routes."article/[slug]"]
ttl_seconds=60
"#,
    );
    write(root, "app/news/page.html", "{{ data.title }}");
    write(root, "app/news/data.json", r#"{"title":"News"}"#);
    write(root, "app/article/[slug]/page.html", "{{ data.title }}");
    write(
        root,
        "app/article/[slug]/params.json",
        r#"[{"slug":"a","title":"A"}]"#,
    );
    let b = Builder::new(root);
    b.build(BuildMode::Incremental).unwrap();
    assert!(!root.join("dist/news/index.html").exists());
    let app = server::with_site(Router::new(), b.clone());
    assert_eq!(get(&app, "/news/", &[]).await.2, "News");
    assert_eq!(get(&app, "/article/a/", &[]).await.2, "A");
    assert_eq!(get(&app, "/article/b/", &[]).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stale_on_error_is_bounded_and_errors_are_not_cached() {
    let t = tempfile::tempdir().unwrap();
    write(
        t.path(),
        "next-rust.toml",
        "[routing]\nruntime=true\n[isr]\nenabled=true\n[isr.routes.'post/[id]']\nttl_seconds=1\nstale_seconds=1",
    );
    write(t.path(), "app/post/[id]/page.html", "{{ data.version }}");
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let b = Builder::new(t.path()).with_runtime_data(move |_, _| {
        if f.load(Ordering::SeqCst) {
            anyhow::bail!("fixture provider failure");
        }
        Ok(Some(serde_json::json!({"version":"available"})))
    });
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    assert_eq!(get(&app, "/post/a/", &[]).await.1, "MISS");
    fail.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let stale = get(&app, "/post/a/", &[]).await;
    assert_eq!(stale.1, "STALE");
    assert_eq!(stale.2, "available");
    tokio::time::sleep(Duration::from_millis(1050)).await;
    assert_eq!(
        get(&app, "/post/a/", &[]).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    fail.store(false, Ordering::SeqCst);
    assert_eq!(get(&app, "/post/a/", &[]).await.1, "MISS");
    assert_eq!(get(&app, "/post/a/", &[]).await.1, "HIT");
}
