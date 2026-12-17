//! Optional full-document navigation with explicitly compatible persistent shells.
use anyhow::{Result, ensure};
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NavigationMode {
    OptIn,
    #[default]
    OptOut,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NavigationConfig {
    pub enabled: bool,
    pub mode: NavigationMode,
    pub max_document_bytes: usize,
    pub timeout_ms: u64,
    pub view_transitions: bool,
    /// Skip framework View Transitions when the visitor requests reduced motion.
    pub respect_reduced_motion: bool,
    /// Explicit paths and prefixes (suffix /*) which always use native navigation.
    pub exclude: Vec<String>,
    /// No-store/private destinations normally get a new document.
    pub allow_no_store: bool,
}
impl Default for NavigationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: NavigationMode::OptOut,
            max_document_bytes: 8 * 1024 * 1024,
            timeout_ms: 10000,
            view_transitions: false,
            respect_reduced_motion: false,
            exclude: vec!["/api/*".into(), "/admin/*".into(), "/admin".into()],
            allow_no_store: false,
        }
    }
}
impl NavigationConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (1024..=64 * 1024 * 1024).contains(&self.max_document_bytes)
                && (100..=120000).contains(&self.timeout_ms),
            "invalid navigation request limits"
        );
        ensure!(
            self.exclude.len() <= 1024
                && self.exclude.iter().all(|p| p.starts_with('/')
                    && !p.starts_with("//")
                    && !p.contains(['?', '#', '\\'])
                    && !p.chars().any(char::is_control)),
            "navigation exclusions must be same-origin absolute paths"
        );
        Ok(())
    }
}
#[derive(Clone)]
pub(crate) struct Script {
    pub path: String,
    pub bytes: Arc<Vec<u8>>,
}
pub(crate) fn script(
    config: &NavigationConfig,
    security: &crate::security::SecurityConfig,
) -> Result<Option<Script>> {
    // A retained document cannot adopt response policies. In a site with
    // intended document security headers, use native navigation immediately.
    if !config.enabled || security.enabled {
        return Ok(None);
    }
    let code = include_str!("navigation.js")
        .replace("/*__NAV_SETTINGS__*/ {}", &serde_json::to_string(config)?);
    let bytes = code.into_bytes();
    let path = format!("_next-rust/navigation-{}.js", crate::build::digest(&bytes));
    Ok(Some(Script {
        path,
        bytes: Arc::new(bytes),
    }))
}
fn marker(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn relative_url(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && !value.starts_with(['/', '#']) && url::Url::parse(value).is_err()
}
fn relative_css(value: &str) -> bool {
    let mut rest = value;
    while let Some(i) = rest.to_ascii_lowercase().find("url(") {
        rest = &rest[i + 4..];
        let Some(end) = rest.find(')') else {
            return true;
        };
        if relative_url(rest[..end].trim().trim_matches(['\'', '"'])) {
            return true;
        }
        rest = &rest[end + 1..];
    }
    value.to_ascii_lowercase().contains("@import")
}

/// The authored shell fingerprint excludes outlet children and the whole head.
/// The browser separately checks head resources and refuses incompatible documents.
/// No executable script is copied into a live document by the navigation runtime.
pub(crate) fn decorate(
    html: String,
    script: Option<&Script>,
    route: &str,
) -> Result<(String, bool)> {
    if !html
        .as_bytes()
        .windows(b"data-next-rust-shell".len())
        .any(|w| w.eq_ignore_ascii_case(b"data-next-rust-shell"))
    {
        return Ok((html, false));
    }
    let mut shell = None;
    let mut count = 0;
    let mut outlets = BTreeSet::new();
    let mut invalid = false;
    rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("html[data-next-rust-shell]", |el| {
                count += 1;
                shell = el.get_attribute("data-next-rust-shell");
                Ok(())
            }))
            .append_element_content_handler(element!("[data-next-rust-outlet]", |el| {
                let name = el
                    .get_attribute("data-next-rust-outlet")
                    .unwrap_or_default();
                if !marker(&name) || !outlets.insert(name) {
                    invalid = true;
                }
                Ok(())
            })),
    )?;
    let Some(shell) = shell else {
        return Ok((html, false));
    };
    let Some(script) = script else {
        return Ok((html, true));
    };
    ensure!(
        count == 1 && marker(&shell) && !invalid && !outlets.is_empty(),
        "navigation requires a valid shell and unique named outlets"
    );
    let mut nested = false;
    rewrite_str(
        &html,
        RewriteStrSettings::new().append_element_content_handler(element!(
            "[data-next-rust-outlet] [data-next-rust-outlet]",
            |_| {
                nested = true;
                Ok(())
            }
        )),
    )?;
    ensure!(!nested, "navigation outlets cannot be nested");
    let authored = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("head", |el| {
                el.set_inner_content("", ContentType::Text);
                Ok(())
            }))
            .append_element_content_handler(element!("[data-next-rust-outlet]", |el| {
                el.set_inner_content("", ContentType::Text);
                Ok(())
            }))
            .append_element_content_handler(element!("html", |el| {
                el.remove_attribute("data-next-rust-shell-hash");
                Ok(())
            })),
    )?;
    // A retained resource outside the outlet must not resolve against a
    // different route directory. Conservatively force native navigation
    // between routes if authored persistent media uses relative resources.
    let mut relative = authored.to_ascii_lowercase().contains("<style");
    rewrite_str(
        &authored,
        RewriteStrSettings::new().append_element_content_handler(element!("*", |el| {
            for attr in ["src", "poster"] {
                relative |= el.get_attribute(attr).is_some_and(|v| relative_url(&v));
            }
            if el.tag_name() == "object" {
                relative |= el.get_attribute("data").is_some_and(|v| relative_url(&v));
            }
            if matches!(el.tag_name().as_str(), "link" | "use" | "image") {
                relative |= el.get_attribute("href").is_some_and(|v| relative_url(&v));
                relative |= el
                    .get_attribute("xlink:href")
                    .is_some_and(|v| relative_url(&v));
            }
            relative |= el.get_attribute("srcset").is_some_and(|v| {
                v.split(',')
                    .any(|part| part.split_whitespace().next().is_some_and(relative_url))
            });
            relative |= el.get_attribute("style").is_some_and(|v| relative_css(&v));
            Ok(())
        })),
    )?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(authored.as_bytes());
    if relative {
        hasher.update(b"\0relative-shell\0");
        hasher.update(route.as_bytes());
    }
    let hash = hasher.finalize().to_hex().to_string();
    let mut inserted = false;
    let tag = format!("<script src=\"/{}\" defer></script>", script.path);
    let output = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("html[data-next-rust-shell]", |el| {
                el.set_attribute("data-next-rust-shell-hash", &hash)?;
                Ok(())
            }))
            .append_element_content_handler(element!("head", |el| {
                if !inserted {
                    el.append(&tag, ContentType::Html);
                    inserted = true;
                }
                Ok(())
            })),
    )?;
    ensure!(inserted, "navigation requires a document head");
    Ok((output, true))
}
