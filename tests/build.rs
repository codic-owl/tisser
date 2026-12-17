use serde_json::json;
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};
use tisser::build::{BuildMode, Builder, Counts};

struct Site {
    root: TempDir,
    builder: Builder,
}
impl Site {
    fn new() -> Self {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("app")).unwrap();
        let builder = Builder::new(root.path());
        Self { root, builder }
    }
    fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fn remove(&self, path: &str) {
        fs::remove_file(self.root.path().join(path)).unwrap();
    }
    fn output(&self, path: &str) -> String {
        fs::read_to_string(self.builder.output_dir().join(path)).unwrap()
    }
    fn build(&self) -> tisser::build::BuildReport {
        self.builder.build(BuildMode::Incremental).unwrap()
    }
    fn path(&self, path: &str) -> std::path::PathBuf {
        self.root.path().join(path)
    }
}

fn counts(built: usize, reused: usize, removed: usize) -> Counts {
    Counts {
        built,
        reused,
        removed,
    }
}

#[test]
fn folder_routes_and_static_fragments() {
    let site = Site::new();
    site.write("app/layout.html", "<html>ROOT {{ content }}</html>");
    site.write("app/page.html", "<h1>home</h1>");
    site.write(
        "app/shop/layout.html",
        "<section>SHOP {{ content }}</section>",
    );
    site.write("app/shop/items/page.html", "<p>{{ route }}</p>");
    site.write("app/shop/items/fragment.html", "<b>fragment</b>");
    site.write("app/_components/page.html", "private");
    site.write("public/assets/app.css", "body {}\n");
    let first = site.build();
    assert_eq!(first.pages, counts(2, 0, 0));
    assert_eq!(first.fragments, counts(1, 0, 0));
    assert_eq!(first.assets, counts(1, 0, 0));
    assert_eq!(site.output("index.html"), "<html>ROOT <h1>home</h1></html>");
    assert_eq!(
        site.output("shop/items/index.html"),
        "<html>ROOT <section>SHOP <p>&#x2f;shop&#x2f;items&#x2f;</p></section></html>"
    );
    assert_eq!(site.output("shop/items/fragment.html"), "<b>fragment</b>");
    assert_eq!(site.output("assets/app.css"), "body {}\n");
    assert!(!site.path("dist/_components/index.html").exists());
    let unchanged = site.build();
    assert_eq!(unchanged.pages, counts(0, 2, 0));
    assert_eq!(unchanged.fragments, counts(0, 1, 0));
    assert_eq!(unchanged.assets, counts(0, 1, 0));
    site.write("app/shop/items/fragment.html", "<b>new fragment</b>");
    let changed_fragment = site.build();
    assert_eq!(changed_fragment.pages, counts(0, 2, 0));
    assert_eq!(changed_fragment.fragments, counts(1, 0, 0));
    assert_eq!(
        site.output("shop/items/fragment.html"),
        "<b>new fragment</b>"
    );
}

#[test]
fn additions_edits_deletion_and_full_build() {
    let site = Site::new();
    site.write("app/page.html", "home");
    site.write("app/a/page.html", "A");
    site.write("public/style.css", "a{}");
    assert_eq!(site.build().pages, counts(2, 0, 0));
    let home_mtime = fs::metadata(site.path("dist/index.html"))
        .unwrap()
        .modified()
        .unwrap();
    site.write("app/b/page.html", "B");
    assert_eq!(site.build().pages, counts(1, 2, 0));
    assert_eq!(site.output("b/index.html"), "B");
    site.write("app/a/page.html", "new A");
    assert_eq!(site.build().pages, counts(1, 2, 0));
    assert_eq!(site.output("a/index.html"), "new A");
    assert_eq!(
        fs::metadata(site.path("dist/index.html"))
            .unwrap()
            .modified()
            .unwrap(),
        home_mtime
    );
    site.write("public/style.css", "b{}");
    let asset = site.build();
    assert_eq!(asset.pages, counts(0, 3, 0));
    assert_eq!(asset.assets, counts(1, 0, 0));
    site.write("dist/a/keep.txt", "unmanaged");
    site.remove("app/a/page.html");
    site.remove("public/style.css");
    let deleted = site.build();
    assert_eq!(deleted.pages, counts(0, 2, 1));
    assert_eq!(deleted.assets, counts(0, 0, 1));
    assert!(!site.path("dist/a/index.html").exists());
    assert!(!site.path("dist/style.css").exists());
    assert_eq!(site.output("a/keep.txt"), "unmanaged");
    assert_eq!(
        site.builder.build(BuildMode::Full).unwrap().pages,
        counts(2, 0, 0)
    );
}

