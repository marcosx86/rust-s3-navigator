mod common;

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
};
use chrono::Utc;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, RgbImage};
use serde_json::Value;
use tempfile::TempDir;
use tokio::task::JoinSet;
use tower::ServiceExt;

use rust_s3_navigator::config::{CliArgs, load_config_with_env};
use rust_s3_navigator::{AppState, build_app};

use common::{MockS3Mode, StatefulS3Store, build_test_app_with_toml, start_mock_s3};

fn profile_toml(endpoint: &str) -> String {
    format!(
        r#"
default_profile = "media-s3"

[[profiles]]
id = "media-s3"
name = "Media Test S3"
endpoint_url = "{endpoint}"
region = "us-east-1"
access_key_id = "TESTACCESSKEY"
secret_access_key = "TESTSECRETKEY"
force_path_style = true
"#
    )
}

fn encode_solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |_, _| image::Rgb(rgb));
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .expect("encode png");
    out
}

fn encode_jpeg_with_exif(width: u32, height: u32, orientation: u16) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([((x * 3) % 255) as u8, ((y * 5) % 255) as u8, 120])
    });
    let mut base_jpg = Vec::new();
    JpegEncoder::new_with_quality(&mut base_jpg, 90)
        .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .expect("encode base jpeg");
    assert_eq!(&base_jpg[..2], &[0xFF, 0xD8]);

    let tiff = build_synthetic_tiff_exif(orientation);
    let mut app1_payload = b"Exif\0\0".to_vec();
    app1_payload.extend_from_slice(&tiff);
    let seg_len = (app1_payload.len() + 2) as u16;

    let mut out = Vec::with_capacity(base_jpg.len() + app1_payload.len() + 4);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(&app1_payload);
    out.extend_from_slice(&base_jpg[2..]);
    out
}

