use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::State as AxumState,
    http::{HeaderMap, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use percent_encoding::percent_decode_str;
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
pub struct StoredMockObject {
    pub body: Vec<u8>,
    pub content_type: String,
    pub etag: String,
    pub last_modified: DateTime<Utc>,
    pub metadata: BTreeMap<String, String>,
    pub tags: Vec<(String, String)>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct StatefulMultipart {
    pub bucket: String,
    pub key: String,
    pub content_type: String,
    pub metadata: BTreeMap<String, String>,
    pub parts: BTreeMap<i32, (String, Vec<u8>)>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct StatefulS3Store {
    pub buckets: BTreeMap<String, BTreeMap<String, StoredMockObject>>,
    pub multiparts: BTreeMap<String, StatefulMultipart>,
    pub deny_list_buckets: bool,
    pub deny_writes: bool,
    pub deny_deletes: bool,
    pub deny_tags: bool,
    pub etag_seq: u64,
}

impl StatefulS3Store {
    #[allow(dead_code)]
    pub fn put_object(
        &mut self,
        bucket: &str,
        key: &str,
        body: Vec<u8>,
        content_type: &str,
        last_modified: DateTime<Utc>,
    ) {
        self.etag_seq += 1;
        let etag = format!("etag-{}", self.etag_seq);
        let obj = StoredMockObject {
            body,
            content_type: content_type.to_string(),
            etag,
            last_modified,
            metadata: BTreeMap::new(),
            tags: Vec::new(),
        };
        self.buckets
            .entry(bucket.to_string())
            .or_default()
            .insert(key.to_string(), obj);
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum MockS3Mode {
    AllowAll { buckets: Vec<String> },
    DenyListBucketsAllowHead { allowed_bucket: String },
    Behavior(MockBucketBehavior),
    Stateful(Arc<Mutex<StatefulS3Store>>),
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
    let raw_path = req.uri().path().to_string();
    let query_map = parse_query_params(req.uri().query());

    let no_leading = raw_path.strip_prefix('/').unwrap_or(&raw_path);
    if no_leading.is_empty() {
        if req.method() != Method::GET {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return match &state.mode {
            MockS3Mode::AllowAll { buckets } => list_buckets_xml(buckets),
            MockS3Mode::DenyListBucketsAllowHead { .. } => {
                s3_error(403, "AccessDenied", "Access Denied")
            }
            MockS3Mode::Behavior(b) => list_buckets_xml(std::slice::from_ref(&b.bucket)),
            MockS3Mode::Stateful(store) => {
                let g = store.lock().unwrap();
                if g.deny_list_buckets {
                    s3_error(403, "AccessDenied", "Access Denied")
                } else {
                    let names: Vec<String> = g.buckets.keys().cloned().collect();
                    list_buckets_xml(&names)
                }
            }
        };
    }

    let (bucket_raw, key_opt_raw) = match no_leading.split_once('/') {
        Some((b, k)) if !k.is_empty() => (b, Some(k)),
        Some((b, _)) => (b, None),
        None => (no_leading, None),
    };
    let bucket = percent_decode_str(bucket_raw)
        .decode_utf8_lossy()
        .into_owned();
    let key_opt = key_opt_raw.map(|k| percent_decode_str(k).decode_utf8_lossy().into_owned());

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
        MockS3Mode::Stateful(store) => {
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, 64 * 1024 * 1024).await.unwrap_or_default();
            handle_stateful_request(
                store,
                &bucket,
                key_opt.as_deref(),
                &parts.method,
                &parts.headers,
                &query_map,
                &bytes,
            )
        }
    }
}

#[allow(dead_code)]
fn handle_stateful_request(
    store: &Arc<Mutex<StatefulS3Store>>,
    bucket: &str,
    key_opt: Option<&str>,
    method: &Method,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    body: &[u8],
) -> Response {
    let mut g = store.lock().unwrap();
    if !g.buckets.contains_key(bucket) {
        return s3_error(404, "NoSuchBucket", "The specified bucket does not exist");
    }

    if let Some(key) = key_opt {
        // Object tagging
        if query.contains_key("tagging") {
            if g.deny_tags {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            if method == Method::GET {
                let Some(obj) = g.buckets.get(bucket).and_then(|b| b.get(key)) else {
                    return s3_error(404, "NoSuchKey", "Key does not exist");
                };
                let tags_xml: String = obj
                    .tags
                    .iter()
                    .map(|(tk, tv)| {
                        format!(
                            "<Tag><Key>{}</Key><Value>{}</Value></Tag>",
                            xml_escape(tk),
                            xml_escape(tv)
                        )
                    })
                    .collect();
                return xml_ok(&format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><Tagging xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><TagSet>{tags_xml}</TagSet></Tagging>"#
                ));
            }
            if method == Method::PUT {
                if g.deny_writes {
                    return s3_error(403, "AccessDenied", "Access Denied");
                }
                let xml_str = String::from_utf8_lossy(body);
                let parsed_tags = extract_xml_tags(&xml_str);
                let Some(obj) = g.buckets.get_mut(bucket).and_then(|b| b.get_mut(key)) else {
                    return s3_error(404, "NoSuchKey", "Key does not exist");
                };
                obj.tags = parsed_tags;
                return StatusCode::OK.into_response();
            }
        }

        // Object ACL
        if query.contains_key("acl") && method == Method::GET {
            return s3_error(501, "NotImplemented", "ACL unsupported");
        }

        // Multipart initiate
        if query.contains_key("uploads") && method == Method::POST {
            if g.deny_writes {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            g.etag_seq += 1;
            let upload_id = format!("mpu-{}", g.etag_seq);
            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let meta = extract_x_amz_meta(headers);
            g.multiparts.insert(
                upload_id.clone(),
                StatefulMultipart {
                    bucket: bucket.to_string(),
                    key: key.to_string(),
                    content_type: ct,
                    metadata: meta,
                    parts: BTreeMap::new(),
                },
            );
            return xml_ok(&format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>{}</Bucket><Key>{}</Key><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>"#,
                xml_escape(bucket),
                xml_escape(key)
            ));
        }

        // Multipart upload part
        if let (Some(upload_id), Some(part_str)) = (query.get("uploadId"), query.get("partNumber"))
            && method == Method::PUT
        {
            if g.deny_writes {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            let part_num: i32 = part_str.parse().unwrap_or(0);
            g.etag_seq += 1;
            let etag = format!("part-etag-{}", g.etag_seq);
            let Some(mpu) = g.multiparts.get_mut(upload_id) else {
                return s3_error(404, "NoSuchUpload", "No such multipart upload");
            };
            mpu.parts.insert(part_num, (etag.clone(), body.to_vec()));
            let mut resp_hdrs = HeaderMap::new();
            resp_hdrs.insert("etag", format!("\"{etag}\"").parse().unwrap());
            return (StatusCode::OK, resp_hdrs).into_response();
        }

        // Multipart complete
        if let Some(upload_id) = query.get("uploadId")
            && method == Method::POST
        {
            if g.deny_writes {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            let Some(mpu) = g.multiparts.remove(upload_id) else {
                return s3_error(404, "NoSuchUpload", "No such multipart upload");
            };
            let mut combined = Vec::new();
            for (_pn, (_etag, chunk)) in mpu.parts {
                combined.extend_from_slice(&chunk);
            }
            g.etag_seq += 1;
            let final_etag = format!("mpu-final-{}", g.etag_seq);
            let obj = StoredMockObject {
                body: combined,
                content_type: mpu.content_type,
                etag: final_etag.clone(),
                last_modified: Utc::now(),
                metadata: mpu.metadata,
                tags: Vec::new(),
            };
            g.buckets
                .get_mut(bucket)
                .unwrap()
                .insert(key.to_string(), obj);
            return xml_ok(&format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><CompleteMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>{}</Bucket><Key>{}</Key><ETag>"{final_etag}"</ETag></CompleteMultipartUploadResult>"#,
                xml_escape(bucket),
                xml_escape(key)
            ));
        }

        // Multipart abort
        if let Some(upload_id) = query.get("uploadId")
            && method == Method::DELETE
        {
            if g.deny_deletes {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            g.multiparts.remove(upload_id);
            return StatusCode::NO_CONTENT.into_response();
        }

        // CopyObject or PutObject
        if method == Method::PUT {
            if g.deny_writes {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            if let Some(copy_hdr) = headers
                .get("x-amz-copy-source")
                .and_then(|v| v.to_str().ok())
            {
                let decoded_src = percent_decode_str(copy_hdr.trim_start_matches('/'))
                    .decode_utf8_lossy()
                    .into_owned();
                let Some((src_bucket, src_key)) = decoded_src.split_once('/') else {
                    return s3_error(400, "InvalidArgument", "Malformed x-amz-copy-source");
                };
                let Some(src_obj) = g
                    .buckets
                    .get(src_bucket)
                    .and_then(|b| b.get(src_key))
                    .cloned()
                else {
                    return s3_error(404, "NoSuchKey", "Source key does not exist");
                };
                g.etag_seq += 1;
                let new_etag = format!("copy-{}", g.etag_seq);
                let mut copied = src_obj;
                copied.etag = new_etag.clone();
                copied.last_modified = Utc::now();
                g.buckets
                    .get_mut(bucket)
                    .unwrap()
                    .insert(key.to_string(), copied);
                return xml_ok(&format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><CopyObjectResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LastModified>{}</LastModified><ETag>"{new_etag}"</ETag></CopyObjectResult>"#,
                    Utc::now().to_rfc3339()
                ));
            }

            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let meta = extract_x_amz_meta(headers);
            g.etag_seq += 1;
            let etag = format!("put-{}", g.etag_seq);
            let obj = StoredMockObject {
                body: body.to_vec(),
                content_type: ct,
                etag: etag.clone(),
                last_modified: Utc::now(),
                metadata: meta,
                tags: Vec::new(),
            };
            g.buckets
                .get_mut(bucket)
                .unwrap()
                .insert(key.to_string(), obj);
            let mut resp_hdrs = HeaderMap::new();
            resp_hdrs.insert("etag", format!("\"{etag}\"").parse().unwrap());
            return (StatusCode::OK, resp_hdrs).into_response();
        }

        if method == Method::DELETE {
            if g.deny_deletes {
                return s3_error(403, "AccessDenied", "Access Denied");
            }
            g.buckets.get_mut(bucket).unwrap().remove(key);
            return StatusCode::NO_CONTENT.into_response();
        }

        if method == Method::HEAD {
            let Some(obj) = g.buckets.get(bucket).and_then(|b| b.get(key)) else {
                return s3_error(404, "NoSuchKey", "The specified key does not exist.");
            };
            let mut resp_hdrs = HeaderMap::new();
            resp_hdrs.insert(
                "content-length",
                obj.body.len().to_string().parse().unwrap(),
            );
            resp_hdrs.insert("content-type", obj.content_type.parse().unwrap());
            resp_hdrs.insert("etag", format!("\"{}\"", obj.etag).parse().unwrap());
            resp_hdrs.insert(
                "last-modified",
                obj.last_modified
                    .format("%a, %d %b %Y %H:%M:%S GMT")
                    .to_string()
                    .parse()
                    .unwrap(),
            );
            for (mk, mv) in &obj.metadata {
                if let (Ok(hn), Ok(hv)) = (
                    axum::http::header::HeaderName::from_bytes(
                        format!("x-amz-meta-{mk}").as_bytes(),
                    ),
                    axum::http::header::HeaderValue::from_str(mv),
                ) {
                    resp_hdrs.insert(hn, hv);
                }
            }
            return (StatusCode::OK, resp_hdrs).into_response();
        }

        if method == Method::GET {
            let Some(obj) = g.buckets.get(bucket).and_then(|b| b.get(key)) else {
                return s3_error(404, "NoSuchKey", "The specified key does not exist.");
            };
            let mut resp_hdrs = HeaderMap::new();
            resp_hdrs.insert("content-type", obj.content_type.parse().unwrap());
            resp_hdrs.insert("etag", format!("\"{}\"", obj.etag).parse().unwrap());
            resp_hdrs.insert("accept-ranges", "bytes".parse().unwrap());

            if let Some(range_hdr) = headers.get("range").and_then(|v| v.to_str().ok())
                && let Some(spec) = range_hdr.strip_prefix("bytes=")
                && let Some((s_str, e_str)) = spec.split_once('-')
            {
                let total = obj.body.len();
                let start: usize = s_str.parse().unwrap_or(0);
                let end: usize = e_str
                    .parse::<usize>()
                    .unwrap_or_else(|_| total.saturating_sub(1))
                    .min(total.saturating_sub(1));
                if start >= total || start > end {
                    return s3_error(416, "InvalidRange", "Requested range not satisfiable");
                }
                let slice = obj.body[start..=end].to_vec();
                resp_hdrs.insert("content-length", slice.len().to_string().parse().unwrap());
                resp_hdrs.insert(
                    "content-range",
                    format!("bytes {start}-{end}/{total}").parse().unwrap(),
                );
                return (StatusCode::PARTIAL_CONTENT, resp_hdrs, slice).into_response();
            }

            resp_hdrs.insert(
                "content-length",
                obj.body.len().to_string().parse().unwrap(),
            );
            return (StatusCode::OK, resp_hdrs, obj.body.clone()).into_response();
        }

        return StatusCode::NOT_IMPLEMENTED.into_response();
    }

    // Bucket-level stateful endpoints
    if method == Method::HEAD {
        return StatusCode::OK.into_response();
    }
    if query.contains_key("delete") && method == Method::POST {
        if g.deny_deletes {
            return s3_error(403, "AccessDenied", "Access Denied");
        }
        let xml_str = String::from_utf8_lossy(body);
        let keys_to_del = extract_delete_keys(&xml_str);
        let b_map = g.buckets.get_mut(bucket).unwrap();
        let mut deleted_xml = String::new();
        for k in keys_to_del {
            b_map.remove(&k);
            deleted_xml.push_str(&format!("<Deleted><Key>{}</Key></Deleted>", xml_escape(&k)));
        }
        return xml_ok(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">{deleted_xml}</DeleteResult>"#
        ));
    }
    if query.contains_key("policy") && method == Method::GET {
        return s3_error(404, "NoSuchBucketPolicy", "NoSuchBucketPolicy");
    }
    if query.contains_key("acl") && method == Method::GET {
        return s3_error(501, "NotImplemented", "ACL unsupported");
    }
    if query.contains_key("location") && method == Method::GET {
        return xml_ok(
            r#"<?xml version="1.0" encoding="UTF-8"?><LocationConstraint xmlns="http://s3.amazonaws.com/doc/2006-03-01/">us-east-1</LocationConstraint>"#,
        );
    }
    if query.contains_key("versioning") && method == Method::GET {
        return xml_ok(
            r#"<?xml version="1.0" encoding="UTF-8"?><VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"/>"#,
        );
    }
    if query.contains_key("cors") && method == Method::GET {
        return s3_error(404, "NoSuchCORSConfiguration", "NoSuchCORSConfiguration");
    }
    if query.contains_key("uploads") && method == Method::GET {
        return xml_ok(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListMultipartUploadsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>{}</Bucket><IsTruncated>false</IsTruncated></ListMultipartUploadsResult>"#,
            xml_escape(bucket)
        ));
    }
    if query.get("list-type").map(String::as_str) == Some("2") && method == Method::GET {
        let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
        let delimiter = query.get("delimiter").map(String::as_str);
        let max_keys: usize = query
            .get("max-keys")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1000)
            .max(1);
        let offset: usize = query
            .get("continuation-token")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);

        let b_map = g.buckets.get(bucket).unwrap();
        let mut common_prefixes: Vec<String> = Vec::new();
        let mut seen_cp: HashSet<String> = HashSet::new();
        let mut contents: Vec<(String, StoredMockObject)> = Vec::new();

        for (k, obj) in b_map {
            if !k.starts_with(prefix) {
                continue;
            }
            if let Some(delim) = delimiter {
                let rem = &k[prefix.len()..];
                if let Some(pos) = rem.find(delim) {
                    let cp = format!("{}{}{delim}", prefix, &rem[..pos]);
                    if seen_cp.insert(cp.clone()) {
                        common_prefixes.push(cp);
                    }
                    continue;
                }
            }
            contents.push((k.clone(), obj.clone()));
        }

        // Unified paginated stream across prefixes + objects
        #[derive(Clone)]
        enum Entry {
            Prefix(String),
            Object(String, StoredMockObject),
        }
        let mut entries: Vec<Entry> = common_prefixes.into_iter().map(Entry::Prefix).collect();
        entries.extend(contents.into_iter().map(|(k, o)| Entry::Object(k, o)));

        let total = entries.len();
        let end = (offset + max_keys).min(total);
        let is_truncated = end < total;
        let page_slice = if offset < total {
            &entries[offset..end]
        } else {
            &[]
        };

        let mut cp_xml = String::new();
        let mut obj_xml = String::new();
        for e in page_slice {
            match e {
                Entry::Prefix(p) => {
                    cp_xml.push_str(&format!(
                        "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                        xml_escape(p)
                    ));
                }
                Entry::Object(k, o) => {
                    obj_xml.push_str(&format!(
                        "<Contents><Key>{}</Key><LastModified>{}</LastModified><ETag>\"{}\"</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                        xml_escape(k),
                        o.last_modified.to_rfc3339(),
                        xml_escape(&o.etag),
                        o.body.len()
                    ));
                }
            }
        }
        let next_tok_xml = if is_truncated {
            format!("<NextContinuationToken>{end}</NextContinuationToken>")
        } else {
            String::new()
        };

        return xml_ok(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>{}</Name><Prefix>{}</Prefix><MaxKeys>{max_keys}</MaxKeys><IsTruncated>{is_truncated}</IsTruncated>{next_tok_xml}{obj_xml}{cp_xml}</ListBucketResult>"#,
            xml_escape(bucket),
            xml_escape(prefix)
        ));
    }

    StatusCode::NOT_IMPLEMENTED.into_response()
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
fn extract_x_amz_meta(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut meta = BTreeMap::new();
    for (k, v) in headers {
        let lower = k.as_str().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("x-amz-meta-")
            && let Ok(val) = v.to_str()
        {
            meta.insert(rest.to_string(), val.to_string());
        }
    }
    meta
}

#[allow(dead_code)]
fn extract_delete_keys(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Key>") {
        let after = &rest[start + 5..];
        if let Some(end) = after.find("</Key>") {
            out.push(xml_unescape(&after[..end]));
            rest = &after[end + 6..];
        } else {
            break;
        }
    }
    out
}

#[allow(dead_code)]
fn extract_xml_tags(xml: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(ts) = rest.find("<Tag>") {
        let after_ts = &rest[ts + 5..];
        let Some(te) = after_ts.find("</Tag>") else {
            break;
        };
        let block = &after_ts[..te];
        if let (Some(ks), Some(ke), Some(vs), Some(ve)) = (
            block.find("<Key>"),
            block.find("</Key>"),
            block.find("<Value>"),
            block.find("</Value>"),
        ) {
            out.push((
                xml_unescape(&block[ks + 5..ke]),
                xml_unescape(&block[vs + 7..ve]),
            ));
        }
        rest = &after_ts[te + 6..];
    }
    out
}

#[allow(dead_code)]
fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[allow(dead_code)]
fn xml_unescape(input: &str) -> String {
    input
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

#[allow(dead_code)]
fn list_buckets_xml(buckets: &[String]) -> Response {
    let buckets_xml: String = buckets
        .iter()
        .map(|b| {
            format!(
                "<Bucket><Name>{}</Name><CreationDate>2026-01-01T00:00:00.000Z</CreationDate></Bucket>",
                xml_escape(b)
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
