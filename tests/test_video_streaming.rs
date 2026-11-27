mod common;

use std::collections::HashSet;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use chrono::Utc;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use common::{MockS3Mode, StatefulS3Store, build_test_app_with_toml, start_mock_s3};

fn profile_toml(endpoint: &str) -> String {
    format!(
        r#"
default_profile = "vid-s3"

[[profiles]]
id = "vid-s3"
name = "Video Test S3"
endpoint_url = "{endpoint}"
region = "us-east-1"
access_key_id = "TESTACCESSKEY"
secret_access_key = "TESTSECRETKEY"
force_path_style = true
"#
    )
}

fn generate_multi_audio_mkv() -> Vec<u8> {
    let dir = TempDir::new().expect("mkv tempdir");
    let srt_path = dir.path().join("sub.srt");
    let ch_path = dir.path().join("chapters.txt");
    let out_path = dir.path().join("movie.mkv");

    std::fs::write(
        &srt_path,
        "1\n00:00:00,000 --> 00:00:02,000\nHello embedded world\n\n2\n00:00:02,500 --> 00:00:05,000\nSecond line, with comma\n",
    )
    .unwrap();
    std::fs::write(
        &ch_path,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=3000\ntitle=Intro\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=3000\nEND=6000\ntitle=Main Scene\n",
    )
    .unwrap();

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
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=6",
            "-i",
            srt_path.to_str().unwrap(),
            "-i",
            ch_path.to_str().unwrap(),
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-map",
            "3:0",
            "-map_metadata",
            "4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-c:s",
            "srt",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:0",
            "title=English",
            "-metadata:s:a:1",
            "language=spa",
            "-metadata:s:a:1",
            "title=Spanish",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:s:0",
            "title=English Subtitles",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffmpeg for multi-audio MKV");

    assert!(
        out.status.success(),
        "ffmpeg MKV generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&out_path).expect("read generated MKV")
}

fn generate_single_audio_mp4() -> Vec<u8> {
    let dir = TempDir::new().expect("mp4 tempdir");
    let out_path = dir.path().join("single.mp4");
    let out = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=3:size=320x180:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffmpeg for single-audio MP4");
    assert!(
        out.status.success(),
        "ffmpeg MP4 generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&out_path).expect("read generated MP4")
}

fn generate_mpeg2_mpg() -> Vec<u8> {
    let dir = TempDir::new().expect("mpg tempdir");
    let out_path = dir.path().join("legacy.mpg");
    let out = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=320x240:rate=25",
            "-c:v",
            "mpeg2video",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffmpeg for mpeg2");
    assert!(
        out.status.success(),
        "ffmpeg mpeg2 generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&out_path).expect("read generated mpg")
}

async fn send_req(
    app: &axum::Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(builder.body(body).unwrap())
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

#[tokio::test]
async fn test_range_streaming_206_416_if_range() {
    let fixture: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "videos",
            "clips/sample.mp4",
            fixture.clone(),
            "video/mp4",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let uri = "/api/v1/profiles/vid-s3/buckets/videos/video/stream?key=clips%2Fsample.mp4";

    // 1. HEAD probe returns Accept-Ranges, Content-Length, ETag, Last-Modified, empty body
    let (st_head, hdr_head, body_head) =
        send_req(&app, Method::HEAD, uri, &[], Body::empty()).await;
    assert_eq!(st_head, StatusCode::OK);
    assert_eq!(hdr_head.get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(hdr_head.get(header::CONTENT_LENGTH).unwrap(), "10000");
    let etag = hdr_head
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let last_mod = hdr_head
        .get(header::LAST_MODIFIED)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(body_head.is_empty());

    // 2. Full 200 GET
    let (st_full, hdr_full, body_full) = send_req(&app, Method::GET, uri, &[], Body::empty()).await;
    assert_eq!(st_full, StatusCode::OK);
    assert_eq!(hdr_full.get(header::CONTENT_LENGTH).unwrap(), "10000");
    assert_eq!(body_full, fixture);

    // 3. Explicit range bytes=0-99 -> 206
    let (st_r1, hdr_r1, body_r1) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=0-99")],
        Body::empty(),
    )
    .await;
    assert_eq!(st_r1, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr_r1.get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-99/10000"
    );
    assert_eq!(hdr_r1.get(header::CONTENT_LENGTH).unwrap(), "100");
    assert_eq!(body_r1, fixture[0..100]);

    // 4. Suffix range bytes=-50 -> last 50 bytes
    let (st_r2, hdr_r2, body_r2) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=-50")],
        Body::empty(),
    )
    .await;
    assert_eq!(st_r2, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr_r2.get(header::CONTENT_RANGE).unwrap(),
        "bytes 9950-9999/10000"
    );
    assert_eq!(body_r2, fixture[9950..10_000]);

    // 5. Open-ended range bytes=9500-
    let (st_r3, hdr_r3, body_r3) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=9500-")],
        Body::empty(),
    )
    .await;
    assert_eq!(st_r3, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdr_r3.get(header::CONTENT_RANGE).unwrap(),
        "bytes 9500-9999/10000"
    );
    assert_eq!(body_r3, fixture[9500..10_000]);

    // 6. Matching If-Range (strong ETag & Last-Modified) honors 206
    let (st_ir_ok, _, body_ir_ok) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=10-19"), ("If-Range", &etag)],
        Body::empty(),
    )
    .await;
    assert_eq!(st_ir_ok, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body_ir_ok, fixture[10..20]);

    let (st_lm_ok, _, body_lm_ok) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=10-19"), ("If-Range", &last_mod)],
        Body::empty(),
    )
    .await;
    assert_eq!(st_lm_ok, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body_lm_ok, fixture[10..20]);

    // 7. Mismatched If-Range ignores Range and serves full 200 OK
    let (st_ir_miss, _, body_ir_miss) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=10-19"), ("If-Range", "\"stale-etag\"")],
        Body::empty(),
    )
    .await;
    assert_eq!(st_ir_miss, StatusCode::OK);
    assert_eq!(body_ir_miss, fixture);

    // 8. Unsatisfiable range bytes=999999- -> 416 with Content-Range: bytes */10000
    let (st_416, hdr_416, body_416) = send_req(
        &app,
        Method::GET,
        uri,
        &[("Range", "bytes=999999-")],
        Body::empty(),
    )
    .await;
    assert_eq!(st_416, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(hdr_416.get(header::CONTENT_RANGE).unwrap(), "bytes */10000");
    let err_json: Value = serde_json::from_slice(&body_416).unwrap();
    assert_eq!(err_json["error"]["code"], "S3_INVALID_RANGE");
}

