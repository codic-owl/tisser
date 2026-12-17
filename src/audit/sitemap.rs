use super::{Report, local_file, valid_url};
use crate::{config::Config, metadata::valid_sitemap_date, sitemap::valid_hreflang_label};
use anyhow::{Context, Result, ensure};
use roxmltree::{Document, Node};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs::File,
    io::Read,
    path::Path,
};
use url::Url;

const NAMESPACE: &str = "http://www.sitemaps.org/schemas/sitemap/0.9";
const XHTML: &str = "http://www.w3.org/1999/xhtml";
const MAX_BYTES: u64 = 50 * 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
const ROOT_FILE: &str = "sitemap.xml";

type Alternates = BTreeMap<String, Url>;

#[derive(Default)]
pub(super) struct Sitemap {
    pub origin: Option<Url>,
    pub entries: BTreeMap<Url, Alternates>,
    pub files_read: usize,
}

pub(super) fn load(
    dist: &Path,
    files: &BTreeSet<String>,
    config: &Config,
    report: &mut Report,
) -> Result<Sitemap> {
    let mut sitemap = Sitemap {
        origin: config.base_url()?,
        ..Sitemap::default()
    };
    if !files.contains(ROOT_FILE) {
        if config.sitemap.enabled {
            report.error(
                "missing-sitemap",
                ROOT_FILE,
                "sitemap generation is enabled but the file is missing from dist/",
            );
        } else {
            report.warn(
                "missing-sitemap",
                ROOT_FILE,
                "no sitemap was found in dist/",
            );
        }
        return Ok(sitemap);
    }

    let mut partitions = BTreeSet::new();
    match read(dist, ROOT_FILE, true, report) {
        Some(SitemapFile::Urls(entries)) => {
            sitemap.files_read += 1;
            sitemap.add_entries(entries, ROOT_FILE, report);
        }
        Some(SitemapFile::Index(locations)) => {
            sitemap.files_read += 1;
            for url in locations {
                if !sitemap.on_origin(&url, ROOT_FILE, report) {
                    continue;
                }
                let Some(file) = local_file(&url, files) else {
                    report.error(
                        "missing-sitemap-partition",
                        url.as_str(),
                        "the sitemap index points to a missing file in dist/",
                    );
                    continue;
                };
                if !partitions.insert(file) {
                    report.error(
                        "duplicate-sitemap-partition",
                        url.as_str(),
                        "the sitemap index lists this file more than once",
                    );
                    continue;
                }
                if let Some(SitemapFile::Urls(entries)) = read(dist, file, false, report) {
                    sitemap.files_read += 1;
                    sitemap.add_entries(entries, file, report);
                }
            }
        }
        None => return Ok(sitemap),
    }

    if sitemap.entries.is_empty() {
        report.warn("empty-sitemap", ROOT_FILE, "no valid page URLs were found");
    }
    sitemap.check_alternates(report);
    Ok(sitemap)
}

impl Sitemap {
    fn on_origin(&mut self, url: &Url, file: &str, report: &mut Report) -> bool {
        let base = self
            .origin
            .get_or_insert_with(|| url.join("/").expect("validated HTTP(S) origin"));
        if url.origin() == base.origin() {
            true
        } else {
            report.error(
                "sitemap-origin",
                file,
                format!("{url} is outside the site origin {base}"),
            );
            false
        }
    }

    fn add_entries(&mut self, entries: Vec<(Url, Alternates)>, file: &str, report: &mut Report) {
        for (url, alternates) in entries {
            if !self.on_origin(&url, file, report) {
                continue;
            }
            match self.entries.entry(url) {
                Entry::Vacant(entry) => {
                    entry.insert(alternates);
                }
                Entry::Occupied(entry) => {
                    report.error(
                        "duplicate-sitemap-url",
                        entry.key().as_str(),
                        format!("listed again in {file:?}"),
                    );
                }
            }
        }
    }

    fn check_alternates(&self, report: &mut Report) {
        for (url, alternates) in &self.entries {
            if alternates.is_empty() {
                continue;
            }
            if !alternates.values().any(|alternate| alternate == url) {
                report.warn(
                    "hreflang-missing-self",
                    url.as_str(),
                    "sitemap alternates should include this page",
                );
            }
            for target in alternates.values().collect::<BTreeSet<_>>() {
                if target == url || target.origin() != url.origin() {
                    continue;
                }
                if !self
                    .entries
                    .get(target)
                    .is_some_and(|links| links.values().any(|link| link == url))
                {
                    report.warn(
                        "hreflang-missing-return",
                        url.as_str(),
                        format!("{target} has no return link in the sitemap"),
                    );
                }
            }
        }
    }
}

enum SitemapFile {
    Urls(Vec<(Url, Alternates)>),
    Index(Vec<Url>),
}

