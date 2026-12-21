//! Local responsive images with prebuilt and bounded deferred variants; no network fetching.
use crate::{
    build::{digest, safe_relative},
    config::{EffectiveImage, ImageConfig, ImageFormat, ImageMode, PngCompression},
    file_index::AssetData,
    metadata::escape,
};
use anyhow::{Context, Result, ensure};
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageEncoder, ImageReader,
    codecs::{
        avif::AvifEncoder,
        gif::GifDecoder,
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType as PngFilter, PngDecoder, PngEncoder},
        webp::{WebPDecoder, WebPEncoder},
    },
    imageops::FilterType,
};
use minijinja::{
    Error, ErrorKind,
    value::{Kwargs, Value as TemplateValue},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    sync::Arc,
};

mod color;
mod lossy;
pub(crate) use lossy::version as lossy_webp_version;

const SOURCE_METADATA_VERSION: u32 = 2;
const JPEG_PLACEHOLDER_QUALITY: u8 = 50;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ImageInfo {
    pub source_hash: String,
    #[serde(default)]
    metadata_version: u32,
    #[serde(default)]
    has_alpha: bool,
    #[serde(default)]
    color_supported: bool,
    #[serde(default)]
    gif_placeholder_safe: bool,
    pub fingerprint: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub native_format: Option<ImageFormat>,
    #[serde(default)]
    pub animated: Option<bool>,
    pub variants: Vec<VariantInfo>,
    #[serde(default)]
    pub placeholder: Option<VariantInfo>,
    #[serde(default)]
    pub generation: Option<Generation>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct VariantInfo {
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    pub path: String,
    #[serde(default)]
    pub deferred: bool,
    #[serde(default)]
    pub placeholder: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Generation {
    pub encoder: String,
    #[serde(default)]
    pub configuration: String,
    pub quality: u8,
    pub speed: u8,
    pub png_compression: PngCompression,
    #[serde(default)]
    pub webp_encoder: Option<String>,
    pub max_pixels: u64,
    pub max_source_bytes: usize,
}
pub(crate) type ImageCatalog = BTreeMap<String, ImageInfo>;

pub(crate) struct ImageVariant {
    pub source_path: String,
    bytes: Arc<AssetData>,
    pub info: VariantInfo,
    pub(crate) generation: Generation,
}

impl ImageVariant {
    pub(crate) fn source_bytes(&self) -> u64 {
        self.bytes.len()
    }

    pub fn encode(&self, decoded: &mut Option<DynamicImage>) -> Result<Vec<u8>> {
        if decoded.is_none() {
            let bytes = self.bytes.bytes()?;
            *decoded = Some(
                color::decode(bytes.as_ref(), self.generation.max_pixels)
                    .with_context(|| format!("decode {}", self.source_path))?,
            );
        }
        let source = decoded.as_ref().expect("image decoded");
        ensure!(
            u64::from(source.width()) * u64::from(source.height()) <= self.generation.max_pixels,
            "image exceeds decoded pixel limit"
        );
        let resized = if source.width() == self.info.width && source.height() == self.info.height {
            source.clone()
        } else {
            source.resize_exact(self.info.width, self.info.height, FilterType::Lanczos3)
        };
        let resized = if self.info.placeholder {
            resized.blur(1.2)
        } else {
            resized
        };
        let mut bytes = Vec::new();
        let (w, h) = (resized.width(), resized.height());
        match self.info.format {
            ImageFormat::Jpeg => {
                let rgb = if resized.color().has_alpha() {
                    let rgba = resized.to_rgba8();
                    image::RgbImage::from_fn(w, h, |x, y| {
                        let p = rgba.get_pixel(x, y).0;
                        let a = u16::from(p[3]);
                        let blend =
                            |v: u8| ((u16::from(v) * a + 255 * (255 - a) + 127) / 255) as u8;
                        image::Rgb([blend(p[0]), blend(p[1]), blend(p[2])])
                    })
                } else {
                    resized.to_rgb8()
                };
                let quality = if self.info.placeholder {
                    JPEG_PLACEHOLDER_QUALITY
                } else {
                    self.generation.quality
                };
                JpegEncoder::new_with_quality(&mut bytes, quality).write_image(
                    rgb.as_raw(),
                    w,
                    h,
                    image::ExtendedColorType::Rgb8,
                )?;
            }
            ImageFormat::Png => {
                let encoder = PngEncoder::new_with_quality(
                    &mut bytes,
                    match self.generation.png_compression {
                        PngCompression::Fast => CompressionType::Fast,
                        PngCompression::Default => CompressionType::Default,
                        PngCompression::Best => CompressionType::Best,
                    },
                    PngFilter::Adaptive,
                );
                // Preserve grayscale/alpha and native 16-bit samples.
                encoder.write_image(resized.as_bytes(), w, h, resized.color().into())?;
            }
            ImageFormat::Webp => {
                let img = resized.to_rgba8();
                if self.generation.webp_encoder.is_some() && !self.info.placeholder {
                    return lossy::encode(&img, self.generation.quality);
                }
                WebPEncoder::new_lossless(&mut bytes).write_image(
                    img.as_raw(),
                    w,
                    h,
                    image::ExtendedColorType::Rgba8,
                )?;
            }
            ImageFormat::Avif => {
                let img = resized.to_rgba8();
                AvifEncoder::new_with_speed_quality(
                    &mut bytes,
                    self.generation.speed,
                    self.generation.quality,
                )
                .with_num_threads(Some(2))
                .write_image(
                    img.as_raw(),
                    w,
                    h,
                    image::ExtendedColorType::Rgba8,
                )?;
            }
        }
        Ok(bytes)
    }
}

// GIF decoders always report RGBA, even for fully opaque animations. A CSS
// background preview is safe only if every displayed canvas is opaque. Inspect
// frame descriptors and disposal operations without decompressing the animation.
// If a full opaque canvas cannot be proved, retain the original without a blur.
fn gif_is_opaque(bytes: &[u8]) -> Result<bool, gif::DecodingError> {
    use gif::DisposalMethod;
    let mut options = gif::DecodeOptions::new();
    options.skip_frame_decoding(true);
    options.check_frame_consistency(true);
    let mut decoder = options.read_info(Cursor::new(bytes))?;
    let (width, height) = (decoder.width(), decoder.height());
    let mut canvas_opaque = false;
    let mut saw_frame = false;
    while let Some(frame) = decoder.next_frame_info()? {
        saw_frame = true;
        let covers_canvas = frame.left == 0
            && frame.top == 0
            && frame.width == width
            && frame.height == height
            && frame.transparent.is_none();
        if !canvas_opaque && !covers_canvas {
            return Ok(false);
        }
        canvas_opaque = match frame.dispose {
            DisposalMethod::Any | DisposalMethod::Keep => true,
            // The restored background may be transparent in a browser.
            DisposalMethod::Background => false,
            DisposalMethod::Previous => canvas_opaque,
        };
    }
    Ok(saw_frame)
}

fn supported(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "ico" | "qoi" | "tif" | "tiff"
        )
    })
}

