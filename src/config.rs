//! Optional, per-site configuration. No file or section is required.
use crate::metadata::Metadata;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path};
use url::Url;

pub const CONFIG_FILE: &str = "tisser.toml";
pub(crate) const LEGACY_CONFIG_FILE: &str = "next-rust.toml";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub site: SiteConfig,
    pub api: ApiConfig,
    pub routing: RoutingConfig,
    pub images: ImageConfig,
    pub sitemap: SitemapConfig,
    pub prefetch: PrefetchConfig,
    pub metadata: MetadataConfig,
    pub cache: CacheConfig,
    pub env: crate::env::EnvConfig,
    pub isr: crate::isr::IsrConfig,
    pub htmx: crate::htmx::HtmxConfig,
    pub compression: crate::compression::CompressionConfig,
    pub javascript: crate::javascript::JavascriptConfig,
    pub css: crate::css::CssConfig,
    pub navigation: crate::navigation::NavigationConfig,
    pub tooling: crate::tooling::ToolingConfig,
    pub security: crate::security::SecurityConfig,
    pub observability: crate::observability::Config,
    pub fonts: crate::fonts::Config,
}

/// Defaults for API routes with a dedicated response.json build source.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub static_by_default: bool,
    /// Share rows with an existing static collection by app-relative pattern.
    pub collections: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SiteConfig {
    /// Absolute HTTP(S) origin for canonical URLs and sitemaps.
    pub base_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    /// Render unenumerated paths through dynamic page templates at request time.
    pub runtime: bool,
    /// Canonical page URLs end in a slash by default; false preserves slashless URLs.
    pub trailing_slash: bool,
    pub max_concurrent: usize,
    /// Deadline for framework-owned async page data providers.
    pub provider_timeout_seconds: u64,
}
impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            runtime: false,
            trailing_slash: true,
            max_concurrent: 8,
            provider_timeout_seconds: 30,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Webp,
    Avif,
    #[serde(alias = "jpg")]
    Jpeg,
    Png,
}
impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Webp => "image/webp",
            Self::Avif => "image/avif",
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PngCompression {
    Fast,
    #[default]
    Default,
    Best,
}
/// How optimized variants are produced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageMode {
    #[serde(alias = "static", alias = "build")]
    BuildTime,
    #[serde(alias = "runtime", alias = "lazy")]
    OnDemand,
    #[default]
    Hybrid,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageOverride {
    pub enabled: Option<bool>,
    pub mode: Option<ImageMode>,
    pub prebuild_widths: Option<Vec<u32>>,
    pub convert: Option<bool>,
    pub widths: Option<Vec<u32>>,
    pub formats: Option<Vec<ImageFormat>>,
    pub quality: Option<u8>,
    pub avif_speed: Option<u8>,
    pub png_compression: Option<PngCompression>,
    pub webp_lossy: Option<bool>,
    pub placeholder: Option<bool>,
    pub placeholder_format: Option<ImageFormat>,
    pub max_pixels: Option<u64>,
    pub max_source_bytes: Option<usize>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageConfig {
    pub enabled: bool,
    /// Automatically optimize ordinary local img tags in rendered HTML.
    pub auto: bool,
    /// Legacy exact-width lookup API even in build-time mode.
    pub runtime: bool,
    /// Default hybrid: prebuild common widths, generate the rest on demand.
    pub mode: ImageMode,
    /// Empty selects the configured width nearest 640 for each source.
    pub prebuild_widths: Vec<u32>,
    /// Persistent runtime cache limits; prebuilt export artifacts are not evicted by these.
    #[serde(alias = "maximum_disk_cache_size")]
    pub cache_max_bytes: u64,
    pub cache_max_entries: usize,
    pub runtime_max_entry_bytes: usize,
    pub runtime_max_concurrent: usize,
    /// False keeps the source format; resizing/compression still runs.
    pub convert: bool,
    pub widths: Vec<u32>,
    pub formats: Vec<ImageFormat>,
    /// Lossy encoder quality for JPEG/AVIF and optional lossy WebP.
    pub quality: u8,
    pub avif_speed: u8,
    pub png_compression: PngCompression,
    pub webp_lossy: bool,
    pub placeholder: bool,
    pub placeholder_format: ImageFormat,
    pub sources: Vec<String>,
    pub max_pixels: u64,
    pub max_source_bytes: usize,
    /// Exact paths relative to public/. Per-source fields override project defaults.
    pub overrides: BTreeMap<String, ImageOverride>,
}
impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto: false,
            runtime: false,
            mode: ImageMode::Hybrid,
            prebuild_widths: Vec::new(),
            cache_max_bytes: 256 * 1024 * 1024,
            cache_max_entries: 1024,
            runtime_max_entry_bytes: 32 * 1024 * 1024,
            runtime_max_concurrent: 1,
            convert: true,
            widths: vec![320, 640, 1280],
            formats: vec![ImageFormat::Webp],
            quality: 80,
            avif_speed: 6,
            png_compression: PngCompression::Default,
            webp_lossy: false,
            placeholder: false,
            placeholder_format: ImageFormat::Webp,
            sources: Vec::new(),
            max_pixels: 40_000_000,
            max_source_bytes: 50 * 1024 * 1024,
            overrides: BTreeMap::new(),
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) struct EffectiveImage {
    pub mode: ImageMode,
    pub prebuild_widths: Vec<u32>,
    pub convert: bool,
    pub widths: Vec<u32>,
    pub formats: Vec<ImageFormat>,
    pub quality: u8,
    pub avif_speed: u8,
    pub png_compression: PngCompression,
    pub webp_lossy: bool,
    pub placeholder: bool,
    pub placeholder_format: ImageFormat,
    pub max_pixels: u64,
    pub max_source_bytes: usize,
}
impl EffectiveImage {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.widths.is_empty()
                && self.widths.len() <= 12
                && self.widths.iter().all(|w| (1..=8192).contains(w)),
            "image widths must contain 1–12 widths in 1..=8192"
        );
        ensure!(
            self.prebuild_widths.len() <= 12
                && self.prebuild_widths.iter().all(|w| self.widths.contains(w)),
            "prebuild_widths must be a subset of configured image widths"
        );
        ensure!(
            !self.convert || (!self.formats.is_empty() && self.formats.len() <= 4),
            "image conversion requires 1–4 configured formats"
        );
        ensure!(
            (1..=100).contains(&self.quality) && (1..=10).contains(&self.avif_speed),
            "invalid image quality or AVIF speed"
        );
        ensure!(
            matches!(
                self.placeholder_format,
                ImageFormat::Webp | ImageFormat::Jpeg
            ),
            "image placeholder_format must be webp or jpeg"
        );
        ensure!(
            (1..=100_000_000).contains(&self.max_pixels)
                && (1..=100 * 1024 * 1024).contains(&self.max_source_bytes),
            "invalid image source limits"
        );
        Ok(())
    }
}
impl ImageConfig {
    pub(crate) fn any_enabled(&self) -> bool {
        self.enabled || self.overrides.values().any(|o| o.enabled == Some(true))
    }
    fn resolve(&self, override_config: Option<&ImageOverride>) -> EffectiveImage {
        let empty = ImageOverride::default();
        let o = override_config.unwrap_or(&empty);
        EffectiveImage {
            mode: o.mode.unwrap_or(self.mode),
            prebuild_widths: o.prebuild_widths.clone().unwrap_or_else(|| {
                // An explicit per-image width override inherits only applicable common widths.
                self.prebuild_widths
                    .iter()
                    .copied()
                    .filter(|w| o.widths.as_ref().is_none_or(|v| v.contains(w)))
                    .collect()
            }),
            convert: o.convert.unwrap_or(self.convert),
            widths: o.widths.clone().unwrap_or_else(|| self.widths.clone()),
            formats: o.formats.clone().unwrap_or_else(|| self.formats.clone()),
            quality: o.quality.unwrap_or(self.quality),
            avif_speed: o.avif_speed.unwrap_or(self.avif_speed),
            png_compression: o.png_compression.unwrap_or(self.png_compression),
            webp_lossy: o.webp_lossy.unwrap_or(self.webp_lossy),
            placeholder: o.placeholder.unwrap_or(self.placeholder),
            placeholder_format: o.placeholder_format.unwrap_or(self.placeholder_format),
            max_pixels: o.max_pixels.unwrap_or(self.max_pixels),
            max_source_bytes: o.max_source_bytes.unwrap_or(self.max_source_bytes),
        }
    }
    pub(crate) fn effective(&self, path: &str) -> Option<EffectiveImage> {
        let o = self.overrides.get(path);
        let selected =
            self.enabled && (self.sources.is_empty() || self.sources.iter().any(|s| s == path));
        o.and_then(|o| o.enabled)
            .unwrap_or(selected)
            .then(|| self.resolve(o))
    }
    pub(crate) fn runtime_enabled(&self) -> bool {
        self.runtime
            || (self.enabled && self.mode != ImageMode::BuildTime)
            || self.overrides.iter().any(|(path, _)| {
                self.effective(path)
                    .is_some_and(|s| s.mode != ImageMode::BuildTime)
            })
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.cache_max_bytes <= 64 * 1024 * 1024 * 1024
                && self.cache_max_entries <= 100_000
                && (1..=128 * 1024 * 1024).contains(&self.runtime_max_entry_bytes)
                && (1..=8).contains(&self.runtime_max_concurrent),
            "invalid runtime image cache limits"
        );
        ensure!(
            self.sources
                .iter()
                .chain(self.overrides.keys())
                .all(|s| crate::build::safe_relative(s)),
            "image sources and override keys must be relative to public/"
        );
        if self.enabled {
            self.resolve(None).validate()?;
        }
        for path in self.overrides.keys() {
            if let Some(effective) = self.effective(path) {
                effective
                    .validate()
                    .with_context(|| format!("images.overrides.{path}"))?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SitemapConfig {
    pub enabled: bool,
    pub max_urls: usize,
    pub robots: bool,
    pub lastmod: LastmodMode,
    pub images: bool,
    pub hreflang: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LastmodMode {
    /// Prefer explicit dates; otherwise use observed per-page content changes.
    #[default]
    Auto,
    Explicit,
    Off,
}
impl Default for SitemapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_urls: 50_000,
            robots: false,
            lastmod: LastmodMode::Auto,
            images: false,
            hreflang: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrefetchMode {
    OptIn,
    #[default]
    OptOut,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrefetchConfig {
    pub enabled: bool,
    /// Default link behavior: ordinary anchors or only explicitly annotated anchors.
    pub mode: PrefetchMode,
    /// Independently choose which concrete static page targets are eligible.
    pub route_mode: PrefetchMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub exclude_noindex: bool,
    pub hover: bool,
    pub focus: bool,
    pub viewport: bool,
    pub hover_delay_ms: u64,
    pub respect_save_data: bool,
    pub skip_slow_connections: bool,
    pub max_entries: usize,
    pub max_concurrent: usize,
    pub ttl_seconds: u64,
    /// Revalidate the deployment revision while speculative entries exist.
    pub manifest_refresh_seconds: u64,
    /// Require an additional manifest revision request before each prefetched click.
    pub revalidate_on_click: bool,
    /// Estimated uncompressed document bytes; zero disables the corresponding budget.
    pub max_document_bytes: usize,
    pub max_total_bytes: usize,
}
impl Default for PrefetchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: PrefetchMode::OptOut,
            route_mode: PrefetchMode::OptOut,
            include: Vec::new(),
            exclude: Vec::new(),
            exclude_noindex: true,
            hover: true,
            focus: true,
            viewport: false,
            hover_delay_ms: 80,
            respect_save_data: true,
            skip_slow_connections: true,
            max_entries: 8,
            max_concurrent: 2,
            ttl_seconds: 300,
            manifest_refresh_seconds: 5,
            revalidate_on_click: false,
            max_document_bytes: 512 * 1024,
            max_total_bytes: 2 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetadataConfig {
    pub enabled: bool,
    pub auto_canonical: bool,
    pub data_title: bool,
    pub defaults: Metadata,
}
impl Default for MetadataConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_canonical: true,
            data_title: true,
            defaults: Metadata::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub enabled: bool,
    /// Use strong Unix file identities to avoid hashing unchanged files.
    /// Opt-in for trusted high-resolution local filesystems. Independent of
    /// HTTP cache.enabled; false (default) always hashes contents.
    pub incremental_index: bool,
    /// Create independent public generations using Btrfs snapshots when available.
    pub generation_snapshots: bool,
    pub fingerprint_assets: bool,
    pub immutable_max_age: u64,
    pub html_max_age: u64,
    pub unversioned_max_age: u64,
    /// Keep superseded immutable artifacts for clients with older HTML.
    pub retain_immutable_seconds: u64,
    pub extensions: Vec<String>,
}
impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            incremental_index: false,
            generation_snapshots: false,
            fingerprint_assets: true,
            immutable_max_age: 31_536_000,
            html_max_age: 0,
            unversioned_max_age: 0,
            retain_immutable_seconds: 604_800,
            extensions: [
                "css", "js", "mjs", "png", "jpg", "jpeg", "webp", "avif", "gif", "svg", "ico",
                "woff", "woff2", "ttf", "otf", "mp4", "webm", "mp3", "pdf", "json",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        }
    }
}

impl Config {
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        for name in [CONFIG_FILE, LEGACY_CONFIG_FILE] {
            let path = root.as_ref().join(name);
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", path.display()));
                }
            };
            let config: Self =
                toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
            config.validate()?;
            return Ok(config);
        }
        Ok(Self::default())
    }

    pub fn base_url(&self) -> Result<Option<Url>> {
        self.site.base_url.as_ref().map(|s| {
            let url = Url::parse(s).context("site.base_url must be an absolute HTTP(S) origin")?;
            ensure!(matches!(url.scheme(), "http" | "https") && url.host_str().is_some() && url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none() && url.path() == "/", "site.base_url must be an HTTP(S) origin without a path, credentials, query or fragment");
            Ok(url)
        }).transpose()
    }

    pub fn validate(&self) -> Result<()> {
        self.env.validate()?;
        self.fonts.validate()?;
        self.tooling.validate()?;
        self.security.validate()?;
        self.compression.validate()?;
        self.javascript.validate()?;
        self.css.validate()?;
        self.navigation.validate()?;
        self.isr.validate(self.routing.runtime)?;
        let base = self.base_url()?;
        ensure!(
            !self.routing.runtime || (1..=32).contains(&self.routing.max_concurrent),
            "routing.max_concurrent must be 1..=32"
        );
        ensure!(
            !self.images.runtime || self.images.any_enabled(),
            "images.runtime requires at least one enabled image policy"
        );
        if self.sitemap.enabled {
            ensure!(base.is_some(), "sitemap.enabled requires site.base_url");
            ensure!(
                (1..=50_000).contains(&self.sitemap.max_urls),
                "sitemap.max_urls must be 1..=50000"
            );
        }
        ensure!(
            (1..=3600).contains(&self.routing.provider_timeout_seconds),
            "routing.provider_timeout_seconds must be 1..=3600"
        );
        self.images.validate()?;
        if self.cache.enabled {
            ensure!(
                self.cache.immutable_max_age <= 31_536_000
                    && self.cache.html_max_age <= 31_536_000
                    && self.cache.unversioned_max_age <= 31_536_000
                    && self.cache.retain_immutable_seconds <= 31_536_000,
                "cache durations must be at most one year"
            );
            ensure!(
                self.cache.extensions.iter().all(|ext| !ext.is_empty()
                    && ext.len() <= 16
                    && ext.bytes().all(|b| b.is_ascii_alphanumeric())),
                "cache.extensions must be simple file extensions"
            );
        }
        if self.prefetch.enabled {
            ensure!(
                self.prefetch.hover_delay_ms <= 5000,
                "prefetch.hover_delay_ms must be at most 5000"
            );
            ensure!(
                self.prefetch.max_document_bytes <= 100 * 1024 * 1024
                    && self.prefetch.max_total_bytes <= 512 * 1024 * 1024,
                "prefetch byte budgets exceed supported limits"
            );
            let origin = base.clone().unwrap_or_else(|| {
                Url::parse("https://next-rust.invalid/").expect("internal origin")
            });
            for path in self.prefetch.include.iter().chain(&self.prefetch.exclude) {
                crate::sitemap::policy_key(&origin, path)?;
            }
            ensure!(
                (1..=32).contains(&self.prefetch.max_entries)
                    && (1..=self.prefetch.max_entries.min(8))
                        .contains(&self.prefetch.max_concurrent)
                    && (1..=300).contains(&self.prefetch.ttl_seconds)
                    && (1..=300).contains(&self.prefetch.manifest_refresh_seconds),
                "invalid prefetch limits (entries 1–32, concurrency 1–8, TTL 1–300s)"
            );
        }
        if self.metadata.enabled || self.sitemap.enabled {
            self.metadata.defaults.validate()?;
        }
        Ok(())
    }
}
