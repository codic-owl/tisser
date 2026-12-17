use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tisser::{
    build::{BuildMode, Builder},
    server,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

async fn get(router: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let response = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let body = String::from_utf8(to_bytes(body, 1024 * 1024).await.unwrap().to_vec()).unwrap();
    (parts.status, parts.headers, body)
}

#[tokio::test]
async fn failed_shared_load_reaches_both_callers_and_allows_retry() {
    use std::{future::poll_fn, task::Poll};
    use tisser::data::{Cache, Limits, Policy};
    use tokio::{sync::oneshot, time::timeout};

    let cache = Cache::new(Limits {
        max_concurrent: 1,
        ..Default::default()
    })
    .unwrap();
    let (entered, wait_for_loader) = oneshot::channel();
    let (fail, wait_to_fail) = oneshot::channel();
    let policy = Policy::ttl(60);
    let initiator_cache = cache.clone();
    let initiator_policy = policy.clone();
    let initiator = tokio::spawn(async move {
        initiator_cache
            .get_or_load_shared::<u32, _, _, _>("catalog-count", &(), initiator_policy, || async {
                entered.send(()).unwrap();
                wait_to_fail.await?;
                anyhow::bail!("catalog temporarily unavailable")
            })
            .await
    });
    let deadline = Duration::from_secs(10);
    timeout(deadline, wait_for_loader)
        .await
        .expect("loader started")
        .unwrap();

    let follower =
        cache.get_or_load_shared("catalog-count", &(), policy.clone(), || async { Ok(99u32) });
    tokio::pin!(follower);
    // Poll once so the follower joins the in-flight load before it fails.
    poll_fn(|cx| {
        assert!(follower.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    fail.send(()).unwrap();

    let (first, second) = timeout(deadline, async { tokio::join!(initiator, follower) })
        .await
        .expect("both callers finished after the loader failed");
    assert!(first.unwrap().is_err());
    assert!(second.is_err());
    let recovered = cache
        .get_or_load_shared("catalog-count", &(), policy.clone(), || async { Ok(7u32) })
        .await
        .unwrap();
    assert_eq!(recovered, 7);
    let cached = cache
        .get_or_load_shared("catalog-count", &(), policy, || async { Ok(99u32) })
        .await
        .unwrap();
    assert_eq!(cached, recovered);
}

#[tokio::test(flavor = "current_thread")]
async fn async_build_and_runtime_providers_with_independent_fragment_modes() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    write(
        p,
        "app/shop/[slug]/page.html",
        "{# use static #}\n<h1>{{ data.name }}</h1><div hx-get='/shop/{{ params.slug }}/fragment.html'></div>",
    );
    write(
        p,
        "app/shop/[slug]/fragment.html",
        "{# use server #}\n<p>{{ data.token }}</p>",
    );
    write(
        p,
        "app/news/[slug]/page.html",
        "{# use incremental revalidate=300 #}\n<h1>{{ data.name }}</h1>",
    );
    write(
        p,
        "app/account/layout.html",
        "{# use server #}\n<main>{{ content }}</main>",
    );
    write(p, "app/account/page.html", "<p>{{ data.token }}</p>");
    let static_calls = Arc::new(AtomicUsize::new(0));
    let runtime_calls = Arc::new(AtomicUsize::new(0));
    let build_calls = static_calls.clone();
    let request_calls = runtime_calls.clone();
    let builder = Builder::new(p)
        .with_static_params_async(move |pattern| {
            let calls = build_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert_eq!(pattern, "shop/[slug]");
                Ok(Some(vec![json!({"slug":"a", "name":"Product A"})]))
            }
        })
        .with_runtime_data_async(move |pattern, params| {
            let calls = request_calls.clone();
            async move {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(Duration::from_millis(5)).await;
                if params["slug"] == "missing" {
                    return Ok(None);
                }
                if pattern == "news/[slug]" {
                    Ok(Some(json!({"name":format!("News {call}")})))
                } else {
                    Ok(Some(json!({"token":format!("runtime-{call}")})))
                }
            }
        });
    assert_eq!(
        builder
            .rebuild(BuildMode::Incremental)
            .await
            .unwrap()
            .pages
            .built,
        1
    );
    assert_eq!(static_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime_calls.load(Ordering::SeqCst), 0);
    assert!(!p.join("dist/shop/a/fragment.html").exists());
    assert!(!p.join("dist/news").exists());
    assert!(!p.join("dist/account").exists());
    let router = server::with_site(Router::new(), builder.clone());
    assert!(get(&router, "/shop/a/").await.2.contains("Product A"));
    assert_eq!(get(&router, "/shop/b/").await.0, StatusCode::NOT_FOUND);
    let (status, headers, fragment) = get(&router, "/shop/a/fragment.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(fragment.contains("runtime-"));
    assert!(fragment.contains("hx-history=\"false\""));
    let next = get(&router, "/shop/a/fragment.html").await.2;
    assert_ne!(next, fragment);
    let account = get(&router, "/account/").await;
    assert_eq!(account.0, StatusCode::OK);
    assert!(account.2.contains("<main"));
    assert!(account.2.contains("hx-history=\"false\""));
    let (one, two) = tokio::join!(get(&router, "/news/first/"), get(&router, "/news/first/"));
    assert_eq!(one.0, StatusCode::OK);
    assert_eq!(one.2, two.2);
    assert_eq!(
        get(&router, "/news/first/").await.1["x-next-rust-cache"],
        "HIT"
    );
    assert!(builder.invalidate_isr_path("/news/first"));
    assert_ne!(get(&router, "/news/first/").await.2, one.2);
    assert_eq!(
        get(&router, "/news/missing/").await.0,
        StatusCode::NOT_FOUND
    );
    assert!(
        builder
            .runtime_page_async("/account/")
            .await
            .unwrap()
            .unwrap()
            .contains("runtime-")
    );
    let before = static_calls.load(Ordering::SeqCst);
    builder.load_runtime_async().await.unwrap();
    assert_eq!(static_calls.load(Ordering::SeqCst), before);
    assert_eq!(
        get(&router, "/shop/a/fragment.html").await.0,
        StatusCode::OK
    );
}

#[test]
fn directive_validation_inheritance_and_inline_shared_access() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    write(p, "app/page.html", "Home");
    write(
        p,
        "app/private/layout.html",
        "{# use server #}\n{{ content }}",
    );
    write(p, "app/private/page.html", "{# use static #}\nbad");
    let builder = Builder::new(p);
    let error = format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err());
    assert!(error.contains("private/page.html:1"));
    assert!(error.contains("private/layout.html:1"));
    write(p, "app/private/page.html", "Private");
    write(p, "app/page.html", "{% include 'private/page.html' %}");
    assert!(
        format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err())
            .contains("cannot inline")
    );
    write(p, "app/page.html", "Home\n{# use staitc #}");
    assert!(
        format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err()).contains("page.html:2")
    );
    write(p, "app/page.html", "{# use staitc #}\nHome");
    assert!(
        format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err())
            .contains("unknown rendering directive")
    );
    write(
        p,
        "app/layout.html",
        "{# use incremental #}\n<main>{{ content }}</main>",
    );
    write(p, "app/page.html", "{# use static #}\nHome");
    builder.build(BuildMode::Incremental).unwrap();
    assert!(
        fs::read_to_string(p.join("dist/index.html"))
            .unwrap()
            .contains("Home")
    );
    assert!(!p.join("dist/private/index.html").exists());
}