pub(crate) fn selected_source(config: &ImageConfig, path: &str) -> Result<Option<EffectiveImage>> {
    let Some(effective) = config.effective(path) else {
        return Ok(None);
    };
    if !supported(path) {
        ensure!(
            !config.sources.iter().any(|s| s == path) && !config.overrides.contains_key(path),
            "unsupported image format: {path} (PNG, JPEG, WebP, GIF, BMP, ICO, QOI and TIFF supported)"
        );
        return Ok(None);
    }
    Ok(Some(effective))
}

/// Delivery policy is independent of the content URL but must match at no-build startup.
pub(crate) fn configuration_key(settings: &EffectiveImage) -> String {
    let widths: BTreeSet<_> = settings.widths.iter().copied().collect();
    let prebuilt: BTreeSet<_> = settings.prebuild_widths.iter().copied().collect();
    let formats: BTreeSet<_> = settings.formats.iter().copied().collect();
    // Preserve existing configuration keys for the default preview policy.
    let placeholder = if settings.placeholder && settings.placeholder_format != ImageFormat::Webp {
        serde_json::json!([true, settings.placeholder_format])
    } else {
        serde_json::Value::Bool(settings.placeholder)
    };
    digest(
        &serde_json::to_vec(&(
            settings.mode,
            widths,
            prebuilt,
            settings.convert,
            formats,
            settings.quality,
            settings.avif_speed,
            settings.png_compression,
            settings.webp_lossy,
            placeholder,
            settings.max_pixels,
            settings.max_source_bytes,
        ))
        .expect("serialize image configuration"),
    )
}

