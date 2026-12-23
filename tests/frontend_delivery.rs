use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
};
use std::{fs, io::Read, path::Path};
use tisser::{
    build::{BuildMode, Builder},
    server,
};
use tower::ServiceExt;

fn write(root: &Path, name: &str, value: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}
fn load(root: &Path, path: &str) -> String {
    fs::read_to_string(root.join("dist").join(path)).unwrap()
}
#[test]
fn htmx_is_only_injected_into_host_pages_that_use_it() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "next-rust.toml", "[htmx]\nmode='auto'");
    write(
        p,
        "app/layout.html",
        "<html><head></head><body>{{ content }}</body></html>",
    );
    write(
        p,
        "app/page.html",
        "<button data-hx-get='/fragment.html'>Load</button>",
    );
    write(
        p,
        "app/plain/page.html",
        "<!-- <a hx-get='/'></a> --><p>hx-get example</p>",
    );
    write(
        p,
        "app/forced/page.html",
        "<main data-htmx='on'>dynamic host</main>",
    );
    write(
        p,
        "app/disabled/page.html",
        "<main data-htmx='off' hx-get='/'>manual</main>",
    );
    write(
        p,
        "app/authored/page.html",
        "<script src='/vendor/htmx.min.js'></script><button hx-get='/'>Load</button>",
    );
    write(
        p,
        "app/part/fragment.html",
        "<button hx-post='/api'>Submit</button>",
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    for name in ["index.html", "forced/index.html"] {
        let page = load(p, name);
        assert_eq!(page.matches("/_next-rust/htmx-").count(), 1);
        assert!(page.find("/_next-rust/htmx-") < page.find("</head>"));
    }
    for name in [
        "plain/index.html",
        "disabled/index.html",
        "authored/index.html",
        "part/fragment.html",
    ] {
        assert!(!load(p, name).contains("/_next-rust/htmx-"), "{name}");
    }
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 0);
    write(p, "next-rust.toml", "[htmx]\nmode='always'");
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 1);
    assert!(load(p, "plain/index.html").contains("/_next-rust/htmx-"));
    write(p, "next-rust.toml", "[htmx]\nmode='off'");
    assert_eq!(b.build(BuildMode::Incremental).unwrap().pages.built, 3);
    assert!(load(p, "authored/index.html").contains("/vendor/htmx.min.js"));
}

async fn response(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let r = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = r.into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, 1024 * 1024).await.unwrap().to_vec(),
    )
}

