//! Optional opinionated browser security headers and HTMX settings.
use anyhow::{Context, Result, ensure};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use serde::{Deserialize, Serialize};

pub mod cookies;
mod csp;
pub mod csrf;
pub mod requests;
pub use cookies::{Cookie, Cookies};
pub(crate) use csp::{collect_hashes, validate_html};
pub use csrf::Csrf;
pub use requests::{ClientInfo, RateConfig, RateRule, RequestConfig, RequestOverride};

/// Server-generated correlation ID, available from request extensions when enabled.
#[derive(Clone, Debug)]
pub struct RequestId(String);
impl RequestId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub(crate) fn generate() -> Option<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).ok()?;
        use base64::Engine;
        Some(Self(
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes),
        ))
    }
}

const DEFAULT_CSP: &str = "default-src 'self'; script-src 'self' 'inline-speculation-rules'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; media-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'; form-action 'self'";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    pub enabled: bool,
    pub csp: String,
    pub report_only: bool,
    pub hsts: bool,
    pub permissions_policy: String,
    pub export_headers: bool,
    pub htmx_hardening: bool,
    pub htmx_history_cache: bool,
    pub requests: RequestConfig,
    pub allowed_hosts: Vec<String>,
    pub trusted_proxies: Vec<ipnet::IpNet>,
    pub rate_limit: RateConfig,
    /// Override generic production error responses only deliberately.
    pub detailed_errors: bool,
    /// Add correlation IDs to successful responses as well as errors.
    pub request_ids: bool,
    #[serde(skip)]
    pub approved_script_hashes: std::collections::BTreeSet<String>,
}
impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            csp: DEFAULT_CSP.into(),
            report_only: false,
            hsts: false,
            permissions_policy: "camera=(), microphone=(), geolocation=()".into(),
            export_headers: false,
            htmx_hardening: true,
            htmx_history_cache: false,
            requests: Default::default(),
            allowed_hosts: Vec::new(),
            trusted_proxies: Vec::new(),
            rate_limit: Default::default(),
            detailed_errors: false,
            request_ids: false,
            approved_script_hashes: Default::default(),
        }
    }
}
impl SecurityConfig {
    pub fn validate(&self) -> Result<()> {
        self.requests.validate()?;
        self.rate_limit.validate()?;
        requests::validate_network(self)?;
        if self.enabled {
            ensure!(!self.csp.trim().is_empty(), "security.csp cannot be empty");
            for (name, value) in self.values() {
                HeaderValue::from_str(value)
                    .with_context(|| format!("invalid security header {name}"))?;
            }
        }
        Ok(())
    }
    pub(crate) fn approve_scripts(
        &mut self,
        hashes: std::collections::BTreeSet<String>,
    ) -> Result<()> {
        if !hashes.is_empty() {
            ensure!(
                self.enabled,
                "approved inline scripts require security.enabled"
            );
            self.csp = csp::extend_policy(&self.csp, &hashes)?;
        }
        self.approved_script_hashes = hashes;
        self.validate()
    }
    fn values(&self) -> Vec<(&'static str, &str)> {
        let mut values = vec![
            (
                if self.report_only {
                    "content-security-policy-report-only"
                } else {
                    "content-security-policy"
                },
                self.csp.as_str(),
            ),
            ("x-content-type-options", "nosniff"),
            ("x-frame-options", "DENY"),
            ("referrer-policy", "strict-origin-when-cross-origin"),
            ("permissions-policy", self.permissions_policy.as_str()),
        ];
        if self.hsts {
            values.push(("strict-transport-security", "max-age=31536000"));
        }
        values
    }
    /// Preserve explicit application response headers while supplying defaults.
    pub fn apply(&self, headers: &mut HeaderMap) {
        if !self.enabled {
            return;
        }
        for (name, value) in self.values() {
            let name = HeaderName::from_static(name);
            if !headers.contains_key(&name)
                && let Ok(value) = HeaderValue::from_str(value)
            {
                headers.insert(name, value);
            }
        }
    }
    /// Prepare immutable header values once per serving publication.
    pub(crate) fn prepared_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if self.enabled {
            for (name, value) in self.values() {
                if let Ok(value) = HeaderValue::from_str(value) {
                    headers.insert(HeaderName::from_static(name), value);
                }
            }
        }
        headers
    }
    pub(crate) fn export(&self, prefetch: bool) -> Option<Vec<u8>> {
        if !self.enabled || !self.export_headers {
            return None;
        }
        let mut content = String::from("/*\n");
        for (name, value) in self.values() {
            content.push_str(&format!("  {name}: {value}\n"));
        }
        if prefetch {
            for path in [
                crate::prefetch::VERSION_PATH,
                crate::prefetch::MANIFEST_PATH,
            ] {
                content.push_str(&format!("/{path}\n  Cache-Control: no-store\n"));
            }
        }
        Some(content.into_bytes())
    }
    pub(crate) fn htmx_policy(&self) -> Option<bool> {
        (self.enabled && self.htmx_hardening).then_some(self.htmx_history_cache)
    }
}