fn variant_key(
    source_hash: &str,
    width: u32,
    height: u32,
    format: ImageFormat,
    generation: &Generation,
    placeholder: bool,
) -> Result<String> {
    let parameters = match format {
        ImageFormat::Avif => serde_json::json!([generation.quality, generation.speed]),
        ImageFormat::Jpeg if placeholder => {
            serde_json::json!(["tiny-blur", 1.2, JPEG_PLACEHOLDER_QUALITY])
        }
        ImageFormat::Jpeg => serde_json::json!([generation.quality, "white-composite"]),
        ImageFormat::Png => serde_json::json!(generation.png_compression),
        ImageFormat::Webp if placeholder => serde_json::json!(["tiny-blur", 1.2]),
        ImageFormat::Webp => generation
            .webp_encoder
            .as_ref()
            .map_or(serde_json::Value::Null, |version| {
                serde_json::json!([version, generation.quality])
            }),
    };
    Ok(digest(&serde_json::to_vec(&(
        &generation.encoder,
        source_hash,
        width,
        height,
        format,
        parameters,
    ))?))
}
pub(crate) fn valid_variant_key(
    source_hash: &str,
    variant: &VariantInfo,
    generation: &Generation,
) -> bool {
    variant_key(
        source_hash,
        variant.width,
        variant.height,
        variant.format,
        generation,
        variant.placeholder,
    )
    .is_ok_and(|key| {
        variant.path == format!("_next-rust/images/{key}.{}", variant.format.extension())
    })
}
pub(crate) fn encoder_revision(application_lock: &str) -> String {
    digest(
        &[
            include_bytes!("images.rs").as_slice(),
            include_bytes!("images/color.rs").as_slice(),
            include_bytes!("images/lossy.rs").as_slice(),
            include_bytes!("../Cargo.lock").as_slice(),
            application_lock.as_bytes(),
        ]
        .concat(),
    )
}
impl ImageVariant {
    pub(crate) fn runtime(
        source_path: String,
        bytes: Vec<u8>,
        info: VariantInfo,
        generation: Generation,
    ) -> Self {
        Self {
            source_path,
            bytes: AssetData::memory(bytes),
            info,
            generation,
        }
    }
}

