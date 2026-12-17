//! SEO diagnostics for an existing static publication.
mod html;
mod sitemap;

use crate::{build, config::Config, file_index::Inventory, redirects, routing};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeSet, fs, path::Path};
use url::Url;

pub(crate) fn run(root: &Path, strict: bool) -> Result<()> {
    let dist = build::publication::resolve_output(&root.join("dist"))?;
    ensure!(
        dist.is_dir(),
        "dist/ is missing; run tiss build before tiss seo-audit"
    );
    let config = Config::load(root)?;
    let (inventory, _) = Inventory::read(&dist, None, true)?;
    let files: BTreeSet<_> = inventory.files.into_iter().collect();
    let redirects: redirects::Redirects = if files.contains(redirects::EXPORT_FILE) {
        serde_json::from_slice(&fs::read(dist.join(redirects::EXPORT_FILE))?)
            .context("parse published redirect inventory")?
    } else {
        redirects::Redirects::new()
    };
    let mut report = Report::default();
    let sitemap = sitemap::load(&dist, &files, &config, &mut report)?;
    let pages = html::scan(
        &dist,
        &files,
        sitemap.origin.as_ref(),
        config.routing.trailing_slash,
        &mut report,
    )?;

    for url in sitemap.entries.keys() {
        let subject = url.as_str();
        if redirects::key(url.path()).is_some_and(|key| redirects.contains_key(&key)) {
            report.error(
                "sitemap-redirect",
                subject,
                "the published redirect is a sitemap URL",
            );
            continue;
        }
        let Some(file) = local_file(url, &files) else {
            report.warn(
                "unverified-sitemap-url",
                subject,
                "no file in dist/; the URL may be missing or served at runtime",
            );
            continue;
        };
        if excluded_html(file) {
            report.error(
                "sitemap-non-page",
                subject,
                "the target is a fragment, error document, or framework file",
            );
        }
        if let Some(page) = pages.get(file) {
            if page.noindex {
                report.error(
                    "sitemap-noindex",
                    subject,
                    "the rendered page declares noindex",
                );
            }
            if let Some(canonical) = &page.canonical
                && canonical != url
            {
                report.error(
                    "sitemap-canonical",
                    subject,
                    format!("the rendered canonical is {canonical}"),
                );
            } else if page.url.path() != url.path() {
                report.error(
                    "sitemap-alias",
                    subject,
                    format!("the static page URL is {}", page.url.path()),
                );
            }
        }
    }

    for diagnostic in &report.diagnostics {
        let level = if diagnostic.error { "Error" } else { "Warning" };
        println!(
            "{level} [{}] {:?}: {}",
            diagnostic.code, diagnostic.subject, diagnostic.message
        );
    }
    println!(
        "HTML pages {} | Sitemap URLs {} | Sitemap files {} | Errors {} | Warnings {}",
        pages.len(),
        sitemap.entries.len(),
        sitemap.files_read,
        report.errors,
        report.diagnostics.len() - report.errors,
    );
    ensure!(
        report.errors == 0 && (!strict || report.diagnostics.is_empty()),
        "SEO audit failed"
    );
    Ok(())
}

fn local_file<'a>(url: &Url, files: &'a BTreeSet<String>) -> Option<&'a str> {
    let path = percent_encoding::percent_decode_str(url.path().strip_prefix('/')?)
        .decode_utf8()
        .ok()?;
    if path.is_empty() {
        return files.get("index.html").map(String::as_str);
    }
    let directory = path.ends_with('/');
    let path = path.strip_suffix('/').unwrap_or(&path);
    if !build::safe_relative(path) {
        return None;
    }
    if !directory && let Some(file) = files.get(path) {
        return Some(file);
    }
    files.get(&format!("{path}/index.html")).map(String::as_str)
}

fn excluded_html(file: &str) -> bool {
    file == "404.html"
        || file.starts_with("_next-rust/")
        || routing::is_fragment_file(file.rsplit('/').next().unwrap_or(file))
}

fn valid_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

#[derive(Default)]
struct Report {
    diagnostics: Vec<Diagnostic>,
    errors: usize,
}

struct Diagnostic {
    error: bool,
    code: &'static str,
    subject: String,
    message: String,
}

impl Report {
    fn error(&mut self, code: &'static str, subject: &str, message: impl Into<String>) {
        self.errors += 1;
        self.diagnostics.push(Diagnostic {
            error: true,
            code,
            subject: subject.to_owned(),
            message: message.into(),
        });
    }

    fn warn(&mut self, code: &'static str, subject: &str, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            error: false,
            code,
            subject: subject.to_owned(),
            message: message.into(),
        });
    }
}
