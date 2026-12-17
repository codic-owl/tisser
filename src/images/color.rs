//! Normalize decoded colors and EXIF orientation before resizing.
use anyhow::{Context, Result, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageReader,
    metadata::{Cicp, Orientation},
};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use std::io::Cursor;

pub(super) fn limits(max_pixels: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(100_000);
    limits.max_image_height = Some(100_000);
    limits.max_alloc = Some(max_pixels * 16);
    limits
}
pub(super) fn dimensions(w: u32, h: u32, orientation: Orientation) -> (u32, u32) {
    if matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    ) {
        (h, w)
    } else {
        (w, h)
    }
}
pub(super) fn profile_supported(icc: Option<&[u8]>) -> bool {
    icc.is_none_or(|profile| {
        ColorProfile::new_from_slice(profile).is_ok_and(|profile| {
            matches!(
                profile.color_space,
                DataColorSpace::Rgb | DataColorSpace::Gray
            )
        })
    })
}
pub(super) fn decode(bytes: &[u8], max_pixels: u64) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(limits(max_pixels));
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        u64::from(w) * u64::from(h) <= max_pixels,
        "image exceeds decoded pixel limit"
    );
    let orientation = decoder.orientation()?;
    let icc = decoder.icc_profile()?;
    let mut decoded = DynamicImage::from_decoder(decoder)?;
    if let Some(icc) = icc {
        decoded = convert_profile(decoded, &icc)?;
    } else if decoded.color_space() != Cicp::SRGB {
        decoded
            .apply_color_space(Cicp::SRGB, Default::default())
            .context("normalize image color space")?;
    }
    decoded.apply_orientation(orientation);
    Ok(decoded)
}

fn convert_profile(image: DynamicImage, icc: &[u8]) -> Result<DynamicImage> {
    let source = ColorProfile::new_from_slice(icc).context("read image ICC profile")?;
    let target = ColorProfile::new_srgb();
    ensure!(
        matches!(
            source.color_space,
            DataColorSpace::Rgb | DataColorSpace::Gray
        ),
        "unsupported ICC color model"
    );
    let alpha = image.color().has_alpha();
    let grayscale = source.color_space == DataColorSpace::Gray;
    let input_layout = match (grayscale, alpha) {
        (true, true) => Layout::GrayAlpha,
        (true, false) => Layout::Gray,
        (false, true) => Layout::Rgba,
        (false, false) => Layout::Rgb,
    };
    let output_layout = if alpha { Layout::Rgba } else { Layout::Rgb };
    let (width, height) = (image.width(), image.height());
    let output_len = width as usize * height as usize * if alpha { 4 } else { 3 };
    if matches!(
        image.color(),
        image::ColorType::L16
            | image::ColorType::La16
            | image::ColorType::Rgb16
            | image::ColorType::Rgba16
    ) {
        let src = match input_layout {
            Layout::Gray => image.to_luma16().into_raw(),
            Layout::GrayAlpha => image.to_luma_alpha16().into_raw(),
            Layout::Rgb => image.to_rgb16().into_raw(),
            _ => image.to_rgba16().into_raw(),
        };
        let mut dst = vec![0u16; output_len];
        source
            .create_transform_16bit(
                input_layout,
                &target,
                output_layout,
                TransformOptions::default(),
            )?
            .transform(&src, &mut dst)?;
        if alpha {
            for (before, after) in image
                .to_rgba16()
                .pixels()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                after[3] = before.0[3];
            }
            Ok(DynamicImage::ImageRgba16(
                image::ImageBuffer::from_raw(width, height, dst).context("ICC output size")?,
            ))
        } else {
            Ok(DynamicImage::ImageRgb16(
                image::ImageBuffer::from_raw(width, height, dst).context("ICC output size")?,
            ))
        }
    } else {
        let src = match input_layout {
            Layout::Gray => image.to_luma8().into_raw(),
            Layout::GrayAlpha => image.to_luma_alpha8().into_raw(),
            Layout::Rgb => image.to_rgb8().into_raw(),
            _ => image.to_rgba8().into_raw(),
        };
        let mut dst = vec![0u8; output_len];
        source
            .create_transform_8bit(
                input_layout,
                &target,
                output_layout,
                TransformOptions::default(),
            )?
            .transform(&src, &mut dst)?;
        if alpha {
            for (before, after) in image
                .to_rgba8()
                .pixels()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                after[3] = before.0[3];
            }
            Ok(DynamicImage::ImageRgba8(
                image::ImageBuffer::from_raw(width, height, dst).context("ICC output size")?,
            ))
        } else {
            Ok(DynamicImage::ImageRgb8(
                image::ImageBuffer::from_raw(width, height, dst).context("ICC output size")?,
            ))
        }
    }
}