pub(crate) fn prepare(
    config: &ImageConfig,
    assets: impl Iterator<Item = (String, Arc<AssetData>, String)>,
    previous: &ImageCatalog,
    application_lock: &str,
) -> Result<(ImageCatalog, Vec<ImageVariant>)> {
    let mut catalog = ImageCatalog::new();
    let mut variants = Vec::new();
    if !config.any_enabled() {
        return Ok((catalog, variants));
    }
    let selected: BTreeSet<_> = config
        .sources
        .iter()
        .chain(config.overrides.keys())
        .filter(|path| config.effective(path).is_some())
        .cloned()
        .collect();
    let encoder = encoder_revision(application_lock);
    let mut webp_version = None;
    for (path, bytes, source_hash) in assets {
        let Some(settings) = selected_source(config, &path)? else {
            continue;
        };
        ensure!(
            bytes.len() <= settings.max_source_bytes as u64,
            "image exceeds max_source_bytes: {path}"
        );
        let (width, height, native, animated, has_alpha, color_supported, gif_placeholder_safe) =
            if let Some(info) = previous.get(&path).filter(|info| {
                info.source_hash == source_hash
                    && info.metadata_version == SOURCE_METADATA_VERSION
                    && info.animated.is_some()
            }) {
                (
                    info.width,
                    info.height,
                    info.native_format,
                    info.animated.expect("known animation"),
                    info.has_alpha,
                    info.color_supported,
                    info.gif_placeholder_safe,
                )
            } else {
                let source_bytes = bytes.bytes()?;
                let mut reader =
                    ImageReader::new(Cursor::new(source_bytes.as_ref())).with_guessed_format()?;
                reader.limits(color::limits(settings.max_pixels));
                let format = reader.format().context("unknown image format")?;
                let native = match format {
                    image::ImageFormat::Jpeg => Some(ImageFormat::Jpeg),
                    image::ImageFormat::Png => Some(ImageFormat::Png),
                    image::ImageFormat::WebP => Some(ImageFormat::Webp),
                    image::ImageFormat::Gif
                    | image::ImageFormat::Bmp
                    | image::ImageFormat::Ico
                    | image::ImageFormat::Qoi
                    | image::ImageFormat::Tiff => None,
                    _ => anyhow::bail!("unsupported image bytes: {path}"),
                };
                let mut decoder = reader
                    .into_decoder()
                    .with_context(|| format!("inspect image {path}"))?;
                let (w, h) = decoder.dimensions();
                ensure!(
                    w > 0 && h > 0 && u64::from(w) * u64::from(h) <= settings.max_pixels,
                    "image exceeds dimension/pixel limits: {path}"
                );
                let (w, h) = color::dimensions(w, h, decoder.orientation()?);
                let has_alpha = decoder.color_type().has_alpha();
                let icc = decoder.icc_profile()?;
                let color_supported = color::profile_supported(icc.as_deref());
                let gif_placeholder_safe = format == image::ImageFormat::Gif
                    && gif_is_opaque(source_bytes.as_ref()).unwrap_or(false);
                let animated = match format {
                    image::ImageFormat::Png => PngDecoder::with_limits(
                        Cursor::new(source_bytes.as_ref()),
                        color::limits(settings.max_pixels),
                    )?
                    .is_apng()?,
                    image::ImageFormat::WebP => {
                        WebPDecoder::new(Cursor::new(source_bytes.as_ref()))?.has_animation()
                    }
                    image::ImageFormat::Gif => {
                        let mut gif = GifDecoder::new(Cursor::new(source_bytes.as_ref()))?;
                        gif.set_limits(color::limits(settings.max_pixels))?;
                        let mut frames = gif.into_frames();
                        let _ = frames.next().transpose()?;
                        frames.next().transpose()?.is_some()
                    }
                    image::ImageFormat::Tiff => {
                        tiff::decoder::Decoder::new(Cursor::new(source_bytes.as_ref()))?
                            .more_images()
                    }
                    _ => false,
                };
                (
                    w,
                    h,
                    native,
                    animated,
                    has_alpha,
                    color_supported,
                    gif_placeholder_safe,
                )
            };
        ensure!(
            width > 0
                && height > 0
                && u64::from(width) * u64::from(height) <= settings.max_pixels
                && width <= 100_000
                && height <= 100_000,
            "image exceeds dimension/pixel limits: {path}"
        );
        // Clamp to original dimensions and deduplicate widths; never upscale.
        let widths: BTreeSet<_> = settings.widths.iter().map(|w| (*w).min(width)).collect();
        let mut prebuilt: BTreeSet<u32> = settings
            .prebuild_widths
            .iter()
            .map(|w| (*w).min(width))
            .collect();
        if prebuilt.is_empty()
            && let Some(w) = widths.iter().min_by_key(|w| w.abs_diff(640))
        {
            prebuilt.insert(*w);
        }
        let formats: BTreeSet<_> = if animated || !color_supported {
            BTreeSet::new()
        } else if settings.convert {
            settings.formats.iter().copied().collect()
        } else {
            native.into_iter().collect()
        };
        let webp_encoder = if settings.webp_lossy && formats.contains(&ImageFormat::Webp) {
            if webp_version.is_none() {
                webp_version = Some(lossy::version()?);
            }
            webp_version.clone()
        } else {
            None
        };
        let generation = Generation {
            encoder: encoder.clone(),
            configuration: configuration_key(&settings),
            quality: settings.quality,
            speed: settings.avif_speed,
            png_compression: settings.png_compression,
            webp_encoder,
            max_pixels: settings.max_pixels,
            max_source_bytes: settings.max_source_bytes,
        };
        let mut info = ImageInfo {
            source_hash: source_hash.clone(),
            metadata_version: SOURCE_METADATA_VERSION,
            has_alpha,
            color_supported,
            gif_placeholder_safe,
            fingerprint: String::new(),
            width,
            height,
            native_format: native,
            animated: Some(animated),
            variants: Vec::new(),
            placeholder: None,
            generation: Some(generation.clone()),
        };
        for format in formats {
            for &w in &widths {
                let h = ((u64::from(height) * u64::from(w) + u64::from(width) / 2)
                    / u64::from(width))
                .max(1) as u32;
                let key = variant_key(&source_hash, w, h, format, &generation, false)?;
                let variant = VariantInfo {
                    width: w,
                    height: h,
                    format,
                    path: format!("_next-rust/images/{}.{}", key, format.extension()),
                    placeholder: false,
                    deferred: match settings.mode {
                        ImageMode::BuildTime => false,
                        ImageMode::OnDemand => true,
                        ImageMode::Hybrid => !prebuilt.contains(&w),
                    },
                };
                info.variants.push(variant.clone());
                if !variant.deferred {
                    variants.push(ImageVariant {
                        source_path: path.clone(),
                        bytes: Arc::clone(&bytes),
                        info: variant,
                        generation: generation.clone(),
                    });
                }
            }
        }
        if settings.placeholder
            && color_supported
            && ((!animated && !has_alpha) || gif_placeholder_safe)
        {
            let largest = width.max(height);
            let limit = largest.min(16);
            let scale = |n: u32| {
                ((u64::from(n) * u64::from(limit) + u64::from(largest) / 2) / u64::from(largest))
                    .max(1) as u32
            };
            let (w, h) = (scale(width), scale(height));
            let format = settings.placeholder_format;
            let key = variant_key(&source_hash, w, h, format, &generation, true)?;
            let variant = VariantInfo {
                width: w,
                height: h,
                format,
                path: format!("_next-rust/images/{key}.{}", format.extension()),
                deferred: false,
                placeholder: true,
            };
            variants.push(ImageVariant {
                source_path: path.clone(),
                bytes: Arc::clone(&bytes),
                info: variant.clone(),
                generation: generation.clone(),
            });
            info.placeholder = Some(variant);
        }
        info.fingerprint = digest(&serde_json::to_vec(&(
            &info.source_hash,
            info.width,
            info.height,
            info.placeholder.as_ref().map(|p| &p.path),
            info.variants
                .iter()
                .map(|v| (&v.path, v.width, v.height, v.format))
                .collect::<Vec<_>>(),
        ))?);
        catalog.insert(path, info);
    }
    for path in selected {
        ensure!(
            catalog.contains_key(&path),
            "configured image source not found: {path}"
        );
    }
    Ok((catalog, variants))
}

