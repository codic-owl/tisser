//! Optional build-time HTTP representations. Encoders never run on requests.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::io::Write;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompressionConfig {
    pub enabled: bool,
    pub gzip: bool,
    pub brotli: bool,
    pub min_bytes: usize,
    pub gzip_level: u32,
    pub brotli_quality: u32,
}
impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            gzip: true,
            brotli: true,
            min_bytes: 512,
            gzip_level: 6,
            brotli_quality: 4,
        }
    }
}
impl CompressionConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.gzip_level <= 9 && self.brotli_quality <= 11,
            "invalid compression levels"
        );
        Ok(())
    }
    pub(crate) fn encodings(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.enabled && self.gzip, "gz"),
            (self.enabled && self.brotli, "br"),
        ]
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
    }
    pub(crate) fn eligible(&self, path: &str, size: u64) -> bool {
        self.enabled
            && size >= self.min_bytes as u64
            && path.rsplit_once('.').is_some_and(|(_, ext)| {
                [
                    "html",
                    "htm",
                    "css",
                    "js",
                    "mjs",
                    "json",
                    "xml",
                    "svg",
                    "txt",
                    "map",
                    "csv",
                    "webmanifest",
                ]
                .iter()
                .any(|e| e.eq_ignore_ascii_case(ext))
            })
    }
    pub(crate) fn key(&self, hash: &str, encoding: &str) -> String {
        crate::build::digest(
            format!(
                "{}:{}:{}:{}:{}",
                encoder_revision(),
                hash,
                encoding,
                if encoding == "gz" {
                    self.gzip_level
                } else {
                    self.brotli_quality
                },
                1
            )
            .as_bytes(),
        )
    }
    pub(crate) fn encode(&self, bytes: &[u8], encoding: &str) -> Result<Vec<u8>> {
        if encoding == "gz" {
            let mut encoder = flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::new(self.gzip_level),
            );
            encoder.write_all(bytes)?;
            Ok(encoder.finish()?)
        } else {
            let mut out = Vec::new();
            {
                let mut encoder =
                    brotli::CompressorWriter::new(&mut out, 4096, self.brotli_quality, 22);
                encoder.write_all(bytes)?;
            }
            Ok(out)
        }
    }
}

fn encoder_revision() -> &'static str {
    static REVISION: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| crate::build::digest(include_bytes!("../Cargo.lock")));
    &REVISION
}
