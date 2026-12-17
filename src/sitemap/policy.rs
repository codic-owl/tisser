//! Sitemap policy, URL identity, and validation.
use super::{MAX_IMAGES, SITEMAP_FILE};
use crate::metadata::{Metadata, SitemapFrequency};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::Path,
};
use url::Url;
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Mode {
    #[default]
    OptIn,
    OptOut,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct PolicyFile {
    pub(super) mode: Mode,
    pub(super) include: Vec<String>,
    pub(super) exclude: Vec<String>,
    pub(super) pages: Vec<ManualPage>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManualPage {
    pub(super) path: String,
    pub(super) include: Option<bool>,
    #[serde(default)]
    pub(super) manual: bool,
    pub(super) last_modified: Option<String>,
    pub(super) initial_last_modified: Option<String>,
    pub(super) images: Option<Vec<String>>,
    pub(super) alternates: Option<BTreeMap<String, String>>,
    pub(super) priority: Option<f64>,
    pub(super) changefreq: Option<SitemapFrequency>,
}

/// Optional sitemap-only fields alongside one page/template. These do not
/// participate in its HTML render key.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LocalPagePolicy {
    pub(super) include: Option<bool>,
    pub(super) last_modified: Option<String>,
    pub(super) initial_last_modified: Option<String>,
    pub(super) images: Option<Vec<String>>,
    pub(super) alternates: Option<BTreeMap<String, String>>,
    pub(super) priority: Option<f64>,
    pub(super) changefreq: Option<SitemapFrequency>,
}
impl LocalPagePolicy {
    pub(crate) fn load(directory: &Path) -> Result<Self> {
        let path = directory.join(SITEMAP_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let policy: Self =
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        policy
            .metadata()
            .validate()
            .with_context(|| format!("validate {}", path.display()))?;
        Ok(policy)
    }
    pub(super) fn metadata(&self) -> Metadata {
        Metadata {
            sitemap: self.include,
            last_modified: self.last_modified.clone(),
            sitemap_initial_last_modified: self.initial_last_modified.clone(),
            sitemap_images: self.images.clone(),
            sitemap_alternates: self.alternates.clone(),
            sitemap_priority: self.priority,
            sitemap_changefreq: self.changefreq,
            ..Default::default()
        }
    }
    pub(crate) fn apply(&self, meta: &mut Metadata) {
        let denied = meta.sitemap == Some(false) || self.include == Some(false);
        meta.merge(self.metadata());
        if denied {
            meta.sitemap = Some(false);
        }
    }
}

#[derive(Default)]
pub(crate) struct Policy {
    pub(super) mode: Mode,
    pub(super) include: BTreeSet<String>,
    pub(super) exclude: BTreeSet<String>,
    pub(super) pages: BTreeMap<String, ManualPage>,
}
impl Policy {
    pub fn load(root: &Path, base: &Url) -> Result<Self> {
        let path = root.join(SITEMAP_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let file: PolicyFile =
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        let mut policy = Self {
            mode: file.mode,
            ..Self::default()
        };
        for path in file.include {
            policy.include.insert(policy_key(base, &path)?);
        }
        for path in file.exclude {
            policy.exclude.insert(policy_key(base, &path)?);
        }
        for page in file.pages {
            let key = policy_key(base, &page.path)?;
            let meta = Metadata {
                last_modified: page.last_modified.clone(),
                sitemap_priority: page.priority,
                ..Default::default()
            };
            meta.validate()
                .with_context(|| format!("sitemap entry {}", page.path))?;
            if let Some(date) = &page.initial_last_modified {
                Metadata {
                    last_modified: Some(date.clone()),
                    ..Metadata::default()
                }
                .validate()
                .with_context(|| format!("sitemap seed date {}", page.path))?;
            }
            if let Some(images) = &page.images {
                validate_images(base, images)?;
            }
            if let Some(alternates) = &page.alternates {
                validate_alternates(base, alternates)?;
            }
            if page.include == Some(false) {
                policy.exclude.insert(key.clone());
            }
            ensure!(
                !policy.pages.contains_key(&key),
                "duplicate sitemap page entry: {}",
                page.path
            );
            policy.pages.insert(key, page);
        }
        Ok(policy)
    }
    pub(crate) fn initial_date<'a>(
        &'a self,
        route: &str,
        meta: Option<&Metadata>,
        base: &Url,
        identities: &PageIdentities,
    ) -> Result<Option<&'a str>> {
        let key = route_key(route);
        let canonical = if let Some(c) = meta.and_then(|m| m.canonical.as_deref()) {
            let url = http_url(base, c)?;
            if url.origin() == base.origin() {
                url_key(&url)
            } else {
                key.clone()
            }
        } else {
            key.clone()
        };
        Ok(identities
            .manual_for(self, &key, &canonical)
            .and_then(|m| m.initial_last_modified.as_deref()))
    }
}

/// Exact URL paths; slashless and trailing-slash spellings are equivalent for
/// selection. Manual paths themselves retain their declared spelling in XML.
pub(crate) fn policy_key(base: &Url, path: &str) -> Result<String> {
    ensure!(
        path.starts_with('/')
            && !path.starts_with("//")
            && !path.contains(['?', '#', '\\'])
            && !path.chars().any(char::is_control),
        "sitemap paths must be root-relative exact paths: {path}"
    );
    ensure!(
        path.split('/').all(|s| s != "." && s != "..") && !path.contains("//"),
        "invalid sitemap path: {path}"
    );
    for segment in path.split('/') {
        let decoded = percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .context("invalid UTF-8 in sitemap path")?;
        ensure!(
            decoded != "."
                && decoded != ".."
                && !decoded.contains(['/', '\\'])
                && !decoded.chars().any(char::is_control),
            "ambiguous encoded sitemap path: {path}"
        );
    }
    let url = base.join(path)?;
    ensure!(
        url.origin() == base.origin() && url.fragment().is_none() && url.query().is_none(),
        "invalid sitemap path: {path}"
    );
    Ok(url_key(&url))
}
pub(super) fn url_key(url: &Url) -> String {
    route_key(url.path())
}
pub(crate) fn route_key(route: &str) -> String {
    let mut normalized = String::with_capacity(route.len());
    let bytes = route.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(pair) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(value) = u8::from_str_radix(pair, 16)
        {
            if value.is_ascii_alphanumeric() || matches!(value, b'-' | b'.' | b'_' | b'~') {
                normalized.push(char::from(value));
            } else {
                normalized.push('%');
                normalized.push_str(&pair.to_ascii_uppercase());
            }
            i += 3;
        } else {
            let ch = route[i..].chars().next().expect("valid route");
            normalized.push(ch);
            i += ch.len_utf8();
        }
    }
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".into()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn output_key(path: &str) -> String {
    let encoded = path
        .split('/')
        .map(|segment| {
            percent_encoding::utf8_percent_encode(segment, percent_encoding::NON_ALPHANUMERIC)
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("/");
    route_key(&format!("/{encoded}"))
}

/// Resolve both directory URLs and the explicit index.html URLs served by
/// static hosts to one generated page identity. This is important for noindex,
/// canonical aliases, and path policy decisions.
#[derive(Default)]
pub(crate) struct PageIdentities {
    pub(super) owners: BTreeMap<String, String>,
    pub(super) files: BTreeMap<String, String>,
}
impl PageIdentities {
    pub(crate) fn new(routes: &BTreeMap<String, Metadata>) -> Self {
        let mut identities = Self::default();
        for route in routes.keys() {
            let key = route_key(route);
            let file = route_key(&format!("{}/index.html", route.trim_end_matches('/')));
            identities.owners.insert(file.clone(), key.clone());
            identities.files.insert(key, file);
        }
        identities
    }
    pub(super) fn owner<'a>(&'a self, key: &'a str) -> &'a str {
        self.owners.get(key).map(String::as_str).unwrap_or(key)
    }
    pub(super) fn candidates<'a>(&'a self, key: &'a str) -> [Option<&'a str>; 3] {
        let owner = self.owner(key);
        [
            Some(key),
            Some(owner),
            self.files.get(owner).map(String::as_str),
        ]
    }
    pub(super) fn selected(&self, paths: &BTreeSet<String>, key: &str) -> bool {
        self.candidates(key)
            .into_iter()
            .flatten()
            .any(|key| paths.contains(key))
    }
    pub(super) fn manual_for<'a>(
        &self,
        policy: &'a Policy,
        key: &str,
        canonical: &str,
    ) -> Option<&'a ManualPage> {
        self.candidates(key)
            .into_iter()
            .chain(self.candidates(canonical))
            .flatten()
            .find_map(|k| policy.pages.get(k))
    }
    pub(super) fn url_identity(&self, url: &Url) -> (String, Option<String>) {
        (
            self.owner(&url_key(url)).to_owned(),
            url.query().map(str::to_owned),
        )
    }
}
pub(super) fn reserved_sitemap_path(key: &str) -> bool {
    key == "/404.html"
        || crate::assets::is_versioned_name(key)
        || key == "/sitemap.xml"
        || key == "/robots.txt"
        || key == "/_next-rust"
        || key.starts_with("/_next-rust/")
        || key
            .strip_prefix("/sitemap-")
            .and_then(|s| s.strip_suffix(".xml"))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn http_url(base: &Url, value: &str) -> Result<Url> {
    ensure!(
        !value.is_empty() && !value.chars().any(char::is_control) && !value.contains('\\'),
        "invalid URL in sitemap: {value}"
    );
    let url = base
        .join(value)
        .with_context(|| format!("invalid URL in sitemap: {value}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "sitemap URLs must use HTTP(S), without credentials: {value}"
    );
    ensure!(url.as_str().len() <= 2048, "sitemap URL exceeds 2048 bytes");
    Ok(url)
}
pub(super) fn image_url(page: &Url, src: &str) -> Option<Url> {
    let mut url = http_url(page, src).ok()?;
    url.set_fragment(None);
    Some(url)
}
pub(super) fn validate_images(base: &Url, images: &[String]) -> Result<()> {
    ensure!(
        images.len() <= MAX_IMAGES,
        "at most {MAX_IMAGES} images per sitemap entry"
    );
    for image in images {
        http_url(base, image)?;
    }
    Ok(())
}
pub(super) fn validate_alternates(base: &Url, alternates: &BTreeMap<String, String>) -> Result<()> {
    ensure!(alternates.len() <= 1000, "too many hreflang alternatives");
    let mut labels = BTreeSet::new();
    for (lang, href) in alternates {
        ensure!(valid_hreflang_label(lang), "invalid hreflang label: {lang}");
        ensure!(
            labels.insert(lang.to_ascii_lowercase()),
            "duplicate hreflang label: {lang}"
        );
        let url = http_url(base, href)?;
        ensure!(
            url.fragment().is_none(),
            "hreflang URLs must not contain fragments"
        );
    }
    Ok(())
}

pub(crate) fn valid_hreflang_label(lang: &str) -> bool {
    let mut parts = lang.split('-');
    let primary = parts.next().unwrap_or_default();
    lang == "x-default"
        || ((2..=8).contains(&primary.len())
            && primary.bytes().all(|b| b.is_ascii_alphabetic())
            && lang.len() <= 35
            && parts.all(|s| {
                (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
            }))
}