/// Builds a compact, valid little-endian TIFF/EXIF block containing Make, Model,
/// Orientation, ExposureTime, FNumber, ISO, DateTimeOriginal, FocalLength, LensModel, and GPS.
fn build_synthetic_tiff_exif(orientation: u16) -> Vec<u8> {
    struct Entry {
        tag: u16,
        ty: u16,
        count: u32,
        inline: Option<[u8; 4]>,
        data: Vec<u8>,
    }

    fn rational_bytes(pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(pairs.len() * 8);
        for (n, d) in pairs {
            buf.extend_from_slice(&n.to_le_bytes());
            buf.extend_from_slice(&d.to_le_bytes());
        }
        buf
    }

    fn write_ifd(buf: &mut Vec<u8>, start_offset: usize, entries: Vec<Entry>, data_start: usize) {
        let mut cursor = data_start;
        let entry_count = entries.len();
        buf[start_offset..start_offset + 2].copy_from_slice(&(entry_count as u16).to_le_bytes());
        for (idx, e) in entries.into_iter().enumerate() {
            let pos = start_offset + 2 + idx * 12;
            buf[pos..pos + 2].copy_from_slice(&e.tag.to_le_bytes());
            buf[pos + 2..pos + 4].copy_from_slice(&e.ty.to_le_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&e.count.to_le_bytes());
            if let Some(inl) = e.inline {
                buf[pos + 8..pos + 12].copy_from_slice(&inl);
            } else {
                buf[pos + 8..pos + 12].copy_from_slice(&(cursor as u32).to_le_bytes());
                buf.extend_from_slice(&e.data);
                cursor += e.data.len();
            }
        }
        let next_pos = start_offset + 2 + entry_count * 12;
        buf[next_pos..next_pos + 4].copy_from_slice(&0u32.to_le_bytes());
    }

    let make = b"Canon\0".to_vec();
    let model = b"EOS R6\0".to_vec();
    let lens = b"RF 50mm F1.8\0".to_vec();
    let dt = b"2025:06:15 12:34:56\0".to_vec();

    // Reserve fixed header + 3 IFDs + fill heap data dynamically.
    let ifd0_count = 5usize;
    let exif_count = 6usize;
    let gps_count = 4usize;

    let ifd0_off = 8usize;
    let ifd0_size = 2 + ifd0_count * 12 + 4;
    let exif_off = ifd0_off + ifd0_size;
    let exif_size = 2 + exif_count * 12 + 4;
    let gps_off = exif_off + exif_size;
    let gps_size = 2 + gps_count * 12 + 4;
    let heap_start = gps_off + gps_size;

    let mut tiff = vec![0u8; heap_start];
    // TIFF header: "II", 42, IFD0 offset = 8
    tiff[0..2].copy_from_slice(b"II");
    tiff[2..4].copy_from_slice(&42u16.to_le_bytes());
    tiff[4..8].copy_from_slice(&(ifd0_off as u32).to_le_bytes());

    let ifd0_entries = vec![
        Entry {
            tag: 0x010F,
            ty: 2,
            count: make.len() as u32,
            inline: None,
            data: make,
        },
        Entry {
            tag: 0x0110,
            ty: 2,
            count: model.len() as u32,
            inline: None,
            data: model,
        },
        Entry {
            tag: 0x0112,
            ty: 3,
            count: 1,
            inline: Some([orientation as u8, (orientation >> 8) as u8, 0, 0]),
            data: Vec::new(),
        },
        Entry {
            tag: 0x8769,
            ty: 4,
            count: 1,
            inline: Some((exif_off as u32).to_le_bytes()),
            data: Vec::new(),
        },
        Entry {
            tag: 0x8825,
            ty: 4,
            count: 1,
            inline: Some((gps_off as u32).to_le_bytes()),
            data: Vec::new(),
        },
    ];
    write_ifd(&mut tiff, ifd0_off, ifd0_entries, heap_start);

    let exif_heap_start = tiff.len();
    let exif_entries = vec![
        Entry {
            tag: 0x829A,
            ty: 5,
            count: 1,
            inline: None,
            data: rational_bytes(&[(1, 250)]),
        },
        Entry {
            tag: 0x829D,
            ty: 5,
            count: 1,
            inline: None,
            data: rational_bytes(&[(28, 10)]),
        },
        Entry {
            tag: 0x8827,
            ty: 3,
            count: 1,
            inline: Some([400u16.to_le_bytes()[0], 400u16.to_le_bytes()[1], 0, 0]),
            data: Vec::new(),
        },
        Entry {
            tag: 0x9003,
            ty: 2,
            count: dt.len() as u32,
            inline: None,
            data: dt,
        },
        Entry {
            tag: 0x920A,
            ty: 5,
            count: 1,
            inline: None,
            data: rational_bytes(&[(50, 1)]),
        },
        Entry {
            tag: 0xA434,
            ty: 2,
            count: lens.len() as u32,
            inline: None,
            data: lens,
        },
    ];
    write_ifd(&mut tiff, exif_off, exif_entries, exif_heap_start);

    let gps_heap_start = tiff.len();
    let gps_entries = vec![
        Entry {
            tag: 0x0001,
            ty: 2,
            count: 2,
            inline: Some([b'N', 0, 0, 0]),
            data: Vec::new(),
        },
        Entry {
            tag: 0x0002,
            ty: 5,
            count: 3,
            inline: None,
            data: rational_bytes(&[(37, 1), (46, 1), (2964, 100)]),
        },
        Entry {
            tag: 0x0003,
            ty: 2,
            count: 2,
            inline: Some([b'W', 0, 0, 0]),
            data: Vec::new(),
        },
        Entry {
            tag: 0x0004,
            ty: 5,
            count: 3,
            inline: None,
            data: rational_bytes(&[(122, 1), (25, 1), (984, 100)]),
        },
    ];
    write_ifd(&mut tiff, gps_off, gps_entries, gps_heap_start);

    tiff
}

fn generate_test_mp4() -> Vec<u8> {
    let dir = TempDir::new().expect("mp4 tempdir");
    let path = dir.path().join("sample.mp4");
    let out = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=6:size=320x180:rate=15",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffmpeg to generate sample MP4");
    assert!(
        out.status.success(),
        "ffmpeg failed generating test MP4: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&path).expect("read generated mp4")
}