fn placeholder_style(info: &ImageInfo) -> Option<(String, String)> {
    let placeholder = info.placeholder.as_ref()?;
    let (stem, _) = placeholder.path.rsplit_once('.')?;
    let hash = stem.rsplit('/').next()?;
    Some((format!("tiss-blur-{hash}"), format!("{stem}.css")))
}

pub(crate) fn placeholder_styles(catalog: &ImageCatalog) -> BTreeMap<String, Vec<u8>> {
    catalog.values().filter_map(|info| {
        let (class, css) = placeholder_style(info)?;
        let image = &info.placeholder.as_ref()?.path;
        let rule = format!(".{class}{{background-image:url('/{image}');background-size:cover;background-position:center;background-repeat:no-repeat}}");
        Some((css, rule.into_bytes()))
    }).collect()
}

/// A body stylesheet can suspend rendering midway through an article. Keep
/// generated placeholder CSS in the document head, deduplicated and scoped
/// to its content-addressed image class. Fragments retain the local links.
pub(crate) fn hoist_placeholder_styles(html: String) -> Result<String> {
    if !html.contains("data-tisser-image-placeholder") {
        return Ok(html);
    }
    let mut has_head = false;
    let mut styles = std::collections::BTreeSet::new();
    let stripped = lol_html::rewrite_str(
        &html,
        lol_html::RewriteStrSettings::new()
            .append_element_content_handler(lol_html::element!("head", |_| {
                has_head = true;
                Ok(())
            }))
            .append_element_content_handler(lol_html::element!(
                "link[data-tisser-image-placeholder]",
                |el| {
                    let Some(href) = el.get_attribute("href") else {
                        return Ok(());
                    };
                    let valid = href
                        .strip_prefix("/_next-rust/images/")
                        .and_then(|name| name.strip_suffix(".css"))
                        .is_some_and(|hash| {
                            hash.len() == 64
                                && hash
                                    .bytes()
                                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                        });
                    if valid
                        && el.get_attribute("rel").as_deref() == Some("stylesheet")
                        && el.attributes().len() == 3
                    {
                        styles.insert(href);
                        el.remove();
                    }
                    Ok(())
                }
            )),
    )?;
    if !has_head || styles.is_empty() {
        return Ok(html);
    }
    let links = styles
        .into_iter()
        .map(|href| {
            format!("<link rel=\"stylesheet\" href=\"{href}\" data-tisser-image-placeholder>")
        })
        .collect::<String>();
    Ok(lol_html::rewrite_str(
        &stripped,
        lol_html::RewriteStrSettings::new().append_element_content_handler(lol_html::element!(
            "head",
            |el| {
                el.append(&links, lol_html::html_content::ContentType::Html);
                Ok(())
            }
        )),
    )?)
}

