use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
    routing::{get, post},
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
    build::{BuildMode, BuildOptions, Builder},
    data,
    guard::Decision,
    middleware, server,
};
use tower::ServiceExt;

fn write(root: &Path, relative: &str, value: impl AsRef<[u8]>) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}
async fn request(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let response = router
        .clone()
        .oneshot(req.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        String::from_utf8(to_bytes(body, 2 * 1024 * 1024).await.unwrap().to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn colocated_data_named_fragments_and_deferred_shell_keep_render_modes_separate() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/shop/[slug]/page.html",
        "<h1>{{data.title}}</h1>{{ defer_fragment('stock') }}{{ defer_fragment('reviews') }}{{ defer_fragment('spec') }}",
    );
    write(
        p,
        "app/shop/[slug]/params.json",
        r#"[{"slug":"tea","title":"Tea"}]"#,
    );
    write(
        p,
        "app/shop/[slug]/fragment.stock.html",
        "{# use server #}\n<p>{{data.message}}</p>",
    );
    write(
        p,
        "app/shop/[slug]/fragment.reviews.html",
        "{# use incremental revalidate=120 #}\n<p>{{data.message}}</p>",
    );
    write(p, "app/shop/[slug]/fragment.spec.html", "<p>spec v1</p>");
    write(
        p,
        "app/shop/[slug]/fragment.stock.loading.html",
        "<p>Loading stock</p>",
    );
    write(
        p,
        "app/shop/[slug]/fragment.stock.error.html",
        "<p>Stock unavailable</p>",
    );
    write(
        p,
        "app/shop/not-found.html",
        "<p>Shop missing {{ data.status }}</p>",
    );
    write(
        p,
        "app/shop/[slug]/fragment.stock.test.json",
        r#"[{"params":{"slug":"tea"},"data":{"message":"fixture"}}]"#,
    );
    write(
        p,
        "app/shop/[slug]/fragment.reviews.test.json",
        r#"[{"params":{"slug":"tea"},"data":{"message":"fixture"}}]"#,
    );
    write(p, "app/shop/[slug]/data.rs", "// registered by test");
    write(p, "tisser.toml", "[observability]\nserver_timing=true");
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let builder = Builder::new(p).with_runtime_route_data_async("shop/[slug]", move |ctx| {
        let calls = seen.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            match ctx.endpoint.as_str() {
                "fragment.stock.html" => {
                    let req = ctx.request.expect("server request context");
                    let value = req
                        .headers()
                        .get("x-fixture")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("normal");
                    if value == "error" {
                        anyhow::bail!("fixture failure")
                    }
                    Ok(Some(json!({"message":value})))
                }
                "fragment.reviews.html" => {
                    assert!(ctx.request.is_none());
                    Ok(Some(json!({"message":"shared reviews"})))
                }
                other => panic!("unexpected endpoint {other}"),
            }
        }
    });
    let validation = builder
        .rebuild_with(BuildOptions {
            test_render: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(validation.test_rendered, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let shell = fs::read_to_string(p.join("dist/shop/tea/index.html")).unwrap();
    assert!(
        shell.contains("Loading stock")
            && shell.contains("/shop/tea/fragment.stock.html")
            && shell.contains("deferred-")
    );
    assert!(!p.join("dist/shop/tea/fragment.stock.html").exists());
    assert!(!p.join("dist/shop/tea/fragment.reviews.html").exists());
    assert!(p.join("dist/shop/tea/fragment.spec.html").exists());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let app = server::with_site(Router::new(), builder.clone());
    let a = request(
        &app,
        Method::GET,
        "/shop/tea/fragment.stock.html",
        &[("x-fixture", "one")],
        "",
    )
    .await;
    let b = request(
        &app,
        Method::GET,
        "/shop/tea/fragment.stock.html",
        &[("x-fixture", "two")],
        "",
    )
    .await;
    assert_eq!(a.0, StatusCode::OK);
    assert!(a.2.contains("one") && b.2.contains("two") && a.1.contains_key("server-timing"));
    let f = request(
        &app,
        Method::GET,
        "/shop/tea/fragment.stock.html",
        &[("x-fixture", "error")],
        "",
    )
    .await;
    assert_eq!(f.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(f.2.contains("Stock unavailable") && f.1.contains_key("x-tisser-fragment-fallback"));
    let reviews = request(
        &app,
        Method::GET,
        "/shop/tea/fragment.reviews.html",
        &[],
        "",
    )
    .await;
    let reviews2 = request(
        &app,
        Method::GET,
        "/shop/tea/fragment.reviews.html",
        &[],
        "",
    )
    .await;
    assert_eq!(reviews.1["x-next-rust-cache"], "MISS");
    assert_eq!(reviews2.1["x-next-rust-cache"], "HIT");
    assert_eq!(reviews.2, reviews2.2);
    let missing = request(&app, Method::GET, "/shop/unknown/", &[], "").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert!(missing.2.contains("Shop missing 404"), "{}", missing.2);
    let calls_before = calls.load(Ordering::SeqCst);
    write(p, "app/shop/[slug]/fragment.spec.html", "<p>spec v2</p>");
    let warm = builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert_eq!((warm.pages.built, warm.pages.reused), (0, 1));
    assert_eq!(warm.fragments.built, 1);
    assert_eq!(calls.load(Ordering::SeqCst), calls_before);
    let out = p.join("out");
    fs::create_dir(&out).unwrap();
    tisser::app::generate_at(p, &out).unwrap();
    assert!(
        fs::read_to_string(out.join("tisser_app.rs"))
            .unwrap()
            .contains("register_data")
    );
    assert!(
        Builder::new(p)
            .rebuild(BuildMode::Incremental)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn shared_data_cache_is_typed_bounded_and_invalidatable() {
    let cache = data::Cache::new(data::Limits {
        max_entries: 2,
        max_bytes: 4096,
        max_entry_bytes: 2048,
        max_concurrent: 2,
    })
    .unwrap();
    let policy = || data::Policy::ttl(60).tag("products");
    let hits = Arc::new(AtomicUsize::new(0));
    let hit = hits.clone();
    let a = cache.get_or_load_shared("prices", &1, policy(), move || async move {
        hit.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        Ok(12u64)
    });
    let hit = hits.clone();
    let b = cache.get_or_load_shared("prices", &1, policy(), move || async move {
        hit.fetch_add(1, Ordering::SeqCst);
        Ok(99u64)
    });
    let (a, b) = tokio::join!(a, b);
    assert_eq!(a.unwrap(), 12);
    assert_eq!(b.unwrap(), 12);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let typed: String = cache
        .get_or_load_shared("prices", &1, policy(), || async { Ok("text".to_owned()) })
        .await
        .unwrap();
    assert_eq!(typed, "text");
    assert_eq!(cache.invalidate_tag("products"), 2);
    let fresh: u64 = cache
        .get_or_load_shared("prices", &1, policy(), || async { Ok(19u64) })
        .await
        .unwrap();
    assert_eq!(fresh, 19);
    let bad: anyhow::Result<u64> = cache
        .get_or_load_shared("fail", &1, policy(), || async { anyhow::bail!("fixture") })
        .await;
    assert!(bad.is_err());
    let fresh: u64 = cache
        .get_or_load_shared("fail", &1, policy(), || async { Ok(1u64) })
        .await
        .unwrap();
    assert_eq!(fresh, 1);
    let large: String = cache
        .get_or_load_shared("large", &1, policy(), || async { Ok("a".repeat(3000)) })
        .await
        .unwrap();
    assert_eq!(large.len(), 3000);
    assert!(cache.stats().entries <= 2 && cache.stats().bytes <= 4096);
    let started = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let worker = cache.clone();
    let s = started.clone();
    let f = finish.clone();
    let pending = tokio::spawn(async move {
        worker
            .get_or_load_shared(
                "pending",
                &1,
                data::Policy::ttl(60).tag("pending"),
                move || async move {
                    s.notify_one();
                    f.notified().await;
                    Ok(1u64)
                },
            )
            .await
            .unwrap()
    });
    started.notified().await;
    assert_eq!(cache.invalidate_tag("pending"), 1);
    let new: u64 = cache
        .get_or_load_shared(
            "pending",
            &1,
            data::Policy::ttl(60).tag("pending"),
            || async { Ok(2u64) },
        )
        .await
        .unwrap();
    finish.notify_one();
    assert_eq!(pending.await.unwrap(), 1);
    assert_eq!(new, 2);
    let current: u64 = cache
        .get_or_load_shared(
            "pending",
            &1,
            data::Policy::ttl(60).tag("pending"),
            || async { Ok(3u64) },
        )
        .await
        .unwrap();
    assert_eq!(current, 2);
}

#[tokio::test]
async fn local_rewrites_reenter_the_route_guard_and_keep_original_url_uncached() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/page.html", "Home");
    write(p, "app/public-page/page.html", "Public target");
    write(p, "app/(members)/guard.rs", "// fixture");
    write(p, "app/(members)/member/page.html", "Private target");
    let builder = Builder::new(p)
        .with_route_guard("(members)", |req| async move {
            if req.headers().contains_key("x-fixture-member") {
                Decision::Allow
            } else {
                Decision::deny(StatusCode::UNAUTHORIZED)
            }
        })
        .with_request_middleware(|req| async move {
            match req.path() {
                "/alias/" | "/member/" => middleware::Decision::rewrite("/public-page/").unwrap(),
                "/private-alias/" => middleware::Decision::rewrite("/member/").unwrap(),
                _ => middleware::Decision::Continue,
            }
        });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let router = server::with_site(
        Router::new().route("/api/ok", get(|| async { "api" })),
        builder,
    );
    let public = request(&router, Method::GET, "/alias/", &[], "").await;
    assert_eq!(public.0, StatusCode::OK);
    assert!(public.2.contains("Public target"));
    assert_eq!(public.1[header::CACHE_CONTROL], "no-store");
    let denied = request(&router, Method::GET, "/private-alias/", &[], "").await;
    assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
    let granted = request(
        &router,
        Method::GET,
        "/private-alias/",
        &[("x-fixture-member", "yes")],
        "",
    )
    .await;
    assert_eq!(granted.0, StatusCode::OK);
    assert!(granted.2.contains("Private target"));
    assert_eq!(granted.1[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        request(&router, Method::GET, "/member/", &[], "").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&router, Method::POST, "/alias/", &[], "").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&router, Method::GET, "/api/ok", &[], "").await.2,
        "api"
    );
    assert!(middleware::Decision::rewrite("https://example.test/").is_err());
}

fn png(color: u8) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(32, 16, image::Rgb([color, 10, 20]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}
#[test]
fn file_metadata_and_generated_social_cards_are_incremental() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[site]\nbase_url='https://example.test'\n[metadata]\nenabled=true",
    );
    write(
        p,
        "app/layout.html",
        "<html><head></head><body>{{ content }}</body></html>",
    );
    write(p, "app/page.html", "Home");
    write(p, "app/opengraph-image.png", png(10));
    write(p, "app/opengraph-image.alt.txt", "Site image");
    write(p, "app/posts/[slug]/page.html", "{{data.title}}");
    write(
        p,
        "app/posts/[slug]/params.json",
        r#"[{"slug":"one","title":"First","color":80},{"slug":"two","title":"Second","color":90}]"#,
    );
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let builder = Builder::new(p).with_social_image("posts/[slug]", "v1", move |_, data| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(tisser::social::Image::png(
            png(data["color"].as_u64().unwrap() as u8),
            data["title"].as_str().unwrap(),
        ))
    });
    builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let root = fs::read_to_string(p.join("dist/index.html")).unwrap();
    let one = fs::read_to_string(p.join("dist/posts/one/index.html")).unwrap();
    assert!(
        root.contains("Site image") && root.contains("https://example.test/_next-rust/metadata/")
    );
    assert!(one.contains("og:image:alt") && one.contains("First"));
    assert_eq!(
        fs::read_dir(p.join("dist/_next-rust/metadata"))
            .unwrap()
            .count(),
        3
    );
    let warm = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(warm.pages.built, 0);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    write(
        p,
        "app/posts/[slug]/params.json",
        r#"[{"slug":"one","title":"Changed","color":100},{"slug":"two","title":"Second","color":90}]"#,
    );
    let changed = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.pages.built, 1);
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[derive(serde::Deserialize)]
struct Form {
    name: String,
}
impl tisser::api::ValidateForm for Form {
    fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            Err("Name required".into())
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn explicit_form_helpers_reject_invalid_origin_body_and_fields() {
    let route = tisser::api::protect_forms(
        post(
            |tisser::api::ValidatedForm(form): tisser::api::ValidatedForm<Form>| async move {
                form.name
            },
        ),
        "https://example.test",
        32,
    )
    .unwrap();
    let router = Router::new().route("/api/form", route);
    let method = Method::POST;
    let valid = [
        ("origin", "https://example.test"),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    assert_eq!(
        request(
            &router,
            method.clone(),
            "/api/form",
            &[("content-type", "application/x-www-form-urlencoded")],
            "name=Alice"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&router, method.clone(), "/api/form", &valid, "name=")
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        request(
            &router,
            method.clone(),
            "/api/form",
            &valid,
            &format!("name={}", "x".repeat(40))
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        request(&router, method, "/api/form", &valid, "name=Alice")
            .await
            .2,
        "Alice"
    );
    let wrong = [
        ("origin", "https://other.example"),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    assert_eq!(
        request(&router, Method::POST, "/api/form", &wrong, "name=Alice")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let repeated = [
        ("origin", "https://example.test"),
        ("origin", "https://example.test"),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    assert_eq!(
        request(&router, Method::POST, "/api/form", &repeated, "name=Alice")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        tisser::htmx::redirect("/done/").unwrap().headers()["hx-redirect"],
        "/done/"
    );
    assert_eq!(
        tisser::htmx::trigger("ok", "updated", json!({"id":1}))
            .unwrap()
            .headers()["hx-trigger"],
        r#"{"updated":{"id":1}}"#
    );
}

#[tokio::test]
async fn guarded_named_fragments_and_fallbacks_stay_private() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/page.html", "Public");
    write(p, "app/(members)/guard.rs", "// fixture");
    write(
        p,
        "app/(members)/secret/page.html",
        "<p>Private shell</p>{{ defer_fragment('live') }}",
    );
    write(
        p,
        "app/(members)/secret/fragment.live.html",
        "{# use server #}\n{{data.message}}",
    );
    write(
        p,
        "app/(members)/secret/fragment.live.error.html",
        "<p>Private fallback {{ data.status }}</p>",
    );
    write(
        p,
        "app/(members)/secret/not-found.html",
        "<p>Guarded not found</p>",
    );
    let builder = Builder::new(p)
        .with_route_guard("(members)", |req| async move {
            if req.headers().contains_key("x-fixture-member") {
                Decision::Allow
            } else {
                Decision::deny(StatusCode::UNAUTHORIZED)
            }
        })
        .with_runtime_route_data("(members)/secret", |ctx| {
            assert!(
                ctx.request
                    .expect("server request")
                    .headers()
                    .contains_key("x-fixture-member")
            );
            anyhow::bail!("fixture error")
        });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert!(!p.join("dist/secret").exists());
    let router = server::with_site(Router::new(), builder.clone());
    let denied = request(&router, Method::GET, "/secret/fragment.live.html", &[], "").await;
    assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
    assert!(!denied.2.contains("Private fallback"));
    let allowed = request(
        &router,
        Method::GET,
        "/secret/fragment.live.html",
        &[("x-fixture-member", "yes")],
        "",
    )
    .await;
    assert_eq!(allowed.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(allowed.2.contains("Private fallback 500"));
    assert_eq!(allowed.1[header::CACHE_CONTROL], "no-store");
    let missing = request(&router, Method::GET, "/secret/missing/", &[], "").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert!(!missing.2.contains("Guarded not found"));
    write(p, "tisser.toml", "[metadata]\nenabled=true");
    write(p, "app/(members)/secret/opengraph-image.png", png(55));
    assert!(builder.rebuild(BuildMode::Incremental).await.is_err());
    assert!(!p.join("dist/_next-rust/metadata").exists());
}

#[tokio::test]
async fn coordinated_tag_invalidation_refreshes_data_and_html() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "app/prices/page.html", "<p>{{data.price}}</p>");
    write(
        root,
        "tisser.toml",
        "[routing]\nruntime=true\n[isr]\nenabled=true\n[isr.routes.prices]\nttl_seconds=120\ntags=['products']\n",
    );
    let prices = Arc::new(AtomicUsize::new(10));
    let source = prices.clone();
    let builder = Builder::new(root).with_runtime_route_data_async("prices", move |ctx| {
        let source = source.clone();
        async move {
            let price = ctx
                .cache
                .get_or_load_shared(
                    "price",
                    &1,
                    data::Policy::ttl(120).tag("products"),
                    move || async move { Ok(source.load(Ordering::SeqCst)) },
                )
                .await?;
            Ok(Some(json!({"price":price})))
        }
    });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let router = server::with_site(Router::new(), builder.clone());
    let first = request(&router, Method::GET, "/prices/", &[], "").await;
    assert!(first.2.contains(">10<"));
    prices.store(20, Ordering::SeqCst);
    assert_eq!(
        request(&router, Method::GET, "/prices/", &[], "").await.1["x-next-rust-cache"],
        "HIT"
    );
    assert_eq!(builder.invalidate_data_tag("products"), 2);
    let second = request(&router, Method::GET, "/prices/", &[], "").await;
    assert_eq!(second.1["x-next-rust-cache"], "MISS");
    assert!(second.2.contains(">20<"));
}

#[tokio::test]
async fn error_fallback_uses_the_runtime_rendering_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(
        root,
        "app/slow/page.html",
        "{# use server #}\n{{data.title}}",
    );
    write(root, "app/shop/page.html", "Shop");
    write(root, "app/shop/not-found.html", "Custom 404");
    write(root, "tisser.toml", "[routing]\nmax_concurrent=1\n");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let e = entered.clone();
    let r = release.clone();
    let builder = Builder::new(root).with_runtime_route_data_async("slow", move |_| {
        let e = e.clone();
        let r = r.clone();
        async move {
            e.notify_one();
            r.notified().await;
            Ok(Some(json!({"title":"Slow"})))
        }
    });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let router = server::with_site(Router::new(), builder);
    let busy = router.clone();
    let pending = tokio::spawn(async move { request(&busy, Method::GET, "/slow/", &[], "").await });
    entered.notified().await;
    let missing = request(&router, Method::GET, "/shop/missing/", &[], "").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert!(!missing.2.contains("Custom 404"));
    release.notify_one();
    assert_eq!(pending.await.unwrap().0, StatusCode::OK);
    assert!(
        request(&router, Method::GET, "/shop/missing/", &[], "")
            .await
            .2
            .contains("Custom 404")
    );
}
