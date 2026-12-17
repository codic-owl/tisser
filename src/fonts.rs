//! Local opt-in font optimization. The build invokes installed HarfBuzz/WOFF2
//! tools only for explicitly selected sources; no remote font fetching.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub entries: BTreeMap<String, Entry>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub source: String,
    pub family: String,
    #[serde(default = "default_weight")]
    pub weight: u16,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub unicode_ranges: Vec<String>,
    pub fallback: Option<Fallback>,
}
fn default_weight() -> u16 {
    400
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Fallback {
    /// Local face name that matches the reference font's metrics.
    pub local: String,
    /// Public TTF/OTF reference font file.
    pub reference: String,
}
fn family(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
}
pub(crate) fn valid_woff2(bytes: &[u8]) -> bool {
    bytes.len() >= 48
        && bytes.starts_with(b"wOF2")
        && u32::from_be_bytes(bytes[8..12].try_into().expect("header length")) as usize
            == bytes.len()
        && u16::from_be_bytes(bytes[12..14].try_into().expect("header length")) > 0
}
pub(crate) fn font_extension(path: &str) -> Option<&str> {
    let ext = path.rsplit_once('.')?.1;
    matches!(ext, "ttf" | "otf" | "woff2").then_some(ext)
}
fn range(value: &str) -> bool {
    let Some(value) = value.strip_prefix("U+") else {
        return false;
    };
    let parse = |v: &str| {
        (1..=6)
            .contains(&v.len())
            .then(|| u32::from_str_radix(v, 16).ok())
            .flatten()
            .filter(|v| *v <= 0x10ffff)
    };
    if let Some((a, b)) = value.split_once('-') {
        parse(a).zip(parse(b)).is_some_and(|(a, b)| a <= b)
    } else {
        parse(value).is_some()
    }
}
impl Config {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(self.entries.len() <= 128, "too many font entries");
        for (id, entry) in &self.entries {
            ensure!(
                crate::routing::valid_segment(id) && family(&entry.family),
                "invalid font entry {id}"
            );
            ensure!(
                crate::build::safe_relative(&entry.source)
                    && font_extension(&entry.source).is_some(),
                "font source must be a public TTF/OTF/WOFF2 file: {id}"
            );
            ensure!(
                (1..=1000).contains(&entry.weight)
                    && entry.unicode_ranges.len() <= 128
                    && entry.unicode_ranges.iter().all(|v| range(v)),
                "invalid font settings for {id}"
            );
            ensure!(
                entry.unicode_ranges.is_empty() || !entry.source.ends_with(".woff2"),
                "font subsetting requires a TTF/OTF source: {id}"
            );
            if let Some(fallback) = &entry.fallback {
                ensure!(
                    family(&fallback.local)
                        && crate::build::safe_relative(&fallback.reference)
                        && matches!(font_extension(&fallback.reference), Some("ttf" | "otf"))
                        && !entry.source.ends_with(".woff2"),
                    "font metric adjustment requires TTF/OTF source and reference: {id}"
                );
            }
        }
        Ok(())
    }
}
pub(crate) fn logical_font(id: &str) -> String {
    format!("fonts/tisser-{id}.woff2")
}
pub(crate) fn logical_css(id: &str) -> String {
    format!("fonts/tisser-{id}.css")
}
pub(crate) fn helper(
    id: &str,
    preload: Option<bool>,
) -> Result<minijinja::Value, minijinja::Error> {
    if !crate::routing::valid_segment(id) {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            "invalid font entry id",
        ));
    }
    let mut html = format!("<link rel=\"stylesheet\" href=\"/{}\">", logical_css(id));
    if preload.unwrap_or(true) {
        html.push_str(&format!("<link rel=\"preload\" as=\"font\" type=\"font/woff2\" href=\"/{}\" crossorigin=\"anonymous\">", logical_font(id)));
    }
    Ok(minijinja::Value::from_safe_string(html))
}