fn responsive_sources(info: &ImageInfo, sizes: &str) -> String {
    let mut html = String::new();
    for format in [
        ImageFormat::Avif,
        ImageFormat::Webp,
        ImageFormat::Jpeg,
        ImageFormat::Png,
    ] {
        let srcset = info
            .variants
            .iter()
            .filter(|v| v.format == format)
            .map(|v| format!("/{} {}w", v.path, v.width))
            .collect::<Vec<_>>()
            .join(", ");
        if !srcset.is_empty() {
            html.push_str(&format!(
                "<source type=\"{}\" srcset=\"{}\" sizes=\"{}\">",
                format.mime_type(),
                escape(&srcset),
                escape(sizes)
            ));
        }
    }
    html
}
pub(crate) type AutoDependencies = BTreeMap<String, Option<String>>;
/// Enhance ordinary HTML without losing author's original img attributes or
/// nesting pictures. Source resolution is local-only and follows page URL semantics.
pub(crate) fn decorate_html(
    html: String,
    base: &url::Url,
    route: &str,
    allow_relative: bool,
    catalog: &ImageCatalog,
) -> Result<(String, AutoDependencies)> {
    use lol_html::{
        RewriteStrSettings, element,
        html_content::{ContentType, UserData},
        rewrite_str,
    };
    let mut deps = AutoDependencies::new();
    let lowercase = html.to_ascii_lowercase();
    if !lowercase.contains("<img") || lowercase.contains("<base") {
        return Ok((html, deps));
    }
    let page = base.join(if route.is_empty() { "/" } else { route })?;
    let html = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(
                // UserData stays on this element across handlers; it never enters HTML.
                element!("picture img", |el| {
                    el.set_user_data(true);
                    Ok(())
                }),
            )
            .append_element_content_handler(element!("img[src]", |el| {
                if el.user_data().downcast_ref::<bool>() == Some(&true)
                    || el.has_attribute("srcset")
                    || el.has_attribute("data-no-optimize")
                    || el
                        .get_attribute("data-optimize")
                        .is_some_and(|v| v.eq_ignore_ascii_case("false"))
                {
                    return Ok(());
                }
                let Some(raw) = el.get_attribute("src") else {
                    return Ok(());
                };
                let decoded = html_escape::decode_html_entities(&raw);
                let raw = decoded.trim();
                if raw.is_empty()
                    || raw.starts_with("//")
                    || raw.contains(['?', '#', '\\'])
                    || raw.chars().any(char::is_control)
                    || (!allow_relative && !raw.starts_with('/'))
                    || url::Url::parse(raw).is_ok()
                {
                    return Ok(());
                }
                let Ok(url) = page.join(raw) else {
                    return Ok(());
                };
                if url.origin() != base.origin() {
                    return Ok(());
                }
                let Ok(path) =
                    percent_encoding::percent_decode_str(url.path().trim_start_matches('/'))
                        .decode_utf8()
                else {
                    return Ok(());
                };
                if !safe_relative(&path) || path.starts_with("_next-rust/") || !supported(&path) {
                    return Ok(());
                }
                let info = catalog.get(path.as_ref());
                deps.insert(path.into_owned(), info.map(|i| i.fingerprint.clone()));
                let Some(info) = info else {
                    return Ok(());
                };
                let width = el.get_attribute("width");
                let height = el.get_attribute("height");
                let positive = |v: &str| v.parse::<u32>().ok().filter(|v| *v > 0);
                match (width.as_deref(), height.as_deref()) {
                    (None, None) => {
                        el.set_attribute("width", &info.width.to_string())?;
                        el.set_attribute("height", &info.height.to_string())?;
                    }
                    (Some(w), None) => {
                        if let Some(w) = positive(w) {
                            let h = ((u64::from(w) * u64::from(info.height)
                                + u64::from(info.width) / 2)
                                / u64::from(info.width))
                            .max(1);
                            el.set_attribute("height", &h.to_string())?;
                        }
                    }
                    (None, Some(h)) => {
                        if let Some(h) = positive(h) {
                            let w = ((u64::from(h) * u64::from(info.width)
                                + u64::from(info.height) / 2)
                                / u64::from(info.height))
                            .max(1);
                            el.set_attribute("width", &w.to_string())?;
                        }
                    }
                    _ => {}
                }
                if !el.has_attribute("loading") {
                    let eager = el
                        .get_attribute("fetchpriority")
                        .is_some_and(|v| v.eq_ignore_ascii_case("high"));
                    el.set_attribute("loading", if eager { "eager" } else { "lazy" })?;
                }
                if !el.has_attribute("decoding") {
                    el.set_attribute("decoding", "async")?;
                }
                if let Some((class, css)) = placeholder_style(info) {
                    let previous = el.get_attribute("class").unwrap_or_default();
                    let previous = html_escape::decode_html_entities(&previous);
                    // The image() helper already attached the preview to
                    // original-only images such as animated GIFs.
                    if !previous.split_ascii_whitespace().any(|name| name == class) {
                        el.set_attribute("class", format!("{previous} {class}").trim())?;
                        el.before(
                            &format!("<link rel=\"stylesheet\" href=\"/{css}\" data-tisser-image-placeholder>"),
                            ContentType::Html,
                        );
                    }
                }
                if !info.variants.is_empty() {
                    let sizes = el
                        .get_attribute("sizes")
                        .map(|v| html_escape::decode_html_entities(&v).into_owned())
                        .unwrap_or_else(|| {
                            width.as_deref().and_then(positive).map_or_else(
                                || "100vw".to_owned(),
                                |w| format!("(max-width: {w}px) 100vw, {w}px"),
                            )
                        });
                    let prefix = format!("<picture>{}", responsive_sources(info, &sizes));
                    el.before(&prefix, ContentType::Html);
                    el.after("</picture>", ContentType::Html);
                }
                Ok(())
            })),
    )?;
    Ok((html, deps))
}

