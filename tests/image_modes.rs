use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tisser::{
    build::{BuildMode, Builder},
    config::{Config, ImageMode},
    server,
};
use tower::ServiceExt;
fn write(root: &Path, name: &str, data: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}
fn image_file(root: &Path, name: &str, seed: u8) {
    let p = root.join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    image::RgbImage::from_fn(120, 80, |x, y| {
        image::Rgb([seed.wrapping_add(x as u8), y as u8, 42])
    })
    .save(p)
    .unwrap();
}
fn inventory(root: &Path, source: &str) -> Vec<(String, bool, u32)> {
    let m: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(".next-rust/manifest.json")).unwrap()).unwrap();
    m["image_catalog"][source]["variants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                format!("/{}", v["path"].as_str().unwrap()),
                v["deferred"].as_bool().unwrap(),
                v["width"].as_u64().unwrap() as u32,
            )
        })
        .collect()
}
fn cache_files(root: &Path) -> Vec<PathBuf> {
    let dir = root.join(".next-rust/runtime-images");
    fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect()
        })
        .unwrap_or_default()
}
async fn get(
    app: &Router,
    uri: &str,
    method: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, 16 * 1024 * 1024).await.unwrap().to_vec(),
    )
}
fn fixture() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    write(t.path(), "app/page.html", r#"{{ image('/a.png','A') }}"#);
    write(t.path(), "app/b/page.html", r#"{{ image('/b.png','B') }}"#);
    image_file(t.path(), "public/a.png", 1);
    image_file(t.path(), "public/b.png", 2);
    t
}
#[test]
fn optional_compression_and_hybrid_defaults_and_full_static_mode() {
    let t = fixture();
    let p = t.path();
    let defaults = Config::load(p).unwrap();
    assert!(!defaults.compression.enabled);
    assert!(!defaults.images.enabled);
    assert_eq!(defaults.images.mode, ImageMode::Hybrid);
    write(
        p,
        "next-rust.toml",
        "[images]\nenabled=true\nwidths=[30,60,90]\n",
    );
    let builder = Builder::new(p);
    let report = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!((report.images.built, report.deferred_images), (2, 4));
    let initial = inventory(p, "a.png");
    assert_eq!(
        initial
            .iter()
            .filter(|v| !v.1)
            .map(|v| v.2)
            .collect::<Vec<_>>(),
        [90]
    );
    assert!(
        fs::read_to_string(p.join("dist/index.html"))
            .unwrap()
            .contains(&initial[0].0)
    );
    write(
        p,
        "next-rust.toml",
        "[images]\nenabled=true\nmode='build-time'\nwidths=[30,60,90]",
    );
    let static_build = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            static_build.images.built,
            static_build.images.reused,
            static_build.deferred_images
        ),
        (4, 2, 0)
    );
    assert_eq!(
        static_build.pages.built, 0,
        "delivery mode alone does not change the image URLs"
    );
    for (url, deferred, _) in inventory(p, "a.png") {
        assert!(!deferred);
        assert!(p.join("dist").join(url.trim_start_matches('/')).is_file());
    }
    write(
        p,
        "next-rust.toml",
        "[images]\nenabled=true\nmode='on-demand'\nwidths=[30,60,90]\n[images.overrides.'b.png']\nmode='hybrid'\nprebuild_widths=[30]",
    );
    let hybrid = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            hybrid.images.built,
            hybrid.images.reused,
            hybrid.images.removed,
            hybrid.deferred_images
        ),
        (0, 1, 5, 5)
    );
    assert_eq!(
        inventory(p, "b.png")
            .iter()
            .filter(|v| !v.1)
            .map(|v| v.2)
            .collect::<Vec<_>>(),
        [30]
    );
}
#[tokio::test]
async fn lazy_generation_is_persistent_and_exact_width_only_and_cleans_removed_sources() {
    let t = fixture();
    let p = t.path();
    let cfg = "[cache]\nenabled=true\nretain_immutable_seconds=604800\n[images]\nenabled=true\nmode='on-demand'\nwidths=[30,60]\nformats=['webp']\n";
    write(p, "next-rust.toml", cfg);
    let b = Builder::new(p);
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!((r.images.built, r.deferred_images), (0, 4));
    let (a, _, w) = inventory(p, "a.png")[0].clone();
    let (other, _, _) = inventory(p, "b.png")[0].clone();
    assert!(!p.join("dist").join(a.trim_start_matches('/')).exists());
    assert!(cache_files(p).is_empty());
    let app = server::with_site(Router::new(), b.clone());
    let (first, second) = tokio::join!(get(&app, &a, "GET", &[]), get(&app, &a, "GET", &[]));
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(second.0, StatusCode::OK);
    assert_eq!(first.2, second.2);
    assert_eq!(first.1[header::CONTENT_TYPE], "image/webp");
    assert_eq!(image::load_from_memory(&first.2).unwrap().width(), w);
    assert_eq!(cache_files(p).len(), 1);
    let hit = get(&app, &a, "GET", &[]).await;
    assert_eq!(hit.1["x-next-rust-image-cache"], "HIT");
    let tag = hit.1[header::ETAG].to_str().unwrap();
    assert_eq!(
        get(&app, &a, "GET", &[("if-none-match", tag)]).await.0,
        StatusCode::NOT_MODIFIED
    );
    assert!(get(&app, &a, "HEAD", &[]).await.2.is_empty());
    let redirect = get(
        &app,
        &format!("/_next-rust/image?src=/a.png&width={w}&format=webp"),
        "GET",
        &[],
    )
    .await;
    assert_eq!(redirect.0, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redirect.1[header::LOCATION], a);
    assert_eq!(
        get(
            &app,
            "/_next-rust/image?src=/a.png&width=31&format=webp",
            "GET",
            &[]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    // Restart runtime against the manifest and disk cache; no rebuild required.
    let restarted = Builder::new(p);
    restarted.load_runtime().unwrap();
    let new_app = server::with_site(Router::new(), restarted.clone());
    assert_eq!(
        get(&new_app, &a, "GET", &[]).await.1["x-next-rust-image-cache"],
        "HIT"
    );
    assert_eq!(get(&new_app, &other, "GET", &[]).await.0, StatusCode::OK);
    assert_eq!(cache_files(p).len(), 2);
    image_file(p, "public/a.png", 33);
    let r = restarted.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.runtime_images_removed, 1);
    assert_eq!(r.pages.built, 1);
    assert_eq!(get(&new_app, &a, "GET", &[]).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&new_app, &other, "GET", &[]).await.1["x-next-rust-image-cache"],
        "HIT"
    );
    assert_eq!(cache_files(p).len(), 1);
    let new_a = inventory(p, "a.png")[0].0.clone();
    assert_ne!(a, new_a);
    assert_eq!(get(&new_app, &new_a, "GET", &[]).await.0, StatusCode::OK);
}
#[tokio::test]
async fn disk_limits_evict_lru_and_zero_disables_persistence() {
    let t = fixture();
    let p = t.path();
    let cfg = "[images]\nenabled=true\nmode='on-demand'\nwidths=[30,60]\ncache_max_entries=2\ncache_max_bytes=1048576";
    write(p, "next-rust.toml", cfg);
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    let a = inventory(p, "a.png");
    let c = inventory(p, "b.png");
    for path in [&a[0].0, &a[1].0, &a[0].0, &c[0].0] {
        assert_eq!(get(&app, path, "GET", &[]).await.0, StatusCode::OK);
    }
    assert_eq!(cache_files(p).len(), 2);
    assert_eq!(
        get(&app, &a[0].0, "GET", &[]).await.1["x-next-rust-image-cache"],
        "HIT"
    );
    assert_eq!(
        get(&app, &a[1].0, "GET", &[]).await.1["x-next-rust-image-cache"],
        "MISS"
    );
    write(
        p,
        "next-rust.toml",
        &cfg.replace("cache_max_bytes=1048576", "cache_max_bytes=1"),
    );
    b.build(BuildMode::Incremental).unwrap();
    assert!(cache_files(p).is_empty());
    assert_eq!(get(&app, &a[0].0, "GET", &[]).await.0, StatusCode::OK);
    assert!(cache_files(p).is_empty());
    write(
        p,
        "next-rust.toml",
        &cfg.replace("cache_max_bytes=1048576", "cache_max_bytes=0"),
    );
    b.build(BuildMode::Incremental).unwrap();
    assert_eq!(get(&app, &a[0].0, "GET", &[]).await.0, StatusCode::OK);
    assert!(cache_files(p).is_empty());
}
#[test]
fn stale_prebuilt_images_removed_even_with_immutable_retention() {
    let t = fixture();
    let p = t.path();
    write(
        p,
        "next-rust.toml",
        "[cache]\nenabled=true\nretain_immutable_seconds=604800\n[images]\nenabled=true\nmode='build-time'\nwidths=[30,60]",
    );
    write(p, "public/site.css", "body{color:red}");
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let previous = inventory(p, "a.png");
    image_file(p, "public/a.png", 99);
    write(p, "public/site.css", "body{color:blue}");
    let r = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(r.images.removed, 2);
    for (old, _, _) in previous {
        assert!(!p.join("dist").join(old.trim_start_matches('/')).exists());
    }
    assert!(
        r.retained_assets >= 1,
        "ordinary immutable assets retain their prior policy"
    );
    assert!(p.join("dist/a.png").exists());
}

