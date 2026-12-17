use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tisser::{
    build::{BuildMode, BuildOptions, Builder, Renderer},
    guard::Decision,
    server,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn private_root(root: &Path) -> PathBuf {
    fs::canonicalize(root.join("dist"))
        .unwrap()
        .parent()
        .unwrap()
        .join("private")
}
fn register(root: &Path, calls: Arc<Mutex<Vec<&'static str>>>) -> Builder {
    let child = calls.clone();
    Builder::new(root)
        .with_route_guard("(members)", move |request| {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push("member");
                if request
                    .headers()
                    .get("x-test-member")
                    .is_some_and(|v| v == "yes")
                {
                    Decision::Allow
                } else {
                    Decision::deny(StatusCode::UNAUTHORIZED)
                }
            }
        })
        .with_route_guard("(members)/admin", move |request| {
            let child = child.clone();
            async move {
                child.lock().unwrap().push("admin");
                if request
                    .headers()
                    .get("x-test-admin")
                    .is_some_and(|v| v == "yes")
                {
                    Decision::Allow
                } else {
                    Decision::deny(StatusCode::FORBIDDEN)
                }
            }
        })
}
async fn request(
    router: &Router,
    method: Method,
    path: &str,
    member: bool,
    admin: bool,
) -> (StatusCode, HeaderMap, String) {
    let mut request = Request::builder().uri(path).method(method);
    if member {
        request = request
            .header("x-test-member", "yes")
            .header(header::COOKIE, "fixture=session");
    }
    if admin {
        request = request.header("x-test-admin", "yes");
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        String::from_utf8(to_bytes(body, 1024 * 1024).await.unwrap().to_vec()).unwrap(),
    )
}
fn private_headers(headers: &HeaderMap) {
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(
        headers
            .get_all("x-robots-tag")
            .iter()
            .any(|v| v == "noindex")
    );
    assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
}

