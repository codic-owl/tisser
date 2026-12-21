//! Request cookie parsing and secure response cookie construction.
use anyhow::{Result, ensure};
use axum::http::{HeaderMap, HeaderValue, header};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::{Serialize, de::DeserializeOwned};
use std::borrow::Cow;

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

/// A borrowed view of the cookies supplied across all Cookie request headers.
/// Cookies with the same name may have been issued for different paths. Lookup
/// rejects ambiguous names rather than depending on their order.
pub struct Cookies<'a> {
    pairs: Vec<(&'a str, &'a str)>,
}
impl<'a> Cookies<'a> {
    /// Parse request cookies, rejecting malformed names and values.
    pub fn from_headers(headers: &'a HeaderMap) -> Result<Self> {
        let mut pairs = Vec::new();
        for header in headers.get_all(header::COOKIE) {
            let header = header
                .to_str()
                .map_err(|_| anyhow::anyhow!("invalid Cookie header"))?;
            for part in header.split(';') {
                let part = part.trim_matches([' ', '\t']);
                if part.is_empty() {
                    continue;
                }
                let (name, value) = part
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("invalid cookie pair"))?;
                ensure!(
                    !name.is_empty()
                        && name.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
                        }),
                    "invalid request cookie name"
                );
                // Quoted values retain their quotes in the raw representation.
                let octets = value
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
                    .unwrap_or(value);
                ensure!(
                    octets.bytes().all(|b| matches!(b, b'!' | b'#'..=b'+' | b'-'..=b':' | b'<'..=b'[' | b']'..=b'~')),
                    "invalid request cookie value"
                );
                pairs.push((name, value));
            }
        }
        Ok(Self { pairs })
    }

    /// Look up a case-sensitive cookie name without decoding its value.
    /// Returns an error if more than one cookie has that name.
    pub fn get_raw(&self, name: &str) -> Result<Option<&'a str>> {
        let mut values = self.pairs.iter().filter(|(key, _)| *key == name);
        let value = values.next().map(|(_, value)| *value);
        ensure!(values.next().is_none(), "duplicate request cookie name");
        Ok(value)
    }

    /// Read a percent-encoded UTF-8 value, as written by [`Cookie::new`].
    /// Use `get_raw` for cookies using another encoding convention.
    pub fn get(&self, name: &str) -> Result<Option<Cow<'a, str>>> {
        let Some(value) = self.get_raw(name)? else {
            return Ok(None);
        };
        for (offset, byte) in value.bytes().enumerate() {
            if byte == b'%' {
                ensure!(
                    value
                        .as_bytes()
                        .get(offset + 1..offset + 3)
                        .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit)),
                    "invalid cookie percent encoding"
                );
            }
        }
        let value = percent_decode_str(value)
            .decode_utf8()
            .map_err(|_| anyhow::anyhow!("invalid cookie UTF-8"))?;
        ensure!(
            !value.chars().any(char::is_control),
            "invalid decoded cookie value"
        );
        Ok(Some(value))
    }

    /// Read a JSON value written by [`Cookie::json`]. Treat the result as
    /// untrusted client input.
    pub fn get_json<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        self.get(name)?
            .map(|value| {
                serde_json::from_str(&value).map_err(|_| anyhow::anyhow!("invalid JSON cookie"))
            })
            .transpose()
    }
}

fn has_prefix(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len())
        .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
}

/// HTTPS, host-only, root-path and HttpOnly by default. Values are
/// percent-encoded with a strict cookie-octet allowlist.
pub struct Cookie {
    name: String,
    value: String,
    path: String,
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
            path: "/".into(),
            same_site: SameSite::Lax,
            http_only: true,
            max_age: None,
        })
    }
    /// Serialize a typed value as JSON, subject to the normal cookie limits.
    pub fn json(name: impl Into<String>, value: &(impl Serialize + ?Sized)) -> Result<Self> {
        let value = serde_json::to_string(value)
            .map_err(|_| anyhow::anyhow!("cannot serialize JSON cookie"))?;
        Self::new(name, value)
    }

    /// Expire a cookie. Set the original path when deleting a scoped cookie.
    pub fn delete(name: impl Into<String>) -> Result<Self> {
        Ok(Self::new(name, "")?.max_age(0))
    }

    /// Set an absolute URL path using visible ASCII and percent encoding.
    /// The 1024-byte limit prevents browsers from silently ignoring the path.
    pub fn path(mut self, path: impl Into<String>) -> Result<Self> {
        let path = path.into();
        ensure!(
            path.len() <= 1024
                && path.starts_with('/')
                && path
                    .bytes()
                    .all(|b| (0x21..=0x7e).contains(&b) && b != b';'),
            "invalid cookie path"
        );
        self.path = path;
        Ok(self)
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
            !has_prefix(&self.name, "__Host-") || self.path == "/",
            "Host cookie prefix requires Path=/"
        );
        ensure!(
            self.http_only
                || !has_prefix(&self.name, "__Host-Http-") && !has_prefix(&self.name, "__Http-"),
            "HttpOnly cookie prefix requires HttpOnly"
        );
        let same_site = match self.same_site {
            SameSite::Lax => "Lax",
            SameSite::Strict => "Strict",
            SameSite::None => "None",
        };
        let encoded = utf8_percent_encode(&self.value, COOKIE_VALUE);
        let mut value = format!(
            "{}={encoded}; Path={}; Secure; SameSite={same_site}",
            self.name, self.path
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