async fn send_get(
    app: &axum::Router,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let resp_headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, resp_headers, bytes)
}

fn decode_image(bytes: &[u8]) -> DynamicImage {
    image::load_from_memory(bytes).expect("decode output image bytes")
}

#[tokio::test]
async fn test_exif_portrait_orientation_baked() {
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        let jpg = encode_jpeg_with_exif(400, 200, 6);
        g.put_object("photos", "trip/portrait.jpg", jpg, "image/jpeg", Utc::now());
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let (status, headers, body) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=trip%2Fportrait.jpg&size=sm",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/webp");
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(headers.get(header::VARY).unwrap(), "Accept");
    assert!(headers.get(header::ETAG).is_some());
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=86400"
    );

    // 400x200 rotated 90° CW -> 200x400, fitted to max edge 256 -> upright 128x256 portrait!
    let thumb = decode_image(&body);
    assert_eq!(thumb.width(), 128);
    assert_eq!(thumb.height(), 256);

    // Metadata omits GPS by default
    let (m_status, _, m_body) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/metadata?key=trip%2Fportrait.jpg",
        &[],
    )
    .await;
    assert_eq!(m_status, StatusCode::OK);
    let meta: Value = serde_json::from_slice(&m_body).unwrap();
    assert_eq!(meta["width"], 200);
    assert_eq!(meta["height"], 400);
    assert_eq!(meta["orientation"], 6);
    assert_eq!(meta["exif"]["camera_make"], "Canon");
    assert_eq!(meta["exif"]["camera_model"], "EOS R6");
    assert_eq!(meta["exif"]["lens_model"], "RF 50mm F1.8");
    assert_eq!(meta["exif"]["iso"], 400);
    assert!(meta["exif"].get("gps_latitude").is_none());
    assert!(meta["exif"].get("gps_longitude").is_none());

    // Opt-in include_gps=true exposes GPS coordinates
    let (gps_status, _, gps_body) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/metadata?key=trip%2Fportrait.jpg&include_gps=true",
        &[],
    )
    .await;
    assert_eq!(gps_status, StatusCode::OK);
    let gps_meta: Value = serde_json::from_slice(&gps_body).unwrap();
    let lat = gps_meta["exif"]["gps_latitude"].as_f64().unwrap();
    let lon = gps_meta["exif"]["gps_longitude"].as_f64().unwrap();
    assert!((lat - 37.7749).abs() < 0.01);
    assert!((lon + 122.4194).abs() < 0.01);
}

#[tokio::test]
async fn test_discrete_size_buckets_and_etag_invalidation() {
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "photos",
            "wide.png",
            encode_solid_png(1200, 600, [20, 120, 220]),
            "image/png",
            Utc::now(),
        );
        g.put_object(
            "photos",
            "tiny.png",
            encode_solid_png(100, 80, [220, 60, 20]),
            "image/png",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store.clone())).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    for (bucket_name, expected_w, expected_h) in
        [("sm", 256, 128), ("md", 512, 256), ("lg", 1024, 512)]
    {
        let (st, _, bytes) = send_get(
            &app,
            &format!(
                "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=wide.png&size={bucket_name}"
            ),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let decoded = decode_image(&bytes);
        assert_eq!(
            (decoded.width(), decoded.height()),
            (expected_w, expected_h)
        );
    }

    // Tiny images are never upscaled even when size=lg
    let (st_tiny, _, tiny_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=tiny.png&size=lg",
        &[],
    )
    .await;
    assert_eq!(st_tiny, StatusCode::OK);
    let tiny_img = decode_image(&tiny_bytes);
    assert_eq!((tiny_img.width(), tiny_img.height()), (100, 80));

    // Accept: image/jpeg fallback when image/webp is excluded
    let (st_jpg, hdr_jpg, jpg_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=wide.png&size=sm",
        &[("Accept", "image/jpeg")],
    )
    .await;
    assert_eq!(st_jpg, StatusCode::OK);
    assert_eq!(hdr_jpg.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
    let etag_v1 = hdr_jpg
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        (
            decode_image(&jpg_bytes).width(),
            decode_image(&jpg_bytes).height()
        ),
        (256, 128)
    );

    // Matching If-None-Match returns 304 Not Modified
    let (st_304, _, body_304) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=wide.png&size=sm",
        &[("Accept", "image/jpeg"), ("If-None-Match", &etag_v1)],
    )
    .await;
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);
    assert!(body_304.is_empty());

    // Mutate object in S3 (new dimensions + new ETag) -> invalidates old cache and ETag cleanly
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "photos",
            "wide.png",
            encode_solid_png(600, 1200, [50, 200, 90]),
            "image/png",
            Utc::now(),
        );
    }
    let (st_v2, hdr_v2, bytes_v2) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=wide.png&size=sm",
        &[("Accept", "image/jpeg"), ("If-None-Match", &etag_v1)],
    )
    .await;
    assert_eq!(st_v2, StatusCode::OK);
    let etag_v2 = hdr_v2
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(etag_v1, etag_v2);
    let decoded_v2 = decode_image(&bytes_v2);
    assert_eq!((decoded_v2.width(), decoded_v2.height()), (128, 256));
}