#[tokio::test]
async fn test_read_ahead_chunk_coalescing() {
    let total_size = 5 * 1024 * 1024usize; // 5 MiB
    let fixture: Vec<u8> = (0..total_size)
        .map(|i| ((i * 7 + 13) % 256) as u8)
        .collect();

    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "videos",
            "big/stream.mp4",
            fixture.clone(),
            "video/mp4",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;

    let toml_with_chunk = format!(
        r#"
{}

[cache]
stream_chunk_bytes = 1048576
stream_prefetch_chunks = 2
stream_cache_max_mb = 32
"#,
        profile_toml(&server.endpoint_url)
    );
    let (_dir, _state, app) = build_test_app_with_toml(Some(&toml_with_chunk));

    // Warm permissions for the "big/" prefix so we strictly measure stream S3 chunk reads
    let (p_st, _, _) = send_req(
        &app,
        Method::GET,
        "/api/v1/profiles/vid-s3/buckets/videos/permissions?prefix=big%2F",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(p_st, StatusCode::OK);
    server.recorded.lock().unwrap().clear();

    // Perform 80 sequential 64 KiB Range reads across the 5 MiB file
    let uri = "/api/v1/profiles/vid-s3/buckets/videos/video/stream?key=big%2Fstream.mp4";
    let step = 64 * 1024usize;
    let mut reconstructed = Vec::with_capacity(total_size);
    let mut offset = 0usize;
    while offset < total_size {
        let end = (offset + step - 1).min(total_size - 1);
        let range_val = format!("bytes={offset}-{end}");
        let (st, _, slice) = send_req(
            &app,
            Method::GET,
            uri,
            &[("Range", &range_val)],
            Body::empty(),
        )
        .await;
        assert_eq!(st, StatusCode::PARTIAL_CONTENT);
        reconstructed.extend_from_slice(&slice);
        offset = end + 1;
    }
    assert_eq!(reconstructed, fixture);

    // Wait briefly for any in-flight prefetch task to finish
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let s3_chunk_gets: Vec<String> = server
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "GET" && r.path == "/videos/big/stream.mp4")
        .filter_map(|r| r.headers.get("range").cloned())
        .collect();

    assert!(
        s3_chunk_gets.len() <= 6,
        "Expected aligned 1 MiB chunk reads (<= 6 requests), got {} requests: {:?}",
        s3_chunk_gets.len(),
        s3_chunk_gets
    );
    // Verify the ranges recorded in S3 are aligned to 1 MiB boundaries
    let unique_ranges: HashSet<&String> = s3_chunk_gets.iter().collect();
    assert_eq!(unique_ranges.len(), 5);
    assert!(unique_ranges.contains(&"bytes=0-1048575".to_string()));
    assert!(unique_ranges.contains(&"bytes=4194304-5242879".to_string()));
}

