//! File-based social preview assets and explicit build-time card generators.
use anyhow::{Result, ensure};
use serde_json::Value;
use std::sync::Arc;

/// A card generated from published page data. PNG is deliberately the only
/// generated format; applications may use any renderer to produce its bytes.
pub struct Image {
    pub png: Vec<u8>,
    pub alt: Option<String>,
}
impl Image {
    pub fn png(png: Vec<u8>, alt: impl Into<String>) -> Self {
        Self {
            png,
            alt: Some(alt.into()),
        }
    }
}
pub(crate) type Hook = dyn Fn(&Value, &Value) -> Result<Image> + Send + Sync;
pub(crate) struct Provider {
    pub revision: String,
    pub hook: Arc<Hook>,
}
impl Image {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.png.len() <= 8 * 1024 * 1024 && self.png.starts_with(b"\x89PNG\r\n\x1a\n"),
            "social card must be a PNG no larger than 8 MiB"
        );
        ensure!(
            self.alt.as_ref().is_none_or(|alt| alt.len() <= 4096),
            "social card alt text exceeds 4096 bytes"
        );
        let (width, height) = image::ImageReader::with_format(
            std::io::Cursor::new(&self.png),
            image::ImageFormat::Png,
        )
        .into_dimensions()?;
        ensure!(
            width > 0 && height > 0 && width <= 8192 && height <= 8192,
            "invalid social card dimensions"
        );
        Ok(())
    }
}
