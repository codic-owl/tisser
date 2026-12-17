use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tisser::build::{BuildMode, Builder, Counts};

struct Site {
    dir: TempDir,
    builder: Builder,
}
impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("app")).unwrap();
        let builder = Builder::new(dir.path());
        let site = Self { dir, builder };
        site.write("next-rust.toml","[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\nimages=true\nhreflang=true\nlastmod='auto'\n");
        site
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }
    fn write(&self, p: &str, data: impl AsRef<[u8]>) {
        let p = self.path(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
    fn build(&self) -> tisser::build::BuildReport {
        self.builder.build(BuildMode::Incremental).unwrap()
    }
    fn xml(&self) -> String {
        fs::read_to_string(self.path("dist/sitemap.xml")).unwrap()
    }
    fn row(&self, path: &str) -> Option<String> {
        let xml = self.xml();
        let needle = format!("<loc>https://example.test{path}</loc>");
        xml.split("<url>")
            .skip(1)
            .find(|s| {
                s.split("</url>")
                    .next()
                    .is_some_and(|e| e.contains(&needle))
            })
            .map(|s| s.split("</url>").next().unwrap().to_owned())
    }
    fn date(&self, path: &str) -> Option<String> {
        self.row(path).and_then(|r| {
            r.split_once("<lastmod>")
                .and_then(|(_, s)| s.split_once("</lastmod>").map(|(date, _)| date.to_owned()))
        })
    }
    fn png(&self, path: &str, red: u8) {
        let p = self.path(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        image::RgbImage::from_pixel(50, 30, image::Rgb([red, 10, 15]))
            .save(p)
            .unwrap();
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
fn default_opt_in_and_page_policy_are_explicit_not_inherited() {
    let site = Site::new();
    site.write("app/page.html", "Home");
    site.write("app/child/page.html", "Child");
    site.write("app/local/page.html", "Local");
    site.write("app/posts/[slug]/page.html", "{{ data.title }}");
    site.write("app/posts/[slug]/params.json",r#"[{"slug":"one","title":"One","metadata":{"sitemap":true}},{"slug":"two","title":"Two"}]"#);
    let initial = site.build();
    assert_eq!(initial.pages.built, 5);
    assert_eq!(site.xml().matches("<url>").count(), 1);
    assert!(site.row("/posts/one/").is_some());
    assert!(site.row("/").is_none());
    site.write("app/metadata.json", r#"{"sitemap":true}"#);
    site.write("app/local/sitemap.toml", "include=true\n");
    // Root inclusion must not inherit onto a child.
    let next = site.build();
    assert_eq!(next.pages, counts(0, 5, 0));
    assert!(site.row("/").is_some());
    assert!(site.row("/local/").is_some());
    assert!(site.row("/posts/one/").is_some());
    assert!(site.row("/child/").is_none());
    assert!(site.row("/posts/two/").is_none());
    site.write("sitemap.toml", "mode='opt-out'\nexclude=['/child']\n");
    let opted_out = site.build();
    assert_eq!(opted_out.pages, counts(0, 5, 0));
    assert!(site.row("/posts/two/").is_some());
    assert!(site.row("/child/").is_none());
    fs::write(site.path("app/local/sitemap.toml"), "include=false\n").unwrap();
    let local = site.build();
    assert_eq!(local.pages, counts(0, 5, 0));
    assert!(site.row("/local/").is_none());
    assert_eq!(local.generated.built, 1);
}

#[test]
fn server_only_routes_cannot_be_reintroduced_by_manual_entries_or_canonical_aliases() {
    let site = Site::new();
    site.write("app/private/[slug]/page.html", "{# use server #}\nPrivate");
    site.write("app/private/public/page.html", "More specific public page");
    site.write("app/profile/page.html", "Originally public profile");
    site.write("app/alias/page.html", "Alias");
    site.write(
        "app/alias/metadata.json",
        r#"{"canonical":"https://example.test/private/secret/"}"#,
    );
    site.write(
        "sitemap.toml",
        r#"mode='opt-out'
[[pages]]
path='/private/secret/'
manual=true
[[pages]]
path='/private/public/'
manual=true
[[pages]]
path='/profile/'
manual=true
[[pages]]
path='/external-app/'
manual=true
"#,
    );
    site.build();
    assert!(site.row("/profile/").is_some());
    assert!(site.row("/private/public/").is_some());
    assert!(site.row("/external-app/").is_some());
    assert!(!site.xml().contains("/private/secret/"));
    site.write("app/profile/page.html", "{# use server #}\nProfile");
    site.build();
    assert!(!site.xml().contains("/profile/"));
    assert!(site.row("/private/public/").is_some());
    assert!(site.row("/external-app/").is_some());
}

#[test]
fn deny_wins_over_manual_and_canonical_aliases_and_noindex() {
    let site = Site::new();
    for route in [
        "public",
        "excluded",
        "metadata-deny",
        "html-deny",
        "canonical",
        "alias",
        "external",
        "parent/child",
    ] {
        site.write(&format!("app/{route}/page.html"), "page");
    }
    site.write("app/metadata-deny/metadata.json", r#"{"sitemap":false}"#);
    site.write("app/metadata-deny/sitemap.toml", "include=true\n");
    site.write("app/canonical/sitemap.toml", "include=false\n");
    site.write("app/html-deny/page.html",r#"<html><head><meta NAME="robots" content="index,&#110;oindex"></head><body>Never index</body></html>"#);
    site.write(
        "app/alias/metadata.json",
        r#"{"canonical":"/canonical/","sitemap":true}"#,
    );
    site.write(
        "app/external/metadata.json",
        r#"{"canonical":"https://outside.test/page"}"#,
    );
    site.write("app/fragments/fragment.html", "fragment");
    site.write("public/file.txt", "public asset");
    site.write(
        "sitemap.toml",
        r#"mode='opt-in'
include=['/public','/excluded/','/metadata-deny/','/html-deny/','/alias/','/external/','/stale/']
exclude=['/excluded','/canonical','/parent/child/']
[[pages]]
path='/metadata-deny/'
manual=true
include=true
[[pages]]
path='/html-deny/'
manual=true
[[pages]]
path='/canonical/'
manual=true
[[pages]]
path='/excluded'
manual=true
[[pages]]
path='/fragments/fragment.html'
manual=true
[[pages]]
path='/file.txt'
manual=true
[[pages]]
path='/sitemap.xml'
manual=true
[[pages]]
path='/api/public-report'
manual=true
last_modified='2026-12-06'
"#,
    );
    site.build();
    let xml = site.xml();
    assert_eq!(xml.matches("<url>").count(), 2);
    assert!(site.row("/public/").is_some());
    assert!(site.row("/api/public-report").is_some());
    assert_eq!(
        site.date("/api/public-report").as_deref(),
        Some("2026-12-06")
    );
    for excluded in [
        "/excluded/",
        "/metadata-deny/",
        "/html-deny/",
        "/canonical/",
        "/alias/",
        "/external/",
        "/stale/",
        "/fragments/fragment.html",
        "/file.txt",
        "/sitemap.xml",
    ] {
        assert!(site.row(excluded).is_none(), "unexpected {excluded}");
    }
    assert!(!xml.contains("outside.test"));
}

#[test]
fn config_manual_data_and_declared_extensions_override_automatic_values() {
    let site = Site::new();
    site.write("app/page.html",r#"<img src="/one.png"><img src="/one.png"><img src="/other.png?x=1&amp;y=2"><img src="https://remote.test/x.png"><img src="data:image/png;base64,ABC">"#);
    site.png("public/one.png", 1);
    site.png("public/other.png", 2);
    site.write("app/fr/page.html", "Bonjour");
    site.write("app/hidden/page.html", "Not opted in");
    site.write("app/excluded/page.html", "Excluded");
    site.write(
        "app/fr/sitemap.toml",
        r#"include=true
last_modified='2026-12-04'
images=['/one.png']
alternates={ en='/',fr='/fr/',x-default='/' }
"#,
    );
    site.write(
        "sitemap.toml",
        r#"include=['/','/excluded/']
exclude=['/excluded/']
[[pages]]
path='/'
initial_last_modified='2026-12-05'
alternates={ en='/',fr='/fr/',x-default='/',de='/hidden/',es='/excluded/' }
priority=0.9
changefreq='weekly'
"#,
    );
    site.build();
    let xml = site.xml();
    assert!(xml.contains("xmlns:image="));
    assert!(xml.contains("xmlns:xhtml="));
    let root = site.row("/").unwrap();
    assert_eq!(root.matches("/one.png</image:loc>").count(), 1);
    assert!(root.contains("other.png?x=1&amp;y=2"));
    assert!(!root.contains("remote.test") && !root.contains("data:image"));
    assert!(root.contains("hreflang=\"fr\" href=\"https://example.test/fr/\""));
    assert!(!root.contains("/hidden/") && !root.contains("/excluded/"));
    assert!(root.contains("<priority>0.9</priority>"));
    assert!(root.contains("<changefreq>weekly</changefreq>"));
    assert_eq!(site.date("/").as_deref(), Some("2026-12-05"));
    site.write(
        "sitemap.toml",
        r#"include=['/']
[[pages]]
path='/'
last_modified='2026-12-03'
images=['/manual.png','https://cdn.example.test/image.jpg']
alternates={ en='/',fr='/fr/' }
"#,
    );
    let report = site.build();
    assert_eq!(report.pages, counts(0, 4, 0));
    assert_eq!(report.generated.built, 1);
    assert_eq!(site.date("/").as_deref(), Some("2026-12-03"));
    let row = site.row("/").unwrap();
    assert!(row.contains("/manual.png"));
    assert!(row.contains("https://cdn.example.test/image.jpg"));
    assert!(!row.contains("/one.png"));
    // Existing valid output survives an invalid manual configuration.
    site.write("sitemap.toml", "[[pages]]\npath='/'\npriority=1.5\n");
    assert!(site.builder.build(BuildMode::Incremental).is_err());
    assert!(site.row("/").unwrap().contains("/manual.png"));
}

#[test]
fn auto_lastmod_tracks_per_page_changes_not_rebuilds_or_layout_churn() {
    let site = Site::new();
    site.write("sitemap.toml","mode='opt-out'\n[[pages]]\npath='/one/'\ninitial_last_modified='2026-11-01'\n[[pages]]\npath='/two/'\ninitial_last_modified='2026-11-02'\n");
    site.write(
        "app/layout.html",
        "<html><body>{{ content }}<footer>Footer</footer></body></html>",
    );
    site.write("app/[slug]/page.html", "<h1>{{ data.title }}</h1>");
    site.write("app/[slug]/params.json",r#"[{"slug":"one","title":"One"},{"slug":"two","title":"Two"},{"slug":"unknown","title":"Unknown"}]"#);
    site.build();
    assert_eq!(site.date("/one/").as_deref(), Some("2026-11-01"));
    assert_eq!(site.date("/two/").as_deref(), Some("2026-11-02"));
    assert!(site.date("/unknown/").is_none());
    site.write("app/[slug]/params.json",r#"[{"slug":"one","title":"Changed One"},{"slug":"two","title":"Two"},{"slug":"unknown","title":"Unknown"},{"slug":"new","title":"New"}]"#);
    let edit = site.build();
    assert_eq!(edit.pages, counts(2, 2, 0));
    let changed = site.date("/one/").unwrap();
    assert_ne!(changed, "2026-11-01");
    assert!(
        time::OffsetDateTime::parse(&changed, &time::format_description::well_known::Rfc3339)
            .is_ok()
    );
    assert_eq!(site.date("/two/").as_deref(), Some("2026-11-02"));
    assert!(site.date("/unknown/").is_none());
    assert!(site.date("/new/").is_some());
    let forced = site.builder.build(BuildMode::Full).unwrap();
    assert_eq!(forced.pages.built, 4);
    assert_eq!(site.date("/one/").as_deref(), Some(changed.as_str()));
    site.write(
        "app/layout.html",
        "<html><body>{{ content }}<footer>Changed decoration</footer></body></html>",
    );
    assert_eq!(site.build().pages.built, 4);
    assert_eq!(site.date("/one/").as_deref(), Some(changed.as_str()));
    assert_eq!(site.date("/two/").as_deref(), Some("2026-11-02"));
}

#[test]
fn sitemap_metadata_dates_are_calendar_valid_and_rfc3339() {
    use tisser::metadata::Metadata;
    for date in [
        "2024-02-29",
        "2026-12-08T16:23:00Z",
        "2026-12-08T16:23:00.123456789-03:00",
    ] {
        let metadata = Metadata {
            last_modified: Some(date.into()),
            ..Default::default()
        };
        assert!(metadata.validate().is_ok(), "{date}");
    }
    for date in [
        "2026-02-29",
        "2026-5-7",
        "2026-12-08T16:23:00",
        "2026-12-08T25:00:00Z",
        "2026-12-08T16:23:00+01",
    ] {
        let metadata = Metadata {
            last_modified: Some(date.into()),
            ..Default::default()
        };
        assert!(metadata.validate().is_err(), "{date}");
    }
}

#[test]
fn image_changes_update_lastmod_but_variant_configuration_does_not() {
    let site = Site::new();
    site.write(
        "sitemap.toml",
        "include=['/']\n[[pages]]\npath='/'\ninitial_last_modified='2026-10-01'\n",
    );
    site.png("public/banner.png", 1);
    site.write(
        "app/page.html",
        r#"{{ image('/banner.png','Banner',width=50,height=30) }}"#,
    );
    site.build();
    let date = site.date("/").unwrap();
    assert_eq!(date, "2026-10-01");
    // An original image changes even when optimization is off. The HTML is
    // reused, yet the semantic observation and sitemap lastmod must advance.
    site.png("public/banner.png", 8);
    let raw_change = site.build();
    assert_eq!(raw_change.pages, counts(0, 1, 0));
    let date = site.date("/").unwrap();
    assert_ne!(date, "2026-10-01");
    site.write("next-rust.toml","[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\nimages=true\n[images]\nenabled=true\nwidths=[20,50]\n");
    let enabled = site.build();
    assert_eq!(enabled.pages.built, 1);
    assert_eq!(site.date("/").as_deref(), Some(date.as_str()));
    assert!(
        site.row("/")
            .unwrap()
            .contains("<image:loc>https://example.test/banner.png</image:loc>")
    );
    assert!(!site.row("/").unwrap().contains("_next-rust/images"));
    site.write("next-rust.toml","[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\nimages=true\n[images]\nenabled=true\nwidths=[20,50]\nplaceholder=true\n");
    assert_eq!(site.build().pages.built, 1);
    assert_eq!(site.date("/").as_deref(), Some(date.as_str()));
    site.png("public/banner.png", 2);
    site.build();
    let changed = site.date("/").unwrap();
    assert_ne!(changed, date);
    site.write("next-rust.toml","[site]\nbase_url='https://example.test'\n[sitemap]\nenabled=true\nimages=true\nlastmod='off'\n[images]\nenabled=true\nwidths=[20,50]\nplaceholder=true\n");
    assert_eq!(site.build().pages, counts(0, 1, 0));
    assert!(site.date("/").is_none());
}

#[test]
fn local_sitemap_settings_override_conflicting_global_settings_with_warnings() {
    let site = Site::new();
    site.write("app/yes/page.html", "Yes");
    site.write("app/no/page.html", "No");
    site.write(
        "app/yes/sitemap.toml",
        "include=true\nlast_modified='2026-11-01'\npriority=0.3\n",
    );
    site.write("app/no/sitemap.toml", "include=false\n");
    site.write("sitemap.toml","include=['/no/']\nexclude=['/yes/']\n[[pages]]\npath='/yes/'\nlast_modified='2026-12-01'\npriority=0.9\n");
    let report = site.build();
    assert!(site.row("/yes/").is_some());
    assert!(site.row("/no/").is_none());
    assert_eq!(site.date("/yes/").as_deref(), Some("2026-11-01"));
    assert!(
        site.row("/yes/")
            .unwrap()
            .contains("<priority>0.3</priority>")
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("/yes/")
            && w.contains("local include=true overrides global include=false"))
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("/no/")
            && w.contains("local include=false overrides global include=true"))
    );
    assert!(report.warnings.iter().any(|w| w.contains("last_modified")));
    assert!(report.warnings.iter().any(|w| w.contains("priority")));
    assert_eq!(site.build().pages, counts(0, 2, 0));
}

#[test]
fn canonical_document_aliases_cannot_reintroduce_denied_pages_and_seed_lookup_matches() {
    let site = Site::new();
    site.write(
        "app/denied/page.html",
        r#"<head><meta name="robots" content="noindex"></head>Denied"#,
    );
    site.write("app/alias/page.html", "Alias");
    site.write(
        "app/alias/metadata.json",
        r#"{"canonical":"/denied/index.html","sitemap":true}"#,
    );
    site.write("app/other/page.html", "Other");
    site.write(
        "app/other/metadata.json",
        r#"{"canonical":"/canonical/","sitemap":true}"#,
    );
    site.write("sitemap.toml","[[pages]]\npath='/canonical/'\ninitial_last_modified='2026-12-01'\n[[pages]]\npath='/sitemap-1.xml'\nmanual=true\n");
    site.build();
    assert!(!site.xml().contains("/denied/"));
    assert_eq!(site.date("/canonical/").as_deref(), Some("2026-12-01"));
    assert!(site.row("/sitemap-1.xml").is_none());
    site.write(
        "sitemap.toml",
        "[[pages]]\npath='/canonical/'\nlast_modified='2026-5-7'\n",
    );
    assert!(site.builder.build(BuildMode::Incremental).is_err());
}
