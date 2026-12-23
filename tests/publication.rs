use std::{fs, path::Path};
use tempfile::tempdir;
use tisser::build::{BuildMode, Builder};

fn write(root: &Path, name: &str, bytes: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn previous(root: &Path) -> std::path::PathBuf {
    let active = root.join("dist").canonicalize().unwrap();
    let generation = active.parent().unwrap();
    let previous = fs::read_to_string(generation.join("previous")).unwrap();
    generation.parent().unwrap().join(previous)
}

#[test]
fn publish_complete_generation_and_retain_previous_with_its_manifest() {
    let root = tempdir().unwrap();
    let p = root.path();
    write(p, "app/page.html", "one");
    write(p, "app/old/page.html", "old");
    write(p, "dist/unmanaged.txt", "keep me");
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    let first = p.join("dist").canonicalize().unwrap();
    let first_manifest = fs::read(p.join(".next-rust/manifest.json")).unwrap();
    assert_eq!(
        fs::read_to_string(first.join("unmanaged.txt")).unwrap(),
        "keep me"
    );
    assert_eq!(
        fs::read_to_string(previous(p).join("dist/unmanaged.txt")).unwrap(),
        "keep me"
    );
    builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(p.join("dist").canonicalize().unwrap(), first);

    write(p, "app/page.html", "two");
    fs::remove_file(p.join("app/old/page.html")).unwrap();
    write(p, "app/new/page.html", "new");
    builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(
        fs::read_to_string(p.join("dist/index.html")).unwrap(),
        "two"
    );
    assert!(p.join("dist/new/index.html").is_file());
    assert!(!p.join("dist/old/index.html").exists());
    let previous = previous(p);
    assert_eq!(previous.join("dist"), first);
    assert_eq!(fs::read_to_string(first.join("index.html")).unwrap(), "one");
    assert_eq!(
        fs::read_to_string(first.join("old/index.html")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read(previous.join("manifest.json")).unwrap(),
        first_manifest
    );
    // An in-place edit of an unchanged output cannot mutate the backup.
    write(p, "dist/unmanaged.txt", "edited");
    assert_eq!(
        fs::read_to_string(first.join("unmanaged.txt")).unwrap(),
        "keep me"
    );
}

#[test]
fn staging_failure_and_abandoned_generation_preserve_current_publication() {
    let root = tempdir().unwrap();
    let p = root.path();
    write(p, "app/page.html", "original");
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    let active = p.join("dist").canonicalize().unwrap();
    let manifest = fs::read(p.join(".next-rust/manifest.json")).unwrap();
    write(p, "app/page.html", "changed");
    write(p, "public/conflict", "asset");
    write(p, "dist/conflict/keep.txt", "unmanaged");
    assert!(builder.build(BuildMode::Incremental).is_err());
    assert_eq!(p.join("dist").canonicalize().unwrap(), active);
    assert_eq!(
        fs::read_to_string(active.join("index.html")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read(p.join(".next-rust/manifest.json")).unwrap(),
        manifest
    );

    let abandoned = p.join(".next-rust/generations/gen-abandoned");
    write(&abandoned, "lease", "");
    write(&abandoned, "dist/index.html", "partial");
    let empty = p.join(".next-rust/generations/gen-empty");
    fs::create_dir(&empty).unwrap();
    fs::remove_dir_all(p.join("dist/conflict")).unwrap();
    // Simulate interruption after the commit but before the compatibility
    // manifest link was maintained.
    fs::remove_file(p.join(".next-rust/manifest.json")).unwrap();
    let report = Builder::new(p).build(BuildMode::Incremental).unwrap();
    assert_eq!(report.pages.built, 1);
    assert_eq!(
        fs::read_to_string(p.join("dist/index.html")).unwrap(),
        "changed"
    );
    assert_eq!(
        fs::read_to_string(p.join("dist/conflict")).unwrap(),
        "asset"
    );
    assert!(!abandoned.exists());
    assert!(!empty.exists());
    assert!(p.join(".next-rust/manifest.json").is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_static_requests_pin_complete_snapshots_during_successive_builds() {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tisser::server;
    use tower::ServiceExt;

    let root = tempdir().unwrap();
    let p = root.path();
    write(p, "app/page.html", "one");
    let builder = Builder::new(p);
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let router = server::with_static_files(Router::new(), p.join("dist"));
    let done = Arc::new(AtomicBool::new(false));
    let reader_done = done.clone();
    let reader = tokio::spawn(async move {
        let mut reads = 0;
        while !reader_done.load(Ordering::SeqCst) || reads < 20 {
            let response = router
                .clone()
                .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert!(body.as_ref() == b"one" || body.as_ref() == b"two");
            reads += 1;
            tokio::task::yield_now().await;
        }
    });
    for i in 0..12 {
        write(p, "app/page.html", if i % 2 == 0 { "two" } else { "one" });
        builder.rebuild(BuildMode::Incremental).await.unwrap();
    }
    done.store(true, Ordering::SeqCst);
    reader.await.unwrap();
}

#[tokio::test]
async fn paused_native_request_keeps_its_body_and_etag_after_two_publications() {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
        response::Response,
    };
    use std::{sync::Mutex, time::Duration};
    use tisser::server;
    use tokio::{sync::oneshot, time::timeout};
    use tower::ServiceExt;

    let root = tempdir().unwrap();
    let p = root.path();
    let deadline = Duration::from_secs(10);
    write(p, "tisser.toml", "[cache]\nenabled=true\n");
    write(p, "app/page.html", "first edition");
    let (entered, wait_for_request) = oneshot::channel();
    let (resume, wait_to_serve) = oneshot::channel();
    let pause = Mutex::new(Some((entered, wait_to_serve)));
    let builder = Builder::new(p).with_request_middleware(move |request| {
        let pause = request
            .headers()
            .contains_key("x-test-pause")
            .then(|| pause.lock().unwrap().take())
            .flatten();
        async move {
            if let Some((entered, wait_to_serve)) = pause {
                entered.send(()).unwrap();
                wait_to_serve.await.unwrap();
            }
            None::<Response>
        }
    });
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    let app = server::with_site(Router::new(), builder.clone());
    let baseline = app
        .clone()
        .oneshot(Request::new(Body::empty()))
        .await
        .unwrap();
    assert_eq!(baseline.status(), StatusCode::OK);
    let first_etag = baseline.headers()[header::ETAG].clone();
    drop(baseline);

    let paused = tokio::spawn(
        app.clone().oneshot(
            Request::builder()
                .header("x-test-pause", "yes")
                .body(Body::empty())
                .unwrap(),
        ),
    );
    timeout(deadline, wait_for_request)
        .await
        .expect("request entered middleware")
        .unwrap();

    // The first edition is older than the previous generation by the second build.
    for edition in ["second edition", "third edition"] {
        write(p, "app/page.html", edition);
        timeout(deadline, builder.rebuild(BuildMode::Incremental))
            .await
            .expect("rebuild finished while the first request was paused")
            .unwrap();
    }
    let current = app.oneshot(Request::new(Body::empty())).await.unwrap();
    assert_eq!(current.status(), StatusCode::OK);
    assert_ne!(current.headers()[header::ETAG], first_etag);
    assert_eq!(
        to_bytes(current.into_body(), 1024).await.unwrap(),
        "third edition"
    );

    resume.send(()).unwrap();
    let first = timeout(deadline, paused)
        .await
        .expect("paused request finished")
        .unwrap()
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()[header::ETAG], first_etag);
    assert_eq!(
        to_bytes(first.into_body(), 1024).await.unwrap(),
        "first edition"
    );
}

#[test]
fn optional_generation_snapshots_preserve_dist_rollback_and_leases() {
    let root = tempdir().unwrap();
    let p = root.path();
    write(
        p,
        "tisser.toml",
        "[cache]\ngeneration_snapshots=true\nincremental_index=true",
    );
    write(p, "app/page.html", "one");
    write(p, "app/old/page.html", "old");
    write(p, "public/shared.txt", "shared");
    write(p, "dist/unmanaged.txt", "unmanaged");
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    let first = p.join("dist").canonicalize().unwrap();
    let lease = fs::File::open(first.parent().unwrap().join("lease")).unwrap();
    lease.lock_shared().unwrap();
    write(p, "app/page.html", "two");
    fs::remove_file(p.join("app/old/page.html")).unwrap();
    write(p, "app/new/page.html", "new");
    let report = builder.build(BuildMode::Incremental).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if fs::metadata(&first).unwrap().ino() == 256
            && rustix::fs::statfs(&first).is_ok_and(|s| s.f_type as u64 == 0x9123683e)
        {
            assert!(report.publication.as_ref().unwrap().snapshot);
        }
    }
    assert_eq!(fs::read_to_string(first.join("index.html")).unwrap(), "one");
    assert!(first.join("old/index.html").exists());
    assert!(!p.join("dist/old/index.html").exists());
    assert!(p.join("dist/new/index.html").is_file());
    write(p, "dist/shared.txt", "edited");
    assert_eq!(
        fs::read_to_string(first.join("shared.txt")).unwrap(),
        "shared"
    );
    write(p, "app/page.html", "three");
    builder.build(BuildMode::Incremental).unwrap();
    assert!(first.is_dir(), "leased generation was reclaimed");
    drop(lease);
    write(p, "app/page.html", "four");
    builder.build(BuildMode::Incremental).unwrap();
    assert!(!first.exists());
    assert_eq!(
        fs::read_to_string(p.join("dist/shared.txt")).unwrap(),
        "shared"
    );
    assert_eq!(
        fs::read_to_string(p.join("dist/unmanaged.txt")).unwrap(),
        "unmanaged"
    );
    assert_eq!(
        fs::read_to_string(previous(p).join("dist/index.html")).unwrap(),
        "three"
    );
}