#[tokio::test]
async fn guarded_static_is_private_and_guarded_isr_checks_each_request_before_cache() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[cache]\nenabled=true\n[security]\nenabled=true\n[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\n[prefetch]\nenabled=true\n",
    );
    write(p, "sitemap.toml", "mode='opt-out'\n");
    write(p, "app/page.html", "<p>Public</p>");
    write(p, "app/(members)/guard.rs", "// registered in test");
    write(p, "app/(members)/admin/guard.rs", "// registered in test");
    write(
        p,
        "app/(members)/library/[slug]/page.html",
        "{# use static #}\n<p>{{ data.title }}</p>",
    );
    write(
        p,
        "app/(members)/library/[slug]/fragment.html",
        "<p>{{ data.title }}</p>",
    );
    write(
        p,
        "app/(members)/library/[slug]/params.json",
        r#"[{"slug":"a","title":"Member fixture A"},{"slug":"b","title":"Member fixture B"}]"#,
    );
    write(
        p,
        "app/(members)/shared/page.html",
        "{# use incremental revalidate=300 #}\n<p>{{ data.title }}</p>",
    );
    write(
        p,
        "app/(members)/shared/page.test.json",
        r#"[{"data":{"title":"Shared fixture"}}]"#,
    );
    write(
        p,
        "app/(members)/account/page.html",
        "{# use server #}\n<p>{{ data.title }}</p>",
    );
    write(
        p,
        "app/(members)/account/page.test.json",
        r#"[{"data":{"title":"Account fixture"}}]"#,
    );
    write(
        p,
        "app/(members)/admin/dashboard/page.html",
        "{# use server #}\n<p>{{ data.title }}</p>",
    );
    write(
        p,
        "app/(members)/admin/dashboard/page.test.json",
        r#"[{"data":{"title":"Admin fixture"}}]"#,
    );
    write(
        p,
        "app/(members)/api/member/route.rs",
        "// generated route in real app",
    );
    let guards = Arc::new(Mutex::new(Vec::new()));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let calls = provider_calls.clone();
    let builder = register(p, guards.clone()).with_runtime_data(move |pattern, _| {
        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Some(json!({"title":format!("{pattern} {n}")})))
    });
    let report = builder
        .rebuild_with(BuildOptions {
            test_render: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(report.validation_only);
    assert_eq!(report.test_rendered, 3);
    assert!(!p.join("dist").exists());
    assert!(guards.lock().unwrap().is_empty());
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    let report = builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert_eq!(report.private_pages.built, 2);
    assert_eq!(report.private_fragments.built, 2);
    assert!(p.join("dist/index.html").exists());
    assert!(!p.join("dist/library").exists());
    assert!(!p.join("dist/shared").exists());
    let private = private_root(p);
    assert!(
        fs::read_to_string(private.join("library/a/index.html"))
            .unwrap()
            .contains("Member fixture A")
    );
    assert!(
        fs::read_to_string(private.join("library/a/fragment.html"))
            .unwrap()
            .contains("hx-history=\"false\"")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let sitemap = fs::read_to_string(p.join("dist/sitemap.xml")).unwrap();
    assert!(!sitemap.contains("/library/") && !sitemap.contains("/shared/"));
    let prefetch = fs::read_to_string(p.join("dist/_next-rust/prefetch.json")).unwrap();
    assert!(!prefetch.contains("/library/") && !prefetch.contains("/shared/"));
    assert!(builder.runtime_page_async("/library/a/").await.is_err());
    assert!(
        Renderer::load(p)
            .unwrap()
            .fragment(
                "(members)/library/[slug]/fragment.html",
                json!({"title":"test"})
            )
            .is_err()
    );

    let api_calls = Arc::new(AtomicUsize::new(0));
    let called = api_calls.clone();
    let router = Router::new().route(
        "/api/member",
        builder.guard_api(
            "(members)/api/member",
            get(move || {
                let called = called.clone();
                async move {
                    called.fetch_add(1, Ordering::SeqCst);
                    (
                        [
                            (header::CACHE_CONTROL, "public, max-age=60"),
                            (header::HeaderName::from_static("x-robots-tag"), "nofollow"),
                        ],
                        "Member API",
                    )
                        .into_response()
                }
            }),
        ),
    );
    let app = server::with_site(router, builder.clone());
    assert_eq!(
        request(&app, Method::GET, "/", false, false).await.0,
        StatusCode::OK
    );
    assert!(guards.lock().unwrap().is_empty());
    for path in [
        "/library/a/",
        "/library/a/fragment.html",
        "/shared/",
        "/account/",
        "/api/member",
        "/admin/dashboard/",
    ] {
        let (status, headers, body) = request(&app, Method::GET, path, false, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        private_headers(&headers);
        assert!(!body.contains("Member fixture"));
    }
    for path in ["/library/a/", "/shared/", "/account/"] {
        let denied = request(&app, Method::POST, path, false, false).await;
        assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
        private_headers(&denied.1);
        let allowed = request(&app, Method::POST, path, true, false).await;
        assert_eq!(allowed.0, StatusCode::METHOD_NOT_ALLOWED);
        private_headers(&allowed.1);
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    assert_eq!(api_calls.load(Ordering::SeqCst), 0);
    guards.lock().unwrap().clear();
    let (status, headers, html) = request(&app, Method::GET, "/library/a/", true, false).await;
    assert_eq!(status, StatusCode::OK);
    private_headers(&headers);
    assert_eq!(headers["x-next-rust-cache"], "PRIVATE_STATIC");
    assert!(html.contains("Member fixture A"));
    assert_eq!(
        request(&app, Method::GET, "/library/missing/", true, false)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    let first = request(&app, Method::GET, "/shared/", true, false).await;
    let second = request(&app, Method::GET, "/shared/", true, false).await;
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(first.1["x-next-rust-cache"], "MISS");
    assert_eq!(second.1["x-next-rust-cache"], "HIT");
    private_headers(&second.1);
    assert_eq!(first.2, second.2);
    assert_eq!(
        request(&app, Method::GET, "/shared/", false, false).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    let account1 = request(&app, Method::GET, "/account/", true, false).await;
    let account2 = request(&app, Method::GET, "/account/", true, false).await;
    assert_ne!(account1.2, account2.2);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 3);
    guards.lock().unwrap().clear();
    assert_eq!(
        request(&app, Method::GET, "/admin/dashboard/", true, false)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(*guards.lock().unwrap(), vec!["member", "admin"]);
    guards.lock().unwrap().clear();
    assert_eq!(
        request(&app, Method::GET, "/admin/dashboard/", true, true)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(*guards.lock().unwrap(), vec!["member", "admin"]);
    let api = request(&app, Method::GET, "/api/member", true, false).await;
    assert_eq!(api.0, StatusCode::OK);
    private_headers(&api.1);
    assert!(
        api.1
            .get_all("x-robots-tag")
            .iter()
            .any(|v| v == "nofollow")
    );
    assert_eq!(api_calls.load(Ordering::SeqCst), 1);
    let head = request(&app, Method::HEAD, "/library/a/", true, false).await;
    assert_eq!(head.0, StatusCode::OK);
    assert!(head.2.is_empty());
    assert_eq!(head.1[header::CONTENT_LENGTH], html.len().to_string());
    let warm = builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert_eq!(warm.private_pages.reused, 2);
    assert_eq!(warm.private_fragments.reused, 2);
    write(
        p,
        "app/(members)/library/[slug]/params.json",
        r#"[{"slug":"a","title":"Member fixture changed"},{"slug":"b","title":"Member fixture B"}]"#,
    );
    let changed = builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert_eq!(
        (changed.private_pages.built, changed.private_pages.reused),
        (1, 1)
    );
    assert!(
        request(&app, Method::GET, "/library/a/", true, false)
            .await
            .2
            .contains("Member fixture changed")
    );
    assert!(!p.join("dist/library").exists());
    let loaded = register(p, Arc::new(Mutex::new(Vec::new())));
    loaded.load_runtime_async().await.unwrap();
    let app = server::with_site(Router::new(), loaded);
    assert_eq!(
        request(&app, Method::GET, "/library/b/", false, false)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        request(&app, Method::GET, "/library/b/", true, false)
            .await
            .2
            .contains("Member fixture B")
    );
}

#[test]
fn guard_registration_and_publication_fail_closed_on_mismatch() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/member/page.html", "Formerly public");
    Builder::new(p).build(BuildMode::Incremental).unwrap();
    assert!(p.join("dist/member/index.html").exists());
    write(p, "app/member/guard.rs", "// registered in test");
    assert!(Builder::new(p).build(BuildMode::Incremental).is_err());
    assert!(Builder::new(p).load_runtime().is_err());
    let builder = Builder::new(p).with_route_guard("member", |_| async { Decision::Allow });
    assert!(
        builder.load_runtime().is_err(),
        "stale public artifact must require rebuild"
    );
    builder.build(BuildMode::Incremental).unwrap();
    assert!(!p.join("dist/member/index.html").exists());
    assert!(private_root(p).join("member/index.html").is_file());
    let previous = fs::canonicalize(p.join("dist")).unwrap();
    write(p, "app/page.html", r#"{% include "member/page.html" %}"#);
    assert!(builder.build(BuildMode::Incremental).is_err());
    assert_eq!(fs::canonicalize(p.join("dist")).unwrap(), previous);
    fs::remove_file(p.join("app/page.html")).unwrap();
    write(p, "public/member/index.html", "Conflicting public artifact");
    assert!(builder.build(BuildMode::Incremental).is_err());
    fs::remove_file(p.join("public/member/index.html")).unwrap();
    write(&private_root(p), "member/index.html", "Modified");
    assert!(builder.load_runtime().is_err());
    builder.build(BuildMode::Incremental).unwrap();
    assert!(
        fs::read_to_string(private_root(p).join("member/index.html"))
            .unwrap()
            .contains("Formerly public")
    );
}

#[test]
fn generated_guard_registrations_cover_physical_ancestors_and_reject_legacy_api() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/(members)/guard.rs", "");
    write(p, "app/(members)/api/items/[[...path]]/route.rs", "");
    write(p, "app/(members)/api/items/guard.rs", "");
    write(p, "app/api/public/route.rs", "");
    let out = p.join("out");
    fs::create_dir(&out).unwrap();
    assert!(tisser::api::generate_at(p, &out.join("legacy.rs")).is_err());
    tisser::app::generate_at(p, &out).unwrap();
    let app = fs::read_to_string(out.join("tisser_app.rs")).unwrap();
    assert!(app.contains("with_route_guard(\"(members)\""));
    assert!(app.contains("with_route_guard(\"(members)/api/items\""));
    let router = fs::read_to_string(out.join("tisser_app_api.rs")).unwrap();
    assert!(router.contains("guard_api(\"(members)/api/items/[[...path]]\""));
    assert!(router.contains(
        ".route(\"/api/public\", ::tisser::api::with_static_json(\"api/public\", __tisser_api_"
    ));
    assert!(
        fs::read_to_string(out.join("tisser_api.rs"))
            .unwrap()
            .contains("compile_error!")
    );
}
