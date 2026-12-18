//! Generate an allowlist for safe static-link prefetch and decorate opt-in pages.
use crate::{
    config::{PrefetchConfig, PrefetchMode},
    metadata::Metadata,
    sitemap::{ContentRecord, policy_key, route_key},
};
use anyhow::Result;
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};
use url::Url;

pub(crate) const SCRIPT_PATH: &str = "_next-rust/prefetch.js";
pub(crate) const MANIFEST_PATH: &str = "_next-rust/prefetch.json";
pub(crate) const VERSION_PATH: &str = "_next-rust/prefetch-version.txt";

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Eligibility {
    pub opt_in: bool,
    pub opt_out: bool,
}
impl Eligibility {
    pub fn enabled(self, config: &PrefetchConfig) -> bool {
        config.enabled
            && (config.hover || config.focus || config.viewport)
            && match config.mode {
                PrefetchMode::OptIn => self.opt_in,
                PrefetchMode::OptOut => self.opt_out,
            }
    }
}

pub(crate) fn generate(
    config: &PrefetchConfig,
    trailing_slash: bool,
    base: &Url,
    routes: &BTreeMap<String, Metadata>,
    contents: &BTreeMap<String, ContentRecord>,
    revisions: &BTreeMap<String, String>,
) -> Result<Vec<(String, Vec<u8>)>> {
    if !config.enabled {
        return Ok(Vec::new());
    }
    let include = config
        .include
        .iter()
        .map(|p| policy_key(base, p))
        .collect::<Result<BTreeSet<_>>>()?;
    let exclude = config
        .exclude
        .iter()
        .map(|p| policy_key(base, p))
        .collect::<Result<BTreeSet<_>>>()?;
    let mut sizes = BTreeMap::new();
    let mut eligible_revisions = BTreeMap::new();
    for (path, meta) in routes {
        let key = route_key(path);
        let Some(content) = contents.get(path) else {
            continue;
        };
        if exclude.contains(&key)
            || meta.prefetch == Some(false)
            || (config.exclude_noindex && (meta.noindex() || content.noindex))
        {
            continue;
        }
        if config.route_mode == PrefetchMode::OptIn
            && !include.contains(&key)
            && meta.prefetch != Some(true)
        {
            continue;
        }
        if config.max_document_bytes != 0 && content.output_size > config.max_document_bytes {
            continue;
        }
        sizes.insert(path.clone(), content.output_size);
        if let Some(revision) = revisions.get(path) {
            eligible_revisions.insert(path, revision);
        }
    }
    let settings = serde_json::json!({
        "trailing_slash":trailing_slash,"mode":config.mode,"viewport":config.viewport,"hover":config.hover,"focus":config.focus,"hover_delay_ms":config.hover_delay_ms,
        "respect_save_data":config.respect_save_data,"skip_slow_connections":config.skip_slow_connections,
        "max_entries":config.max_entries,"max_concurrent":config.max_concurrent,"ttl_seconds":config.ttl_seconds,"max_total_bytes":config.max_total_bytes,"manifest_refresh_seconds":config.manifest_refresh_seconds,"revalidate_on_click":config.revalidate_on_click,
    });
    let mut document = settings.clone();
    document["routes"] = serde_json::to_value(sizes.keys().collect::<Vec<_>>())?;
    document["sizes"] = serde_json::to_value(&sizes)?;
    let version = crate::build::digest(&serde_json::to_vec(&(
        &document,
        eligible_revisions,
        include_str!("prefetch.js"),
    ))?);
    document["version"] = serde_json::Value::String(version.clone());
    // Embed the small policy in the script so slow/data-saver connections can
    // exit before downloading the route allowlist. Changes affect assets, not HTML.
    let script = include_str!("prefetch.js").replacen(
        "/*__PREFETCH_SETTINGS__*/ {}",
        &serde_json::to_string(&settings)?,
        1,
    );
    Ok(vec![
        (SCRIPT_PATH.to_owned(), script.into_bytes()),
        (MANIFEST_PATH.to_owned(), serde_json::to_vec(&document)?),
        (VERSION_PATH.to_owned(), version.into_bytes()),
    ])
}

