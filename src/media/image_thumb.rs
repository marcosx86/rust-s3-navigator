use std::io::Cursor;

use bytes::Bytes;
use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageReader};

use crate::error::AppError;
use crate::media::classify::{ThumbFormat, ThumbSize};
use crate::media::exif::parse_exif;

/// Computes aspect-ratio-preserving thumbnail dimensions, never upscaling beyond source pixels.
pub fn fit_dimensions(src_w: u32, src_h: u32, max_edge: u32) -> (u32, u32) {
    let w = src_w.max(1);
    let h = src_h.max(1);
    let longest = w.max(h);
    if longest <= max_edge {
        return (w, h);
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let dst_w = (f64::from(w) * scale).round().max(1.0) as u32;
    let dst_h = (f64::from(h) * scale).round().max(1.0) as u32;
    (dst_w.min(max_edge), dst_h.min(max_edge))
}

/// Decodes raw image bytes, applies EXIF orientation upright, resizes via SIMD Lanczos3, and encodes WebP/JPEG.
pub fn generate_image_thumbnail_blocking(
    raw_bytes: &[u8],
    size: ThumbSize,
    format: ThumbFormat,
) -> Result<Bytes, AppError> {
    let reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| AppError::media_unsupported(format!("Unreadable image stream: {err}")))?;

    let mut decoder = reader.into_decoder().map_err(|err| {
        AppError::media_unsupported(format!("Unsupported or malformed image: {err}"))
    })?;

    let orientation = decoder
        .orientation()
        .ok()
        .filter(|o| *o != Orientation::NoTransforms)
        .or_else(|| {
            parse_exif(raw_bytes, false)
                .0
                .and_then(|tag| u8::try_from(tag).ok())
                .and_then(Orientation::from_exif)
        })
        .unwrap_or(Orientation::NoTransforms);

    let mut img = DynamicImage::from_decoder(decoder)
        .map_err(|err| AppError::media_unsupported(format!("Failed to decode image: {err}")))?;

    if orientation != Orientation::NoTransforms {
        img.apply_orientation(orientation);
    }

    encode_dynamic_image_thumbnail(img, size, format)
}

/// Resizes and encodes an already-decoded [`DynamicImage`] using `fast_image_resize` Lanczos3.
pub fn encode_dynamic_image_thumbnail(
    img: DynamicImage,
    size: ThumbSize,
    format: ThumbFormat,
) -> Result<Bytes, AppError> {
    let src_w = img.width().max(1);
    let src_h = img.height().max(1);
    let (dst_w, dst_h) = fit_dimensions(src_w, src_h, size.max_edge());

    let resize_options =
        ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    let mut resizer = Resizer::new();
    let mut out = Vec::with_capacity(16 * 1024);

    if format == ThumbFormat::Webp && img.color().has_alpha() {
        let rgba = img.into_rgba8();
        let src_fir = FirImage::from_vec_u8(src_w, src_h, rgba.into_raw(), PixelType::U8x4)
            .map_err(|err| AppError::internal(format!("RGBA image buffer error: {err}")))?;
        let mut dst_fir = FirImage::new(dst_w, dst_h, PixelType::U8x4);
        resizer
            .resize(&src_fir, &mut dst_fir, &resize_options)
            .map_err(|err| AppError::internal(format!("SIMD resize error: {err}")))?;

        WebPEncoder::new_lossless(&mut out)
            .encode(dst_fir.buffer(), dst_w, dst_h, ExtendedColorType::Rgba8)
            .map_err(|err| AppError::internal(format!("WebP encode error: {err}")))?;
    } else {
        let rgb = img.into_rgb8();
        let src_fir = FirImage::from_vec_u8(src_w, src_h, rgb.into_raw(), PixelType::U8x3)
            .map_err(|err| AppError::internal(format!("RGB image buffer error: {err}")))?;
        let mut dst_fir = FirImage::new(dst_w, dst_h, PixelType::U8x3);
        resizer
            .resize(&src_fir, &mut dst_fir, &resize_options)
            .map_err(|err| AppError::internal(format!("SIMD resize error: {err}")))?;

        match format {
            ThumbFormat::Webp | ThumbFormat::Svg => {
                WebPEncoder::new_lossless(&mut out)
                    .encode(dst_fir.buffer(), dst_w, dst_h, ExtendedColorType::Rgb8)
                    .map_err(|err| AppError::internal(format!("WebP encode error: {err}")))?;
            }
            ThumbFormat::Jpeg => {
                JpegEncoder::new_with_quality(&mut out, 82)
                    .encode(dst_fir.buffer(), dst_w, dst_h, ExtendedColorType::Rgb8)
                    .map_err(|err| AppError::internal(format!("JPEG encode error: {err}")))?;
            }
        }
    }

    Ok(Bytes::from(out))
}