#[tokio::test]
async fn test_single_flight_deduplication() {
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "photos",
            "concurrent.png",
            encode_solid_png(800, 600, [90, 140, 200]),
            "image/png",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let (perm_status, _, _) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/permissions",
        &[],
    )
    .await;
    assert_eq!(perm_status, StatusCode::OK);

    server.recorded.lock().unwrap().clear();

    let mut set = JoinSet::new();
    for _ in 0..20 {
        let app_clone = app.clone();
        set.spawn(async move {
            send_get(
                &app_clone,
                "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=concurrent.png&size=md",
                &[],
            )
            .await
        });
    }

    let mut first_body: Option<Vec<u8>> = None;
    let mut first_etag: Option<String> = None;
    while let Some(joined) = set.join_next().await {
        let (st, hdrs, bytes) = joined.expect("task succeeded");
        assert_eq!(st, StatusCode::OK);
        let etag = hdrs
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        if let Some(ref expected) = first_body {
            assert_eq!(&bytes, expected);
            assert_eq!(&etag, first_etag.as_ref().unwrap());
        } else {
            assert_eq!(
                (decode_image(&bytes).width(), decode_image(&bytes).height()),
                (512, 384)
            );
            first_body = Some(bytes);
            first_etag = Some(etag);
        }
    }

    let s3_get_count = server
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "GET" && r.path == "/photos/concurrent.png")
        .count();
    assert_eq!(
        s3_get_count, 1,
        "20 parallel thumbnail requests must trigger exactly 1 S3 GetObject"
    );
}

