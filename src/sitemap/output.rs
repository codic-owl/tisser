//! Sitemap entry selection and XML generation.
use super::{
    MAX_IMAGES,
    content::ContentRecord,
    policy::{
        ManualPage, Mode, PageIdentities, Policy, http_url, image_url, reserved_sitemap_path,
        route_key, url_key, validate_alternates, validate_images,
    },
};
use crate::{
    config::{LastmodMode, SitemapConfig},
    metadata::{Metadata, SitemapFrequency, escape},
};
use anyhow::{Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;
#[derive(Default)]
struct UrlEntry {
    date: Option<String>,
    images: BTreeSet<String>,
    alternates: BTreeMap<String, String>,
    priority: Option<f64>,
    changefreq: Option<SitemapFrequency>,
    canonical_owner: bool,
}

fn entry(
    config: &SitemapConfig,
    base: &Url,
    url: &Url,
    source_url: &Url,
    meta: &Metadata,
    manual: Option<&ManualPage>,
    content: Option<&ContentRecord>,
) -> Result<UrlEntry> {
    let explicit = meta
        .last_modified
        .clone()
        .or_else(|| manual.and_then(|m| m.last_modified.clone()));
    let date = match config.lastmod {
        LastmodMode::Off => None,
        LastmodMode::Explicit => explicit,
        LastmodMode::Auto => explicit.or_else(|| content.and_then(|c| c.last_modified.clone())),
    };
    let mut images = BTreeSet::new();
    if config.images {
        let chosen = meta
            .sitemap_images
            .as_ref()
            .or_else(|| manual.and_then(|m| m.images.as_ref()));
        if let Some(chosen) = chosen {
            validate_images(url, chosen)?;
            for src in chosen {
                let mut img = http_url(url, src)?;
                img.set_fragment(None);
                images.insert(img.to_string());
            }
        } else if let Some(content) = content {
            // Automatic discovery is same-origin; explicit declarations can name
            // a verified CDN. Use original <img src>, not transient optimizer URLs.
            for src in &content.images {
                if let Some(img) = image_url(source_url, src)
                    && img.origin() == base.origin()
                    && !img.path().starts_with("/_next-rust/")
                {
                    images.insert(img.to_string());
                }
                if images.len() >= MAX_IMAGES {
                    break;
                }
            }
        }
    }
    let mut alternates = BTreeMap::new();
    if config.hreflang
        && let Some(chosen) = meta
            .sitemap_alternates
            .as_ref()
            .or_else(|| manual.and_then(|m| m.alternates.as_ref()))
    {
        validate_alternates(url, chosen)?;
        for (lang, href) in chosen {
            alternates.insert(lang.clone(), http_url(url, href)?.to_string());
        }
    }
    Ok(UrlEntry {
        date,
        images,
        alternates,
        priority: meta
            .sitemap_priority
            .or_else(|| manual.and_then(|m| m.priority)),
        changefreq: meta
            .sitemap_changefreq
            .or_else(|| manual.and_then(|m| m.changefreq)),
        canonical_owner: false,
    })
}

pub(crate) struct SitemapOutput {
    pub files: Vec<(String, Vec<u8>)>,
    pub warnings: Vec<String>,
}
fn warn_fields(route: &str, meta: &Metadata, manual: &ManualPage, warnings: &mut Vec<String>) {
    fn compare<T: PartialEq + std::fmt::Debug>(
        route: &str,
        field: &str,
        local: Option<&T>,
        global: Option<&T>,
        warnings: &mut Vec<String>,
    ) {
        if let (Some(local), Some(global)) = (local, global)
            && local != global
        {
            warnings.push(format!(
                "sitemap {route}: local {field}={local:?} overrides global {field}={global:?}"
            ));
        }
    }
    compare(
        route,
        "last_modified",
        meta.last_modified.as_ref(),
        manual.last_modified.as_ref(),
        warnings,
    );
    compare(
        route,
        "initial_last_modified",
        meta.sitemap_initial_last_modified.as_ref(),
        manual.initial_last_modified.as_ref(),
        warnings,
    );
    compare(
        route,
        "images",
        meta.sitemap_images.as_ref(),
        manual.images.as_ref(),
        warnings,
    );
    compare(
        route,
        "alternates",
        meta.sitemap_alternates.as_ref(),
        manual.alternates.as_ref(),
        warnings,
    );
    compare(
        route,
        "priority",
        meta.sitemap_priority.as_ref(),
        manual.priority.as_ref(),
        warnings,
    );
    compare(
        route,
        "changefreq",
        meta.sitemap_changefreq.as_ref(),
        manual.changefreq.as_ref(),
        warnings,
    );
}

pub(crate) fn generate(
    config: &SitemapConfig,
    base: &Url,
    policy: &Policy,
    routes: &BTreeMap<String, Metadata>,
    contents: &BTreeMap<String, ContentRecord>,
    output_files: &BTreeSet<String>,
    server_only: &impl Fn(&str) -> bool,
) -> Result<SitemapOutput> {
    if !config.enabled {
        return Ok(SitemapOutput {
            files: Vec::new(),
            warnings: Vec::new(),
        });
    }
    let mut warnings = Vec::new();
    let identities = PageIdentities::new(routes);
    let mut url_entries: BTreeMap<(String, Option<String>), (String, UrlEntry)> = BTreeMap::new();
    let mut local_denied = BTreeSet::new();
    for (route, meta) in routes {
        if !meta.indexable() || contents.get(route).is_some_and(|c| c.noindex) {
            local_denied.insert(route_key(route));
        }
    }
    let mut denied: BTreeSet<String> = policy
        .exclude
        .iter()
        .map(|key| identities.owner(key).to_owned())
        .collect();
    denied.extend(local_denied.iter().cloned());
    let mut known = output_files.clone();
    known.insert("/sitemap.xml".to_owned());
    known.insert("/robots.txt".to_owned());
    for (route, meta) in routes {
        let key = route_key(route);
        known.insert(key.clone());
        let url = match &meta.canonical {
            Some(c) => http_url(base, c)?,
            None => base.join(route)?,
        };
        if url.origin() != base.origin() {
            continue;
        }
        ensure!(
            url.fragment().is_none(),
            "sitemap canonical URLs cannot contain fragments"
        );
        ensure!(
            url.as_str().len() <= 2048,
            "sitemap canonical URL exceeds 2048 bytes"
        );
        let canonical_key = url_key(&url);
        if server_only(&canonical_key) {
            continue;
        }
        known.insert(canonical_key.clone());
        let canonical_owner = identities.owner(&canonical_key);
        let manual = identities.manual_for(policy, &key, &canonical_key);
        let global = if identities.selected(&policy.exclude, &key)
            || identities.selected(&policy.exclude, &canonical_key)
        {
            Some(false)
        } else if identities.selected(&policy.include, &key)
            || identities.selected(&policy.include, &canonical_key)
            || manual.is_some_and(|m| m.include == Some(true) || m.manual)
        {
            Some(true)
        } else {
            None
        };
        if let (Some(local), Some(global)) = (meta.sitemap, global)
            && local != global
        {
            warnings.push(format!(
                "sitemap {route}: local include={local} overrides global include={global}"
            ));
        }
        if let Some(manual) = manual {
            warn_fields(route, meta, manual, &mut warnings);
        }
        if local_denied.contains(&key) || local_denied.contains(canonical_owner) {
            if meta.sitemap == Some(true)
                && (meta.noindex() || contents.get(route).is_some_and(|c| c.noindex))
            {
                warnings.push(format!(
                    "sitemap {route}: opted-in page excluded by noindex"
                ));
            }
            continue;
        }
        let include = meta
            .sitemap
            .or(global)
            .unwrap_or(policy.mode == Mode::OptOut);
        if !include {
            continue;
        }
        let source_url = base.join(route)?;
        let mut value = entry(
            config,
            base,
            &url,
            &source_url,
            meta,
            manual,
            contents.get(route),
        )?;
        if reserved_sitemap_path(&canonical_key)
            || (output_files.contains(&canonical_key)
                && !identities.owners.contains_key(&canonical_key))
        {
            continue;
        }
        value.canonical_owner = key == canonical_owner;
        let identity = identities.url_identity(&url);
        match url_entries.get_mut(&identity) {
            Some(existing) if value.canonical_owner && !existing.1.canonical_owner => {
                *existing = (url.to_string(), value)
            }
            Some(_) => {}
            None => {
                url_entries.insert(identity, (url.to_string(), value));
            }
        }
    }
    // Non-file routes are permitted only via an explicit manual=true declaration.
    for (key, manual) in &policy.pages {
        if !manual.manual
            || known.contains(key)
            || denied.contains(identities.owner(key))
            || manual.include == Some(false)
            || reserved_sitemap_path(key)
            || server_only(key)
        {
            continue;
        }
        let url = http_url(base, &manual.path)?;
        ensure!(
            url.origin() == base.origin() && url.fragment().is_none(),
            "manual sitemap entry must be same-origin"
        );
        let value = entry(
            config,
            base,
            &url,
            &url,
            &Metadata::default(),
            Some(manual),
            None,
        )?;
        url_entries
            .entry(identities.url_identity(&url))
            .or_insert((url.to_string(), value));
    }
    // Do not leak excluded or non-opted-in pages as same-origin hreflang
    // alternates. Explicit external translations are permitted by the protocol.
    let included: BTreeMap<(String, Option<String>), String> = url_entries
        .iter()
        .map(|(identity, (url, _))| (identity.clone(), url.clone()))
        .collect();
    let mut urls: BTreeMap<String, UrlEntry> = url_entries.into_values().collect();
    for key in included.keys() {
        denied.remove(&key.0);
    }
    for value in urls.values_mut() {
        value.alternates.retain(|_, href| {
            let Ok(url) = Url::parse(href) else {
                return false;
            };
            if url.origin() != base.origin() {
                return true;
            }
            if let Some(canonical) = included.get(&identities.url_identity(&url)) {
                *href = canonical.clone();
                true
            } else {
                false
            }
        });
        value.images.retain(|src| {
            Url::parse(src).is_ok_and(|url| {
                url.origin() != base.origin()
                    || (!server_only(&url_key(&url))
                        && !denied.contains(identities.owner(&url_key(&url))))
            })
        });
    }
    Ok(SitemapOutput {
        files: serialize(config, base, urls)?,
        warnings,
    })
}

fn serialize(
    config: &SitemapConfig,
    base: &Url,
    urls: BTreeMap<String, UrlEntry>,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut outputs = Vec::new();
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    let has_images = urls.values().any(|e| !e.images.is_empty());
    let has_alternates = urls.values().any(|e| !e.alternates.is_empty());
    for (url, value) in urls {
        let mut entry = format!("  <url>\n    <loc>{}</loc>\n", escape(&url));
        if let Some(date) = value.date {
            entry.push_str(&format!("    <lastmod>{}</lastmod>\n", escape(&date)));
        }
        if let Some(frequency) = value.changefreq {
            entry.push_str(&format!(
                "    <changefreq>{}</changefreq>\n",
                frequency.as_str()
            ));
        }
        if let Some(priority) = value.priority {
            entry.push_str(&format!("    <priority>{priority}</priority>\n"));
        }
        for image in value.images {
            entry.push_str(&format!(
                "    <image:image><image:loc>{}</image:loc></image:image>\n",
                escape(&image)
            ));
        }
        for (lang, href) in value.alternates {
            entry.push_str(&format!(
                "    <xhtml:link rel=\"alternate\" hreflang=\"{}\" href=\"{}\"/>\n",
                escape(&lang),
                escape(&href)
            ));
        }
        entry.push_str("  </url>\n");
        ensure!(
            entry.len() <= 45_000_000,
            "single sitemap entry exceeds size limit"
        );
        if count == config.max_urls || current.len() + entry.len() > 45_000_000 {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push_str(&entry);
        count += 1;
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    ensure!(
        chunks.len() <= 50_000,
        "too many sitemap partitions; increase sitemap.max_urls"
    );
    let header = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";
    let image_ns = if has_images {
        " xmlns:image=\"http://www.google.com/schemas/sitemap-image/1.1\""
    } else {
        ""
    };
    let alternate_ns = if has_alternates {
        " xmlns:xhtml=\"http://www.w3.org/1999/xhtml\""
    } else {
        ""
    };
    let many = chunks.len() > 1;
    let mut index = String::new();
    for (i, chunk) in chunks.into_iter().enumerate() {
        let path = if many {
            format!("sitemap-{}.xml", i + 1)
        } else {
            "sitemap.xml".to_owned()
        };
        let xml = format!(
            "{header}<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"{image_ns}{alternate_ns}>\n{chunk}</urlset>\n"
        );
        if many {
            index.push_str(&format!(
                "  <sitemap><loc>{}</loc></sitemap>\n",
                escape(base.join(&path)?.as_str())
            ));
        }
        outputs.push((path, xml.into_bytes()));
    }
    if many {
        ensure!(
            index.len() <= 45_000_000,
            "sitemap index exceeds size limit"
        );
        outputs.push(("sitemap.xml".into(),format!("{header}<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{index}</sitemapindex>\n").into_bytes()));
    }
    if config.robots {
        outputs.push((
            "robots.txt".into(),
            format!(
                "User-agent: *\nAllow: /\nSitemap: {}\n",
                base.join("sitemap.xml")?
            )
            .into_bytes(),
        ));
    }
    Ok(outputs)
}
