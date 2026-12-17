//! Explicit expiring CSRF tokens bound to application-owned session context.
//! This never authenticates a caller, creates a session, or opts a route in.
use anyhow::{Result, ensure};
use axum::http::HeaderMap;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Csrf {
    key: [u8; 32],
    lifetime_seconds: u64,
}
impl Csrf {
    /// Supply a high-entropy server-only secret (at least 32 bytes).
    pub fn new(secret: &crate::env::SecretString) -> Result<Self> {
        ensure!(
            secret.expose_secret().len() >= 32,
            "CSRF secret must be at least 32 bytes"
        );
        Ok(Self {
            key: blake3::derive_key("tisser csrf token v1", secret.expose_secret().as_bytes()),
            lifetime_seconds: 7200,
        })
    }
    pub fn lifetime(mut self, seconds: u64) -> Result<Self> {
        ensure!(
            (1..=86400).contains(&seconds),
            "invalid CSRF token lifetime"
        );
        self.lifetime_seconds = seconds;
        Ok(self)
    }
    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
    fn mac(&self, binding: &str, issued: u64, nonce: &[u8]) -> Option<Hmac<Sha256>> {
        if binding.is_empty() || binding.len() > 4096 {
            return None;
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).ok()?;
        mac.update(b"tisser-csrf-v1\0");
        mac.update(&(binding.len() as u64).to_be_bytes());
        mac.update(binding.as_bytes());
        mac.update(&issued.to_be_bytes());
        mac.update(nonce);
        Some(mac)
    }
    /// Issue only to an already authorized caller. The binding must identify
    /// that app-owned session; rotate it when the session changes.
    pub fn issue(&self, binding: &str) -> Result<String> {
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("secure randomness unavailable"))?;
        let issued = Self::now();
        let mac = self
            .mac(binding, issued, &nonce)
            .ok_or_else(|| anyhow::anyhow!("invalid CSRF session binding"))?;
        Ok(format!(
            "v1.{issued}.{}.{}",
            URL_SAFE_NO_PAD.encode(nonce),
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        ))
    }
    pub fn verify(&self, binding: &str, token: &str) -> bool {
        self.verify_at(binding, token, Self::now())
    }
    fn verify_at(&self, binding: &str, token: &str, now: u64) -> bool {
        if token.len() > 160 {
            return false;
        }
        let parts: Vec<_> = token.split('.').collect();
        let ["v1", issued, nonce, tag] = parts.as_slice() else {
            return false;
        };
        let Ok(issued) = issued.parse::<u64>() else {
            return false;
        };
        if issued > now || now - issued > self.lifetime_seconds {
            return false;
        }
        let (Ok(nonce), Ok(tag)) = (URL_SAFE_NO_PAD.decode(nonce), URL_SAFE_NO_PAD.decode(tag))
        else {
            return false;
        };
        if nonce.len() != 32 || tag.len() != 32 {
            return false;
        }
        self.mac(binding, issued, &nonce)
            .is_some_and(|mac| mac.verify_slice(&tag).is_ok())
    }
    /// Exactly one token header. For ordinary forms, verify the extracted
    /// hidden field with verify instead.
    pub fn verify_header(&self, binding: &str, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all("x-csrf-token").iter();
        let Some(value) = values.next().and_then(|v| v.to_str().ok()) else {
            return false;
        };
        values.next().is_none() && self.verify(binding, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_token_expiry_and_integrity() {
        let csrf = Csrf::new(&crate::env::SecretString::new(
            "only a deterministic test value for key setup",
        ))
        .unwrap()
        .lifetime(60)
        .unwrap();
        let token = csrf.issue("session-example").unwrap();
        let timestamp: u64 = token.split('.').nth(1).unwrap().parse().unwrap();
        assert!(csrf.verify_at("session-example", &token, timestamp + 60));
        assert!(!csrf.verify_at("session-example", &token, timestamp + 61));
        assert!(!csrf.verify_at("session-example", &token, timestamp.saturating_sub(1)));
        let mut parts: Vec<_> = token.split('.').map(str::to_owned).collect();
        parts[2] = URL_SAFE_NO_PAD.encode([0u8; 32]);
        assert!(!csrf.verify_at("session-example", &parts.join("."), timestamp));
    }
}
