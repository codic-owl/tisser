use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};
use tempfile::tempdir;
use tisser::build::{BuildMode, Builder};

#[tokio::test]
async fn backend_rebuilds_share_lifecycle_and_publish_only_changed_pages() {
    let dir = tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let value = Arc::new(Mutex::new("one".to_owned()));
    let before_events = events.clone();
    let content = value.clone();
    let after_events = events.clone();
    let builder = Builder::new(dir.path())
        .before_build(move |ctx| {
            before_events.lock().unwrap().push("before");
            fs::create_dir_all(ctx.root.join("app/about"))?;
            fs::write(
                ctx.root.join("app/page.html"),
                format!("<p>{}</p>", content.lock().unwrap()),
            )?;
            fs::write(ctx.root.join("app/about/page.html"), "<p>About</p>")?;
            Ok(())
        })
        .after_build(move |ctx, report| {
            assert!(ctx.output_dir.join("index.html").is_file());
            assert!(report.pages.built + report.pages.reused >= 2);
            after_events.lock().unwrap().push("after");
            Ok(())
        });
    assert_eq!(
        builder
            .rebuild(BuildMode::Incremental)
            .await
            .unwrap()
            .pages
            .built,
        2
    );
    *value.lock().unwrap() = "two".into();
    let a = builder.clone();
    let b = builder.clone();
    let (a, b) = tokio::join!(
        a.rebuild(BuildMode::Incremental),
        b.rebuild(BuildMode::Incremental)
    );
    assert_eq!(a.unwrap().pages.built + b.unwrap().pages.built, 1);
    assert_eq!(
        fs::read_to_string(dir.path().join("dist/index.html")).unwrap(),
        "<p>two</p>"
    );
    assert_eq!(
        *events.lock().unwrap(),
        ["before", "after", "before", "after", "before", "after"]
    );
}

#[tokio::test]
async fn cancellation_keeps_running_build_serialized_and_before_failures_do_not_publish() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("app")).unwrap();
    fs::write(dir.path().join("app/page.html"), "<p>Good</p>").unwrap();
    let builder = Builder::new(dir.path());
    builder.build(BuildMode::Incremental).unwrap();
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let start_tx = Mutex::new(Some(start_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let configured = builder.clone().before_build(move |_| {
        if let Some(tx) = start_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        release_rx.lock().unwrap().recv()?;
        anyhow::bail!("failure before discovery")
    });
    let running = configured.clone();
    let task = tokio::spawn(async move { running.rebuild(BuildMode::Incremental).await });
    start_rx.await.unwrap();
    task.abort();
    assert!(
        configured
            .try_rebuild(BuildMode::Incremental)
            .await
            .unwrap()
            .is_none()
    );
    release_tx.send(()).unwrap();
    // A separate clone's successful rebuild waits for the cancelled caller's
    // blocking build to release the gate and disk lock.
    let clean = builder.clone();
    assert_eq!(
        clean
            .rebuild(BuildMode::Incremental)
            .await
            .unwrap()
            .pages
            .reused,
        1
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("dist/index.html")).unwrap(),
        "<p>Good</p>"
    );
    let failing = builder
        .clone()
        .after_build(|_, _| anyhow::bail!("post hook failed"));
    fs::write(dir.path().join("app/page.html"), "<p>Published</p>").unwrap();
    let err = failing.rebuild(BuildMode::Incremental).await.unwrap_err();
    assert!(format!("{err:#}").contains("build already published"));
    assert_eq!(
        err.downcast_ref::<tisser::build::PublishedBuildError>()
            .unwrap()
            .report
            .pages
            .built,
        1
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("dist/index.html")).unwrap(),
        "<p>Published</p>"
    );
}

fn write(root: &Path, name: &str, html: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, html).unwrap();
}

#[tokio::test]
async fn failed_async_provider_releases_the_build_lock_for_an_independent_builder() {
    use std::time::Duration;
    use tokio::{sync::oneshot, time::timeout};

    let dir = tempdir().unwrap();
    let root = dir.path();
    let deadline = Duration::from_secs(10);
    let params = "app/books/[slug]/params.json";
    write(root, "app/books/[slug]/page.html", "{{ data.title }}");
    write(
        root,
        params,
        r#"[{"slug":"sample","title":"first edition"}]"#,
    );
    let next_builder = Builder::new(root);
    next_builder.rebuild(BuildMode::Incremental).await.unwrap();
    let published = root.join("dist/books/sample/index.html");
    let generation = root.join("dist").canonicalize().unwrap();

    let (entered, wait_for_provider) = oneshot::channel();
    let (fail, wait_to_fail) = oneshot::channel();
    let provider = Mutex::new(Some((entered, wait_to_fail)));
    let builder = Builder::new(root).with_static_route_params_async("books/[slug]", move || {
        let (entered, wait_to_fail) = provider.lock().unwrap().take().unwrap();
        async move {
            entered.send(()).unwrap();
            wait_to_fail.await?;
            anyhow::bail!("catalog temporarily unavailable")
        }
    });
    let failing = tokio::spawn(async move { builder.rebuild(BuildMode::Incremental).await });
    timeout(deadline, wait_for_provider)
        .await
        .expect("provider started")
        .unwrap();

    let busy = timeout(deadline, next_builder.rebuild(BuildMode::Incremental))
        .await
        .expect("a competing builder returned while the provider was paused")
        .unwrap_err();
    assert!(format!("{busy:#}").contains("site already being built"));

    fail.send(()).unwrap();
    let failed = timeout(deadline, failing)
        .await
        .expect("failed build returned")
        .unwrap()
        .unwrap_err();
    assert!(format!("{failed:#}").contains("catalog temporarily unavailable"));
    assert_eq!(root.join("dist").canonicalize().unwrap(), generation);
    assert_eq!(fs::read_to_string(&published).unwrap(), "first edition");

    write(
        root,
        params,
        r#"[{"slug":"sample","title":"second edition"}]"#,
    );
    let recovered = timeout(deadline, next_builder.rebuild(BuildMode::Incremental))
        .await
        .expect("independent builder recovered after the failed build")
        .unwrap();
    assert_eq!(recovered.pages.built, 1);
    assert_eq!(fs::read_to_string(published).unwrap(), "second edition");
}

#[test]
fn route_groups_have_physical_layouts_and_logical_urls() {
    let dir = tempdir().unwrap();
    write(
        dir.path(),
        "app/(main)/layout.html",
        "<main>{{ content }}</main>",
    );
    write(dir.path(), "app/(main)/page.html", "Home");
    write(
        dir.path(),
        "app/(plain)/plain/layout.html",
        "<article>{{ content }}</article>",
    );
    write(
        dir.path(),
        "app/(plain)/plain/[slug]/page.html",
        "{{ params.slug }}",
    );
    let builder = Builder::new(dir.path()).with_static_params(|pattern| {
        assert_eq!(pattern, "(plain)/plain/[slug]");
        Ok(Some(vec![serde_json::json!({"slug":"book"})]))
    });
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().pages.built,
        2
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("dist/index.html")).unwrap(),
        "<main>Home</main>"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("dist/plain/book/index.html")).unwrap(),
        "<article>book</article>"
    );
    write(dir.path(), "app/(collision)/page.html", "Oops");
    assert!(builder.build(BuildMode::Incremental).is_err());
}
