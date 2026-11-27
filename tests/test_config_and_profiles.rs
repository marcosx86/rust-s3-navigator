mod common;

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

use rust_s3_navigator::config::{CliArgs, ConfigSource, load_config_with_env};
use rust_s3_navigator::{AppState, build_app};

use common::{MockS3Mode, build_test_app_with_toml, start_mock_s3};

#[derive(Clone, Default)]
struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for SharedLogBuffer {
    type Writer = SharedLogWriter;
    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(self.0.clone())
    }
}

struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_precedence_cli_over_env_over_dotenv_over_toml() {
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let dotenv_path = dir.path().join(".env");

    // Tier 4: config.toml
    std::fs::write(
        &cfg_path,
        r#"
default_profile = "primary"

[server]
listen_addr = "127.0.0.1:7000"
log_level = "warn"

[[profiles]]
id = "primary"
name = "Primary"
endpoint_url = "http://toml-endpoint:9000"
region = "ap-south-1"
access_key_id = "TOML_AK"
secret_access_key = "TOML_SK"
force_path_style = false
read_timeout_secs = 15
"#,
    )
    .unwrap();

    // Tier 3: .env overrides TOML (but yields to Process Env & CLI)
    std::fs::write(
        &dotenv_path,
        r#"
S3NAV_LOG_LEVEL=debug
S3NAV_ENDPOINT_URL=http://dotenv-endpoint:9000
S3NAV_REGION=eu-central-1
AWS_ACCESS_KEY_ID=DOTENV_AWS_AK
S3NAV_READ_TIMEOUT_SECS=25
"#,
    )
    .unwrap();

    // Tier 2: Process env overrides .env (including AWS_* fallback beating .env S3NAV_*)
    let mut env = HashMap::new();
    env.insert("S3NAV_LOG_LEVEL".to_string(), "trace".to_string());
    env.insert("AWS_REGION".to_string(), "us-west-2".to_string());
    env.insert(
        "S3NAV_ACCESS_KEY_ID".to_string(),
        "ENV_S3NAV_AK".to_string(),
    );
    env.insert("S3NAV_FORCE_PATH_STYLE".to_string(), "true".to_string());

    // Tier 1: CLI beats everything
    let cli = CliArgs {
        config: Some(cfg_path),
        dotenv_path: Some(dotenv_path),
        endpoint_url: Some("http://cli-endpoint:9000".to_string()),
        read_timeout_secs: Some(45),
        ..Default::default()
    };

    let loaded = load_config_with_env(&cli, &env).expect("load 5-tier config");

    // Server precedence assertions
    assert_eq!(
        loaded.global.server.listen_addr.to_string(),
        "127.0.0.1:7000"
    ); // Tier 4 TOML
    assert_eq!(loaded.global.server.log_level, "trace"); // Tier 2 Env > Tier 3 .env > Tier 4 TOML

    let p = &loaded.profiles[0];
    assert_eq!(
        p.stored.endpoint_url.as_deref(),
        Some("http://cli-endpoint:9000")
    ); // Tier 1 CLI
    assert_eq!(p.stored.region, "us-west-2"); // Tier 2 AWS_REGION > Tier 3 .env S3NAV_REGION
    assert_eq!(p.stored.access_key_id.as_deref(), Some("ENV_S3NAV_AK")); // Tier 2 S3NAV_AK > Tier 3 DOTENV
    assert_eq!(
        p.stored
            .secret_access_key
            .as_ref()
            .map(|s| s.expose_secret()),
        Some("TOML_SK")
    ); // Tier 4 TOML preserved when unoverridden
    assert!(p.stored.force_path_style); // Tier 2 Env
    assert_eq!(p.stored.read_timeout_secs, 45); // Tier 1 CLI

    assert_eq!(
        p.overridden_fields.get("endpoint_url"),
        Some(&ConfigSource::Cli)
    );
    assert_eq!(p.overridden_fields.get("region"), Some(&ConfigSource::Env));
    assert_eq!(
        p.overridden_fields.get("access_key_id"),
        Some(&ConfigSource::Env)
    );
    assert_eq!(
        p.overridden_fields.get("read_timeout_secs"),
        Some(&ConfigSource::Cli)
    );
    assert!(!p.overridden_fields.contains_key("secret_access_key"));
}

