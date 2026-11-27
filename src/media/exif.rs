use std::io::Cursor;

use exif::{In, Reader, Tag, Value};
use image::ImageReader;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::media::classify::MediaKind;

/// Structured photographic EXIF summary extracted from image headers.
///
/// GPS coordinates are omitted unless explicitly requested via `include_gps=true`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ToSchema)]
pub struct ExifMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aperture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutter_speed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focal_length_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gps_latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gps_longitude: Option<f64>,
}

/// Condensed `ffprobe` stream summary returned on `/media/metadata` for videos.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VideoMetadataSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
}

/// Response payload returned by `GET .../media/metadata`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MediaMetadataResponse {
    pub bucket: String,
    pub key: String,
    pub media_kind: MediaKind,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    pub content_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exif: Option<ExifMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoMetadataSummary>,
}

/// Parses EXIF orientation and camera metadata from raw encoded image bytes.
pub fn parse_exif(bytes: &[u8], include_gps: bool) -> (Option<u16>, Option<ExifMetadata>) {
    let Ok(exif_data) = Reader::new().read_from_container(&mut Cursor::new(bytes)) else {
        return (None, None);
    };

    let orientation = exif_data
        .get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .and_then(|v| u16::try_from(v).ok())
        .filter(|v| (1..=8).contains(v));

    let mut meta = ExifMetadata {
        camera_make: read_ascii_tag(&exif_data, Tag::Make),
        camera_model: read_ascii_tag(&exif_data, Tag::Model),
        lens_model: read_ascii_tag(&exif_data, Tag::LensModel),
        taken_at: read_ascii_tag(&exif_data, Tag::DateTimeOriginal)
            .or_else(|| read_ascii_tag(&exif_data, Tag::DateTimeDigitized))
            .or_else(|| read_ascii_tag(&exif_data, Tag::DateTime)),
        iso: exif_data
            .get_field(Tag::PhotographicSensitivity, In::PRIMARY)
            .and_then(|f| f.value.get_uint(0)),
        aperture: read_aperture(&exif_data),
        shutter_speed: read_shutter_speed(&exif_data),
        focal_length_mm: read_first_rational(&exif_data, Tag::FocalLength, In::PRIMARY)
            .map(|v| (v * 100.0).round() / 100.0),
        gps_latitude: None,
        gps_longitude: None,
    };

    if include_gps {
        meta.gps_latitude = read_gps_coordinate(&exif_data, Tag::GPSLatitude, Tag::GPSLatitudeRef);
        meta.gps_longitude =
            read_gps_coordinate(&exif_data, Tag::GPSLongitude, Tag::GPSLongitudeRef);
    }

    let has_any = meta.camera_make.is_some()
        || meta.camera_model.is_some()
        || meta.lens_model.is_some()
        || meta.taken_at.is_some()
        || meta.iso.is_some()
        || meta.aperture.is_some()
        || meta.shutter_speed.is_some()
        || meta.focal_length_mm.is_some()
        || meta.gps_latitude.is_some()
        || meta.gps_longitude.is_some();

    (orientation, has_any.then_some(meta))
}

/// Extracts display-oriented `(width, height, format)` from raw image bytes.
///
/// Swaps raw pixel dimensions for EXIF orientations `5..=8` so `width`/`height`
/// reflect how the baked upright thumbnail and preview appear visually.
pub fn extract_image_dimensions_and_format(
    bytes: &[u8],
    orientation: Option<u16>,
) -> Option<(u32, u32, String)> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let format_str = reader
        .format()
        .and_then(|f| f.extensions_str().first().copied())
        .unwrap_or("unknown")
        .to_string();
    let (raw_w, raw_h) = reader.into_dimensions().ok()?;
    if matches!(orientation, Some(5..=8)) {
        Some((raw_h, raw_w, format_str))
    } else {
        Some((raw_w, raw_h, format_str))
    }
}

fn read_ascii_tag(exif_data: &exif::Exif, tag: Tag) -> Option<String> {
    let field = exif_data.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Ascii(items) => items
            .iter()
            .filter_map(|raw| {
                let text = String::from_utf8_lossy(raw);
                let clean = text.trim_matches(['\0', ' ', '\t', '\r', '\n']);
                (!clean.is_empty()).then(|| clean.to_string())
            })
            .next(),
        _ => {
            let text = field.display_value().to_string();
            let clean = text.trim_matches(['"', '\0', ' ']);
            (!clean.is_empty()).then(|| clean.to_string())
        }
    }
}

fn read_first_rational(exif_data: &exif::Exif, tag: Tag, ifd: In) -> Option<f64> {
    let field = exif_data.get_field(tag, ifd)?;
    if let Value::Rational(ref list) = field.value
        && let Some(r) = list.first()
        && r.denom != 0
    {
        return Some(r.to_f64());
    }
    None
}

fn read_aperture(exif_data: &exif::Exif) -> Option<String> {
    let val = read_first_rational(exif_data, Tag::FNumber, In::PRIMARY)?;
    if (val - val.round()).abs() < 0.05 {
        Some(format!("f/{}", val.round() as u32))
    } else {
        Some(format!("f/{val:.1}"))
    }
}

fn read_shutter_speed(exif_data: &exif::Exif) -> Option<String> {
    let field = exif_data.get_field(Tag::ExposureTime, In::PRIMARY)?;
    if let Value::Rational(ref list) = field.value
        && let Some(r) = list.first()
        && r.denom != 0
    {
        if r.num == 0 {
            return None;
        }
        let secs = r.to_f64();
        if secs < 0.5 && r.denom > r.num {
            let reciprocal = (r.denom as f64 / r.num as f64).round() as u64;
            return Some(format!("1/{reciprocal}s"));
        }
        return Some(format!("{secs:.2}s"));
    }
    None
}

fn read_gps_coordinate(exif_data: &exif::Exif, coord_tag: Tag, ref_tag: Tag) -> Option<f64> {
    let field = exif_data.get_field(coord_tag, In::PRIMARY)?;
    let Value::Rational(ref dms) = field.value else {
        return None;
    };
    if dms.len() < 3 || dms[0].denom == 0 || dms[1].denom == 0 || dms[2].denom == 0 {
        return None;
    }
    let decimal = dms[0].to_f64() + dms[1].to_f64() / 60.0 + dms[2].to_f64() / 3600.0;
    let hemi = read_ascii_tag(exif_data, ref_tag).unwrap_or_default();
    let signed = if matches!(hemi.chars().next(), Some('S' | 's' | 'W' | 'w')) {
        -decimal
    } else {
        decimal
    };
    Some((signed * 1_000_000.0).round() / 1_000_000.0)
}