#[tokio::test]
async fn test_ffprobe_multi_audio_subtitle_and_sidecar_discovery() {
    let mkv_bytes = generate_multi_audio_mkv();
    let mp4_bytes = generate_single_audio_mp4();
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "cinema",
            "films/feature.mkv",
            mkv_bytes,
            "video/x-matroska",
            Utc::now(),
        );
        g.put_object(
            "cinema",
            "films/feature.pt-BR.srt",
            b"1\n00:00:00,000 --> 00:00:01,500\nOla, mundo!\n".to_vec(),
            "application/x-subrip",
            Utc::now(),
        );
        g.put_object(
            "cinema",
            "films/feature.fr.forced.vtt",
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nBonjour\n".to_vec(),
            "text/vtt",
            Utc::now(),
        );
        g.put_object(
            "cinema",
            "films/unrelated.srt",
            b"1\n00:00:00,000 --> 00:00:01,000\nShould not match\n".to_vec(),
            "text/plain",
            Utc::now(),
        );
        g.put_object(
            "cinema",
            "films/single.mp4",
            mp4_bytes,
            "video/mp4",
            Utc::now(),
        );
    }

    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    // 1. Multi-audio + embedded sub + chapters + sidecars MKV -> recommends hls_remux
    let (st_mkv, _, body_mkv) = send_req(
        &app,
        Method::GET,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/tracks?key=films%2Ffeature.mkv",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_mkv, StatusCode::OK);
    let report: Value = serde_json::from_slice(&body_mkv).unwrap();
    assert_eq!(report["video_streams"].as_array().unwrap().len(), 1);
    assert_eq!(report["video_streams"][0]["codec_name"], "h264");
    assert_eq!(report["video_streams"][0]["browser_native"], "native");

    let audio = report["audio_streams"].as_array().unwrap();
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0]["language"], "eng");
    assert_eq!(audio[1]["language"], "spa");

    let chapters = report["chapters"].as_array().unwrap();
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0]["title"], "Intro");
    assert_eq!(chapters[1]["title"], "Main Scene");

    let subs = report["subtitle_tracks"].as_array().unwrap();
    assert_eq!(subs.len(), 3);
    assert!(
        subs.iter().any(|s| s["source"] == "embedded"
            && s["language"] == "eng"
            && s["extractable"] == true)
    );
    assert!(
        subs.iter().any(|s| {
            s["source"] == "sidecar" && s["format"] == "srt" && s["language"] == "pt-BR"
        })
    );
    assert!(subs.iter().any(|s| {
        s["source"] == "sidecar"
            && s["format"] == "vtt"
            && s["language"] == "fr"
            && s["forced"] == true
    }));
    assert!(
        !subs
            .iter()
            .any(|s| s["sidecar_key"] == "films/unrelated.srt")
    );

    assert_eq!(
        report["playback_recommendation"]["recommended_mode"],
        "hls_remux"
    );

    // 2. Single-audio H.264/AAC MP4 -> recommends direct
    let (st_mp4, _, body_mp4) = send_req(
        &app,
        Method::GET,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/tracks?key=films%2Fsingle.mp4",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_mp4, StatusCode::OK);
    let mp4_report: Value = serde_json::from_slice(&body_mp4).unwrap();
    assert_eq!(
        mp4_report["playback_recommendation"]["recommended_mode"],
        "direct"
    );
}

