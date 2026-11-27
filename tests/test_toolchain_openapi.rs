mod common;

use std::collections::HashMap;
use std::process::Command;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

use rust_s3_navigator::api::export_openapi_json;
use rust_s3_navigator::config::{CliArgs, load_config_with_env};
use rust_s3_navigator::{AppState, build_app};

use common::build_test_app_with_toml;

#[test]
fn test_openapi_export_contract() {
    let exported = export_openapi_json().expect("export OpenAPI JSON");
    let parsed: Value = serde_json::from_str(&exported).expect("parse exported OpenAPI JSON");

    let openapi_ver = parsed["openapi"].as_str().expect("openapi version string");
    assert!(
        openapi_ver.starts_with("3.1."),
        "expected OpenAPI 3.1.x, got {openapi_ver}"
    );

    let paths = parsed["paths"].as_object().expect("paths object");
    for expected in [
        "/healthz",
        "/readyz",
        "/api/v1/system/capabilities",
        "/api/v1/profiles",
        "/api/v1/profiles/{profile_id}",
        "/api/v1/profiles/{profile_id}/default",
        "/api/v1/profiles/{profile_id}/test",
        "/api/v1/profiles/test-adhoc",
        "/api/v1/profiles/{profile_id}/permissions",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/permissions",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/permissions/probe",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/policy",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/acl",
        "/api/v1/profiles/{profile_id}/buckets",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/folders",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/metadata",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/download",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/object",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/initiate",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/{upload_id}/parts/{part_number}",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/{upload_id}/complete",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/multipart/{upload_id}",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects/copy",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects/move",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/objects/delete-batch",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/tags",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/object/presign",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/thumbnail",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/metadata",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/folder-cover",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/storyboard.vtt",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/storyboard.jpg",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/media/preview",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/stream",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/tracks",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/subtitles/{track_file}",
        "/api/v1/profiles/{profile_id}/buckets/{bucket}/video/hls/sessions",
        "/api/v1/video/hls/{session_id}/master.m3u8",
        "/api/v1/video/hls/{session_id}/{rendition}/{file}",
        "/api/v1/video/hls/{session_id}",
    ] {
        assert!(
            paths.contains_key(expected),
            "OpenAPI schema is missing expected path {expected}"
        );
    }

    let committed_path = concat!(env!("CARGO_MANIFEST_DIR"), "/openapi/openapi.json");
    let committed_raw = std::fs::read_to_string(committed_path)
        .expect("committed openapi/openapi.json must exist (run --export-openapi)");
    let committed: Value =
        serde_json::from_str(&committed_raw).expect("parse committed openapi.json");
    assert_eq!(
        parsed, committed,
        "committed openapi/openapi.json drifted; re-run `cargo run -- --export-openapi openapi/openapi.json`"
    );
}

#[tokio::test]
async fn test_system_capabilities_and_health() {
    let (_dir, _state, app) = build_test_app_with_toml(None);

    let health_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_res.status(), StatusCode::OK);
    let health_body: Value =
        serde_json::from_slice(&to_bytes(health_res.into_body(), 1024 * 64).await.unwrap())
            .unwrap();
    assert_eq!(health_body["status"], "ok");

    let ready_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready_res.status(), StatusCode::OK);
    let ready_body: Value =
        serde_json::from_slice(&to_bytes(ready_res.into_body(), 1024 * 64).await.unwrap()).unwrap();
    assert_eq!(ready_body["status"], "ready");
    assert_eq!(ready_body["ffmpeg"], true);
    assert_eq!(ready_body["ffprobe"], true);
    assert_eq!(ready_body["cache_dir_writable"], true);

    let cap_res = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_res.status(), StatusCode::OK);
    let cap_body: Value =
        serde_json::from_slice(&to_bytes(cap_res.into_body(), 1024 * 64).await.unwrap()).unwrap();
    assert_eq!(cap_body["transcode_enabled"], false);
    assert_eq!(cap_body["config_writable"], true);
    assert_eq!(cap_body["index_max_entries"], 50000);

    // Verify /readyz degrades cleanly when ffmpeg binary is missing.
    let dir2 = TempDir::new().unwrap();
    let cli = CliArgs {
        config: Some(dir2.path().join("config.toml")),
        cache_dir: Some(dir2.path().join("cache")),
        ffmpeg_path: Some("/nonexistent/missing-ffmpeg-bin".to_string()),
        ..Default::default()
    };
    let loaded = load_config_with_env(&cli, &HashMap::new()).unwrap();
    let degraded_app = build_app(AppState::from_loaded(loaded));
    let degraded_res = degraded_app
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(degraded_res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let degraded_body: Value =
        serde_json::from_slice(&to_bytes(degraded_res.into_body(), 1024 * 64).await.unwrap())
            .unwrap();
    assert_eq!(degraded_body["status"], "degraded");
    assert_eq!(degraded_body["ffmpeg"], false);
}

#[test]
fn test_cli_utility_modes() {
    let bin = env!("CARGO_BIN_EXE_s3-navigator");
    let dir = TempDir::new().unwrap();

    // 1. --export-openapi
    let openapi_out = dir.path().join("nested/schema.json");
    let out = Command::new(bin)
        .arg("--export-openapi")
        .arg(&openapi_out)
        .output()
        .expect("run --export-openapi");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = std::fs::read_to_string(&openapi_out).unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert!(parsed["openapi"].as_str().unwrap().starts_with("3.1."));

    // 2. --validate-config (valid config with secret -> redacted output)
    let cfg_path = dir.path().join("valid.toml");
    std::fs::write(
        &cfg_path,
        r#"
[[profiles]]
id = "demo"
name = "Demo"
region = "us-east-1"
access_key_id = "AKIA1234567890DEMO"
secret_access_key = "TOP-SECRET-VALUE-DO-NOT-PRINT"
"#,
    )
    .unwrap();
    let val_out = Command::new(bin)
        .arg("--config")
        .arg(&cfg_path)
        .arg("--validate-config")
        .output()
        .expect("run --validate-config");
    assert!(val_out.status.success());
    let stdout = String::from_utf8_lossy(&val_out.stdout);
    assert!(!stdout.contains("TOP-SECRET-VALUE-DO-NOT-PRINT"));
    assert!(stdout.contains("AKIA••••DEMO"));

    // 3. --validate-config (malformed TOML -> fail-fast exit code 2)
    let bad_cfg = dir.path().join("bad.toml");
    std::fs::write(&bad_cfg, "not valid toml = = =").unwrap();
    let bad_out = Command::new(bin)
        .arg("--config")
        .arg(&bad_cfg)
        .arg("--validate-config")
        .output()
        .expect("run --validate-config on malformed TOML");
    assert_eq!(bad_out.status.code(), Some(2));
}