/// Record both link modes even when prefetch is disabled, so policy toggles
/// rerender only pages whose script-inclusion decision actually changes.
pub(crate) fn decorate(
    html: String,
    metadata: Option<&Metadata>,
    prefetch: &PrefetchConfig,
) -> Result<(String, Eligibility)> {
    let opted_in = Cell::new(false);
    let opted_out = Cell::new(false);
    if html
        .as_bytes()
        .windows(2)
        .any(|w| w.eq_ignore_ascii_case(b"<a"))
    {
        rewrite_str(
            &html,
            RewriteStrSettings::new().append_element_content_handler(element!("a[href]", |el| {
                if el.has_attribute("download")
                    || el
                        .get_attribute("target")
                        .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("_self"))
                {
                    return Ok(());
                }
                if [
                    "hx-get",
                    "hx-post",
                    "hx-put",
                    "hx-patch",
                    "hx-delete",
                    "data-hx-get",
                    "data-hx-post",
                    "data-hx-put",
                    "data-hx-patch",
                    "data-hx-delete",
                ]
                .iter()
                .any(|name| el.has_attribute(name))
                {
                    return Ok(());
                }
                let href = el.get_attribute("href").unwrap_or_default();
                if href.is_empty() || href.starts_with('#') {
                    return Ok(());
                }
                if el.get_attribute("data-prefetch").as_deref() != Some("false") {
                    opted_out.set(true);
                    if el.has_attribute("data-prefetch") {
                        opted_in.set(true);
                    }
                }
                Ok(())
            })),
        )?;
    }
    let opted = Eligibility {
        opt_in: opted_in.get(),
        opt_out: opted_out.get(),
    };
    let mut head = metadata.map_or_else(String::new, Metadata::tags);
    if opted.enabled(prefetch) {
        let script_revision = crate::build::digest(include_bytes!("prefetch.js"));
        head.push_str(&format!(
            "<script src=\"/{SCRIPT_PATH}?v={script_revision}\" defer></script>\n"
        ));
    }
    if head.is_empty() {
        return Ok((html, opted));
    }
    let found_head = Cell::new(false);
    let found_html = Cell::new(false);
    let transformed = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("html", |_| {
                found_html.set(true);
                Ok(())
            }))
            .append_element_content_handler(element!("head", |el| {
                if !found_head.replace(true) {
                    el.append(&head, ContentType::Html);
                }
                Ok(())
            }))
            .append_element_content_handler(element!("head title, head meta, head link", |el| {
                if let Some(meta) = metadata {
                    let name = el.get_attribute("name").map(|s| s.to_ascii_lowercase());
                    let property = el.get_attribute("property").map(|s| s.to_ascii_lowercase());
                    let rel = el.get_attribute("rel").map(|s| s.to_ascii_lowercase());
                    if meta.overrides(
                        &el.tag_name(),
                        name.as_deref(),
                        property.as_deref(),
                        rel.as_deref(),
                    ) {
                        el.remove();
                    }
                }
                Ok(())
            })),
    )?;
    if found_head.get() {
        return Ok((transformed, opted));
    }
    // Support standalone page templates as well as ordinary root layouts.
    if found_html.get() {
        let transformed = rewrite_str(
            &transformed,
            RewriteStrSettings::new().append_element_content_handler(element!("html", |el| {
                el.prepend(&format!("<head>{head}</head>"), ContentType::Html);
                Ok(())
            })),
        )?;
        return Ok((transformed, opted));
    }
    Ok((
        format!("<!doctype html><html><head>{head}</head><body>{transformed}</body></html>"),
        opted,
    ))
}