#[tokio::test]
async fn test_subtitle_srt_to_webvtt_and_embedded_extraction() {
    let mkv_bytes = generate_multi_audio_mkv();
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "cinema",
            "subs/feature.mkv",
            mkv_bytes,
            "video/x-matroska",
            Utc::now(),
        );
        g.put_object(
            "cinema",
            "subs/feature.pt-BR.srt",
            b"\xEF\xBB\xBF1\r\n00:00:00,250 --> 00:00:01,750\r\nOla, mundo!\r\n".to_vec(),
            "application/x-subrip",
            Utc::now(),
        );
        g.put_object(
            "cinema",
            "subs/feature.en.vtt",
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nDirect VTT\n".to_vec(),
            "text/vtt",
            Utc::now(),
        );
    }

    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, _state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let (_, _, tracks_raw) = send_req(
        &app,
        Method::GET,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/tracks?key=subs%2Ffeature.mkv",
        &[],
        Body::empty(),
    )
    .await;
    let tracks: Value = serde_json::from_slice(&tracks_raw).unwrap();
    let subs = tracks["subtitle_tracks"].as_array().unwrap();

    let embedded_id = subs.iter().find(|s| s["source"] == "embedded").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let srt_id = subs.iter().find(|s| s["format"] == "srt").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let vtt_id = subs.iter().find(|s| s["format"] == "vtt").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Sidecar .srt converts to valid WEBVTT without altering cue commas
    let (st_srt, hdr_srt, srt_bytes) = send_req(
        &app,
        Method::GET,
        &format!(
            "/api/v1/profiles/vid-s3/buckets/cinema/video/subtitles/{srt_id}.vtt?key=subs%2Ffeature.mkv"
        ),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_srt, StatusCode::OK);
    assert_eq!(
        hdr_srt.get(header::CONTENT_TYPE).unwrap(),
        "text/vtt; charset=utf-8"
    );
    let srt_vtt = String::from_utf8(srt_bytes).unwrap();
    assert!(srt_vtt.starts_with("WEBVTT"));
    assert!(srt_vtt.contains("00:00:00.250 --> 00:00:01.750"));
    assert!(srt_vtt.contains("Ola, mundo!"));
    let srt_etag = hdr_srt
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // 304 Not Modified on If-None-Match
    let (st_304, _, body_304) = send_req(
        &app,
        Method::GET,
        &format!(
            "/api/v1/profiles/vid-s3/buckets/cinema/video/subtitles/{srt_id}.vtt?key=subs%2Ffeature.mkv"
        ),
        &[("If-None-Match", &srt_etag)],
        Body::empty(),
    )
    .await;
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);
    assert!(body_304.is_empty());

    // 2. Sidecar .vtt
    let (st_vtt, _, vtt_bytes) = send_req(
        &app,
        Method::GET,
        &format!(
            "/api/v1/profiles/vid-s3/buckets/cinema/video/subtitles/{vtt_id}.vtt?key=subs%2Ffeature.mkv"
        ),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_vtt, StatusCode::OK);
    assert!(String::from_utf8(vtt_bytes).unwrap().contains("Direct VTT"));

    // 3. Embedded subtitle extracted via FFmpeg over loopback Range proxy
    let (st_emb, _, emb_bytes) = send_req(
        &app,
        Method::GET,
        &format!(
            "/api/v1/profiles/vid-s3/buckets/cinema/video/subtitles/{embedded_id}.vtt?key=subs%2Ffeature.mkv"
        ),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_emb, StatusCode::OK);
    let emb_text = String::from_utf8(emb_bytes).unwrap();
    assert!(emb_text.starts_with("WEBVTT"));
    assert!(emb_text.contains("Hello embedded world"));
}