#[test]
fn test_fail_fast_malformed_toml_and_partial_creds() {
    let dir = TempDir::new().unwrap();

    // 1. Malformed TOML must fail and remain untouched
    let bad_toml = dir.path().join("bad.toml");
    let raw = "[[profiles]\nbroken = ";
    std::fs::write(&bad_toml, raw).unwrap();
    let err = load_config_with_env(
        &CliArgs {
            config: Some(bad_toml.clone()),
            ..Default::default()
        },
        &HashMap::new(),
    )
    .expect_err("malformed TOML must fail");
    assert!(err.message.contains("Malformed TOML"));
    assert_eq!(std::fs::read_to_string(&bad_toml).unwrap(), raw);

    // 2. Partial credentials (access_key_id without secret_access_key)
    let partial_toml = dir.path().join("partial.toml");
    std::fs::write(
        &partial_toml,
        r#"
[[profiles]]
id = "half"
name = "Half"
region = "us-east-1"
access_key_id = "AKIAONLY"
"#,
    )
    .unwrap();
    let err = load_config_with_env(
        &CliArgs {
            config: Some(partial_toml),
            ..Default::default()
        },
        &HashMap::new(),
    )
    .expect_err("partial credentials must fail");
    assert!(err.message.contains("Incomplete credentials"));

    // 3. Anonymous + credentials conflict
    let anon_toml = dir.path().join("anon.toml");
    std::fs::write(
        &anon_toml,
        r#"
[[profiles]]
id = "anon-bad"
name = "Anon Bad"
anonymous = true
access_key_id = "AKIA"
secret_access_key = "SECRET"
"#,
    )
    .unwrap();
    let err = load_config_with_env(
        &CliArgs {
            config: Some(anon_toml),
            ..Default::default()
        },
        &HashMap::new(),
    )
    .expect_err("anonymous with credentials must fail");
    assert!(err.message.contains("Anonymous profile cannot specify"));

    // 4. Traversal in root_prefix
    let trav_toml = dir.path().join("trav.toml");
    std::fs::write(
        &trav_toml,
        r#"
[[profiles]]
id = "trav"
name = "Traversal"
anonymous = true
root_prefix = "photos/../secrets"
"#,
    )
    .unwrap();
    let err = load_config_with_env(
        &CliArgs {
            config: Some(trav_toml),
            ..Default::default()
        },
        &HashMap::new(),
    )
    .expect_err("root_prefix traversal must fail");
    assert!(err.message.contains(".."));
}