#[tokio::test]
async fn runtime_cache_repairs_corruption_and_never_encodes_unpublished_source() {
    let t = fixture();
    let p = t.path();
    write(
        p,
        "next-rust.toml",
        "[images]\nenabled=true\nmode='on-demand'\nwidths=[30,60]",
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    let urls = inventory(p, "a.png");
    let first = get(&app, &urls[0].0, "GET", &[]).await;
    assert_eq!(first.0, StatusCode::OK);
    let stats = b.image_cache_stats();
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.bytes, first.2.len() as u64);
    fs::write(&cache_files(p)[0], b"damaged cache fixture").unwrap();
    let repaired = get(&app, &urls[0].0, "GET", &[]).await;
    assert_eq!(repaired.2, first.2);
    assert_eq!(repaired.1["x-next-rust-image-cache"], "MISS");
    // A manually edited published original cannot produce an older versioned URL.
    image_file(p, "dist/a.png", 88);
    let fallback = get(&app, &urls[1].0, "GET", &[]).await;
    assert_eq!(fallback.0, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(fallback.1[header::CACHE_CONTROL], "no-store");
    assert_eq!(b.image_cache_stats().entries, 1);
    // Removing the selected public source cleans both pre-existing cache data and inventory.
    fs::remove_file(p.join("public/a.png")).unwrap();
    let report = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(report.runtime_images_removed, 1);
    assert_eq!(
        get(&app, &urls[0].0, "GET", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_distinct_encodes_are_bounded_and_rebuild_detaches_old_variant() {
    let t = fixture();
    let p = t.path();
    let pixels = image::RgbImage::from_fn(2000, 1500, |x, y| {
        image::Rgb([x as u8, y as u8, (x + y) as u8])
    });
    pixels.save(p.join("public/a.png")).unwrap();
    write(
        p,
        "next-rust.toml",
        "[images]\nenabled=true\nmode='on-demand'\nwidths=[640]\nruntime_max_concurrent=1",
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let app = server::with_site(Router::new(), b.clone());
    let old = inventory(p, "a.png")[0].0.clone();
    let other = inventory(p, "b.png")[0].0.clone();
    let worker_app = app.clone();
    let old_job = old.clone();
    let pending = tokio::spawn(async move { get(&worker_app, &old_job, "GET", &[]).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while b.image_cache_stats().in_flight == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("encode started");
    // One large decode owns the only generation slot.
    let overflow = get(&app, &other, "GET", &[]).await;
    assert_eq!(overflow.0, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(overflow.1[header::LOCATION], "/b.png");
    fs::remove_file(p.join("public/a.png")).unwrap();
    b.rebuild(BuildMode::Incremental).await.unwrap();
    let old_response = pending.await.unwrap();
    assert_eq!(
        old_response.0,
        StatusCode::OK,
        "the in-flight request is pinned to its generation"
    );
    assert_eq!(get(&app, &old, "GET", &[]).await.0, StatusCode::NOT_FOUND);
    assert!(
        cache_files(p).is_empty(),
        "removed variant cannot reappear after publication"
    );
    assert_eq!(b.image_cache_stats().in_flight, 0);
}

#[test]
fn no_build_rejects_changed_deferred_inventory_but_accepts_new_cache_limits() {
    let t = fixture();
    let p = t.path();
    let cfg = "[images]\nenabled=true\nmode='hybrid'\nwidths=[30,60,90]\nprebuild_widths=[60]\nformats=['webp']\n";
    write(p, "next-rust.toml", cfg);
    Builder::new(p).build(BuildMode::Incremental).unwrap();
    for changed in [
        cfg.replace("widths=[30,60,90]", "widths=[30,60]"),
        cfg.replace("formats=['webp']", "formats=['png']"),
        cfg.replace("prebuild_widths=[60]", "prebuild_widths=[30]"),
        cfg.replace("mode='hybrid'", "mode='on-demand'"),
        format!("{cfg}quality=60"),
    ] {
        write(p, "next-rust.toml", &changed);
        let err = Builder::new(p).load_runtime().unwrap_err();
        assert!(format!("{err:#}").contains("rebuild site"), "{err:#}");
    }
    write(p, "next-rust.toml", &format!("{cfg}cache_max_bytes=1024"));
    Builder::new(p).load_runtime().unwrap();
}

#[test]
fn blurred_placeholders_are_independent_prebuilt_and_removed_when_disabled() {
    let t = fixture();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[images]\nenabled=true\nmode='hybrid'\nwidths=[40,80]\nplaceholder=true\n[images.overrides.'b.png']\nplaceholder=false\n",
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let manifest = || {
        serde_json::from_slice::<serde_json::Value>(
            &fs::read(p.join(".next-rust/manifest.json")).unwrap(),
        )
        .unwrap()
    };
    let first = manifest();
    let placeholder = first["image_catalog"]["a.png"]["placeholder"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let css = placeholder.replace(".webp", ".css");
    assert!(first["image_catalog"]["b.png"]["placeholder"].is_null());
    let tiny = image::open(p.join("dist").join(&placeholder)).unwrap();
    assert_eq!(tiny.width(), 16);
    assert!(tiny.height() <= 16);
    let html = fs::read_to_string(p.join("dist/index.html")).unwrap();
    assert!(html.contains("tiss-blur-") && html.contains(&css) && html.contains("srcset="));
    assert!(
        fs::read_to_string(p.join("dist").join(&css))
            .unwrap()
            .contains(&placeholder)
    );
    assert_eq!(b.build(BuildMode::Incremental).unwrap().images.built, 0);
    image_file(p, "public/a.png", 99);
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.pages.built, 1);
    assert_ne!(
        manifest()["image_catalog"]["a.png"]["placeholder"]["path"],
        placeholder
    );
    assert!(!p.join("dist").join(&placeholder).exists());
    assert!(!p.join("dist").join(&css).exists());
    let second = manifest();
    let previous = second["image_catalog"]["a.png"]["placeholder"]["path"]
        .as_str()
        .unwrap();
    write(
        p,
        "tisser.toml",
        "[images]\nenabled=true\nmode='hybrid'\nwidths=[40,80]\nplaceholder=false\n",
    );
    let disabled = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(disabled.pages.built, 1);
    assert!(!p.join("dist").join(previous).exists());
    assert!(
        !fs::read_to_string(p.join("dist/index.html"))
            .unwrap()
            .contains("tiss-blur-")
    );
}

#[test]
fn jpeg_placeholder_has_separate_bytes_and_stylesheet_from_the_responsive_variant() {
    let t = fixture();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[images]\nenabled=true\nwidths=[16,32]\nprebuild_widths=[16]\nformats=['jpeg']\nplaceholder=true\nplaceholder_format='jpeg'\n",
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(p.join(".next-rust/manifest.json")).unwrap()).unwrap();
    let image = &manifest["image_catalog"]["a.png"];
    let preview = &image["placeholder"];
    let path = preview["path"].as_str().unwrap();
    let responsive = image["variants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|variant| variant["width"] == preview["width"])
        .unwrap();
    let responsive_path = responsive["path"].as_str().unwrap();
    assert_eq!(preview["height"], responsive["height"]);
    assert!(path.ends_with(".jpg"));
    assert_ne!(path, responsive_path);
    let preview_bytes = fs::read(p.join("dist").join(path)).unwrap();
    let responsive_bytes = fs::read(p.join("dist").join(responsive_path)).unwrap();
    assert_eq!(
        image::guess_format(&preview_bytes).unwrap(),
        image::ImageFormat::Jpeg
    );
    assert_ne!(preview_bytes, responsive_bytes);
    let css = Path::new(path).with_extension("css");
    let html = fs::read_to_string(p.join("dist/index.html")).unwrap();
    assert!(html.contains(css.to_str().unwrap()));
    assert!(
        fs::read_to_string(p.join("dist").join(css))
            .unwrap()
            .contains(path)
    );
}

#[test]
fn gif_placeholders_preserve_animation_and_transparency() {
    use gif::{DisposalMethod, Frame};
    use std::borrow::Cow;

    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    let frame = |width, height, color, dispose, transparent| Frame {
        width,
        height,
        dispose,
        transparent,
        buffer: Cow::Owned(vec![color; usize::from(width) * usize::from(height)]),
        ..Frame::default()
    };
    let opaque = |color| frame(32, 24, color, DisposalMethod::Keep, None);
    let delta = || {
        let mut f = frame(12, 10, 1, DisposalMethod::Keep, Some(2));
        f.buffer.to_mut()[0] = 2;
        f
    };
    let gif = |name: &str, frames: Vec<Frame<'static>>| {
        let mut bytes = Vec::new();
        {
            let mut encoder =
                gif::Encoder::new(&mut bytes, 32, 24, &[240, 0, 0, 0, 240, 0, 0, 0, 240]).unwrap();
            encoder.set_repeat(gif::Repeat::Infinite).unwrap();
            for frame in frames {
                encoder.write_frame(&frame).unwrap();
            }
        }
        fs::create_dir_all(p.join("public")).unwrap();
        fs::write(p.join("public").join(name), bytes).unwrap();
    };
    gif("opaque.gif", vec![opaque(0), opaque(1)]);
    // A transparent delta over retained opaque pixels does not reveal the preview.
    gif("delta.gif", vec![opaque(0), delta()]);
    gif("still.gif", vec![opaque(0)]);
    gif("disabled.gif", vec![opaque(0), opaque(1)]);
    gif(
        "transparent.gif",
        vec![frame(32, 24, 2, DisposalMethod::Keep, Some(2)), opaque(1)],
    );
    gif("partial-first.gif", vec![delta(), opaque(0)]);
    for (name, disposal) in [
        ("background.gif", DisposalMethod::Background),
        ("previous.gif", DisposalMethod::Previous),
    ] {
        gif(name, vec![frame(32, 24, 0, disposal, None), delta()]);
    }
    let config = "[images]\nenabled=true\nauto=true\nmode='on-demand'\nwidths=[16,32]\nplaceholder=true\n[images.overrides.'disabled.gif']\nplaceholder=false\n";
    write(p, "tisser.toml", config);
    write(
        p,
        "app/page.html",
        r#"{{ image('/opaque.gif','Animation') }}<img src="/delta.gif" alt="Delta" loading="eager"><img src="/still.gif" alt="Still">"#,
    );
    let builder = Builder::new(p);
    builder.build(BuildMode::Incremental).unwrap();
    let manifest = || {
        serde_json::from_slice::<serde_json::Value>(
            &fs::read(p.join(".next-rust/manifest.json")).unwrap(),
        )
        .unwrap()
    };
    let first = manifest();
    let catalog = &first["image_catalog"];
    let html = fs::read_to_string(p.join("dist/index.html")).unwrap();
    for name in ["opaque.gif", "delta.gif", "still.gif"] {
        let info = &catalog[name];
        let preview = info["placeholder"]["path"].as_str().expect(name);
        assert_eq!(info["placeholder"]["deferred"], false);
        let decoded = image::open(p.join("dist").join(preview))
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (16, 12));
        // The first displayed frame is red; later green frames must not flatten
        // the original animation or change which still is used for the preview.
        assert!(decoded.pixels().all(|pixel| pixel.0 == [240, 0, 0, 255]));
        assert_eq!(html.matches(&preview.replace(".webp", ".css")).count(), 1);
        assert!(
            fs::read_to_string(p.join("dist").join(preview.replace(".webp", ".css")))
                .unwrap()
                .contains(preview)
        );
    }
    for name in [
        "opaque.gif",
        "delta.gif",
        "disabled.gif",
        "transparent.gif",
        "partial-first.gif",
        "background.gif",
        "previous.gif",
    ] {
        assert_eq!(catalog[name]["animated"], true, "{name}");
        assert_eq!(
            catalog[name]["variants"].as_array().unwrap().len(),
            0,
            "{name}"
        );
        assert_eq!(
            fs::read(p.join("dist").join(name)).unwrap(),
            fs::read(p.join("public").join(name)).unwrap(),
            "{name}"
        );
    }
    for name in [
        "disabled.gif",
        "transparent.gif",
        "partial-first.gif",
        "background.gif",
        "previous.gif",
    ] {
        assert!(catalog[name]["placeholder"].is_null(), "{name}");
    }
    assert!(html.contains("src=\"/opaque.gif\"") && html.contains("src=\"/delta.gif\""));
    assert_eq!(
        builder.build(BuildMode::Incremental).unwrap().images.built,
        0
    );
    let old_path = catalog["opaque.gif"]["placeholder"]["path"]
        .as_str()
        .unwrap();
    gif("opaque.gif", vec![opaque(1), opaque(0)]);
    builder.build(BuildMode::Incremental).unwrap();
    assert_ne!(
        manifest()["image_catalog"]["opaque.gif"]["placeholder"]["path"],
        old_path
    );
    assert!(!p.join("dist").join(old_path).exists());
    assert!(
        !p.join("dist")
            .join(old_path.replace(".webp", ".css"))
            .exists()
    );
    write(
        p,
        "tisser.toml",
        &config.replace("placeholder=true", "placeholder=false"),
    );
    builder.build(BuildMode::Incremental).unwrap();
    assert!(manifest()["image_catalog"]["opaque.gif"]["placeholder"].is_null());
    assert!(
        !fs::read_to_string(p.join("dist/index.html"))
            .unwrap()
            .contains("tiss-blur-")
    );
}

#[test]
fn extra_decoders_orientation_and_wide_gamut_icc_normalize_variants() {
    use image::{ImageEncoder, codecs::png::PngEncoder};
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        "[images]\nenabled=true\nmode='build-time'\nwidths=[100]\nformats=['webp']\n",
    );
    write(
        p,
        "app/page.html",
        r#"{{ image('/orient.png','Rotated') }}{{ image('/color.png','P3') }}{{ image('/extra.bmp','BMP') }}{{ image('/extra.qoi','QOI') }}{{ image('/extra.tiff','TIFF') }}"#,
    );
    fs::create_dir_all(p.join("public")).unwrap();
    let pixels = image::RgbImage::from_fn(6, 4, |x, _| {
        if x < 3 {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([0, 0, 255])
        }
    });
    let mut encoder = PngEncoder::new(fs::File::create(p.join("public/orient.png")).unwrap());
    // TIFF IFD entry 0x0112, SHORT 1, orientation 6 (rotate 90°).
    encoder
        .set_exif_metadata(vec![
            0x49, 0x49, 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
        ])
        .unwrap();
    encoder
        .write_image(pixels.as_raw(), 6, 4, image::ExtendedColorType::Rgb8)
        .unwrap();
    let mut encoder = PngEncoder::new(fs::File::create(p.join("public/color.png")).unwrap());
    encoder
        .set_icc_profile(moxcms::ColorProfile::new_display_p3().encode().unwrap())
        .unwrap();
    encoder
        .write_image(&[180, 100, 80], 1, 1, image::ExtendedColorType::Rgb8)
        .unwrap();
    for ext in ["bmp", "qoi", "tiff"] {
        pixels.save(p.join(format!("public/extra.{ext}"))).unwrap();
    }
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(p.join(".next-rust/manifest.json")).unwrap()).unwrap();
    let variant = |name: &str| {
        let path = manifest["image_catalog"][name]["variants"][0]["path"]
            .as_str()
            .unwrap();
        image::open(p.join("dist").join(path)).unwrap().to_rgb8()
    };
    let rotated = variant("orient.png");
    assert_eq!((rotated.width(), rotated.height()), (4, 6));
    assert_eq!(rotated.get_pixel(0, 0).0, [255, 0, 0]);
    assert_eq!(rotated.get_pixel(0, 5).0, [0, 0, 255]);
    let converted = variant("color.png").get_pixel(0, 0).0;
    assert!(
        converted[0] > 180 && converted[1] < 100 && converted[2] < 80,
        "P3 converted to {converted:?}"
    );
    for ext in ["bmp", "qoi", "tiff"] {
        assert_eq!(variant(&format!("extra.{ext}")), pixels);
    }
}

#[test]
fn optional_lossy_webp_uses_versioned_quality_and_real_lossy_encoding() {
    if !std::process::Command::new("cwebp")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("lossy WebP test requires optional cwebp");
        return;
    }
    let t = fixture();
    let p = t.path();
    let config = |quality| {
        format!(
            "[images]\nenabled=true\nmode='build-time'\nwidths=[80]\nformats=['webp']\nwebp_lossy=true\nquality={quality}\n"
        )
    };
    write(p, "tisser.toml", &config(65));
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let first = inventory(p, "a.png")[0].0.clone();
    let bytes = fs::read(p.join("dist").join(first.trim_start_matches('/'))).unwrap();
    assert!(bytes.windows(4).any(|bytes| bytes == b"VP8 "));
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 80);
    assert_eq!(b.build(BuildMode::Incremental).unwrap().images.built, 0);
    write(p, "tisser.toml", &config(85));
    assert_eq!(b.build(BuildMode::Incremental).unwrap().images.built, 2);
    assert_ne!(inventory(p, "a.png")[0].0, first);
}