#[test]
fn synchronous_entry_point_can_use_async_static_provider() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "app/items/[id]/page.html", "{{ data.title }}");
    let builder = Builder::new(root.path()).with_static_params_async(|_| async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        Ok(Some(vec![json!({"id":"one", "title":"One"})]))
    });
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        1
    );
}

#[test]
fn runtime_directives_reject_conflicting_public_outputs_and_stale_no_build_exports() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    write(p, "app/account/page.html", "<p>Old static page</p>");
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    write(
        p,
        "app/account/page.html",
        "{# use server #}\n<p>Runtime only</p>",
    );
    assert!(
        format!("{:#}", Builder::new(p).load_runtime().unwrap_err())
            .contains("conflicts with request-time")
    );
    write(p, "public/account/index.html", "<p>Public collision</p>");
    assert!(
        format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err())
            .contains("conflicts with request-time")
    );
    fs::remove_file(p.join("public/account/index.html")).unwrap();
    builder.build(BuildMode::Incremental).unwrap();
    assert!(!p.join("dist/account/index.html").exists());
    Builder::new(p).load_runtime().unwrap();
}

#[test]
fn literal_directive_examples_and_whitespace_control_are_supported() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    write(
        p,
        "app/page.html",
        "{% raw %}{# use server #}{% endraw %}\n{{ '{# use server #}' }}",
    );
    write(
        p,
        "app/private/page.html",
        "{#- use server -#}\n<p>{{ data.runtime }}</p>",
    );
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    assert!(
        fs::read_to_string(p.join("dist/index.html"))
            .unwrap()
            .contains("{# use server #}")
    );
    assert!(!p.join("dist/private/index.html").exists());
    write(p, "app/page.html", "Home\n{#- use server -#}");
    assert!(
        format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err()).contains("page.html:2")
    );
}
