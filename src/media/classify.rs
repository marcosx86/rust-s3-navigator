use bytes::Bytes;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

pub use crate::navigation::{MediaKind, classify_media_kind};

/// Strict Content-Security-Policy header applied to untrusted inline SVGs.
pub const SVG_SANDBOX_CSP: &str = "sandbox; default-src 'none'";

/// Fallback vector placeholder returned when an SVG exceeds size caps or contains active markup.
const SAFE_SVG_PLACEHOLDER: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" fill="none"><rect x="16" y="16" width="224" height="224" rx="20" fill="#1E293B" stroke="#475569" stroke-width="6"/><path d="M56 184l44-52 34 38 26-30 40 44H56z" fill="#64748B"/><circle cx="96" cy="88" r="18" fill="#94A3B8"/><text x="128" y="218" text-anchor="middle" font-family="sans-serif" font-size="22" font-weight="600" fill="#CBD5E1">SVG</text></svg>"##;

const MAX_SAFE_SVG_BYTES: usize = 2 * 1024 * 1024;

/// Discrete thumbnail bounding-box size buckets (`specs/04` Section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ThumbSize {
    Sm,
    #[default]
    Md,
    Lg,
}

impl ThumbSize {
    /// Maximum long-edge dimension in pixels for this bucket.
    pub const fn max_edge(self) -> u32 {
        match self {
            Self::Sm => 256,
            Self::Md => 512,
            Self::Lg => 1024,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sm => "sm",
            Self::Md => "md",
            Self::Lg => "lg",
        }
    }
}

/// Output image encoding for generated thumbnails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbFormat {
    Webp,
    Jpeg,
    Svg,
}

impl ThumbFormat {
    pub const fn ext(self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Jpeg => "jpg",
            Self::Svg => "svg",
        }
    }

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Webp => "image/webp",
            Self::Jpeg => "image/jpeg",
            Self::Svg => "image/svg+xml",
        }
    }
}

/// Negotiates WebP vs JPEG thumbnail format from the HTTP `Accept` header.
///
/// Defaults to `WebP` unless the client explicitly excludes WebP (either via
/// `image/webp;q=0` or specifying `image/jpeg` without `image/webp`, `image/*`, or `*/*`).
pub fn negotiate_thumb_format(accept_header: Option<&str>) -> ThumbFormat {
    let Some(raw) = accept_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return ThumbFormat::Webp;
    };

    let mut webp_allowed = false;
    let mut webp_explicitly_zero = false;
    let mut jpeg_allowed = false;
    let mut wildcard_allowed = false;

    for part in raw.split(',') {
        let mut segments = part.split(';');
        let media_range = segments
            .next()
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut q = 1.0f32;
        for param in segments {
            let trimmed = param.trim();
            if let Some(val) = trimmed
                .strip_prefix("q=")
                .or_else(|| trimmed.strip_prefix("Q="))
                && let Ok(parsed) = val.trim().parse::<f32>()
            {
                q = parsed;
            }
        }

        if media_range == "image/webp" {
            if q <= 0.0 {
                webp_explicitly_zero = true;
            } else {
                webp_allowed = true;
            }
        } else if (media_range == "image/jpeg" || media_range == "image/jpg") && q > 0.0 {
            jpeg_allowed = true;
        } else if (media_range == "image/*" || media_range == "*/*") && q > 0.0 {
            wildcard_allowed = true;
        }
    }

    if webp_allowed {
        return ThumbFormat::Webp;
    }
    if jpeg_allowed && (webp_explicitly_zero || !wildcard_allowed) {
        return ThumbFormat::Jpeg;
    }
    ThumbFormat::Webp
}

/// Classifies an S3 object into its gallery [`MediaKind`].
pub fn classify_media(key: &str, content_type: Option<&str>) -> MediaKind {
    classify_media_kind(key, content_type)
}

/// Extracts the lowercased file extension (without leading dot) from an S3 object key.
pub fn extension_lower(key: &str) -> Option<String> {
    let basename = key.rsplit('/').next().unwrap_or(key);
    basename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
}

/// Returns `true` when the key or declared MIME type identifies an SVG image.
pub fn is_svg(key: &str, content_type: Option<&str>) -> bool {
    extension_lower(key).as_deref() == Some("svg")
        || content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("image/svg+xml"))
}