#[test]
fn layouts_and_includes_only_invalidate_dependents() {
    let site = Site::new();
    site.write("app/layout.html", "<main>{{ content }}</main>");
    site.write("app/page.html", "home");
    site.write("app/docs/a/page.html", "{% include '_parts/card.html' %}");
    site.write(
        "app/docs/b/page.html",
        "B{% include '_parts/optional.html' ignore missing %}",
    );
    site.write("app/_parts/card.html", "<b>card</b>");
    assert_eq!(site.build().pages, counts(3, 0, 0));
    site.write("app/_parts/card.html", "<b>changed card</b>");
    assert_eq!(site.build().pages, counts(1, 2, 0));
    assert!(site.output("docs/a/index.html").contains("changed card"));
    site.write("app/_parts/optional.html", " optional");
    assert_eq!(site.build().pages, counts(1, 2, 0));
    assert!(site.output("docs/b/index.html").contains(" optional"));
    site.remove("app/_parts/optional.html");
    assert_eq!(site.build().pages, counts(1, 2, 0));
    site.write("app/docs/layout.html", "<article>{{ content }}</article>");
    assert_eq!(site.build().pages, counts(2, 1, 0));
    assert_eq!(
        site.output("docs/b/index.html"),
        "<main><article>B</article></main>"
    );
    site.write("app/docs/layout.html", "<aside>{{ content }}</aside>");
    assert_eq!(site.build().pages, counts(2, 1, 0));
    site.remove("app/docs/layout.html");
    assert_eq!(site.build().pages, counts(2, 1, 0));
    site.write("app/layout.html", "<body>{{ content }}</body>");
    assert_eq!(site.build().pages, counts(3, 0, 0));
}

#[test]
fn corrupt_or_missing_outputs_are_repaired() {
    let site = Site::new();
    site.write("app/page.html", "root");
    site.write("app/about/page.html", "about");
    site.write("public/app.js", "console.log('hello')");
    site.build();
    site.write("dist/index.html", "incorrect");
    site.remove("dist/about/index.html");
    site.remove("dist/app.js");
    let repaired = site.build();
    assert_eq!(repaired.pages, counts(2, 0, 0));
    assert_eq!(repaired.assets, counts(1, 0, 0));
    assert_eq!(site.output("index.html"), "root");
    assert_eq!(site.output("about/index.html"), "about");
    assert_eq!(site.output("app.js"), "console.log('hello')");
}

#[test]
fn render_error_preserves_previous_good_outputs() {
    let site = Site::new();
    site.write("app/page.html", "original");
    site.write("app/about/page.html", "about");
    site.build();
    let manifest = fs::read(site.path(".next-rust/manifest.json")).unwrap();
    site.write("app/page.html", "changed");
    site.write("app/about/page.html", "{{ missing }}");
    assert!(site.builder.build(BuildMode::Incremental).is_err());
    assert_eq!(site.output("index.html"), "original");
    assert_eq!(site.output("about/index.html"), "about");
    assert_eq!(
        fs::read(site.path(".next-rust/manifest.json")).unwrap(),
        manifest
    );
    site.write("app/about/page.html", "fixed");
    assert_eq!(site.build().pages, counts(2, 0, 0));
}

