//! Content-derived modification times and stable page observations.
use super::policy::image_url;
use crate::{
    build::{digest, safe_relative},
    metadata::Metadata,
};
use anyhow::Result;
use lol_html::{RewriteStrSettings, element, rewrite_str};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;
const CONTENT_VERSION: u32 = 1;
/// Stable content facts recorded on the page cache independently of sitemap
/// membership. No timestamps are derived from a full build or file rewrite.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ContentRecord {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    pub noindex: bool,
    #[serde(default)]
    pub output_size: usize,
    pub primary_hash: String,
    pub images: Vec<String>,
    #[serde(default)]
    pub observed_hash: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
}
impl ContentRecord {
    pub fn current(&self) -> bool {
        self.version == CONTENT_VERSION
    }
}

/// Capture primary page content, excluding ancestor layouts, generated image
/// variant markup and purely presentational image loading attributes. This is
/// a conservative change heuristic, not a semantic understanding of the page.
pub(crate) fn capture(primary: &str, metadata: Option<&Metadata>) -> Result<ContentRecord> {
    let mut images = BTreeSet::new();
    let has_images = primary
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"<img"));
    let normalized = if has_images {
        rewrite_str(
            primary,
            RewriteStrSettings::new()
                .append_element_content_handler(element!("picture source", |el| {
                    el.remove();
                    Ok(())
                }))
                .append_element_content_handler(element!("picture", |el| {
                    el.remove_and_keep_content();
                    Ok(())
                }))
                .append_element_content_handler(element!("link[href]", |el| {
                    if el.get_attribute("href").is_some_and(|href| {
                        href.starts_with("/_next-rust/images/") && href.ends_with(".css")
                    }) {
                        el.remove();
                    }
                    Ok(())
                }))
                .append_element_content_handler(element!("img", |el| {
                    if let Some(src) = el.get_attribute("src") {
                        let src = html_escape::decode_html_entities(&src).trim().to_owned();
                        if !src.is_empty() {
                            images.insert(src);
                        }
                    }
                    if let Some(classes) = el.get_attribute("class") {
                        let kept = classes
                            .split_ascii_whitespace()
                            .filter(|name| !name.starts_with("tiss-blur-"))
                            .collect::<Vec<_>>();
                        if kept.len() != classes.split_ascii_whitespace().count() {
                            if kept.is_empty() {
                                el.remove_attribute("class");
                            } else {
                                el.set_attribute("class", &kept.join(" "))?;
                            }
                        }
                    }
                    for attr in [
                        "srcset",
                        "sizes",
                        "width",
                        "height",
                        "loading",
                        "decoding",
                        "fetchpriority",
                    ] {
                        el.remove_attribute(attr);
                    }
                    Ok(())
                })),
        )?
    } else {
        primary.to_owned()
    };
    let seo = metadata.map_or_else(String::new, Metadata::tags);
    let primary_hash = digest(&serde_json::to_vec(&(&normalized, &seo))?);
    Ok(ContentRecord {
        version: CONTENT_VERSION,
        noindex: false,
        output_size: 0,
        primary_hash,
        images: images.into_iter().collect(),
        observed_hash: None,
        last_modified: None,
    })
}

pub(crate) fn rendered_noindex(html: &str) -> Result<bool> {
    if !html
        .as_bytes()
        .windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"<meta"))
    {
        return Ok(false);
    }
    let mut noindex = false;
    rewrite_str(
        html,
        RewriteStrSettings::new().append_element_content_handler(element!("meta[name]", |el| {
            if let Some(name) = el.get_attribute("name") {
                let name = html_escape::decode_html_entities(&name).to_ascii_lowercase();
                if matches!(name.as_str(), "robots" | "googlebot" | "bingbot")
                    && let Some(value) = el.get_attribute("content")
                {
                    noindex |=
                        crate::metadata::robots_noindex(&html_escape::decode_html_entities(&value));
                }
            }
            Ok(())
        })),
    )?;
    Ok(noindex)
}

pub(crate) fn now() -> Result<String> {
    Ok(
        time::OffsetDateTime::now_utc().format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
        ))?,
    )
}

/// Compare the primary fingerprint and original local image bytes, independently
/// of the chosen optimizer format/width. First observation of an existing page
/// is not evidence that its content was just modified.
pub(crate) struct Observer<'a> {
    pub base: &'a Url,
    pub assets: &'a BTreeMap<String, String>,
    pub observed_at: &'a str,
}
impl Observer<'_> {
    pub(crate) fn observe(
        &self,
        record: &mut ContentRecord,
        previous: Option<&ContentRecord>,
        new_route: bool,
        route: &str,
        seed: Option<&str>,
    ) -> Result<()> {
        let hash = if record.images.is_empty() {
            record.primary_hash.clone()
        } else {
            let page = self.base.join(route)?;
            let mut image_hashes = Vec::new();
            for src in &record.images {
                if let Some(url) = image_url(&page, src)
                    && url.origin() == self.base.origin()
                {
                    let path =
                        percent_encoding::percent_decode_str(url.path().trim_start_matches('/'))
                            .decode_utf8_lossy();
                    if safe_relative(&path) {
                        image_hashes.push((src, self.assets.get(path.as_ref())));
                    }
                }
            }
            digest(&serde_json::to_vec(&(&record.primary_hash, image_hashes))?)
        };
        let initial = || {
            previous
                .and_then(|p| p.last_modified.clone())
                .or_else(|| seed.map(str::to_owned))
        };
        record.last_modified = match previous
            .filter(|p| p.current())
            .and_then(|p| p.observed_hash.as_ref())
        {
            Some(prior) if prior == &hash => initial(),
            Some(_) => Some(self.observed_at.to_owned()),
            None if new_route => initial().or_else(|| Some(self.observed_at.to_owned())),
            None => initial(),
        };
        record.observed_hash = Some(hash);
        Ok(())
    }
}
