//! Opt-in HTML-driven HTMX loading with the vendored, immutable runtime.
use anyhow::Result;
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HtmxMode {
    #[default]
    Manual,
    Auto,
    Always,
    Off,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HtmxConfig {
    pub mode: HtmxMode,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Usage {
    used: bool,
    on: bool,
    off: bool,
    authored: bool,
}
impl Usage {
    pub(crate) fn active(self, config: &HtmxConfig) -> bool {
        self.authored || self.used || self.on || self.inject(config)
    }
    pub(crate) fn inject(self, config: &HtmxConfig) -> bool {
        !self.off
            && !self.authored
            && match config.mode {
                HtmxMode::Auto => self.used || self.on,
                HtmxMode::Always => true,
                _ => false,
            }
    }
}

pub(crate) const SCRIPT: &[u8] = include_bytes!("../public/vendor/htmx.min.js");
pub(crate) const LICENSE: &[u8] = include_bytes!("../public/vendor/htmx.LICENSE");
pub(crate) fn path() -> String {
    format!("_next-rust/htmx-{}.js", crate::build::digest(SCRIPT))
}

pub(crate) fn decorate(
    html: String,
    config: &HtmxConfig,
    history: Option<bool>,
) -> Result<(String, Usage)> {
    let mut usage = Usage::default();
    let mut has_config = false;
    let lower = html.to_ascii_lowercase();
    if lower.contains("hx-") || lower.contains("htmx") {
        rewrite_str(
            &html,
            RewriteStrSettings::new()
                .append_element_content_handler(element!("meta[name=\"htmx-config\"]", |_| {
                    has_config = true;
                    Ok(())
                }))
                .append_element_content_handler(element!("*", |el| {
                    if let Some(mark) = el.get_attribute("data-htmx") {
                        usage.on |= mark.eq_ignore_ascii_case("on");
                        usage.off |= mark.eq_ignore_ascii_case("off");
                    }
                    usage.used |= el.attributes().iter().any(|a| {
                        let name = a.name();
                        let name = name.strip_prefix("data-").unwrap_or(&name);
                        name.starts_with("hx-") && name != "hx-disable"
                    });
                    if el.tag_name() == "script"
                        && let Some(src) = el.get_attribute("src")
                    {
                        let src = src.split(['?', '#']).next().unwrap_or("");
                        let file = src.rsplit('/').next().unwrap_or("");
                        usage.authored |= file.eq_ignore_ascii_case("htmx.js")
                            || file.eq_ignore_ascii_case("htmx.min.js")
                            || file.starts_with("htmx-");
                    }
                    Ok(())
                })),
        )?;
    }
    let inject = usage.inject(config);
    let history = history.filter(|_| usage.active(config));
    if !inject && history.is_none() {
        return Ok((html, usage));
    }
    let script = inject.then(|| format!("<script src=\"/{}\" defer></script>", path()));
    let meta = history
        .filter(|_| !has_config)
        .map(crate::security::hardened_htmx_tag)
        .transpose()?;
    let mut inserted = false;
    let mut found = false;
    let mut decorated = rewrite_str(
        &html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("meta[name=\"htmx-config\"]", |el| {
                if let Some(history) = history {
                    if found {
                        el.remove();
                    } else {
                        found = true;
                        let content = crate::security::hardened_htmx_content(
                            &el.get_attribute("content").unwrap_or_default(),
                            history,
                        )?;
                        el.set_attribute("content", &content)?;
                    }
                }
                Ok(())
            }))
            .append_element_content_handler(element!("head", |el| {
                if !inserted {
                    if let Some(tag) = &meta {
                        el.prepend(tag, ContentType::Html);
                    }
                    if let Some(tag) = &script {
                        el.append(tag, ContentType::Html);
                    }
                    inserted = true;
                }
                Ok(())
            })),
    )?;
    if !inserted {
        if let Some(tag) = &meta {
            decorated.insert_str(0, tag);
        }
        if let Some(tag) = &script {
            decorated.push_str(tag);
        }
    }
    Ok((decorated, usage))
}

/// A request-only response must never be stored in HTMX's history cache.
pub(crate) fn disable_history(html: String) -> Result<String> {
    let mut marked = false;
    let html = rewrite_str(
        &html,
        RewriteStrSettings::new().append_element_content_handler(element!("*", |el| {
            // HTMX may discard a response's outer document or swap only
            // part of a fragment. Keep the marker on the inserted nodes.
            el.set_attribute("hx-history", "false")?;
            marked = true;
            Ok(())
        })),
    )?;
    if marked {
        Ok(html)
    } else {
        Ok(format!("<span hx-history=\"false\">{html}</span>"))
    }
}

/// Explicit local navigation after a successful HTMX handler. For ordinary
/// forms, return an ordinary HTTP redirect from the same handler instead.
pub fn redirect(path: &str) -> Result<axum::response::Response> {
    use axum::{
        http::{HeaderValue, StatusCode, header},
        response::IntoResponse,
    };
    let uri: axum::http::Uri = path.parse()?;
    anyhow::ensure!(
        uri.scheme().is_none()
            && uri.authority().is_none()
            && uri.path().starts_with('/')
            && !uri.path().starts_with("//")
            && !uri.path().contains('\\'),
        "HTMX redirect requires same-origin URL"
    );
    let mut response = StatusCode::OK.into_response();
    response
        .headers_mut()
        .insert("hx-redirect", HeaderValue::from_str(path)?);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
/// Attach a JSON HX-Trigger event to an explicit handler response.
pub fn trigger(
    response: impl axum::response::IntoResponse,
    event: &str,
    payload: serde_json::Value,
) -> Result<axum::response::Response> {
    use axum::http::{HeaderValue, header};
    anyhow::ensure!(
        !event.is_empty()
            && event.len() <= 128
            && event
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.')),
        "invalid HTMX event name"
    );
    let mut response = response.into_response();
    let value = serde_json::json!({event: payload});
    response.headers_mut().insert(
        "hx-trigger",
        HeaderValue::from_str(&serde_json::to_string(&value)?)?,
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardening_and_injection_preserve_authored_meta_and_headless_documents() {
        let config = HtmxConfig {
            mode: HtmxMode::Auto,
        };
        let html = r#"<html><head><title>Example</title><meta name="htmx-config" content='{"timeout":10,"allowEval":true}'><meta name="htmx-config" content='bad'></head><body hx-get="/fragment.html"></body></html>"#;
        let (decorated, usage) = decorate(html.into(), &config, Some(false)).unwrap();
        assert!(usage.inject(&config));
        assert_eq!(decorated.matches("name=\"htmx-config\"").count(), 1);
        assert!(decorated.contains("timeout"));
        assert!(decorated.contains("historyCacheSize"));
        assert!(decorated.contains(&format!(
            "<script src=\"/{}\" defer></script></head>",
            path()
        )));
        let (headless, _) = decorate(
            "<button hx-get='/fragment.html'>Load</button>".into(),
            &config,
            Some(true),
        )
        .unwrap();
        assert!(headless.starts_with("<meta name=\"htmx-config\""));
        assert!(headless.ends_with(&format!("<script src=\"/{}\" defer></script>", path())));
        assert!(!headless.contains("historyCacheSize"));
        assert!(
            decorate(
                "<button hx-get='/fragment.html'></button><meta name='htmx-config' content='bad'>"
                    .into(),
                &config,
                Some(false)
            )
            .is_err()
        );
    }
}