#[tokio::test]
async fn test_video_poster_and_storyboard_via_range_proxy() {
    let mp4_bytes = generate_test_mp4();
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "media",
            "videos/demo.mp4",
            mp4_bytes,
            "video/mp4",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let (perm_status, _, _) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/permissions",
        &[],
    )
    .await;
    assert_eq!(perm_status, StatusCode::OK);

    server.recorded.lock().unwrap().clear();

    // 1. Video poster WebP thumbnail
    let (st_thumb, hdr_thumb, thumb_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/media/media/thumbnail?key=videos%2Fdemo.mp4&size=sm",
        &[],
    )
    .await;
    assert_eq!(st_thumb, StatusCode::OK);
    assert_eq!(hdr_thumb.get(header::CONTENT_TYPE).unwrap(), "image/webp");
    let poster = decode_image(&thumb_bytes);
    assert!(poster.width() > 0 && poster.width() <= 256);
    assert!(poster.height() > 0 && poster.height() <= 256);

    // Confirm Range requests hit mock S3 via loopback RangeProxy
    let ranged_gets = server
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| {
            r.method == "GET"
                && r.path == "/media/videos/demo.mp4"
                && r.headers.contains_key("range")
        })
        .count();
    assert!(
        ranged_gets > 0,
        "FFmpeg must fetch video bytes via HTTP Range proxy"
    );

    // 2. Storyboard WebVTT + tiled sprite JPEG
    let (st_vtt, hdr_vtt, vtt_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/media/media/storyboard.vtt?key=videos%2Fdemo.mp4",
        &[],
    )
    .await;
    assert_eq!(st_vtt, StatusCode::OK);
    assert!(
        hdr_vtt
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/vtt")
    );
    let vtt_text = String::from_utf8(vtt_bytes).unwrap();
    assert!(vtt_text.starts_with("WEBVTT"));
    assert!(vtt_text.contains("storyboard.jpg#xywh=0,0,160,90"));

    let (st_jpg, hdr_jpg, jpg_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/media/media/storyboard.jpg?key=videos%2Fdemo.mp4",
        &[],
    )
    .await;
    assert_eq!(st_jpg, StatusCode::OK);
    assert_eq!(hdr_jpg.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
    let sprite = decode_image(&jpg_bytes);
    assert_eq!(sprite.width() % 160, 0);
    assert_eq!(sprite.height() % 90, 0);
    assert!(sprite.width() >= 160 && sprite.height() >= 90);

    // 3. Video metadata via ffprobe
    let (st_meta, _, meta_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/media/media/metadata?key=videos%2Fdemo.mp4",
        &[],
    )
    .await;
    assert_eq!(st_meta, StatusCode::OK);
    let meta: Value = serde_json::from_slice(&meta_bytes).unwrap();
    assert_eq!(meta["media_kind"], "video");
    assert_eq!(meta["width"], 320);
    assert_eq!(meta["height"], 180);
    assert_eq!(meta["video"]["video_codec"], "h264");
    let dur = meta["video"]["duration_secs"].as_f64().unwrap();
    assert!((dur - 6.0).abs() < 0.5, "expected ~6s duration, got {dur}");
}

