//! Optional build-time HTTP representations. Encoders never run on requests.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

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
    pub(crate) fn encode_to(
        &self,
        mut source: impl Read,
        target: impl Write,
        encoding: &str,
    ) -> Result<()> {
        if encoding == "gz" {
            let mut encoder =
                flate2::write::GzEncoder::new(target, flate2::Compression::new(self.gzip_level));
            std::io::copy(&mut source, &mut encoder)?;
            encoder.finish()?.flush()?;
        } else {
            let mut encoder = brotli::CompressorWriter::new(target, 4096, self.brotli_quality, 22);
            std::io::copy(&mut source, &mut encoder)?;
            encoder.finish()?.flush()?;
        }
        Ok(())
    }

    pub(crate) fn estimated_memory(&self, size: u64, encoding: &str) -> u64 {
        let mib = 1024 * 1024;
        if encoding == "gz" {
            2 * mib
        } else if self.brotli_quality >= 10 {
            16 * mib + size.saturating_mul(20).min(192 * mib)
        } else {
            4 * mib + size.saturating_mul(8).min(64 * mib)
        }
    }
}

fn encoder_revision() -> &'static str {
    static REVISION: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| crate::build::digest(include_bytes!("../Cargo.lock")));
    &REVISION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_compression_matches_existing_encoder_bytes() {
        let config = CompressionConfig::default();
        let input = b"<p>Repeated test data -- 0123456789</p>\n".repeat(100_000);
        for encoding in ["gz", "br"] {
            let mut streamed = Vec::new();
            config
                .encode_to(input.as_slice(), &mut streamed, encoding)
                .unwrap();
            let original = if encoding == "gz" {
                let mut encoder = flate2::write::GzEncoder::new(
                    Vec::new(),
                    flate2::Compression::new(config.gzip_level),
                );
                encoder.write_all(&input).unwrap();
                encoder.finish().unwrap()
            } else {
                let mut output = Vec::new();
                {
                    let mut encoder =
                        brotli::CompressorWriter::new(&mut output, 4096, config.brotli_quality, 22);
                    encoder.write_all(&input).unwrap();
                }
                output
            };
            assert_eq!(streamed, original, "{encoding}");
        }
    }
}
