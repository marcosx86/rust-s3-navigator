use std::collections::HashMap;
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
pub enum MockS3Mode {
    AllowAll { buckets: Vec<String> },
    DenyListBucketsAllowHead { allowed_bucket: String },
}

#[allow(dead_code)]
#[derive(Clone)]
struct MockS3State {
    mode: MockS3Mode,
    recorded: Arc<Mutex<Vec<RecordedS3Request>>>,
}

#[allow(dead_code)]
pub struct MockS3Server {
    pub endpoint_url: String,
    pub recorded: Arc<Mutex<Vec<RecordedS3Request>>>,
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
    let state = MockS3State {
        mode,
        recorded: recorded.clone(),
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
async fn handle_mock_any(AxumState(state): AxumState<MockS3State>, req: Request<Body>) -> Response {
    record_request(&state, &req);
    let trimmed = req.uri().path().trim_matches('/');

    if trimmed.is_empty() {
        if req.method() != Method::GET {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return match &state.mode {
            MockS3Mode::AllowAll { buckets } => {
                let buckets_xml: String = buckets
                    .iter()
                    .map(|b| {
                        format!(
                            "<Bucket><Name>{b}</Name><CreationDate>2026-01-01T00:00:00.000Z</CreationDate></Bucket>"
                        )
                    })
                    .collect();
                let xml = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<ListAllMyBucketsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Owner><ID>mock-owner</ID><DisplayName>mock</DisplayName></Owner>
  <Buckets>{buckets_xml}</Buckets>
</ListAllMyBucketsResult>"#
                );
                let mut resp = Response::new(Body::from(xml));
                *resp.status_mut() = StatusCode::OK;
                resp.headers_mut()
                    .insert("content-type", "application/xml".parse().unwrap());
                resp
            }
            MockS3Mode::DenyListBucketsAllowHead { .. } => access_denied_response(),
        };
    }

    if !trimmed.contains('/') && req.method() == Method::HEAD {
        return match &state.mode {
            MockS3Mode::AllowAll { buckets } => {
                if buckets.iter().any(|b| b == trimmed) {
                    StatusCode::OK.into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
            MockS3Mode::DenyListBucketsAllowHead { allowed_bucket } => {
                if trimmed == allowed_bucket {
                    StatusCode::OK.into_response()
                } else {
                    access_denied_response()
                }
            }
        };
    }

    StatusCode::NOT_IMPLEMENTED.into_response()
}

#[allow(dead_code)]
fn access_denied_response() -> Response {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>"#;
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/xml".parse().unwrap());
    (StatusCode::FORBIDDEN, headers, xml).into_response()
}
