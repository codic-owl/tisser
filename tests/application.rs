use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::{IntoResponse, Redirect},
    routing::get,
};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tisser::{
    StaticEntry, StaticRecord,
    build::{BuildMode, BuildOptions, Builder},
    server, static_collection,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn discovers_colocated_providers_and_optional_middleware() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    for folder in [
        "(catalog)/shop/[slug]",
        "docs/[[...path]]",
        "_private/[id]",
        ".hidden/[id]",
        "api/[id]",
    ] {
        write(p, &format!("app/{folder}/page.html"), "");
        write(p, &format!("app/{folder}/params.rs"), "");
    }
    write(p, "app/api/status/route.rs", "");
    write(p, "app/api/status/params.rs", "");
    write(p, "app/middleware.rs", "");
    let out = p.join("out");
    fs::create_dir(&out).unwrap();
    tisser::app::generate_at(p, &out).unwrap();
    let generated = fs::read_to_string(out.join("tisser_app.rs")).unwrap();
    assert!(generated.contains("\"(catalog)/shop/[slug]\""));
    assert!(generated.contains("\"docs/[[...path]]\""));
    assert!(generated.contains("with_request_middleware"));
    assert!(generated.contains("\"api/[id]\""));
    assert!(
        !generated.contains("_private")
            && !generated.contains(".hidden")
            && !generated.contains("api/status/params.rs")
    );
    assert!(
        fs::read_to_string(out.join("tisser_api.rs"))
            .unwrap()
            .contains("/api/status")
    );
    fs::remove_file(p.join("app/middleware.rs")).unwrap();
    tisser::app::generate_at(p, &out).unwrap();
    assert!(
        !fs::read_to_string(out.join("tisser_app.rs"))
            .unwrap()
            .contains("with_request_middleware")
    );
    write(p, "app/orphan/[id]/params.rs", "");
    assert!(tisser::app::generate_at(p, &out).is_err());
}

#[test]
fn route_providers_coexist_with_collections_global_and_file_data_and_fixtures() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    for folder in [
        "(catalog)/shop/[slug]",
        "async/[slug]",
        "global/[slug]",
        "file/[slug]",
        "collection/[slug]",
        "empty/[slug]",
    ] {
        write(
            p,
            &format!("app/{folder}/page.html"),
            "<h1>{{ data.title }}</h1>",
        );
        write(
            p,
            &format!("app/{folder}/test-render.json"),
            r#"[{"params":{"slug":"fixture"},"data":{"title":"Fixture"}}]"#,
        );
    }
    write(
        p,
        "app/(catalog)/shop/[slug]/fragment.html",
        "<strong>{{ data.title }}</strong>",
    );
    write(
        p,
        "app/(catalog)/shop/[slug]/params.json",
        r#"[{"slug":"fallback","title":"Wrong"}]"#,
    );
    write(
        p,
        "app/file/[slug]/params.json",
        r#"[{"slug":"f","title":"File"}]"#,
    );
    write(
        p,
        "app/empty/[slug]/params.json",
        r#"[{"slug":"fallback","title":"Wrong"}]"#,
    );
    write(
        p,
        "app/live/[slug]/page.html",
        "{# use server #}\n{{ data.title }}",
    );
    write(
        p,
        "app/live/[slug]/page.test.json",
        r#"[{"params":{"slug":"live"},"data":{"title":"Fixture"}}]"#,
    );
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_count = sync_calls.clone();
    let async_calls = Arc::new(AtomicUsize::new(0));
    let async_count = async_calls.clone();
    let global_calls = Arc::new(AtomicUsize::new(0));
    let global_count = global_calls.clone();
    let builder = Builder::new(p)
        .with_static_params(move |pattern| {
            global_count.fetch_add(1, Ordering::SeqCst);
            Ok((pattern == "global/[slug]").then(|| vec![json!({"slug":"g","title":"Global"})]))
        })
        .with_static_route_params("collection/[slug]", || panic!("collection must win"))
        .with_static_collection(
            "collection/[slug]",
            static_collection()
                .index(|| Ok(vec![StaticEntry::slug(1u64, "c", "v1")]))
                .load(|_| {
                    Ok(vec![StaticRecord {
                        id: 1u64,
                        revision: "v1".into(),
                        data: json!({"title":"Collection"}),
                    }])
                }),
        )
        .with_static_route_params("empty/[slug]", || Ok(vec![]))
        .with_static_route_params("live/[slug]", || {
            panic!("server-only providers must not run")
        });
    let builder = tisser::app::register_params(builder, "(catalog)/shop/[slug]", move || {
        sync_count.fetch_add(1, Ordering::SeqCst);
        Ok(vec![json!({"slug":"a","title":"Local"})])
    });
    let builder = tisser::app::register_params(builder, "async/[slug]", move || {
        let count = async_count.clone();
        async move {
            tokio::task::yield_now().await;
            count.fetch_add(1, Ordering::SeqCst);
            Ok(vec![json!({"slug":"b","title":"Async"})])
        }
    });
    let report = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(report.pages.built, 5);
    assert_eq!(report.fragments.built, 1);
    assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
    assert_eq!(async_calls.load(Ordering::SeqCst), 1);
    assert_eq!(global_calls.load(Ordering::SeqCst), 2); // global and file fallback
    for (file, expected) in [
        ("shop/a/index.html", "Local"),
        ("shop/a/fragment.html", "Local"),
        ("async/b/index.html", "Async"),
        ("global/g/index.html", "Global"),
        ("file/f/index.html", "File"),
        ("collection/c/index.html", "Collection"),
    ] {
        assert!(
            fs::read_to_string(p.join("dist").join(file))
                .unwrap()
                .contains(expected)
        );
    }
    assert!(
        !p.join("dist/shop/fallback").exists()
            && !p.join("dist/empty").exists()
            && !p.join("dist/live").exists()
    );
    let active = fs::canonicalize(p.join("dist")).unwrap();
    let warm = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!((warm.pages.built, warm.fragments.built), (0, 0));
    let fixture = builder
        .build_with(BuildOptions {
            test_render: true,
            ..Default::default()
        })
        .unwrap();
    assert!(fixture.validation_only);
    assert_eq!(fixture.test_rendered, 1);
    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    assert_eq!(async_calls.load(Ordering::SeqCst), 2);
    assert_eq!(global_calls.load(Ordering::SeqCst), 4);
    assert_eq!(fs::canonicalize(p.join("dist")).unwrap(), active);
}

