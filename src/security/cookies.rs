//! Explicit cookie construction; no session or authentication system.
use anyhow::{Result, ensure};
use axum::http::{HeaderMap, HeaderValue, header};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

/// The browser's SameSite policy for this cookie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameSite {
    Lax,
    Strict,
    None,
}

// Encode all bytes excluded by RFC 6265 cookie-octet, and literal percent
// signs for an unambiguous percent-encoded value. Non-ASCII is encoded too.
const COOKIE_VALUE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b',')
    .add(b';')
    .add(b'\\')
    .add(b'%');

/// HTTPS, host-only, root-path and HttpOnly by default. Values are
/// percent-encoded with a strict cookie-octet allowlist.
pub struct Cookie {
    name: String,
    value: String,
    same_site: SameSite,
    http_only: bool,
    max_age: Option<i64>,
}
impl Cookie {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let value = value.into();
        ensure!(
            !name.is_empty()
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
            "invalid cookie name"
        );
        ensure!(
            value.len() <= 3072 && !value.chars().any(char::is_control),
            "invalid cookie value"
        );
        Ok(Self {
            name,
            value,
            same_site: SameSite::Lax,
            http_only: true,
            max_age: None,
        })
    }
    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.same_site = same_site;
        self
    }
    /// Explicitly permit browser JavaScript to read this non-secret cookie.
    pub fn js_readable(mut self) -> Self {
        self.http_only = false;
        self
    }
    pub fn max_age(mut self, seconds: i64) -> Self {
        self.max_age = Some(seconds.max(0));
        self
    }
    pub fn header(&self) -> Result<HeaderValue> {
        ensure!(
            self.http_only
                || !self.name.starts_with("__Host-Http-") && !self.name.starts_with("__Http-"),
            "HttpOnly cookie prefix requires HttpOnly"
        );
        let same_site = match self.same_site {
            SameSite::Lax => "Lax",
            SameSite::Strict => "Strict",
            SameSite::None => "None",
        };
        let encoded = utf8_percent_encode(&self.value, COOKIE_VALUE);
        let mut value = format!(
            "{}={encoded}; Path=/; Secure; SameSite={same_site}",
            self.name
        );
        if self.http_only {
            value.push_str("; HttpOnly");
        }
        if let Some(seconds) = self.max_age {
            value.push_str(&format!("; Max-Age={seconds}"));
        }
        ensure!(value.len() <= 4096, "encoded cookie exceeds 4 KiB");
        Ok(HeaderValue::from_str(&value)?)
    }
    pub fn append(&self, headers: &mut HeaderMap) -> Result<()> {
        headers.append(header::SET_COOKIE, self.header()?);
        Ok(())
    }
}