#[tokio::test]
async fn test_hls_fmp4_multi_audio_session_and_cleanup() {
    let mkv_bytes = generate_multi_audio_mkv();
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object(
            "cinema",
            "hls/multi.mkv",
            mkv_bytes,
            "video/x-matroska",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    let create_payload = json!({
        "key": "hls/multi.mkv",
        "mode": "auto",
        "quality": "original"
    })
    .to_string();

    // 1. Create HLS session (201 Created)
    let (st_c, _, body_c) = send_req(
        &app,
        Method::POST,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/hls/sessions",
        &[("content-type", "application/json")],
        Body::from(create_payload.clone()),
    )
    .await;
    assert_eq!(st_c, StatusCode::CREATED);
    let sess: Value = serde_json::from_slice(&body_c).unwrap();
    let session_id = sess["session_id"].as_str().unwrap().to_string();
    let master_url = sess["master_playlist_url"].as_str().unwrap().to_string();
    assert_eq!(sess["mode"], "hls_remux");
    assert_eq!(sess["audio_tracks"].as_array().unwrap().len(), 2);

    // 2. Duplicate POST reuses active session (200 OK, identical session_id)
    let (st_dup, _, body_dup) = send_req(
        &app,
        Method::POST,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/hls/sessions",
        &[("content-type", "application/json")],
        Body::from(create_payload),
    )
    .await;
    assert_eq!(st_dup, StatusCode::OK);
    let dup_sess: Value = serde_json::from_slice(&body_dup).unwrap();
    assert_eq!(dup_sess["session_id"], session_id);

    // 3. Fetch master.m3u8 and verify HLS v7 multi-audio tags
    let (st_m, hdr_m, body_m) = send_req(&app, Method::GET, &master_url, &[], Body::empty()).await;
    assert_eq!(st_m, StatusCode::OK);
    assert_eq!(
        hdr_m.get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.apple.mpegurl"
    );
    let master_text = String::from_utf8(body_m).unwrap();
    assert!(master_text.contains("#EXT-X-VERSION:7"));
    assert!(master_text.contains("#EXT-X-MEDIA:TYPE=AUDIO"));
    assert!(master_text.contains("LANGUAGE=\"eng\""));
    assert!(master_text.contains("LANGUAGE=\"spa\""));
    assert!(master_text.contains("English"));
    assert!(master_text.contains("Spanish"));

    // 4. Fetch v0/playlist.m3u8, init MP4 (ftyp/moov), and fMP4 segment (.m4s with moof/mdat)
    let (st_v0, _, body_v0) = send_req(
        &app,
        Method::GET,
        &format!("/api/v1/video/hls/{session_id}/v0/playlist.m3u8"),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_v0, StatusCode::OK);
    let v0_text = String::from_utf8(body_v0).unwrap();

    let init_name = v0_text
        .lines()
        .find_map(|line| {
            line.strip_prefix("#EXT-X-MAP:URI=\"")
                .and_then(|s| s.strip_suffix('"'))
        })
        .expect("#EXT-X-MAP present in v0 playlist");
    let seg_name = v0_text
        .lines()
        .find(|line| line.ends_with(".m4s"))
        .expect("at least one .m4s segment in v0 playlist");

    let (st_init, hdr_init, init_bytes) = send_req(
        &app,
        Method::GET,
        &format!("/api/v1/video/hls/{session_id}/v0/{init_name}"),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_init, StatusCode::OK);
    assert_eq!(hdr_init.get(header::CONTENT_TYPE).unwrap(), "video/mp4");
    assert!(init_bytes.windows(4).any(|w| w == b"ftyp"));
    assert!(init_bytes.windows(4).any(|w| w == b"moov"));

    let (st_seg, hdr_seg, seg_bytes) = send_req(
        &app,
        Method::GET,
        &format!("/api/v1/video/hls/{session_id}/v0/{seg_name}"),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_seg, StatusCode::OK);
    assert_eq!(
        hdr_seg.get(header::CONTENT_TYPE).unwrap(),
        "video/iso.segment"
    );
    assert!(seg_bytes.windows(4).any(|w| w == b"moof"));
    assert!(seg_bytes.windows(4).any(|w| w == b"mdat"));

    // Verify secondary audio rendition a1 also exists and has init/segments
    let (st_a1, _, body_a1) = send_req(
        &app,
        Method::GET,
        &format!("/api/v1/video/hls/{session_id}/a1/playlist.m3u8"),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_a1, StatusCode::OK);
    assert!(String::from_utf8(body_a1).unwrap().contains(".m4s"));

    // 5. DELETE session cleans up disk directory and terminates cleanly
    let session_dir = state.streaming.hls_manager().remux_dir().join(&session_id);
    assert!(session_dir.exists());

    let (st_del, _, _) = send_req(
        &app,
        Method::DELETE,
        &format!("/api/v1/video/hls/{session_id}"),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_del, StatusCode::NO_CONTENT);
    assert!(!session_dir.exists());

    let (st_after, _, _) = send_req(&app, Method::GET, &master_url, &[], Body::empty()).await;
    assert_eq!(st_after, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_transcode_disabled_rejected() {
    let mp4_bytes = generate_single_audio_mp4();
    let mpg_bytes = generate_mpeg2_mpg();
    let store = Arc::new(Mutex::new(StatefulS3Store::default()));
    {
        let mut g = store.lock().unwrap();
        g.put_object("cinema", "clips/ok.mp4", mp4_bytes, "video/mp4", Utc::now());
        g.put_object(
            "cinema",
            "clips/legacy.mpg",
            mpg_bytes,
            "video/mpeg",
            Utc::now(),
        );
    }
    let server = start_mock_s3(MockS3Mode::Stateful(store)).await;
    let (_dir, state, app) = build_test_app_with_toml(Some(&profile_toml(&server.endpoint_url)));

    // 1. Explicit mode="transcode" rejected cleanly when transcode_enabled=false
    let (st_tc, _, body_tc) = send_req(
        &app,
        Method::POST,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/hls/sessions",
        &[("content-type", "application/json")],
        Body::from(json!({ "key": "clips/ok.mp4", "mode": "transcode" }).to_string()),
    )
    .await;
    assert_eq!(st_tc, StatusCode::FORBIDDEN);
    let err_tc: Value = serde_json::from_slice(&body_tc).unwrap();
    assert_eq!(err_tc["error"]["code"], "MEDIA_UNSUPPORTED");

    // 2. Non-original quality tier rejected cleanly when transcode_enabled=false
    let (st_720, _, _) = send_req(
        &app,
        Method::POST,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/hls/sessions",
        &[("content-type", "application/json")],
        Body::from(json!({ "key": "clips/ok.mp4", "mode": "auto", "quality": "720p" }).to_string()),
    )
    .await;
    assert_eq!(st_720, StatusCode::FORBIDDEN);

    // 3. Unsupported codec (mpeg2video) reports recommended_mode="unsupported" on /video/tracks
    let (st_tr, _, body_tr) = send_req(
        &app,
        Method::GET,
        "/api/v1/profiles/vid-s3/buckets/cinema/video/tracks?key=clips%2Flegacy.mpg",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(st_tr, StatusCode::OK);
    let tr_json: Value = serde_json::from_slice(&body_tr).unwrap();
    assert_eq!(
        tr_json["playback_recommendation"]["recommended_mode"],
        "unsupported"
    );

    // No remux directory entries created by rejected transcode attempts
    assert!(!state.streaming.hls_manager().remux_dir().exists());
}