#[tokio::test]
async fn test_atomic_toml_persistence_preserves_secrets_and_mode() {
    let initial_toml = r#"
[server]
listen_addr = "127.0.0.1:9090"
log_level = "debug"

[cache]
index_max_entries = 12345
"#;
    let (dir, _state, app) = build_test_app_with_toml(Some(initial_toml));
    let config_path = dir.path().join("config.toml");

    // 1. POST creates profile and persists config.toml with 0600 permissions
    let create_req = json!({
        "name": "Local MinIO",
        "endpoint_url": "http://127.0.0.1:9000",
        "region": "us-east-1",
        "access_key_id": "AKIA1234567890TEST",
        "secret_access_key": "PERSISTED_SUPER_SECRET",
        "force_path_style": true,
        "set_as_default": true
    });
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(create_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(created["id"], "local-minio");
    assert_eq!(created["has_secret_access_key"], true);
    assert_eq!(created["is_default"], true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.toml must have mode 0600");
    }

    // 2. PUT omitting secret_access_key preserves the stored secret + [server]/[cache] sections
    let update_req = json!({
        "name": "Local MinIO Renamed",
        "endpoint_url": "http://127.0.0.1:9000",
        "region": "eu-west-1",
        "access_key_id": "AKIA1234567890TEST",
        "force_path_style": true
    });
    let put_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/profiles/local-minio")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(update_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let on_disk = std::fs::read_to_string(&config_path).unwrap();
    assert!(on_disk.contains("PERSISTED_SUPER_SECRET"));
    assert!(on_disk.contains("index_max_entries = 12345"));
    assert!(on_disk.contains("Local MinIO Renamed"));
    assert!(on_disk.contains("eu-west-1"));

    // 3. Create second profile and switch default
    let create_second = json!({
        "id": "public-archive",
        "name": "Public Archive",
        "endpoint_url": "http://127.0.0.1:9001",
        "region": "us-east-1",
        "anonymous": true
    });
    let res2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(create_second.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::CREATED);

    let def_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/public-archive/default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(def_res.status(), StatusCode::OK);
    let def_json: Value =
        serde_json::from_slice(&to_bytes(def_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(def_json["is_default"], true);

    // 4. DELETE removes profile cleanly
    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/profiles/local-minio")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::NO_CONTENT);

    let list_res = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_json: Value =
        serde_json::from_slice(&to_bytes(list_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(list_json["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["default_profile_id"], "public-archive");
}

#[tokio::test]
async fn test_zero_secret_leakage() {
    let secret = "ULTRA-SENSITIVE-SECRET-KEY-987654321";
    let token = "ULTRA-SENSITIVE-STS-SESSION-TOKEN-12345";
    let log_buf = SharedLogBuffer::default();

    let subscriber = tracing_subscriber::fmt()
        .with_writer(log_buf.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let (_dir, _state, app) = build_test_app_with_toml(None);

    let create_req = json!({
        "id": "secret-check",
        "name": "Secret Check",
        "endpoint_url": "http://127.0.0.1:9000",
        "region": "us-east-1",
        "access_key_id": "AKIASECRETCHECK1234",
        "secret_access_key": secret,
        "session_token": token
    });

    let post_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(create_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let post_text = String::from_utf8(
        to_bytes(post_res.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!post_text.contains(secret));
    assert!(!post_text.contains(token));

    for uri in [
        "/api/v1/profiles",
        "/api/v1/profiles/secret-check",
        "/api/v1/profiles/does-not-exist",
        "/api/openapi.json",
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let req_id_hdr = res
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let text = String::from_utf8(
            to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!text.contains(secret), "secret leaked in {uri}");
        assert!(!text.contains(token), "token leaked in {uri}");
        if uri.ends_with("does-not-exist") {
            let err_json: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(err_json["error"]["request_id"], req_id_hdr);
        }
    }

    let logs = String::from_utf8(log_buf.0.lock().unwrap().clone()).unwrap();
    assert!(!logs.contains(secret), "secret leaked into tracing logs");
    assert!(!logs.contains(token), "token leaked into tracing logs");
}

#[tokio::test]
async fn test_ssrf_guard_blocks_imds_and_respects_private_flag() {
    // Default security: allow_private_endpoints = true, allow_metadata_ip = false
    let (_dir1, _state1, app_default) = build_test_app_with_toml(None);

    for blocked_imds in [
        "http://169.254.169.254/latest/meta-data",
        "http://[::ffff:169.254.169.254]/",
        "http://metadata.google.internal/",
    ] {
        let req = json!({
            "name": "IMDS Attempt",
            "endpoint_url": blocked_imds,
            "region": "us-east-1",
            "anonymous": true
        });
        let res = app_default
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/profiles")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "SSRF_BLOCKED");
    }

    // Hardened security: allow_private_endpoints = false blocks 127.0.0.1
    let dir2 = TempDir::new().unwrap();
    let loaded = load_config_with_env(
        &CliArgs {
            config: Some(dir2.path().join("config.toml")),
            cache_dir: Some(dir2.path().join("cache")),
            allow_private_endpoints: Some(false),
            ..Default::default()
        },
        &HashMap::new(),
    )
    .unwrap();
    let hardened_app = build_app(AppState::from_loaded(loaded));

    let local_req = json!({
        "name": "Local Blocked",
        "endpoint_url": "http://127.0.0.1:9000",
        "region": "us-east-1",
        "anonymous": true
    });
    let res = hardened_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(local_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "SSRF_BLOCKED");
}

#[tokio::test]
async fn test_s3_client_path_style_checksum_anonymous_and_fallback() {
    // 1. Full ListBuckets mock verifying path-style, checksum=when_required, and reuse_secret
    let mock_ok = start_mock_s3(MockS3Mode::AllowAll {
        buckets: vec!["photos".to_string(), "videos".to_string()],
    })
    .await;

    let (_dir, _state, app) = build_test_app_with_toml(None);

    let create_req = json!({
        "id": "mock-s3",
        "name": "Mock S3",
        "endpoint_url": mock_ok.endpoint_url,
        "region": "us-east-1",
        "access_key_id": "MOCKAK12345",
        "secret_access_key": "MOCKSK12345",
        "force_path_style": true,
        "request_checksum_calculation": "when_required",
        "response_checksum_validation": "when_required"
    });
    let post_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(create_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_res.status(), StatusCode::CREATED);

    let test_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/mock-s3/test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_res.status(), StatusCode::OK);
    let test_json: Value =
        serde_json::from_slice(&to_bytes(test_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(test_json["ok"], true);
    assert_eq!(test_json["probe_operation"], "list_buckets");
    assert_eq!(test_json["bucket_count"], 2);
    assert_eq!(test_json["path_style"], true);
    assert_eq!(test_json["checksum_mode"], "when_required");

    {
        let recorded = mock_ok.recorded.lock().unwrap();
        let req = recorded.last().expect("recorded ListBuckets request");
        assert!(req.headers.contains_key("authorization"));
        assert!(!req.headers.contains_key("x-amz-checksum-crc32"));
    }

    // 2. Test adhoc reuse_secret_from_profile_id without resending secret
    let adhoc_reuse = json!({
        "reuse_secret_from_profile_id": "mock-s3",
        "endpoint_url": mock_ok.endpoint_url,
        "region": "us-east-1",
        "access_key_id": "MOCKAK12345",
        "force_path_style": true
    });
    let reuse_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/test-adhoc")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(adhoc_reuse.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reuse_res.status(), StatusCode::OK);
    let reuse_json: Value =
        serde_json::from_slice(&to_bytes(reuse_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(reuse_json["ok"], true);

    // 3. Anonymous profile targeting default_bucket -> unsigned HeadBucket with path-style URL
    let adhoc_anon = json!({
        "endpoint_url": mock_ok.endpoint_url,
        "region": "us-east-1",
        "anonymous": true,
        "force_path_style": true,
        "default_bucket": "photos"
    });
    let anon_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/test-adhoc")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(adhoc_anon.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon_res.status(), StatusCode::OK);
    let anon_json: Value =
        serde_json::from_slice(&to_bytes(anon_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(anon_json["ok"], true, "anon_json={anon_json}");
    assert_eq!(anon_json["probe_operation"], "head_bucket");
    {
        let recorded = mock_ok.recorded.lock().unwrap();
        let req = recorded.last().expect("recorded HeadBucket request");
        assert_eq!(req.method, "HEAD");
        assert!(
            req.path == "/photos" || req.path == "/photos/",
            "expected path-style /photos, got {}",
            req.path
        );
        assert!(
            !req.headers.contains_key("authorization"),
            "anonymous request must NOT send Authorization header"
        );
    }

    // 4. Authenticated user denied ListBuckets falls back to HeadBucket(default_bucket)
    let mock_scoped = start_mock_s3(MockS3Mode::DenyListBucketsAllowHead {
        allowed_bucket: "scoped-bucket".to_string(),
    })
    .await;
    let adhoc_scoped = json!({
        "endpoint_url": mock_scoped.endpoint_url,
        "region": "us-east-1",
        "access_key_id": "SCOPEDAK123",
        "secret_access_key": "SCOPEDSK123",
        "force_path_style": true,
        "default_bucket": "scoped-bucket"
    });
    let scoped_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/test-adhoc")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(adhoc_scoped.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scoped_res.status(), StatusCode::OK);
    let scoped_json: Value =
        serde_json::from_slice(&to_bytes(scoped_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(scoped_json["ok"], true);
    assert_eq!(scoped_json["probe_operation"], "head_bucket");
    assert!(
        scoped_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("HeadBucket"))
    );
}
