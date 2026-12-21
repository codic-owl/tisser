//! Warning-only validation of the exact HTML and route inventory that would
//! be published. Facts are stored with verified output entries for warm builds.
use super::{
    evaluation::Outcome,
    filesystem::safe_relative,
    manifest::{Input, Kind, Plan, Plans},
    runtime::RuntimeRoute,
};
use crate::{images::ImageCatalog, redirects};
use anyhow::{Context, Result};
use lol_html::{RewriteStrSettings, element, rewrite_str};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::Path,
};

const FACTS_VERSION: u32 = 1;
const MAX_WARNINGS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
enum LinkKind {
    Link,
    Asset,
    Fragment,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Link {
    target: String,
    kind: LinkKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Facts {
    version: u32,
    base: Option<String>,
    anchors: BTreeSet<String>,
    links: BTreeSet<Link>,
}
impl Facts {
    fn new() -> Self {
        Self {
            version: FACTS_VERSION,
            base: None,
            anchors: BTreeSet::new(),
            links: BTreeSet::new(),
        }
    }
    fn add(&mut self, target: String, kind: LinkKind) {
        let target = target.trim();
        if !target.is_empty() && target.len() <= 8192 {
            self.links.insert(Link {
                target: target.to_owned(),
                kind,
            });
        }
    }
}
fn parse(bytes: &[u8]) -> Result<Facts> {
    let mut facts = Facts::new();
    rewrite_str(
        &String::from_utf8_lossy(bytes),
        RewriteStrSettings::new().append_element_content_handler(element!("*", |el| {
            let tag = el.tag_name();
            if let Some(id) = el.get_attribute("id") {
                facts
                    .anchors
                    .insert(html_escape::decode_html_entities(&id).into_owned());
            }
            if tag == "a"
                && let Some(name) = el.get_attribute("name")
            {
                facts
                    .anchors
                    .insert(html_escape::decode_html_entities(&name).into_owned());
            }
            if tag == "base" {
                if facts.base.is_none() {
                    facts.base = el
                        .get_attribute("href")
                        .map(|href| html_escape::decode_html_entities(&href).into_owned());
                }
            } else if let Some(href) = el.get_attribute("href") {
                let kind = if tag == "link"
                    && el.get_attribute("rel").is_some_and(|rel| {
                        rel.split_whitespace().any(|rel| {
                            matches!(
                                rel.to_ascii_lowercase().as_str(),
                                "stylesheet"
                                    | "icon"
                                    | "preload"
                                    | "modulepreload"
                                    | "manifest"
                                    | "apple-touch-icon"
                            )
                        })
                    }) {
                    LinkKind::Asset
                } else {
                    LinkKind::Link
                };
                facts.add(html_escape::decode_html_entities(&href).into_owned(), kind);
            }
            for attr in ["src", "poster"] {
                if let Some(value) = el.get_attribute(attr) {
                    facts.add(
                        html_escape::decode_html_entities(&value).into_owned(),
                        LinkKind::Asset,
                    );
                }
            }
            if let Some(value) = el.get_attribute("srcset")
                && !value.trim_start().starts_with("data:")
            {
                for item in value.split(',') {
                    if let Some(target) = item.split_whitespace().next() {
                        facts.add(
                            html_escape::decode_html_entities(target).into_owned(),
                            LinkKind::Asset,
                        );
                    }
                }
            }
            if let Some(target) = el
                .get_attribute("hx-get")
                .or_else(|| el.get_attribute("data-hx-get"))
            {
                facts.add(
                    html_escape::decode_html_entities(&target).into_owned(),
                    LinkKind::Fragment,
                );
            }
            Ok(())
        })),
    )?;
    Ok(facts)
}

fn output_for(path: &str, files: &BTreeSet<String>) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    let raw = decoded.trim_matches('/');
    if raw.is_empty() {
        return files.contains("index.html").then(|| "index.html".into());
    }
    if !safe_relative(raw) {
        return None;
    }
    if files.contains(raw) {
        return Some(raw.to_owned());
    }
    let index = format!("{raw}/index.html");
    files.contains(&index).then_some(index)
}

fn source_url(base: &url::Url, file: &str, plan: &Plan) -> Result<url::Url> {
    if let Input::Render(render) = &plan.input {
        base.join(&render.route).map_err(Into::into)
    } else {
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid check base"))?
            .clear()
            .extend(file.split('/'));
        Ok(url)
    }
}

pub(super) struct CheckContext<'a> {
    pub base: &'a url::Url,
    pub plans: &'a Plans,
    pub previous: &'a Path,
    pub spool: &'a Path,
    pub runtime: &'a [RuntimeRoute],
    pub redirects: &'a redirects::Redirects,
    pub images: &'a ImageCatalog,
    pub unmanaged: &'a BTreeSet<String>,
}