fn harden(value: &mut serde_json::Map<String, serde_json::Value>, history: bool) {
    value.insert("allowEval".into(), false.into());
    value.insert("allowScriptTags".into(), false.into());
    value.insert("selfRequestsOnly".into(), true.into());
    value.insert("includeIndicatorStyles".into(), false.into());
    if !history {
        value.insert("historyCacheSize".into(), 0.into());
    }
}

pub(crate) fn harden_htmx(html: String, history: bool) -> Result<String> {
    let mut found = false;
    let html = rewrite_str(
        &html,
        RewriteStrSettings::new().append_element_content_handler(element!(
            "meta[name=\"htmx-config\"]",
            |el| {
                if found {
                    el.remove();
                    return Ok(());
                }
                found = true;
                let original = el.get_attribute("content").unwrap_or_default();
                let decoded = html_escape::decode_html_entities(&original);
                let mut config: serde_json::Map<String, serde_json::Value> =
                    if decoded.trim().is_empty() {
                        serde_json::Map::new()
                    } else {
                        serde_json::from_str(&decoded)
                            .map_err(|e| anyhow::anyhow!("invalid htmx-config meta: {e}"))?
                    };
                harden(&mut config, history);
                el.set_attribute("content", &serde_json::to_string(&config)?)?;
                Ok(())
            }
        )),
    )?;
    if found {
        return Ok(html);
    }
    let mut config = serde_json::Map::new();
    harden(&mut config, history);
    let tag = format!(
        "<meta name=\"htmx-config\" content='{}'>",
        html_escape::encode_quoted_attribute(&serde_json::to_string(&config)?)
    );
    let mut inserted = false;
    let mut html = rewrite_str(
        &html,
        RewriteStrSettings::new().append_element_content_handler(element!("head", |el| {
            if !inserted {
                el.prepend(&tag, ContentType::Html);
                inserted = true;
            }
            Ok(())
        })),
    )?;
    if !inserted {
        html.insert_str(0, &tag);
    }
    Ok(html)
}

/// Header directives for Nginx, derived from the same published policy as
/// native responses and static _headers. Nginx expands dollar variables, so
/// refuse them in exported values rather than silently changing a policy.
pub(crate) fn nginx_headers(config: &SecurityConfig) -> Result<String> {
    if !config.enabled {
        return Ok(String::new());
    }
    config.validate()?;
    let mut output = String::new();
    for (name, value) in config.values() {
        ensure!(
            !value.contains('$'),
            "Nginx header export does not accept dollar-variable syntax"
        );
        let value = value.replace('\\', "\\\\").replace('"', "\\\"");
        output.push_str(&format!("add_header {name} \"{value}\" always;\n"));
    }
    Ok(output)
}

/// Static-only Docker starter includes the actual build's security policy.
pub(crate) fn nginx_static_config() -> String {
    let mut config = String::from(
        "server {\n  listen 80;\n  root /usr/share/nginx/html;\n  index index.html;\n  include /etc/nginx/tisser-headers.conf;\n",
    );
    for path in [
        crate::prefetch::VERSION_PATH,
        crate::prefetch::MANIFEST_PATH,
    ] {
        config.push_str(&format!(
            "  location = /{path} {{ include /etc/nginx/tisser-headers.conf; add_header Cache-Control \"no-store\" always; try_files $uri =404; }}\n"
        ));
    }
    config.push_str("  location / { try_files $uri $uri/ $uri/index.html =404; }\n}\n");
    config
}