#[tokio::test]
async fn compression_variants_negotiate_cache_and_invalidate_independently() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    let config = "[compression]\nenabled=true\nmin_bytes=1\n[cache]\nenabled=true";
    write(p, "next-rust.toml", config);
    let raw = "homepage repeated text ".repeat(300);
    write(p, "app/page.html", &raw);
    write(p, "app/other/page.html", &"other page ".repeat(50));
    let b = Builder::new(p);
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.compressed.built, 4);
    assert_eq!(
        b.build(BuildMode::Incremental).unwrap().compressed.reused,
        4
    );
    let app = server::with_site(Router::new(), b.clone());
    let (status, head, body) = response(&app, "GET", "/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    let raw_etag = head[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(body, raw.as_bytes());
    assert!(
        head.get_all(header::VARY)
            .iter()
            .any(|v| v.to_str().unwrap().contains("Accept-Encoding"))
    );
    for (encoding, suffix) in [("gzip", "gz"), ("br", "br")] {
        let (status, head, body) =
            response(&app, "GET", "/", &[("accept-encoding", encoding)]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(head[header::CONTENT_ENCODING], encoding);
        assert_eq!(
            body,
            fs::read(p.join(format!("dist/index.html.{suffix}"))).unwrap()
        );
        let mut text = String::new();
        if encoding == "gzip" {
            flate2::read::GzDecoder::new(&body[..])
                .read_to_string(&mut text)
                .unwrap();
        } else {
            brotli::Decompressor::new(&body[..], 4096)
                .read_to_string(&mut text)
                .unwrap();
        }
        assert_eq!(text, raw);
        let tag = head[header::ETAG].to_str().unwrap();
        assert_ne!(tag, raw_etag);
        assert_eq!(
            response(
                &app,
                "GET",
                "/",
                &[("accept-encoding", encoding), ("if-none-match", tag)]
            )
            .await
            .0,
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            response(
                &app,
                "GET",
                "/",
                &[("accept-encoding", encoding), ("if-none-match", &raw_etag)]
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            response(
                &app,
                "GET",
                "/",
                &[("accept-encoding", encoding), ("if-match", &raw_etag)]
            )
            .await
            .0,
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(
            response(
                &app,
                "GET",
                "/",
                &[
                    ("accept-encoding", encoding),
                    ("range", "bytes=900000-"),
                    ("if-none-match", tag)
                ]
            )
            .await
            .0,
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            response(
                &app,
                "GET",
                "/",
                &[
                    ("accept-encoding", encoding),
                    ("range", "bytes=900000-"),
                    ("if-match", &raw_etag)
                ]
            )
            .await
            .0,
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(
            response(
                &app,
                "GET",
                "/",
                &[
                    ("accept-encoding", encoding),
                    ("range", "bytes=900000-"),
                    ("if-match", tag)
                ]
            )
            .await
            .0,
            StatusCode::RANGE_NOT_SATISFIABLE
        );

        let (_, headers, body) =
            response(&app, "HEAD", "/", &[("accept-encoding", encoding)]).await;
        assert_eq!(headers[header::ETAG], tag);
        assert!(body.is_empty());
    }
    write(p, "app/other/page.html", "changed other");
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!((r.compressed.built, r.compressed.reused), (2, 2));
    write(
        p,
        "next-rust.toml",
        &config.replace("enabled=true\nmin_bytes", "enabled=false\nmin_bytes"),
    );
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.compressed.removed, 4);
    let (_, h, bytes) = response(&app, "GET", "/", &[("accept-encoding", "gzip")]).await;
    assert!(!h.contains_key(header::CONTENT_ENCODING));
    assert_eq!(bytes, raw.as_bytes());
}
#[test]
fn generated_sidecar_does_not_override_an_authored_file() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "next-rust.toml",
        "[compression]\nenabled=true\nmin_bytes=1",
    );
    write(p, "app/page.html", "content");
    write(p, "public/index.html.gz", "authored");
    assert!(Builder::new(p).build(BuildMode::Incremental).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn static_fallback_rejects_symlink_files_and_indexes_in_existing_output() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "app/page.html", "home");
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    write(p, "outside.txt", "fixture outside published tree");
    fs::create_dir_all(p.join("dist/alias")).unwrap();
    std::os::unix::fs::symlink(p.join("outside.txt"), p.join("dist/linked.txt")).unwrap();
    std::os::unix::fs::symlink(p.join("outside.txt"), p.join("dist/alias/index.html")).unwrap();
    for app in [
        server::with_static_files(Router::new(), p.join("dist")),
        server::with_site(Router::new(), builder.clone()),
    ] {
        assert_eq!(response(&app, "GET", "/", &[]).await.0, StatusCode::OK);
        assert_eq!(
            response(&app, "GET", "/linked.txt", &[]).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            response(&app, "GET", "/alias/", &[]).await.0,
            StatusCode::NOT_FOUND
        );
    }
}

#[test]
fn identical_compression_artifacts_are_shared_across_routes_and_repaired() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "tisser.toml", "[compression]\nenabled=true\nmin_bytes=1");
    let body = "identical document ".repeat(500);
    write(p, "app/page.html", &body);
    write(p, "app/alias/page.html", &body);
    let builder = Builder::new(p);
    let cold = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(cold.compressed.built, 4);
    assert_eq!(cold.timings.compression_encoded, 2);
    assert_eq!(cold.timings.compression_shared, 2);
    for encoding in ["gz", "br"] {
        let a = p.join(format!("dist/index.html.{encoding}"));
        let b = p.join(format!("dist/alias/index.html.{encoding}"));
        assert_eq!(fs::read(&a).unwrap(), fs::read(&b).unwrap());
        // The aliases own independent files.
        fs::write(&b, "corrupt").unwrap();
        assert_ne!(fs::read(&a).unwrap(), fs::read(&b).unwrap());
    }
    write(p, "app/third/page.html", &body);
    let repair = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(repair.timings.compression_encoded, 0);
    assert_eq!(repair.timings.compression_shared, 4);
    for encoding in ["gz", "br"] {
        let a = fs::read(p.join(format!("dist/index.html.{encoding}"))).unwrap();
        for alias in ["alias", "third"] {
            assert_eq!(
                a,
                fs::read(p.join(format!("dist/{alias}/index.html.{encoding}"))).unwrap()
            );
        }
    }
    // Previous content can serve a new route even if every old route was removed.
    for path in [
        "app/page.html",
        "app/alias/page.html",
        "app/third/page.html",
    ] {
        fs::remove_file(p.join(path)).unwrap();
    }
    write(p, "app/new/page.html", &body);
    let moved = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(moved.timings.compression_encoded, 0);
    assert_eq!(moved.timings.compression_shared, 2);
    for encoding in ["gz", "br"] {
        fs::write(p.join(format!("dist/new/index.html.{encoding}")), "corrupt").unwrap();
    }
    let rebuilt = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(rebuilt.timings.compression_encoded, 2);
    assert_eq!(rebuilt.timings.compression_shared, 0);
}