/// Returns `true` when the key or declared MIME type identifies an AVIF image.
pub fn is_avif(key: &str, content_type: Option<&str>) -> bool {
    extension_lower(key).as_deref() == Some("avif")
        || content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("image/avif"))
}

/// Infers a safe MIME type from well-known media file extensions.
pub fn sniff_mime_from_extension(key: &str) -> Option<&'static str> {
    match extension_lower(key).as_deref()? {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "avif" => Some("image/avif"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "svg" => Some("image/svg+xml"),
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mkv" => Some("video/x-matroska"),
        "mov" => Some("video/quicktime"),
        "avi" => Some("video/x-msvideo"),
        "ts" | "m2ts" => Some("video/mp2t"),
        "ogv" => Some("video/ogg"),
        "mp3" => Some("audio/mpeg"),
        "flac" => Some("audio/flac"),
        "wav" => Some("audio/wav"),
        "aac" => Some("audio/aac"),
        "m4a" => Some("audio/mp4"),
        "ogg" => Some("audio/ogg"),
        "opus" => Some("audio/opus"),
        "vtt" => Some("text/vtt"),
        _ => None,
    }
}

/// Resolves the inline response `Content-Type`, preventing generic binary or HTML sniffing for SVG/images.
pub fn effective_content_type(key: &str, s3_content_type: Option<&str>) -> String {
    if is_svg(key, s3_content_type) {
        return "image/svg+xml".to_string();
    }
    if let Some(ct) = s3_content_type.map(str::trim).filter(|s| {
        !s.is_empty() && *s != "application/octet-stream" && *s != "binary/octet-stream"
    }) {
        return ct.to_string();
    }
    sniff_mime_from_extension(key)
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// Returns either sanitized SVG bytes (free of scripts/event handlers/external links) or a static vector badge.
pub fn safe_svg_thumbnail_bytes(raw: &[u8]) -> Bytes {
    if raw.len() > MAX_SAFE_SVG_BYTES {
        return Bytes::from_static(SAFE_SVG_PLACEHOLDER.as_bytes());
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return Bytes::from_static(SAFE_SVG_PLACEHOLDER.as_bytes());
    };
    let lower = text.to_ascii_lowercase();
    if !lower.contains("<svg") {
        return Bytes::from_static(SAFE_SVG_PLACEHOLDER.as_bytes());
    }

    const FORBIDDEN_SUBSTRINGS: &[&str] = &[
        "<script",
        "</script",
        "<foreignobject",
        "<iframe",
        "<object",
        "<embed",
        "javascript:",
        "vbscript:",
        "data:text/html",
    ];
    if FORBIDDEN_SUBSTRINGS.iter().any(|pat| lower.contains(pat))
        || has_inline_event_handler(&lower)
        || has_external_svg_reference(&lower)
    {
        return Bytes::from_static(SAFE_SVG_PLACEHOLDER.as_bytes());
    }

    Bytes::copy_from_slice(raw)
}

fn has_inline_event_handler(lower_svg: &str) -> bool {
    let bytes = lower_svg.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        let is_attr_boundary = bytes[i].is_ascii_whitespace() || bytes[i] == b'/';
        if is_attr_boundary && bytes[i + 1] == b'o' && bytes[i + 2] == b'n' {
            let mut j = i + 3;
            while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > i + 3 {
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn has_external_svg_reference(lower_svg: &str) -> bool {
    for attr in ["href", "xlink:href"] {
        let mut offset = 0;
        while let Some(pos) = lower_svg[offset..].find(attr) {
            let idx = offset + pos;
            let prev_ok = idx == 0
                || lower_svg.as_bytes()[idx - 1].is_ascii_whitespace()
                || lower_svg.as_bytes()[idx - 1] == b':';
            if prev_ok {
                let mut rest = lower_svg[idx + attr.len()..].trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    rest = after_eq.trim_start().trim_start_matches(['"', '\'']);
                    if rest.starts_with("http://")
                        || rest.starts_with("https://")
                        || rest.starts_with("//")
                    {
                        return true;
                    }
                }
            }
            offset = idx + attr.len();
        }
    }
    false
}