pub(super) fn validate(
    context: CheckContext<'_>,
    outcomes: &mut [(String, Outcome)],
    pool: &rayon::ThreadPool,
    resources: &super::BuildResources,
) -> Result<(usize, Vec<String>)> {
    let mut documents = BTreeMap::new();
    let mut files: BTreeSet<_> = context.plans.keys().cloned().collect();
    files.extend(context.unmanaged.iter().cloned());
    let deferred: BTreeSet<_> = context
        .images
        .values()
        .flat_map(|image| image.variants.iter())
        .filter(|variant| variant.deferred)
        .map(|variant| variant.path.as_str())
        .collect();
    let mut parse_jobs = Vec::new();
    for (file, outcome) in outcomes.iter_mut() {
        let (entry, dir) = match outcome {
            Outcome::Built(entry, _) => (entry, context.spool),
            Outcome::Reused(entry) => (entry, context.previous),
        };
        if !(matches!(entry.kind, Kind::Page | Kind::Fragment | Kind::NotFound)
            || (entry.kind == Kind::Asset && file.ends_with(".html")))
        {
            continue;
        }
        if entry
            .link_facts
            .as_ref()
            .is_none_or(|facts| facts.version != FACTS_VERSION)
        {
            let path = dir.join(&*file);
            let bytes = fs::metadata(&path)
                .with_context(|| format!("stat HTML for check {file}"))?
                .len();
            parse_jobs.push((
                (entry, path),
                bytes
                    .saturating_mul(4)
                    .saturating_add(super::resources::MIB),
            ));
        }
    }
    resources.map(pool, parse_jobs, "check HTML document", |(entry, path)| {
        let bytes =
            fs::read(&path).with_context(|| format!("read HTML for check {}", path.display()))?;
        if let Ok(facts) = parse(&bytes) {
            entry.link_facts = Some(std::sync::Arc::new(facts));
        }
        Ok(())
    })?;
    for (file, outcome) in outcomes {
        let entry = match outcome {
            Outcome::Built(entry, _) | Outcome::Reused(entry) => entry,
        };
        if !(matches!(entry.kind, Kind::Page | Kind::Fragment | Kind::NotFound)
            || (entry.kind == Kind::Asset && file.ends_with(".html")))
        {
            continue;
        }
        if let Some(facts) = &entry.link_facts {
            documents.insert(file.as_str(), facts.as_ref());
        }
    }
    let mut warnings = BTreeSet::new();
    let mut omitted = 0;
    let mut shared_links = HashMap::new();
    for (file, facts) in &documents {
        let plan = &context.plans[*file];
        let original = source_url(context.base, file, plan)?;
        let base = facts
            .base
            .as_ref()
            .and_then(|href| original.join(href).ok())
            .unwrap_or(original.clone());
        for link in &facts.links {
            let resolve = || {
                let Ok(url) = base.join(&link.target) else {
                    return None;
                };
                if !matches!(url.scheme(), "http" | "https")
                    || url.origin() != context.base.origin()
                {
                    return None;
                }
                let path = url.path();
                // Explicit API handlers belong to the application. A dynamic route
                // can also resolve without a concrete static output.
                if path == "/api" || path.starts_with("/api/") {
                    return None;
                }
                if let Some(output) = output_for(path, &files) {
                    if let Some(fragment) = url.fragment().filter(|f| !f.is_empty())
                        && let Some(target) = documents.get(output.as_str())
                        && let Ok(anchor) =
                            percent_encoding::percent_decode_str(fragment).decode_utf8()
                        && !target.anchors.contains(anchor.as_ref())
                    {
                        Some("missing anchor")
                    } else {
                        None
                    }
                } else if redirects::key(path)
                    .is_some_and(|key| context.redirects.contains_key(&key))
                    || deferred.contains(path.trim_start_matches('/'))
                    || context
                        .runtime
                        .iter()
                        .any(|route| route.match_path(path).is_some())
                    || (link.kind == LinkKind::Fragment
                        && !path
                            .rsplit('/')
                            .next()
                            .is_some_and(crate::routing::is_fragment_file))
                {
                    // An HTMX URL may point at a custom dynamic handler.
                    None
                } else {
                    Some(match link.kind {
                        LinkKind::Link => "broken link",
                        LinkKind::Asset => "missing asset",
                        LinkKind::Fragment => "missing HTMX fragment",
                    })
                }
            };
            let shared = link.target.starts_with('/')
                && !link.target.starts_with("//")
                && base.origin() == context.base.origin();
            let key = (link.target.as_str(), link.kind);
            let warning = if shared {
                if let Some(warning) = shared_links.get(&key) {
                    *warning
                } else {
                    let warning = resolve();
                    if shared_links.len() < 4096 {
                        shared_links.insert(key, warning);
                    }
                    warning
                }
            } else {
                resolve()
            };
            if let Some(warning) = warning {
                let message = format!("{warning} in {} -> {}", original.path(), link.target);
                if warnings.len() < MAX_WARNINGS {
                    warnings.insert(message);
                } else {
                    omitted += 1;
                }
            }
        }
    }
    let mut warnings: Vec<_> = warnings.into_iter().collect();
    if omitted > 0 {
        warnings.push(format!("{omitted} additional link/asset warnings omitted"));
    }
    Ok((documents.len(), warnings))
}