#[test]
fn autoescaping_does_not_escape_layout_markup() {
    let site = Site::new();
    site.write("app/layout.html", "<main>{{ content }}</main>");
    site.write("app/page.html", "<p>{{ data.name }}</p>");
    site.write("app/data.json", r#"{"name":"<b>Alice</b>"}"#);
    site.build();
    assert_eq!(
        site.output("index.html"),
        "<main><p>&lt;b&gt;Alice&lt;&#x2f;b&gt;</p></main>"
    );
}

#[test]
fn route_conflicts_fail_before_writing() {
    let site = Site::new();
    site.write("app/page.html", "root");
    site.write("app/shop/a/page.html", "literal A");
    site.write("app/shop/[slug]/page.html", "{{ params.slug }}");
    site.write("app/shop/[slug]/params.json", r#"[{"slug":"a"}]"#);
    let err = site.builder.build(BuildMode::Incremental).unwrap_err();
    assert!(format!("{err:#}").contains("multiple routes/assets"));
    assert!(!site.path("dist/index.html").exists());
    site.write("app/shop/[slug]/params.json", r#"[{"slug":"b"}]"#);
    site.write("public/shop", "file");
    let err = site.builder.build(BuildMode::Incremental).unwrap_err();
    assert!(format!("{err:#}").contains("file/directory collision"));
    assert!(!site.path("dist/index.html").exists());
}

#[test]
fn invalid_parameter_and_output_symlink_are_rejected() {
    let site = Site::new();
    site.write("app/posts/[slug]/page.html", "post");
    site.write(
        "app/posts/[slug]/params.json",
        r#"[{"slug":"not a segment"}]"#,
    );
    assert!(site.builder.build(BuildMode::Incremental).is_err());
    assert!(!site.path("dist/posts").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        site.write("app/posts/[slug]/params.json", r#"[{"slug":"ok"}]"#);
        let outside = tempdir().unwrap();
        symlink(outside.path(), site.path("dist/posts")).unwrap();
        assert!(site.builder.build(BuildMode::Incremental).is_err());
        assert_eq!(outside.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn multiple_dynamic_segments_and_unchanged_rows() {
    let site = Site::new();
    site.write(
        "app/[category]/[slug]/page.html",
        "{{ params.category }}/{{ params.slug }}: {{ data.title }}",
    );
    site.write("app/[category]/[slug]/params.json", r#"[{"category":"docs","slug":"first","title":"First"},{"category":"blog","slug":"second","title":"Second"}]"#);
    assert_eq!(site.build().pages, counts(2, 0, 0));
    assert_eq!(site.output("docs/first/index.html"), "docs/first: First");
    assert_eq!(site.output("blog/second/index.html"), "blog/second: Second");
    site.write("app/[category]/[slug]/params.json", r#"[{"title":"Second","slug":"second","category":"blog"},{"title":"First","slug":"first","category":"docs"}]"#);
    assert_eq!(site.build().pages, counts(0, 2, 0));
}

fn write_rows(site: &Site, rows: &[serde_json::Value]) {
    site.write(
        "app/posts/[slug]/params.json",
        serde_json::to_vec(rows).unwrap(),
    );
}
fn mtime(path: impl AsRef<Path>) -> std::time::SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn ten_thousand_pages_only_render_the_changes() {
    let site = Site::new();
    site.write(
        "app/layout.html",
        "<!doctype html><html><body>{{ content }}</body></html>",
    );
    site.write(
        "app/posts/[slug]/page.html",
        "<h1>{{ data.title }}</h1><p>{{ params.slug }}</p>",
    );
    let mut rows: Vec<_> = (0..10_000)
        .map(|i| json!({"slug": format!("post-{i}"), "title": format!("Post {i}")}))
        .collect();
    write_rows(&site, &rows);
    let cold = site.build();
    println!("10K initial: {cold}");
    assert_eq!(cold.pages, counts(10_000, 0, 0));
    let stable = site.path("dist/posts/post-9999/index.html");
    let stable_mtime = mtime(&stable);
    let cached = site.build();
    println!("10K unchanged: {cached}");
    assert_eq!(cached.pages, counts(0, 10_000, 0));
    rows.push(json!({"slug":"post-10000","title":"Post 10000"}));
    write_rows(&site, &rows);
    let added = site.build();
    println!("10K + one row: {added}");
    assert_eq!(added.pages, counts(1, 10_000, 0));
    assert!(
        site.output("posts/post-10000/index.html")
            .contains("Post 10000")
    );
    rows[100]["title"] = json!("Edited post");
    write_rows(&site, &rows);
    let edited = site.build();
    println!("10K edit one row: {edited}");
    assert_eq!(edited.pages, counts(1, 10_000, 0));
    assert!(
        site.output("posts/post-100/index.html")
            .contains("Edited post")
    );
    site.write("app/new/page.html", "<h1>New standalone page</h1>");
    let standalone = site.build();
    println!("10K + one file-based page: {standalone}");
    assert_eq!(standalone.pages, counts(1, 10_001, 0));
    assert_eq!(mtime(&stable), stable_mtime);
    assert!(
        site.output("new/index.html")
            .contains("New standalone page")
    );
    rows.pop();
    write_rows(&site, &rows);
    let deleted = site.build();
    println!("10K delete one row: {deleted}");
    assert_eq!(deleted.pages, counts(0, 10_001, 1));
    assert!(!site.path("dist/posts/post-10000/index.html").exists());
}
