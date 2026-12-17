use std::{fs, path::Path, time::Duration};
use tisser::{
    build::{BuildMode, Builder},
    dev::DevWatcher,
};

async fn wait_for_file(path: &Path, expected: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fs::read_to_string(path).is_ok_and(|s| s == expected) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("watcher did not publish updated output");
}

#[tokio::test]
async fn dev_watches_new_pages_and_edits() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("page.html"), "home").unwrap();
    let watcher = DevWatcher::new(dir.path()).unwrap();
    let builder = Builder::new(dir.path());
    builder.build(BuildMode::Incremental).unwrap();
    let original = fs::metadata(dir.path().join("dist/index.html"))
        .unwrap()
        .modified()
        .unwrap();
    let task = tokio::spawn(watcher.run());
    fs::create_dir(app.join("new")).unwrap();
    fs::write(app.join("new/page.html"), "new page").unwrap();
    wait_for_file(&dir.path().join("dist/new/index.html"), "new page").await;
    fs::write(app.join("new/page.html"), "edited page").unwrap();
    wait_for_file(&dir.path().join("dist/new/index.html"), "edited page").await;
    assert_eq!(
        fs::metadata(dir.path().join("dist/index.html"))
            .unwrap()
            .modified()
            .unwrap(),
        original
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn dev_reloads_optional_config_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("app")).unwrap();
    fs::write(
        dir.path().join("app/page.html"),
        "<html><head></head><body>Home</body></html>",
    )
    .unwrap();
    fs::write(dir.path().join("sitemap.toml"), "mode='opt-out'\n").unwrap();
    let builder = Builder::new(dir.path());
    let watcher = DevWatcher::from_builder(builder.clone()).unwrap();
    builder.build(BuildMode::Incremental).unwrap();
    let task = tokio::spawn(watcher.run());
    fs::write(
        dir.path().join("next-rust.toml"),
        "[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\n",
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fs::read_to_string(dir.path().join("dist/sitemap.xml"))
                .is_ok_and(|s| s.contains("https://example.test/"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("config state was not applied");
    fs::remove_file(dir.path().join("next-rust.toml")).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while dir.path().join("dist/sitemap.xml").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("config deletion was not applied");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn dev_watches_sitemap_policy_without_rebuilding_pages() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("app")).unwrap();
    fs::write(dir.path().join("app/page.html"), "Home").unwrap();
    fs::write(
        dir.path().join("next-rust.toml"),
        "[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\n",
    )
    .unwrap();
    let builder = Builder::new(dir.path());
    let watcher = DevWatcher::from_builder(builder.clone()).unwrap();
    builder.build(BuildMode::Incremental).unwrap();
    let mtime = fs::metadata(dir.path().join("dist/index.html"))
        .unwrap()
        .modified()
        .unwrap();
    let task = tokio::spawn(watcher.run());
    fs::write(dir.path().join("sitemap.toml"), "include=['/']\n").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fs::read_to_string(dir.path().join("dist/sitemap.xml"))
            .is_ok_and(|s| s.contains("<loc>https://example.test/</loc>"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("watcher did not include page");
    fs::remove_file(dir.path().join("sitemap.toml")).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while fs::read_to_string(dir.path().join("dist/sitemap.xml"))
            .is_ok_and(|s| s.contains("<loc>https://example.test/</loc>"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("watcher did not restore safe default");
    assert_eq!(
        fs::metadata(dir.path().join("dist/index.html"))
            .unwrap()
            .modified()
            .unwrap(),
        mtime
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[cfg(feature = "javascript")]
#[tokio::test]
async fn dev_tracks_changes_to_the_configured_frontend_directory() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fs::create_dir_all(root.join("app")).unwrap();
    fs::create_dir_all(root.join("browser-a")).unwrap();
    fs::create_dir_all(root.join("browser-b")).unwrap();
    fs::write(
        root.join("app/page.html"),
        r#"<script type="module" src="/app.js"></script>"#,
    )
    .unwrap();
    fs::write(
        root.join("browser-a/app.ts"),
        "document.body.textContent='first';",
    )
    .unwrap();
    fs::write(
        root.join("browser-b/app.ts"),
        "document.body.textContent='second';",
    )
    .unwrap();
    let builder = Builder::new(root);
    builder.build(BuildMode::Incremental).unwrap();
    let task = tokio::spawn(DevWatcher::from_builder(builder).unwrap().run());
    let config = |dir| {
        format!(
            "[javascript]\nenabled=true\nsource_dir='{dir}'\n[javascript.entries]\n'app.js'='app.ts'"
        )
    };
    async fn wait_chunk(root: &Path, text: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                // The alias references the currently published chunk.
                if let Ok(alias) = fs::read_to_string(root.join("dist/app.js"))
                    && let Some(path) = alias.split('\'').nth(1)
                    && fs::read_to_string(root.join("dist").join(path.trim_start_matches('/')))
                        .is_ok_and(|s| s.contains(text))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("frontend change was not rebuilt");
    }
    fs::write(root.join("next-rust.toml"), config("browser-a")).unwrap();
    wait_chunk(root, "first").await;
    fs::write(
        root.join("browser-a/app.ts"),
        "document.body.textContent='first edited';",
    )
    .unwrap();
    wait_chunk(root, "first edited").await;
    fs::write(root.join("next-rust.toml"), config("browser-b")).unwrap();
    wait_chunk(root, "second").await;
    fs::write(
        root.join("browser-b/app.ts"),
        "document.body.textContent='second edited';",
    )
    .unwrap();
    wait_chunk(root, "second edited").await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}
