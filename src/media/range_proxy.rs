use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use aws_sdk_s3::Client;
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use dashmap::DashMap;
use http_range_header::parse_range_header;
use tokio::net::TcpListener;
use tokio::sync::{OnceCell, oneshot};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::error::AppError;

/// S3 object target mapped to an ephemeral loopback bearer token.
#[derive(Debug, Clone)]
pub struct RangeProxyTarget {
    pub client: Client,
    pub bucket: String,
    pub key: String,
    pub size: u64,
    pub etag: Option<String>,
    pub content_type: Option<String>,
}

/// RAII lease granting `ffmpeg`/`ffprobe` short-lived ranged HTTP access on `127.0.0.1`.
///
/// Dropping the lease revokes the 256-bit bearer token immediately.
pub struct RangeProxyLease {
    url: String,
    token: String,
    tokens: Arc<DashMap<String, RangeProxyTarget>>,
}

impl RangeProxyLease {
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for RangeProxyLease {
    fn drop(&mut self) {
        self.tokens.remove(&self.token);
    }
}

#[derive(Debug)]
struct RangeProxyInner {
    addr: OnceCell<SocketAddr>,
    tokens: Arc<DashMap<String, RangeProxyTarget>>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
}

impl Drop for RangeProxyInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shutdown.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
    }
}

/// Ephemeral loopback-only (`127.0.0.1:0`) HTTP Range proxy shared by FFmpeg media & streaming pipelines.
#[derive(Debug, Clone)]
pub struct RangeProxy {
    inner: Arc<RangeProxyInner>,
}

impl Default for RangeProxy {
    fn default() -> Self {
        Self::new()
    }
}

impl RangeProxy {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RangeProxyInner {
                addr: OnceCell::new(),
                tokens: Arc::new(DashMap::new()),
                shutdown: Mutex::new(None),
            }),
        }
    }

    /// Binds and spawns the loopback-only HTTP Range listener once (`127.0.0.1:0`).
    pub async fn ensure_started(&self) -> Result<SocketAddr, AppError> {
        let tokens = self.inner.tokens.clone();
        let inner_ref = &self.inner;
        let addr = self
            .inner
            .addr
            .get_or_try_init(|| async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|err| {
                    AppError::internal(format!("Failed to bind loopback Range proxy: {err}"))
                })?;
                let bound = listener.local_addr().map_err(|err| {
                    AppError::internal(format!("Failed to read Range proxy local address: {err}"))
                })?;

                let (tx, rx) = oneshot::channel::<()>();
                if let Ok(mut guard) = inner_ref.shutdown.lock() {
                    *guard = Some(tx);
                }

                let app = Router::new()
                    .route("/r/{token}", get(handle_get).head(handle_head))
                    .with_state(tokens);

                tokio::spawn(async move {
                    let _ = axum::serve(listener, app)
                        .with_graceful_shutdown(async {
                            let _ = rx.await;
                        })
                        .await;
                });

                Ok::<SocketAddr, AppError>(bound)
            })
            .await?;

        Ok(*addr)
    }

    /// Registers an S3 object target behind a fresh 256-bit random token and returns an RAII lease.
    pub async fn register(&self, target: RangeProxyTarget) -> Result<RangeProxyLease, AppError> {
        let addr = self.ensure_started().await?;
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.inner.tokens.insert(token.clone(), target);
        Ok(RangeProxyLease {
            url: format!("http://{addr}/r/{token}"),
            token,
            tokens: self.inner.tokens.clone(),
        })
    }
}

async fn handle_head(
    State(tokens): State<Arc<DashMap<String, RangeProxyTarget>>>,
    Path(token): Path<String>,
) -> Response {
    let Some(entry) = tokens.get(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let target = entry.value();
    let mut headers = common_target_headers(target);
    if let Ok(val) = HeaderValue::from_str(&target.size.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    (StatusCode::OK, headers, Body::empty()).into_response()
}

async fn handle_get(
    State(tokens): State<Arc<DashMap<String, RangeProxyTarget>>>,
    Path(token): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    let Some(target) = tokens.get(&token).map(|r| r.value().clone()) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let range_hdr = req_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(raw_range) = range_hdr {
        if target.size == 0 {
            return invalid_range_response(0);
        }
        let Ok(parsed) = parse_range_header(raw_range) else {
            return invalid_range_response(target.size);
        };
        let Ok(validated) = parsed.validate(target.size) else {
            return invalid_range_response(target.size);
        };
        let Some(first) = validated.first() else {
            return invalid_range_response(target.size);
        };
        let start = *first.start();
        let end = *first.end();
        let expected_len = end.saturating_sub(start).saturating_add(1);

        let Ok(out) = target
            .client
            .get_object()
            .bucket(&target.bucket)
            .key(&target.key)
            .range(format!("bytes={start}-{end}"))
            .send()
            .await
        else {
            return StatusCode::BAD_GATEWAY.into_response();
        };

        let mut headers = common_target_headers(&target);
        if let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{}", target.size)) {
            headers.insert(header::CONTENT_RANGE, val);
        }
        if let Ok(val) = HeaderValue::from_str(&expected_len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, val);
        }
        let stream = ReaderStream::new(out.body.into_async_read());
        return (
            StatusCode::PARTIAL_CONTENT,
            headers,
            Body::from_stream(stream),
        )
            .into_response();
    }

    let Ok(out) = target
        .client
        .get_object()
        .bucket(&target.bucket)
        .key(&target.key)
        .send()
        .await
    else {
        return StatusCode::BAD_GATEWAY.into_response();
    };

    let mut headers = common_target_headers(&target);
    let len = out
        .content_length()
        .map(|l| l.max(0) as u64)
        .unwrap_or(target.size);
    if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    let stream = ReaderStream::new(out.body.into_async_read());
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}

fn common_target_headers(target: &RangeProxyTarget) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(ref ct) = target.content_type
        && let Ok(val) = HeaderValue::from_str(ct)
    {
        headers.insert(header::CONTENT_TYPE, val);
    }
    if let Some(ref etag) = target.etag
        && let Ok(val) = HeaderValue::from_str(&format!("\"{}\"", etag.trim_matches('"')))
    {
        headers.insert(header::ETAG, val);
    }
    headers
}

fn invalid_range_response(total_size: u64) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
        headers.insert(header::CONTENT_RANGE, val);
    }
    (StatusCode::RANGE_NOT_SATISFIABLE, headers, Body::empty()).into_response()
}
