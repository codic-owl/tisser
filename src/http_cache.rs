//! HTTP cache metadata for verified static outputs only.
use crate::{build::safe_relative, config::Config};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}
impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        let m = fs::symlink_metadata(path).ok()?;
        Self::from_metadata(&m)
    }
    fn from_metadata(m: &fs::Metadata) -> Option<Self> {
        if !m.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            size: m.len(),
            modified: m.modified().ok()?,
            #[cfg(unix)]
            inode: m.ino(),
            #[cfg(unix)]
            device: m.dev(),
            #[cfg(unix)]
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}
#[derive(Clone, Debug)]
pub(crate) struct CacheEntry {
    pub etag: HeaderValue,
    pub control: HeaderValue,
    pub html: bool,
    path: PathBuf,
    stamp: FileStamp,
}
impl CacheEntry {
    pub fn current(&self) -> bool {
        FileStamp::read(&self.path) == Some(self.stamp)
    }
    pub fn precondition(&self, headers: &HeaderMap) -> Option<StatusCode> {
        etag_precondition(&self.etag, headers)
    }
    pub fn apply(&self, headers: &mut HeaderMap) {
        headers.insert(header::ETAG, self.etag.clone());
        headers.insert(header::CACHE_CONTROL, self.control.clone());
    }
}
fn matches_etag(
    etag: &HeaderValue,
    headers: &HeaderMap,
    name: header::HeaderName,
    weak: bool,
) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .any(|value| {
            if value.trim() == "*" {
                return true;
            }
            // Commas inside an opaque quoted tag are not list separators.
            let mut quoted = false;
            value
                .split(|c| {
                    if c == '"' {
                        quoted = !quoted;
                    }
                    c == ',' && !quoted
                })
                .any(|tag| {
                    let tag = tag.trim();
                    let tag = if weak {
                        tag.strip_prefix("W/").unwrap_or(tag)
                    } else {
                        tag
                    };
                    tag.as_bytes() == etag.as_bytes()
                })
        })
}
pub(crate) fn etag_precondition(etag: &HeaderValue, headers: &HeaderMap) -> Option<StatusCode> {
    if headers.contains_key(header::IF_MATCH)
        && !matches_etag(etag, headers, header::IF_MATCH, false)
    {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    if matches_etag(etag, headers, header::IF_NONE_MATCH, true) {
        return Some(StatusCode::NOT_MODIFIED);
    }
    None
}
pub(crate) struct Snapshot {
    pub enabled: bool,
    pub trailing_slash: bool,
    pub runtime_enabled: bool,
    pub custom_not_found: bool,
    pub security: crate::security::SecurityConfig,
    security_headers: HeaderMap,
    pub allowed_hosts: Vec<axum::http::uri::Authority>,
    pub observability: crate::observability::Config,
    redirects: crate::redirects::Redirects,
    dist: PathBuf,
    _lease: Option<fs::File>,
    pages: BTreeSet<String>,
    pub(crate) static_json: BTreeMap<String, String>,
    entries: BTreeMap<String, CacheEntry>,
    compressed: BTreeSet<String>,
    prefetch_version: Option<HeaderValue>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            trailing_slash: true,
            runtime_enabled: false,
            custom_not_found: false,
            security: Default::default(),
            security_headers: HeaderMap::new(),
            allowed_hosts: Vec::new(),
            observability: Default::default(),
            redirects: Default::default(),
            dist: PathBuf::new(),
            _lease: None,
            pages: BTreeSet::new(),
            static_json: BTreeMap::new(),
            entries: BTreeMap::new(),
            compressed: BTreeSet::new(),
            prefetch_version: None,
        }
    }
}
impl Snapshot {
    pub(crate) fn static_json_asset(&self, path: &str, source: Option<&str>) -> Option<String> {
        if self.static_json.is_empty() || !(path == "/api" || path.starts_with("/api/")) {
            return None;
        }
        let file = format!("{}/index.json", path.strip_prefix('/')?);
        let recorded = self.static_json.get(&file)?;
        (source.is_none_or(|source| source == recorded)).then_some(file)
    }
    pub fn from_files<'a>(
        config: &Config,
        dist: &Path,
        lease: Option<fs::File>,
        verify_hash: bool,
        redirects: crate::redirects::Redirects,
        custom_not_found: bool,
        files: impl Iterator<
            Item = (
                &'a str,
                &'a str,
                bool,
                bool,
                bool,
                Option<crate::file_index::Stamp>,
                bool,
            ),
        >,
    ) -> Self {
        let security_config = config.security.clone();
        let observability = config.observability;
        let trailing_slash = config.routing.trailing_slash;
        let runtime_enabled = config.routing.runtime;
        let compression = config.compression.enabled;
        let gzip = compression && config.compression.gzip;
        let brotli = compression && config.compression.brotli;
        let prefetch_enabled = config.prefetch.enabled;
        let config = &config.cache;

        let mut pages = BTreeSet::new();
        let mut compressed = BTreeSet::new();
        let entries: BTreeMap<String, CacheEntry> = files
            .filter_map(
                |(name, hash, immutable, html, page, verified_stamp, sidecar)| {
                    if !trailing_slash
                        && page
                        && let Some(folder) = name.strip_suffix("/index.html")
                    {
                        pages.insert(folder.to_owned());
                    }
                    if !config.enabled && !compression {
                        return None;
                    }
                    let path = dist.join(name);
                    let metadata = fs::symlink_metadata(&path).ok()?;
                    let stamp = FileStamp::from_metadata(&metadata)?;
                    if !verify_hash
                        && verified_stamp.is_some()
                        && crate::file_index::Stamp::from_metadata(&metadata) != verified_stamp
                    {
                        return None;
                    }
                    if verify_hash
                        && (crate::file_index::digest_file(&path).ok()? != hash
                            || FileStamp::read(&path) != Some(stamp))
                    {
                        return None;
                    }
                    if sidecar
                        && ((gzip && name.ends_with(".gz")) || (brotli && name.ends_with(".br")))
                    {
                        compressed.insert(name.to_owned());
                    }
                    let control = if immutable {
                        format!("public, max-age={}, immutable", config.immutable_max_age)
                    } else {
                        format!(
                            "public, max-age={}, must-revalidate",
                            if html {
                                config.html_max_age
                            } else {
                                config.unversioned_max_age
                            }
                        )
                    };
                    let etag = HeaderValue::from_str(&format!("\"{hash}\"")).ok()?;
                    let control = HeaderValue::from_str(&control).ok()?;
                    Some((
                        name.to_owned(),
                        CacheEntry {
                            etag,
                            control,
                            html,
                            path,
                            stamp,
                        },
                    ))
                },
            )
            .collect();
        // The no-store revision document belongs to this pinned, checked
        // publication. Static HTML may carry this token for application-level
        // speculative revalidation, independently of HTTP cache freshness.
        let prefetch_version = (prefetch_enabled && config.enabled)
            .then(|| entries.get(crate::prefetch::VERSION_PATH))
            .flatten()
            .filter(|entry| entry.current())
            .and_then(|_| fs::read_to_string(dist.join(crate::prefetch::VERSION_PATH)).ok())
            .filter(|value| {
                value.len() == 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
            .and_then(|value| HeaderValue::from_str(&value).ok());
        Self {
            enabled: config.enabled,
            trailing_slash,
            runtime_enabled,
            custom_not_found,
            security_headers: security_config.prepared_headers(),
            allowed_hosts: crate::security::requests::prepare_hosts(&security_config),
            security: security_config,
            observability,
            redirects,
            dist: dist.to_owned(),
            _lease: lease,
            pages,
            static_json: BTreeMap::new(),
            entries,
            compressed,
            prefetch_version,
        }
    }

    pub(crate) fn prefetch_version(&self) -> Option<&HeaderValue> {
        self.entries
            .get(crate::prefetch::VERSION_PATH)
            .filter(|entry| entry.current())?;
        self.prefetch_version.as_ref()
    }
    pub(crate) fn apply_security(&self, headers: &mut HeaderMap) {
        for (name, value) in &self.security_headers {
            if !headers.contains_key(name) {
                headers.insert(name.clone(), value.clone());
            }
        }
    }
    pub(crate) fn output(&self) -> Option<&Path> {
        (!self.dist.as_os_str().is_empty()).then_some(&self.dist)
    }
    pub fn redirect(&self, path: &str) -> Option<&crate::redirects::Rule> {
        let key = crate::redirects::key(path)?;
        let rule = self.redirects.get(&key)?;
        if self.static_source_exists(&key) {
            return None;
        }
        if crate::redirects::key(&rule.to).is_none()
            || !matches!(rule.status, 301 | 302 | 307 | 308)
        {
            return None;
        }
        if rule.target_file.as_ref().is_some_and(|name| {
            !safe_relative(name) || FileStamp::read(&self.dist.join(name)).is_none()
        }) {
            return None;
        }
        Some(rule)
    }
    fn static_source_exists(&self, key: &str) -> bool {
        if key == "/" {
            return FileStamp::read(&self.dist.join("index.html")).is_some();
        }
        let Some(raw) = key.strip_prefix('/') else {
            return false;
        };
        let Ok(decoded) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
            return false;
        };
        if !safe_relative(&decoded) {
            return false;
        }
        let path = self.dist.join(decoded.as_ref());
        FileStamp::read(&path).is_some() || FileStamp::read(&path.join("index.html")).is_some()
    }
    /// Resolve only known concrete page routes; never reinterpret asset or API paths.
    pub fn slashless_page(&self, uri_path: &str) -> Option<String> {
        if self.trailing_slash {
            return None;
        }
        let decoded = percent_encoding::percent_decode_str(uri_path.strip_prefix('/')?)
            .decode_utf8()
            .ok()?;
        let name = decoded.trim_end_matches('/');
        if name.is_empty() || !safe_relative(name) || !self.pages.contains(name) {
            return None;
        }
        Some(format!("/{name}"))
    }
    /// Decode the URI once and validate each available representation once.
    pub(crate) fn representations(&self, uri_path: &str) -> Representations<'_> {
        let Some(name) = self.file_name(uri_path) else {
            return Representations::default();
        };
        let raw = self.entries.get(&name).filter(|e| e.current());
        if raw.is_none() || self.compressed.is_empty() {
            return Representations {
                raw,
                ..Default::default()
            };
        }
        let encoded = |suffix| {
            let name = format!("{name}.{suffix}");
            self.compressed
                .contains(&name)
                .then(|| self.entries.get(&name))
                .flatten()
                .filter(|e| e.current())
        };
        Representations {
            raw,
            br: encoded("br"),
            gzip: encoded("gz"),
        }
    }
    fn file_name(&self, uri_path: &str) -> Option<String> {
        let raw = uri_path.strip_prefix('/')?;
        let decoded = percent_encoding::percent_decode_str(raw)
            .decode_utf8()
            .ok()?;
        let file = if decoded.is_empty() {
            "index.html".to_owned()
        } else if decoded.ends_with('/') {
            format!("{decoded}index.html")
        } else {
            decoded.into_owned()
        };
        if !safe_relative(&file) {
            return None;
        }
        Some(file)
    }
}

#[derive(Default)]
pub(crate) struct Representations<'a> {
    pub raw: Option<&'a CacheEntry>,
    pub br: Option<&'a CacheEntry>,
    pub gzip: Option<&'a CacheEntry>,
}
impl Representations<'_> {
    /// After an asynchronous file-service call, recheck the stamp before
    /// attaching content-addressed validators to the chosen representation.
    pub(crate) fn selected(&self, suffix: Option<&str>) -> Option<&CacheEntry> {
        match suffix {
            Some("br") => self.br,
            Some("gz") => self.gzip,
            _ => self.raw,
        }
        .filter(|entry| entry.current())
    }
}

pub(crate) fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
