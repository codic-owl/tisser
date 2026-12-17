//! Optional libwebp command-line encoder. The native lossless encoder remains
//! the dependency-free default; the external encoder version belongs to keys.
use anyhow::{Context, Result, ensure};
use image::{ImageEncoder, RgbaImage, codecs::png::PngEncoder};
use std::{fs, process::Command};

pub(crate) fn version() -> Result<String> {
    let output = Command::new("cwebp")
        .arg("-version")
        .output()
        .context("images.webp_lossy requires the cwebp (libwebp) executable")?;
    ensure!(output.status.success(), "cwebp -version failed");
    let version = String::from_utf8(output.stdout)?.trim().to_owned();
    ensure!(!version.is_empty(), "cwebp did not report its version");
    Ok(version)
}
pub(super) fn encode(image: &RgbaImage, quality: u8) -> Result<Vec<u8>> {
    let stage = tempfile::tempdir()?;
    let input = stage.path().join("input.png");
    let output = stage.path().join("output.webp");
    PngEncoder::new(fs::File::create(&input)?).write_image(
        image.as_raw(),
        image.width(),
        image.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    let result = Command::new("cwebp")
        .args(["-quiet", "-q", &quality.to_string(), "-metadata", "none"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .output()
        .context("encode lossy WebP with cwebp")?;
    ensure!(
        result.status.success(),
        "cwebp failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bytes = fs::read(output)?;
    ensure!(!bytes.is_empty(), "cwebp returned empty output");
    Ok(bytes)
}
