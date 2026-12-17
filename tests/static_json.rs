use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Method, Request, StatusCode, header},
    routing::get,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};
use tisser::{
    StaticEntry, StaticRecord,
    build::{BuildMode, Builder},
    server, static_collection,
};
use tower::ServiceExt;

fn write(root: &Path, file: &str, text: &str) {
    let file = root.join(file);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

async fn request(app: &Router, method: Method, path: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn json_body(response: axum::response::Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

#[tokio::test]
async fn published_json_is_opt_in_and_can_be_disabled_per_route() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = "app/api/catalog/response.json";
    let artifact = root.join("dist/api/catalog/index.json");
    write(root, source, r#"{"source":"build"}"#);
    write(
        root,
        "app/api/health/response.json",
        "{# use static #}\n{\"ok\":true}",
    );
    let builder = Builder::new(root);
    let route =
        get(|State(source): State<&'static str>| async move { Json(json!({"source": source})) })
            .post(|| async { StatusCode::CREATED });
    let app = server::with_site(
        Router::new()
            .route(
                "/api/catalog",
                tisser::api::with_static_json("api/catalog", route),
            )
            .with_state("runtime"),
        builder.clone(),
    );

    builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert!(!artifact.exists());
    assert_eq!(
        json_body(request(&app, Method::GET, "/api/catalog").await).await,
        json!({"source": "runtime"})
    );
    assert_eq!(
        json_body(request(&app, Method::GET, "/api/health").await).await,
        json!({"ok": true})
    );

    write(root, "tisser.toml", "[api]\nstatic_by_default = true");
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert!(artifact.is_file());
    let response = request(&app, Method::GET, "/api/catalog").await;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(json_body(response).await, json!({"source": "build"}));
    let head = request(&app, Method::HEAD, "/api/catalog").await;
    assert_eq!(head.status(), StatusCode::OK);
    assert!(to_bytes(head.into_body(), 4096).await.unwrap().is_empty());
    assert_eq!(
        request(&app, Method::POST, "/api/catalog").await.status(),
        StatusCode::CREATED
    );

    write(root, source, "{ invalid JSON");
    let error = builder.rebuild(BuildMode::Incremental).await.unwrap_err();
    assert!(format!("{error:#}").contains("generated invalid JSON"));
    assert_eq!(
        json_body(request(&app, Method::GET, "/api/catalog").await).await,
        json!({"source": "build"})
    );

    write(root, source, "{# use server #}\n{\"source\":\"ignored\"}");
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert!(!artifact.exists());
    assert_eq!(
        json_body(request(&app, Method::GET, "/api/catalog").await).await,
        json!({"source": "runtime"})
    );
}

#[test]
fn json_routes_share_and_reuse_collection_rows() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(
        root,
        "tisser.toml",
        "[api.collections]\n\"api/products/[slug]\" = \"shop/[slug]\"",
    );
    write(
        root,
        "app/shop/[slug]/page.html",
        "<h1>{{ data.title }}</h1>",
    );
    write(
        root,
        "app/api/products/[slug]/response.json",
        "{# use static #}\n{{ {'title': data.title} | tojson }}",
    );
    let revision = Arc::new(Mutex::new(1));
    let queries = Arc::new(Mutex::new(Vec::new()));
    let index = Arc::clone(&revision);
    let load = Arc::clone(&revision);
    let calls = Arc::clone(&queries);
    let builder = Builder::new(root).with_static_collection(
        "shop/[slug]",
        static_collection()
            .index(move || {
                Ok(vec![StaticEntry::slug(
                    1,
                    "one",
                    index.lock().unwrap().to_string(),
                )])
            })
            .load(move |ids| {
                calls.lock().unwrap().push(ids.to_vec());
                let revision = load.lock().unwrap().to_string();
                Ok(vec![StaticRecord {
                    id: 1,
                    data: json!({"title": format!("Product {revision}")}),
                    revision,
                }])
            }),
    );
    let json_path = root.join("dist/api/products/one/index.json");
    for expected in [1, 1, 2] {
        *revision.lock().unwrap() = expected;
        builder.build(BuildMode::Incremental).unwrap();
        let payload: Value = serde_json::from_slice(&fs::read(&json_path).unwrap()).unwrap();
        assert_eq!(payload, json!({"title": format!("Product {expected}")}));
        let page = fs::read_to_string(root.join("dist/shop/one/index.html")).unwrap();
        assert!(page.contains(&format!("Product {expected}")));
    }
    assert_eq!(*queries.lock().unwrap(), vec![vec![1], vec![1]]);
}

#[test]
fn guarded_sources_cannot_be_published_as_static_json() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "app/(members)/guard.rs", "");
    write(
        root,
        "app/(members)/api/settings/response.json",
        "{# use static #}\n{}",
    );
    let builder = Builder::new(root)
        .with_route_guard("(members)", |_| async { tisser::guard::Decision::Allow });
    let error = builder.build(BuildMode::Incremental).unwrap_err();
    assert!(format!("{error:#}").contains("guarded routes cannot publish static JSON"));
    assert!(!root.join("dist/api/settings/index.json").exists());
    fs::remove_file(root.join("app/(members)/api/settings/response.json")).unwrap();
    write(
        root,
        "app/(members)/api/settings/page.html",
        "<p>Private</p>",
    );
    write(
        root,
        "app/(public)/api/settings/response.json",
        "{# use static #}\n{}",
    );
    let error = builder.build(BuildMode::Incremental).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("conflicts with request-time route app/(members)/api/settings/page.html")
    );
    assert!(!root.join("dist/api/settings/index.json").exists());
}

#[test]
fn static_aliases_reject_a_shadowing_rust_route() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "app/api/items/[id]/route.rs", "");
    write(
        root,
        "app/api/items/report/response.json",
        "{# use static #}\n{}",
    );
    let builder = Builder::new(root);
    let error = builder.build(BuildMode::Incremental).unwrap_err();
    assert!(format!("{error:#}").contains("is handled by app/api/items/[id]/route.rs"));
    write(root, "app/api/items/report/route.rs", "");
    builder.build(BuildMode::Incremental).unwrap();
    assert!(root.join("dist/api/items/report/index.json").is_file());
}