/// HTML helper for MiniJinja: `image('/photo.jpg', 'alt', sizes='100vw', priority=true)`.
pub(crate) fn render_image(
    src: &str,
    alt: &str,
    kwargs: Kwargs,
    catalog: &ImageCatalog,
) -> Result<TemplateValue, Error> {
    let path = src
        .strip_prefix('/')
        .filter(|s| safe_relative(s) && !s.contains(['?', '#']) && !s.chars().any(char::is_control))
        .ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidOperation,
                "image source must be a root-relative public path",
            )
        })?;
    let sizes: Option<String> = kwargs.get("sizes")?;
    let priority: Option<bool> = kwargs.get("priority")?;
    let width: Option<u32> = kwargs.get("width")?;
    let height: Option<u32> = kwargs.get("height")?;
    let mut class: Option<String> = kwargs.get("class")?;
    kwargs.assert_all_used()?;
    let info = catalog.get(path);
    let sizes = sizes.as_deref().unwrap_or("100vw");
    let mut html = String::new();
    if let Some((placeholder, css)) = info.and_then(placeholder_style) {
        html.push_str(&format!(
            "<link rel=\"stylesheet\" href=\"/{css}\" data-tisser-image-placeholder>"
        ));
        class = Some(match class {
            Some(class) => format!("{class} {placeholder}"),
            None => placeholder,
        });
    }
    let has_variants = info.is_some_and(|i| !i.variants.is_empty());
    if let Some(info) = info.filter(|_| has_variants) {
        html.push_str("<picture>");
        html.push_str(&responsive_sources(info, sizes));
    }
    html.push_str(&format!(
        "<img src=\"{}\" alt=\"{}\"",
        escape(src),
        escape(alt)
    ));
    // Intrinsic dimensions prevent layout shift. Explicit dimensions are useful
    // when optimization is disabled or the source isn't selected.
    let (w, h) = info.map_or((width, height), |i| (Some(i.width), Some(i.height)));
    if let Some(w) = w {
        html.push_str(&format!(" width=\"{w}\""));
    }
    if let Some(h) = h {
        html.push_str(&format!(" height=\"{h}\""));
    }
    if let Some(class) = class {
        html.push_str(&format!(" class=\"{}\"", escape(&class)));
    }
    if priority.unwrap_or(false) {
        html.push_str(" loading=\"eager\" fetchpriority=\"high\"");
    } else {
        html.push_str(" loading=\"lazy\" decoding=\"async\"");
    }
    html.push('>');
    if has_variants {
        html.push_str("</picture>");
    }
    Ok(TemplateValue::from_safe_string(html))
}
