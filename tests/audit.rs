//! CLI coverage against published and standalone static artifacts.
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const SITEMAP_NS: &str = "http://www.sitemaps.org/schemas/sitemap/0.9";

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn tiss(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tiss"))
        .arg("--site")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}

fn result(output: Output, code: i32) -> String {
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn audits_a_partitioned_build_with_reciprocal_alternates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "tisser.toml",
        "
[site]
base_url = 'https://example.test'
[routing]
trailing_slash = false
[metadata]
enabled = true
auto_canonical = true
[sitemap]
enabled = true
hreflang = true
max_urls = 1
",
    );
    write(root, "sitemap.toml", "include=['/', '/fr']");
    write(
        root,
        "app/layout.html",
        "<!doctype html><html><head></head><body>{% block body %}{% endblock %}</body></html>",
    );
    for (folder, title) in [("", "English"), ("fr/", "Français")] {
        write(root, &format!("app/{folder}page.html"), "<p>Hello</p>");
        write(
            root,
            &format!("app/{folder}metadata.json"),
            &format!(
                r#"{{"title":"{title}","description":"A description in {title}","sitemap_alternates":{{"en":"/","fr":"/fr"}}}}"#
            ),
        );
    }
    write(root, "app/hidden/page.html", "<p>Hidden</p>");
    write(root, "app/hidden/metadata.json", r#"{"robots":"noindex"}"#);
    result(tiss(root, &["build"]), 0);
    let dist = fs::read_link(root.join("dist")).unwrap_or_else(|_| "dist".into());

    let report = result(tiss(root, &["seo-audit", "--strict"]), 0);
    assert!(
        report.contains("HTML pages 3 | Sitemap URLs 2 | Sitemap files 3 | Errors 0 | Warnings 0"),
        "{report}"
    );
    assert_eq!(
        fs::read_link(root.join("dist")).unwrap_or_else(|_| "dist".into()),
        dist
    );
}

#[test]
fn audit_reports_metadata_warnings_without_invoking_the_backend() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname='unavailable-backend'\n[package.metadata.tisser]\nbackend=true\n",
    );
    write(
        root,
        "dist/index.html",
        r#"<html><head><title>Tea &amp; Biscuits</title><meta name="description" content="The menu"><link rel="canonical" href="https://example.test/"></head></html>"#,
    );
    write(
        root,
        "dist/second/index.html",
        r#"<html><head><title>Tea &#38;   Biscuits</title><meta name="description" content="the menu"><link rel="canonical" href="/second/?edition=1"></head></html>"#,
    );
    write(
        root,
        "dist/third/index.html",
        "<html><head><title> </title></head></html>",
    );
    write(root, "dist/fragment.sidebar.html", "<p>A fragment</p>");
    write(root, "dist/404.html", "<p>Not found</p>");
    write(
        root,
        "dist/sitemap.xml",
        &format!(
            r#"<urlset xmlns="{SITEMAP_NS}"><url><loc>https://example.test/</loc></url><url><loc>https://example.test/second/?edition=1</loc></url><url><loc>https://example.test/runtime/</loc></url></urlset>"#
        ),
    );

    let report = result(tiss(root, &["seo-audit"]), 0);
    for warning in [
        "missing or blank title",
        "missing or blank meta description",
        "[missing-canonical]",
        "[relative-canonical]",
        "title is shared by 2 pages",
        "meta description is shared by 2 pages",
        "[unverified-sitemap-url]",
        "HTML pages 3 | Sitemap URLs 3 | Sitemap files 1",
    ] {
        assert!(report.contains(warning), "{warning}: {report}");
    }
    assert_eq!(result(tiss(root, &["seo-audit", "--strict"]), 1), report);
    assert_eq!(result(tiss(root, &["audit"]), 0), report);
    let help = result(tiss(root, &["--help"]), 0);
    let mut commands = help
        .lines()
        .filter_map(|line| line.split_whitespace().next());
    assert!(commands.clone().any(|name| name == "seo-audit"));
    assert!(!commands.any(|name| name == "audit"));
    assert!(!root.join("target").exists());
    assert!(!root.join(".next-rust").exists());
}

#[test]
fn audit_fails_for_invalid_xml_and_conflicting_sitemap_urls() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "tisser.toml",
        "[site]\nbase_url='https://example.test'\n",
    );
    write(
        root,
        "dist/sitemap.xml",
        &format!(
            r#"<sitemapindex xmlns="{SITEMAP_NS}">
<sitemap><loc>https://example.test/sitemap-a.xml</loc></sitemap>
<sitemap><loc>https://example.test/sitemap-b.xml</loc></sitemap>
<sitemap><loc>https://example.test/malformed.xml</loc></sitemap>
<sitemap><loc>https://example.test/absent.xml</loc></sitemap>
</sitemapindex>"#
        ),
    );
    write(
        root,
        "dist/sitemap-a.xml",
        &format!(
            r#"<urlset xmlns="{SITEMAP_NS}" xmlns:xhtml="http://www.w3.org/1999/xhtml">
<url><loc>https://example.test/</loc><lastmod>2026-02-30</lastmod><xhtml:link rel="alternate" hreflang="fr" href="https://example.test/private/"/></url>
<url><loc>https://example.test/private/</loc></url>
<url><loc>https://example.test/old/</loc></url>
<url><loc>https://other.test/</loc></url>
<url><loc>/relative/</loc></url>
</urlset>"#
        ),
    );
    write(
        root,
        "dist/sitemap-b.xml",
        &format!(
            r#"<urlset xmlns="{SITEMAP_NS}"><url><loc>https://example.test/</loc></url></urlset>"#
        ),
    );
    write(root, "dist/malformed.xml", "<urlset>");
    write(
        root,
        "dist/index.html",
        r#"<html><head><link rel="canonical" href="https://example.test/private/"></head></html>"#,
    );
    write(
        root,
        "dist/private/index.html",
        r#"<html><head><meta name="googlebot" content="noindex"></head></html>"#,
    );
    write(
        root,
        "dist/_next-rust/redirects.json",
        r#"{"/old":{"to":"/","status":301,"preserve_query":true}}"#,
    );

    let report = result(tiss(root, &["seo-audit"]), 1);
    for diagnostic in [
        "[invalid-sitemap]",
        "[invalid-sitemap-loc]",
        "[invalid-sitemap-lastmod]",
        "[duplicate-sitemap-url]",
        "[sitemap-origin]",
        "[missing-sitemap-partition]",
        "[hreflang-missing-self]",
        "[hreflang-missing-return]",
        "[sitemap-redirect]",
        "[sitemap-noindex]",
        "[sitemap-canonical]",
        "[canonical-noindex]",
    ] {
        assert!(report.contains(diagnostic), "{diagnostic}: {report}");
    }
}
