//! Per-file content-addressed static assets and targeted HTML dependency tracking.
use crate::{build::safe_relative, config::CacheConfig, file_index::AssetData, metadata::escape};
use anyhow::Result;
use lol_html::{RewriteStrSettings, element, rewrite_str};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};
use url::Url;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AssetInfo {
    pub hash: String,
    pub path: String,
}
pub(crate) type AssetCatalog = BTreeMap<String, AssetInfo>;
pub(crate) type AssetDeps = BTreeMap<String, Option<String>>;
type AssetInput = (String, Arc<AssetData>, String);

pub(crate) fn is_versioned_name(path: &str) -> bool {
    let Some((_, suffix)) = path.rsplit_once(".__nr_") else {
        return false;
    };
    let Some((hash, ext)) = suffix.split_once('.') else {
        return false;
    };
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !ext.is_empty()
}
fn output_path(path: &str, hash: &str) -> Option<String> {
    let (stem, ext) = path.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || stem.ends_with('/') {
        return None;
    }
    Some(format!("{stem}.__nr_{hash}.{ext}"))
}
pub(crate) fn prepare(
    config: &CacheConfig,
    assets: impl Iterator<Item = AssetInput>,
) -> (AssetCatalog, Vec<AssetInput>) {
    let mut catalog = AssetCatalog::new();
    let mut variants = Vec::new();
    if !config.enabled || !config.fingerprint_assets {
        return (catalog, variants);
    }
    for (path, bytes, hash) in assets {
        let Some(ext) = path.rsplit_once('.').map(|(_, ext)| ext) else {
            continue;
        };
        if !config
            .extensions
            .iter()
            .any(|e| e.eq_ignore_ascii_case(ext))
        {
            continue;
        }
        let Some(output) = output_path(&path, &hash) else {
            continue;
        };
        catalog.insert(
            path,
            AssetInfo {
                hash: hash.clone(),
                path: output.clone(),
            },
        );
        variants.push((output, bytes, hash));
    }
    (catalog, variants)
}
fn public_url(path: &str) -> String {
    let mut base = Url::parse("https://next-rust.invalid/").expect("internal URL");
    base.path_segments_mut()
        .expect("hierarchical URL")
        .clear()
        .extend(path.split('/'));
    base.path().to_owned()
}
/// Decode an original, root-relative public asset path without looking up
/// files or accepting remote/generated URLs.
pub(crate) fn original_public_path(src: &str) -> Option<Cow<'_, str>> {
    let raw = src
        .strip_prefix('/')
        .filter(|path| !path.contains(['?', '#']) && !path.chars().any(char::is_control))?;
    let path = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    if !safe_relative(&path)
        || path.starts_with("_next-rust/")
        || path.chars().any(char::is_control)
        || is_versioned_name(&path)
    {
        return None;
    }
    Some(path)
}
/// Render a standard same-origin font preload. The ordinary HTML asset pass
/// resolves its URL and records the dependency just like a stylesheet link.
pub(crate) fn font_preload(src: &str) -> Result<minijinja::Value, minijinja::Error> {
    let invalid = || {
        minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            "font_preload requires a root-relative public .woff2, .woff, .ttf or .otf path",
        )
    };
    let path = original_public_path(src).ok_or_else(invalid)?;
    let content_type = match path
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        _ => return Err(invalid()),
    };
    Ok(minijinja::Value::from_safe_string(format!(
        r#"<link rel="preload" as="font" type="{content_type}" href="{}" crossorigin="anonymous">"#,
        escape(&public_url(&path))
    )))
}

/// Preload the exact original image used by an authored URL (e.g. a
/// critical CSS background), not a responsive variant.
pub(crate) fn image_preload(src: &str) -> Result<minijinja::Value, minijinja::Error> {
    let invalid = || {
        minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            "image_preload requires a root-relative public image path",
        )
    };
    let path = original_public_path(src).ok_or_else(invalid)?;
    if !path.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "avif" | "gif" | "svg" | "ico" | "bmp" | "apng"
        )
    }) {
        return Err(invalid());
    }
    Ok(minijinja::Value::from_safe_string(format!(
        r#"<link rel="preload" as="image" href="{}" fetchpriority="high">"#,
        escape(&public_url(&path))
    )))
}

pub(crate) fn resolve_resource(
    raw: &str,
    page: &Url,
    base: &Url,
    allow_relative: bool,
    catalog: &AssetCatalog,
    deps: &mut AssetDeps,
) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.starts_with('#')
        || raw.starts_with("//")
        || Url::parse(raw).is_ok()
        || (!allow_relative && !raw.starts_with('/'))
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    let url = page.join(raw).ok()?;
    if url.origin() != base.origin() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let path = percent_encoding::percent_decode_str(url.path().trim_start_matches('/'))
        .decode_utf8()
        .ok()?;
    if !safe_relative(&path) || path.starts_with("_next-rust/") || is_versioned_name(&path) {
        return None;
    }
    let info = catalog.get(path.as_ref());
    deps.insert(path.into_owned(), info.map(|i| i.hash.clone()));
    let info = info?;
    let mut version = public_url(&info.path);
    if let Some(query) = url.query() {
        version.push('?');
        version.push_str(query);
    }
    if let Some(fragment) = url.fragment() {
        version.push('#');
        version.push_str(fragment);
    }
    Some(version)
}
/// Rewrite only resource URLs; navigation/canonical links remain original.
/// Fingerprints are in the same directory as originals so relative CSS/ESM
/// dependencies remain valid. Compiled CSS also resolves public resources
/// through this catalog; other unversioned subresources use revalidation.
pub(crate) fn rewrite_html(
    html: String,
    base: &Url,
    route: &str,
    allow_relative: bool,
    catalog: &AssetCatalog,
) -> Result<(String, AssetDeps)> {
    let mut deps = AssetDeps::new();
    let lowercase = html.to_ascii_lowercase();
    if lowercase.contains("<base") {
        return Ok((html, deps));
    }
    if ![
        "<script", "<link", "<img", "<source", "<video", "<audio", "<track", "<input",
    ]
    .iter()
    .any(|tag| lowercase.contains(tag))
    {
        return Ok((html, deps));
    }
    let page = base.join(if route.is_empty() { "/" } else { route })?;
    let html = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!(
                "script[src], link[href], img[src], source[src], video[src], video[poster], audio[src], track[src], input[type=image][src]",
                |el| {
                    let tag = el.tag_name();
                    if tag == "link" {
                        let rel = el
                            .get_attribute("rel")
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        if !rel.split_ascii_whitespace().any(|r| {
                            matches!(
                                r,
                                "stylesheet"
                                    | "icon"
                                    | "apple-touch-icon"
                                    | "preload"
                                    | "modulepreload"
                            )
                        }) {
                            return Ok(());
                        }
                    }
                    let attrs: &[&str] = match tag.as_str() {
                        "link" => &["href"],
                        "video" => &["src", "poster"],
                        _ => &["src"],
                    };
                    for attr in attrs {
                        if let Some(raw) = el.get_attribute(attr)
                            && let Some(version) = resolve_resource(
                                &html_escape::decode_html_entities(&raw),
                                &page,
                                base,
                                allow_relative,
                                catalog,
                                &mut deps,
                            )
                        {
                            el.set_attribute(attr, &escape(&version))?;
                        }
                    }
                    Ok(())
                }
            )),
    )?;
    Ok((html, deps))
}
