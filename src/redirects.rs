//! Optional exact, same-site redirects resolved against the generated inventory.
use crate::{build::safe_relative, routing::canonical_page};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path};
use url::Url;

pub(crate) const CONFIG_FILE: &str = "redirects.toml";
pub(crate) const EXPORT_FILE: &str = "_next-rust/redirects.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    pub to: String,
    pub status: u16,
    pub preserve_query: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
}
pub(crate) type Redirects = BTreeMap<String, Rule>;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct File {
    redirects: Vec<Declaration>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    from: String,
    to: String,
    #[serde(default = "status_default")]
    status: u16,
    #[serde(default = "yes")]
    preserve_query: bool,
    #[serde(default = "yes")]
    require_target: bool,
}
fn status_default() -> u16 {
    301
}
fn yes() -> bool {
    true
}

/// Canonical comparison key (trailing slash is an alias, as for page routing).
/// No external origins, query/fragment, traversal, backslash or control chars.
pub(crate) fn key(path: &str) -> Option<String> {
    if path == "/" {
        return Some("/".into());
    }
    let raw = path.strip_prefix('/')?;
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.contains(['?', '#', '\\'])
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(raw.trim_end_matches('/'))
        .decode_utf8()
        .ok()?;
    if !safe_relative(&decoded) || decoded.chars().any(char::is_control) {
        return None;
    }
    let mut url = Url::parse("https://next-rust.invalid/").ok()?;
    url.path_segments_mut()
        .ok()?
        .clear()
        .extend(decoded.split('/'));
    Some(url.path().to_owned())
}
pub(crate) fn file_url(name: &str) -> String {
    let mut url = Url::parse("https://next-rust.invalid/").expect("internal URL");
    url.path_segments_mut()
        .expect("hierarchical URL")
        .clear()
        .extend(name.split('/'));
    url.path().to_owned()
}
fn reserved(path: &str) -> bool {
    path == "/_next-rust" || path.starts_with("/_next-rust/") || path == "/404.html"
}
pub(crate) struct Resolved {
    pub present: bool,
    pub rules: Redirects,
    pub warnings: Vec<String>,
}
pub(crate) fn load<'a>(
    root: &Path,
    trailing_slash: bool,
    files: impl Iterator<Item = (&'a str, bool)>,
    json: impl Iterator<Item = &'a str>,
) -> Result<Resolved> {
    let path = root.join(CONFIG_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(Resolved {
                present: false,
                rules: Redirects::new(),
                warnings: vec![],
            });
        }
        Err(e) => return Err(e).context("read redirects.toml"),
    };
    let file: File = toml::from_str(&text).context("parse redirects.toml")?;
    let mut inventory = BTreeMap::new();
    for (name, page) in files {
        let url = file_url(name);
        if let Some(k) = key(&url) {
            inventory.insert(k, (url, name.to_owned()));
        }
        if page || name == "index.html" || name.ends_with("/index.html") {
            let folder = if name == "index.html" {
                ""
            } else {
                name.strip_suffix("/index.html")
                    .context("page output name")?
            };
            let canonical = if page || folder.is_empty() {
                canonical_page(folder, trailing_slash)
            } else {
                format!("{}/", file_url(folder))
            };
            if let Some(k) = key(&canonical) {
                inventory.insert(k, (canonical, name.to_owned()));
            }
        }
    }
    for name in json {
        let url = file_url(name);
        if let Some(k) = key(&url) {
            inventory.insert(k, (url.clone(), name.to_owned()));
        }
        if let Some(alias) = url.strip_suffix("/index.json")
            && let Some(k) = key(alias)
        {
            inventory.insert(k, (alias.to_owned(), name.to_owned()));
        }
    }
    let mut declared = BTreeMap::new();
    for rule in file.redirects {
        let from =
            key(&rule.from).with_context(|| format!("invalid redirect source: {}", rule.from))?;
        let to = key(&rule.to).with_context(|| format!("invalid redirect target: {}", rule.to))?;
        ensure!(
            !reserved(&from) && !reserved(&to),
            "framework paths cannot be redirected"
        );
        ensure!(from != to, "redirect cannot target itself: {from}");
        ensure!(
            matches!(rule.status, 301 | 302 | 307 | 308),
            "unsupported redirect status {}",
            rule.status
        );
        ensure!(
            declared.insert(from.clone(), (to, rule)).is_none(),
            "duplicate redirect source: {from}"
        );
    }
    let mut rules = Redirects::new();
    let mut missing = 0;
    for (from, (to, decl)) in &declared {
        if inventory.contains_key(from) {
            continue;
        }
        ensure!(
            !declared.contains_key(to) || inventory.contains_key(to),
            "active redirect chains are not supported: {from} -> {to}"
        );
        let target = if let Some(canonical) = inventory.get(to) {
            canonical.0.clone()
        } else if decl.require_target {
            missing += 1;
            continue;
        } else if decl.to.ends_with('/') && to != "/" {
            format!("{to}/")
        } else {
            to.clone()
        };
        rules.insert(
            from.clone(),
            Rule {
                to: target,
                status: decl.status,
                preserve_query: decl.preserve_query,
                target_file: if decl.require_target {
                    inventory.get(to).map(|v| v.1.clone())
                } else {
                    None
                },
            },
        );
    }
    let warnings = if missing > 0 {
        vec![format!("Skipped {missing} redirects with missing targets")]
    } else {
        vec![]
    };
    Ok(Resolved {
        present: true,
        rules,
        warnings,
    })
}