#[tokio::test]
async fn test_thumbnail_disk_quota_eviction() {
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        for idx in 0..4 {
            g.put_object(
                "photos",
                &format!("batch/img-{idx}.png"),
                encode_solid_png(600, 400, [idx as u8 * 40, 80, 160]),
                "image/png",
                Utc::now(),
            );
        }
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let mut disk_files = Vec::new();
    for idx in 0..4 {
        let (st, hdrs, _) = send_get(
            &app,
            &format!(
                "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=batch%2Fimg-{idx}.png&size=lg"
            ),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let etag = hdrs
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_matches('"')
            .to_string();
        let disk_path = state.media.cache().thumbnail_disk_path(&etag, "webp");
        assert!(disk_path.exists());
        // Assign strictly increasing mtimes so LRU eviction order is 100% deterministic.
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + idx * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&disk_path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let size = std::fs::metadata(&disk_path).unwrap().len();
        disk_files.push((disk_path, size));
    }

    let smallest_keep = disk_files[3].1;
    let quota = smallest_keep + 64;
    state.media.cache().set_max_disk_bytes(quota);

    let stats = state.media.cache().evict_disk_cache().await.unwrap();
    assert!(
        stats.files_removed >= 3,
        "expected older thumbnails evicted, got {stats:?}"
    );
    assert!(
        stats.remaining_bytes <= quota,
        "remaining bytes {} should be <= quota {quota}",
        stats.remaining_bytes
    );
    assert!(
        !disk_files[0].0.exists(),
        "oldest cached thumbnail must be evicted"
    );
    assert!(
        disk_files[3].0.exists(),
        "newest cached thumbnail should be retained"
    );
}

#[tokio::test]
async fn test_folder_cover_svg_sandbox_and_error_guards() {
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        for idx in 1..=5 {
            g.put_object(
                "photos",
                &format!("album/p{idx}.png"),
                encode_solid_png(120, 90, [idx as u8 * 30, 120, 200]),
                "image/png",
                Utc::now(),
            );
        }
        g.put_object(
            "photos",
            "album/icon.svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><script>alert(1)</script><circle cx="50" cy="50" r="40"/></svg>"#.to_vec(),
            "image/svg+xml",
            Utc::now(),
        );
        g.put_object(
            "photos",
            "album/readme.txt",
            b"plain text file".to_vec(),
            "text/plain",
            Utc::now(),
        );
        g.put_object(
            "photos",
            "album/huge.jpg",
            vec![0xFFu8; 1_048_600],
            "image/jpeg",
            Utc::now(),
        );
    }

    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;

    // Build app with minimum allowed max_image_thumb_bytes (1 MiB) via CliArgs/TempDir
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(&cfg_path, profile_toml(&server.endpoint_url)).unwrap();
    let cli = CliArgs {
        config: Some(cfg_path),
        cache_dir: Some(cache_dir),
        max_image_thumb_bytes: Some(1_048_576),
        ..Default::default()
    };
    let loaded = load_config_with_env(&cli, &HashMap::new()).unwrap();
    let app = build_app(AppState::from_loaded(loaded));

    // 1. Folder 2x2 collage cover picks up to 4 items
    let (st_cover, _, cover_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/folder-cover?prefix=album%2F",
        &[],
    )
    .await;
    assert_eq!(st_cover, StatusCode::OK);
    let cover: Value = serde_json::from_slice(&cover_bytes).unwrap();
    assert_eq!(cover["effective_prefix"], "album/");
    let items = cover["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert!(
        items[0]["thumbnail_url"]
            .as_str()
            .unwrap()
            .contains("/media/thumbnail?key=album%2F")
    );

    // 2. SVG preview enforces strict CSP sandbox & supports inline + Range 206
    let (st_prev, hdr_prev, prev_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/preview?key=album%2Ficon.svg",
        &[],
    )
    .await;
    assert_eq!(st_prev, StatusCode::OK);
    assert_eq!(hdr_prev.get(header::CONTENT_DISPOSITION).unwrap(), "inline");
    assert_eq!(
        hdr_prev.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(
        hdr_prev.get(header::CONTENT_SECURITY_POLICY).unwrap(),
        "sandbox; default-src 'none'"
    );
    assert_eq!(hdr_prev.get(header::CONTENT_TYPE).unwrap(), "image/svg+xml");
    assert!(prev_bytes.starts_with(b"<svg"));

    let (st_part, hdr_part, part_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/preview?key=album%2Ficon.svg",
        &[("Range", "bytes=0-15")],
    )
    .await;
    assert_eq!(st_part, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part_bytes.len(), 16);
    assert!(hdr_part.get(header::CONTENT_RANGE).is_some());

    // 3. SVG thumbnail neutralizes active <script> and emits placeholder + CSP sandbox
    let (st_svg_t, hdr_svg_t, svg_thumb_bytes) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=album%2Ficon.svg&size=sm",
        &[],
    )
    .await;
    assert_eq!(st_svg_t, StatusCode::OK);
    assert_eq!(
        hdr_svg_t.get(header::CONTENT_SECURITY_POLICY).unwrap(),
        "sandbox; default-src 'none'"
    );
    let svg_thumb_text = String::from_utf8(svg_thumb_bytes).unwrap();
    assert!(!svg_thumb_text.contains("<script"));
    assert!(svg_thumb_text.contains("SVG"));

    // 4. Unsupported & oversized errors
    let (st_unsup, _, err_unsup) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=album%2Freadme.txt",
        &[],
    )
    .await;
    assert_eq!(st_unsup, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let v_unsup: Value = serde_json::from_slice(&err_unsup).unwrap();
    assert_eq!(v_unsup["error"]["code"], "MEDIA_UNSUPPORTED");

    let (st_big, _, err_big) = send_get(
        &app,
        "/api/v1/profiles/media-s3/buckets/photos/media/thumbnail?key=album%2Fhuge.jpg",
        &[],
    )
    .await;
    assert_eq!(st_big, StatusCode::PAYLOAD_TOO_LARGE);
    let v_big: Value = serde_json::from_slice(&err_big).unwrap();
    assert_eq!(v_big["error"]["code"], "MEDIA_TOO_LARGE");
}