fn read(dist: &Path, file: &str, allow_index: bool, report: &mut Report) -> Option<SitemapFile> {
    match parse(dist, file, allow_index, report) {
        Ok(sitemap) => Some(sitemap),
        Err(error) => {
            report.error("invalid-sitemap", file, format!("{error:#}"));
            None
        }
    }
}

fn parse(dist: &Path, file: &str, allow_index: bool, report: &mut Report) -> Result<SitemapFile> {
    let input = File::open(dist.join(file))?;
    let input: Box<dyn Read> = if file.ends_with(".gz") {
        Box::new(flate2::read::MultiGzDecoder::new(input))
    } else {
        Box::new(input)
    };
    let mut xml = String::new();
    input
        .take(MAX_BYTES + 1)
        .read_to_string(&mut xml)
        .context("read UTF-8 sitemap XML")?;
    ensure!(
        xml.len() as u64 <= MAX_BYTES,
        "sitemap exceeds the 50 MiB uncompressed limit"
    );
    let doc = Document::parse(&xml).context("parse sitemap XML")?;
    let root = doc.root_element();
    let is_index = root.has_tag_name((NAMESPACE, "sitemapindex"));
    ensure!(
        root.has_tag_name((NAMESPACE, "urlset")) || (is_index && allow_index),
        "expected a sitemap urlset{} with namespace {NAMESPACE}",
        if allow_index { " or sitemapindex" } else { "" },
    );
    let entry_tag = if is_index { "sitemap" } else { "url" };
    ensure!(
        root.children().filter(Node::is_element).count() <= MAX_ENTRIES,
        "sitemap exceeds {MAX_ENTRIES} entries"
    );
    let mut entries = Vec::new();
    for node in root.children().filter(Node::is_element) {
        if !node.has_tag_name((NAMESPACE, entry_tag)) {
            report.error(
                "invalid-sitemap-entry",
                file,
                format!(
                    "expected a {entry_tag} element at {}",
                    doc.text_pos_at(node.range().start)
                ),
            );
            continue;
        }
        let mut locations = node
            .children()
            .filter(|child| child.has_tag_name((NAMESPACE, "loc")));
        let url = locations
            .next()
            .and_then(node_text)
            .and_then(|text| parse_url(text.trim()));
        let Some(url) = url.filter(|_| locations.next().is_none()) else {
            report.error(
                "invalid-sitemap-loc",
                file,
                format!(
                    "expected one absolute HTTP(S) loc without credentials or fragments at {}",
                    doc.text_pos_at(node.range().start)
                ),
            );
            continue;
        };
        let mut dates = node
            .children()
            .filter(|child| child.has_tag_name((NAMESPACE, "lastmod")));
        if let Some(date) = dates.next()
            && (dates.next().is_some()
                || !node_text(date).is_some_and(|value| valid_sitemap_date(value.trim())))
        {
            report.error(
                "invalid-sitemap-lastmod",
                url.as_str(),
                "expected a single valid YYYY-MM-DD or RFC 3339 date",
            );
        }
        let alternates = if is_index {
            Alternates::new()
        } else {
            read_alternates(node, &url, report)
        };
        entries.push((url, alternates));
    }
    Ok(if is_index {
        SitemapFile::Index(entries.into_iter().map(|(url, _)| url).collect())
    } else {
        SitemapFile::Urls(entries)
    })
}

fn node_text(node: Node<'_, '_>) -> Option<String> {
    if node.children().any(|child| child.is_element()) {
        return None;
    }
    Some(
        node.children()
            .filter(Node::is_text)
            .filter_map(|child| child.text())
            .collect(),
    )
}

fn read_alternates(node: Node<'_, '_>, url: &Url, report: &mut Report) -> Alternates {
    let mut alternates = Alternates::new();
    for link in node.children().filter(|child| {
        child.has_tag_name((XHTML, "link")) && child.attribute("rel") == Some("alternate")
    }) {
        let lang = link
            .attribute("hreflang")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let target = link.attribute("href").and_then(parse_url);
        if let Some(target) = target.filter(|_| valid_hreflang_label(&lang)) {
            if alternates.insert(lang.clone(), target).is_some() {
                report.warn(
                    "duplicate-hreflang",
                    url.as_str(),
                    format!("multiple sitemap alternates for {lang:?}"),
                );
            }
        } else {
            report.warn(
                "invalid-hreflang",
                url.as_str(),
                "sitemap alternate needs a valid hreflang label and an absolute HTTP(S) URL",
            );
        }
    }
    alternates
}

fn parse_url(raw: &str) -> Option<Url> {
    if !raw.contains("://")
        || raw.len() > 2048
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Url::parse(raw).ok().filter(valid_url)
}