async fn request(
    router: &Router,
    method: Method,
    path: &str,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let response = router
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
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, 1024 * 1024).await.unwrap().to_vec(),
    )
}

#[tokio::test]
async fn middleware_intercepts_static_api_and_runtime_and_keeps_normal_policy() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[cache]\nenabled=true\n[security]\nenabled=true\n",
    );
    write(p, "app/page.html", "Home");
    write(p, "app/old/page.html", "Old");
    write(p, "app/new/page.html", "New");
    write(
        p,
        "app/live/[slug]/page.html",
        "{# use server #}\n{{ data.title }}",
    );
    write(
        p,
        "redirects.toml",
        "[[redirects]]\nfrom='/legacy/'\nto='/new/'\n",
    );
    let runtime_calls = Arc::new(AtomicUsize::new(0));
    let called = runtime_calls.clone();
    let builder = Builder::new(p).with_runtime_data(move |_, _| {
        called.fetch_add(1, Ordering::SeqCst);
        Ok(Some(json!({"title":"Live"})))
    });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let api_calls = Arc::new(AtomicUsize::new(0));
    let calls = api_calls.clone();
    let api = Router::new().route(
        "/api/status",
        get(move || {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                "API"
            }
        }),
    );
    let baseline = server::with_site(api.clone(), builder.clone());
    let middleware = builder.with_request_middleware(|request| async move {
        tokio::task::yield_now().await;
        if request.path() == "/old/" {
            return Some(Redirect::temporary("/new/").into_response());
        }
        if request.path() == "/live/blocked/" || request.path() == "/api/status" {
            return Some(
                (
                    StatusCode::FORBIDDEN,
                    [(header::CACHE_CONTROL, "public, max-age=60")],
                    "Blocked",
                )
                    .into_response(),
            );
        }
        None
    });
    let app = server::with_site(api, middleware);
    let (status, headers, _) = request(&app, Method::GET, "/old/").await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(headers[header::LOCATION], "/new/");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
    for path in ["/api/status", "/live/blocked/"] {
        let (status, headers, body) = request(&app, Method::GET, path).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(body, b"Blocked");
    }
    let (_, get_headers, _) = request(&app, Method::GET, "/api/status").await;
    let (status, head_headers, body) = request(&app, Method::HEAD, "/api/status").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.is_empty());
    assert_eq!(
        head_headers[header::CONTENT_LENGTH],
        get_headers[header::CONTENT_LENGTH]
    );
    assert_eq!(api_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime_calls.load(Ordering::SeqCst), 0);
    let ordinary = request(&app, Method::GET, "/new/").await;
    let original = request(&baseline, Method::GET, "/new/").await;
    assert_eq!(ordinary.0, original.0);
    assert_eq!(
        ordinary.1.get(header::CACHE_CONTROL),
        original.1.get(header::CACHE_CONTROL)
    );
    assert_eq!(ordinary.2, original.2);
    let (status, headers, _) = request(&app, Method::GET, "/legacy/").await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/new/");
    assert_eq!(
        request(&app, Method::GET, "/.env").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&app, Method::GET, "/live/ok/").await.0,
        StatusCode::OK
    );
    assert_eq!(runtime_calls.load(Ordering::SeqCst), 1);
}
