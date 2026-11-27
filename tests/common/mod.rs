use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::State as AxumState,
    http::{HeaderMap, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use tempfile::TempDir;
use tokio::net::TcpListener;

use rust_s3_navigator::config::{CliArgs, LoadedConfig, load_config_with_env};
use rust_s3_navigator::{AppState, build_app};

/// Builds a fresh isolated [`AppState`] and router inside a temporary directory.
pub fn build_test_app_with_toml(toml_body: Option<&str>) -> (TempDir, AppState, Router) {
    let dir = TempDir::new().expect("create tempdir");
    let config_path = dir.path().join("config.toml");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("create cache dir");

    if let Some(body) = toml_body {
        std::fs::write(&config_path, body).expect("write config.toml");
    }

    let cli = CliArgs {
        config: Some(config_path),
        cache_dir: Some(cache_dir),
        ..Default::default()
    };
    let loaded: LoadedConfig =
        load_config_with_env(&cli, &HashMap::new()).expect("load test config");
    let state = AppState::from_loaded(loaded);
    let app = build_app(state.clone());
    (dir, state, app)
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RecordedS3Request {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: HashMap<String, String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum MockEndpointRule<T> {
    Allow(T),
    Denied,
    NotFound(&'static str),
    Unsupported,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct MockBucketBehavior {
    pub bucket: String,
    pub sample_keys: Vec<String>,
    pub policy: MockEndpointRule<String>,
    pub policy_is_public: bool,
    pub bucket_acl_grants: MockEndpointRule<Vec<(&'static str, &'static str)>>,
    pub list_objects_allowed: bool,
    pub read_object_allowed: bool,
    pub read_tags_allowed: bool,
    pub write_multipart_allowed: bool,
    pub abort_multipart_allowed: bool,
    pub versioning_allowed: bool,
    pub cors_rule: MockEndpointRule<()>,
}

impl Default for MockBucketBehavior {
    fn default() -> Self {
        Self {
            bucket: "photos".to_string(),
            sample_keys: vec!["public/photo.jpg".to_string()],
            policy: MockEndpointRule::NotFound("NoSuchBucketPolicy"),
            policy_is_public: false,
            bucket_acl_grants: MockEndpointRule::Unsupported,
            list_objects_allowed: true,
            read_object_allowed: true,
            read_tags_allowed: true,
            write_multipart_allowed: true,
            abort_multipart_allowed: true,
            versioning_allowed: true,
            cors_rule: MockEndpointRule::NotFound("NoSuchCORSConfiguration"),
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum MockS3Mode {
    AllowAll { buckets: Vec<String> },
    DenyListBucketsAllowHead { allowed_bucket: String },
    Behavior(MockBucketBehavior),
}

#[allow(dead_code)]
#[derive(Clone)]
struct MockS3State {
    mode: MockS3Mode,
    recorded: Arc<Mutex<Vec<RecordedS3Request>>>,
    active_multipart_uploads: Arc<Mutex<HashSet<String>>>,
    committed_objects: Arc<Mutex<HashSet<String>>>,
}

#[allow(dead_code)]
pub struct MockS3Server {
    pub endpoint_url: String,
    pub recorded: Arc<Mutex<Vec<RecordedS3Request>>>,
    pub active_multipart_uploads: Arc<Mutex<HashSet<String>>>,
    pub committed_objects: Arc<Mutex<HashSet<String>>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

#[allow(dead_code)]
pub async fn start_mock_s3(mode: MockS3Mode) -> MockS3Server {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let active_multipart_uploads = Arc::new(Mutex::new(HashSet::new()));
    let committed_objects = Arc::new(Mutex::new(HashSet::new()));
    let state = MockS3State {
        mode,
        recorded: recorded.clone(),
        active_multipart_uploads: active_multipart_uploads.clone(),
        committed_objects: committed_objects.clone(),
    };

    let router = Router::new().fallback(handle_mock_any).with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock s3");
    let addr: SocketAddr = listener.local_addr().expect("mock local_addr");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    MockS3Server {
        endpoint_url: format!("http://{addr}"),
        recorded,
        active_multipart_uploads,
        committed_objects,
        shutdown: Some(tx),
    }
}

#[allow(dead_code)]
fn record_request(state: &MockS3State, req: &Request<Body>) {
    let mut headers = HashMap::new();
    for (k, v) in req.headers() {
        if let Ok(val) = v.to_str() {
            headers.insert(k.as_str().to_ascii_lowercase(), val.to_string());
        }
    }
    let rec = RecordedS3Request {
        method: req.method().to_string(),
        path: req.uri().path().to_string(),
        query: req.uri().query().map(str::to_string),
        headers,
    };
    state.recorded.lock().expect("lock recorded").push(rec);
}

#[allow(dead_code)]
fn parse_query_params(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = query else {
        return map;
    };
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        map.insert(k.into_owned(), v.into_owned());
    }
    map
}

#[allow(dead_code)]
async fn handle_mock_any(AxumState(state): AxumState<MockS3State>, req: Request<Body>) -> Response {
    record_request(&state, &req);
    let trimmed = req.uri().path().trim_matches('/').to_string();
    let query_map = parse_query_params(req.uri().query());

    if trimmed.is_empty() {
        if req.method() != Method::GET {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return match &state.mode {
            MockS3Mode::AllowAll { buckets } => list_buckets_xml(buckets),
            MockS3Mode::DenyListBucketsAllowHead { .. } => {
                s3_error(403, "AccessDenied", "Access Denied")
            }
            MockS3Mode::Behavior(b) => list_buckets_xml(std::slice::from_ref(&b.bucket)),
        };
    }

    let (bucket, key_opt) = match trimmed.split_once('/') {
        Some((b, k)) => (b.to_string(), Some(k.to_string())),
        None => (trimmed.clone(), None),
    };

    match &state.mode {
        MockS3Mode::AllowAll { buckets } => {
            if key_opt.is_none() && req.method() == Method::HEAD {
                return if buckets.iter().any(|b| b == &bucket) {
                    StatusCode::OK.into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                };
            }
            StatusCode::NOT_IMPLEMENTED.into_response()
        }
        MockS3Mode::DenyListBucketsAllowHead { allowed_bucket } => {
            if key_opt.is_none() && req.method() == Method::HEAD {
                return if &bucket == allowed_bucket {
                    StatusCode::OK.into_response()
                } else {
                    s3_error(403, "AccessDenied", "Access Denied")
                };
            }
            StatusCode::NOT_IMPLEMENTED.into_response()
        }
        MockS3Mode::Behavior(b) => {
            if bucket != b.bucket {
                return s3_error(404, "NoSuchBucket", "The specified bucket does not exist");
            }
            handle_behavior_request(&state, b, key_opt.as_deref(), req.method(), &query_map)
        }
    }
}

#[allow(dead_code)]
fn handle_behavior_request(
    state: &MockS3State,
    b: &MockBucketBehavior,
    key_opt: Option<&str>,
    method: &Method,
    query: &HashMap<String, String>,
) -> Response {
    if let Some(key) = key_opt {
        if query.contains_key("acl") && method == Method::GET {
            return match &b.bucket_acl_grants {
                MockEndpointRule::Allow(grants) => acl_xml(grants),
                MockEndpointRule::Denied => s3_error(403, "AccessDenied", "Access Denied"),
                MockEndpointRule::Unsupported => s3_error(501, "NotImplemented", "ACL unsupported"),
                MockEndpointRule::NotFound(c) => s3_error(404, c, c),
            };
        }

        if query.contains_key("tagging") && method == Method::GET {
            return if b.read_tags_allowed {
                xml_ok(
                    r#"<?xml version="1.0" encoding="UTF-8"?><Tagging xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><TagSet/></Tagging>"#,
                )
            } else {
                s3_error(403, "AccessDenied", "Access Denied")
            };
        }

        if query.contains_key("uploads") && method == Method::POST {
            return if b.write_multipart_allowed {
                let upload_id = format!("upload-{}", key.len());
                state
                    .active_multipart_uploads
                    .lock()
                    .unwrap()
                    .insert(upload_id.clone());
                xml_ok(&format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>{}</Bucket><Key>{key}</Key><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>"#,
                    b.bucket
                ))
            } else {
                s3_error(403, "AccessDenied", "Access Denied")
            };
        }

        if let Some(upload_id) = query.get("uploadId")
            && method == Method::DELETE
        {
            return if b.abort_multipart_allowed {
                state
                    .active_multipart_uploads
                    .lock()
                    .unwrap()
                    .remove(upload_id);
                StatusCode::NO_CONTENT.into_response()
            } else {
                s3_error(403, "AccessDenied", "Access Denied")
            };
        }

        if method == Method::HEAD {
            return if b.read_object_allowed {
                let mut headers = HeaderMap::new();
                headers.insert("content-length", "12".parse().unwrap());
                headers.insert("etag", "\"mock-etag\"".parse().unwrap());
                (StatusCode::OK, headers).into_response()
            } else {
                s3_error(403, "AccessDenied", "Access Denied")
            };
        }

        if method == Method::GET {
            return if b.read_object_allowed {
                let mut headers = HeaderMap::new();
                headers.insert("content-range", "bytes 0-0/12".parse().unwrap());
                headers.insert("content-length", "1".parse().unwrap());
                (StatusCode::PARTIAL_CONTENT, headers, "X").into_response()
            } else {
                s3_error(403, "AccessDenied", "Access Denied")
            };
        }

        return StatusCode::NOT_IMPLEMENTED.into_response();
    }

    // Bucket-level endpoints
    if method == Method::HEAD {
        return StatusCode::OK.into_response();
    }
    if query.contains_key("policy") && method == Method::GET {
        return match &b.policy {
            MockEndpointRule::Allow(json_str) => {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "application/json".parse().unwrap());
                (StatusCode::OK, headers, json_str.clone()).into_response()
            }
            MockEndpointRule::Denied => s3_error(403, "AccessDenied", "Access Denied"),
            MockEndpointRule::NotFound(c) => s3_error(404, c, c),
            MockEndpointRule::Unsupported => s3_error(501, "NotImplemented", "Unsupported"),
        };
    }
    if query.contains_key("policyStatus") && method == Method::GET {
        return xml_ok(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><PolicyStatus xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><IsPublic>{}</IsPublic></PolicyStatus>"#,
            b.policy_is_public
        ));
    }
    if query.contains_key("publicAccessBlock") && method == Method::GET {
        return s3_error(404, "NoSuchPublicAccessBlockConfiguration", "Not found");
    }
    if query.contains_key("acl") && method == Method::GET {
        return match &b.bucket_acl_grants {
            MockEndpointRule::Allow(grants) => acl_xml(grants),
            MockEndpointRule::Denied => s3_error(403, "AccessDenied", "Access Denied"),
            MockEndpointRule::Unsupported => s3_error(501, "NotImplemented", "ACL unsupported"),
            MockEndpointRule::NotFound(c) => s3_error(404, c, c),
        };
    }
    if query.contains_key("location") && method == Method::GET {
        return xml_ok(
            r#"<?xml version="1.0" encoding="UTF-8"?><LocationConstraint xmlns="http://s3.amazonaws.com/doc/2006-03-01/">us-east-1</LocationConstraint>"#,
        );
    }
    if query.contains_key("versioning") && method == Method::GET {
        return if b.versioning_allowed {
            xml_ok(
                r#"<?xml version="1.0" encoding="UTF-8"?><VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#,
            )
        } else {
            s3_error(403, "AccessDenied", "Access Denied")
        };
    }
    if query.contains_key("cors") && method == Method::GET {
        return match b.cors_rule {
            MockEndpointRule::Allow(_) => xml_ok(
                r#"<?xml version="1.0" encoding="UTF-8"?><CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"/>"#,
            ),
            MockEndpointRule::Denied => s3_error(403, "AccessDenied", "Access Denied"),
            MockEndpointRule::NotFound(c) => s3_error(404, c, c),
            MockEndpointRule::Unsupported => s3_error(501, "NotImplemented", "Unsupported"),
        };
    }
    if query.contains_key("uploads") && method == Method::GET {
        return xml_ok(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListMultipartUploadsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>{}</Bucket><IsTruncated>false</IsTruncated></ListMultipartUploadsResult>"#,
            b.bucket
        ));
    }
    if query.get("list-type").map(String::as_str) == Some("2") && method == Method::GET {
        if !b.list_objects_allowed {
            return s3_error(403, "AccessDenied", "Access Denied");
        }
        let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
        let contents: String = b
            .sample_keys
            .iter()
            .filter(|k| k.starts_with(prefix))
            .map(|k| {
                format!(
                    "<Contents><Key>{k}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified><ETag>\"mock-etag\"</ETag><Size>12</Size></Contents>"
                )
            })
            .collect();
        return xml_ok(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>{}</Name><Prefix>{prefix}</Prefix><MaxKeys>2</MaxKeys><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"#,
            b.bucket
        ));
    }

    StatusCode::NOT_IMPLEMENTED.into_response()
}

#[allow(dead_code)]
fn list_buckets_xml(buckets: &[String]) -> Response {
    let buckets_xml: String = buckets
        .iter()
        .map(|b| {
            format!(
                "<Bucket><Name>{b}</Name><CreationDate>2026-01-01T00:00:00.000Z</CreationDate></Bucket>"
            )
        })
        .collect();
    xml_ok(&format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ListAllMyBucketsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Owner><ID>mock-owner</ID><DisplayName>mock</DisplayName></Owner>
  <Buckets>{buckets_xml}</Buckets>
</ListAllMyBucketsResult>"#
    ))
}

#[allow(dead_code)]
fn acl_xml(grants: &[(&str, &str)]) -> Response {
    let grants_xml: String = grants
        .iter()
        .map(|(uri, perm)| {
            format!(
                r#"<Grant><Grantee xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="Group"><URI>{uri}</URI></Grantee><Permission>{perm}</Permission></Grant>"#
            )
        })
        .collect();
    xml_ok(&format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<AccessControlPolicy xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Owner><ID>owner-1</ID><DisplayName>Owner</DisplayName></Owner>
  <AccessControlList>{grants_xml}</AccessControlList>
</AccessControlPolicy>"#
    ))
}

#[allow(dead_code)]
fn xml_ok(body: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/xml".parse().unwrap());
    (StatusCode::OK, headers, body.to_string()).into_response()
}

#[allow(dead_code)]
fn s3_error(status: u16, code: &str, message: &str) -> Response {
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>{code}</Code><Message>{message}</Message></Error>"#
    );
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/xml".parse().unwrap());
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        headers,
        xml,
    )
        .into_response()
}
