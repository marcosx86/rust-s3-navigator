use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_config::BehaviorVersion;
use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{Region, retry::RetryConfig, timeout::TimeoutConfig};
use aws_smithy_http_client::tls::{self, rustls_provider::CryptoMode};
use aws_smithy_runtime_api::client::connector_metadata::ConnectorMetadata;
use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpClient,
    SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client as HyperLegacyClient;
use hyper_util::client::legacy::connect::HttpConnector as HyperTcpConnector;
use hyper_util::rt::TokioExecutor;
use moka::future::Cache;
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

use crate::config::{
    EffectiveProfile, ProfileTestResult, SecurityConfig, validate_endpoint_ssrf_async,
};
use crate::error::AppError;
use crate::s3::types::{map_checksum_request, map_checksum_response};

/// Builds and caches `aws_sdk_s3::Client` instances keyed by `(profile_id, revision)`.
#[derive(Clone)]
pub struct S3ClientFactory {
    security: SecurityConfig,
    clients: Cache<(String, u64), Client>,
}

impl std::fmt::Debug for S3ClientFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3ClientFactory")
            .field("security", &self.security)
            .finish_non_exhaustive()
    }
}

impl S3ClientFactory {
    pub fn new(security: SecurityConfig) -> Self {
        Self {
            security,
            clients: Cache::builder()
                .max_capacity(256)
                .time_to_idle(Duration::from_secs(1800))
                .build(),
        }
    }

    pub async fn get_or_build(&self, profile: &EffectiveProfile) -> Result<Client, AppError> {
        let key = (profile.stored.id.clone(), profile.revision);
        if profile.revision > 0
            && let Some(cached) = self.clients.get(&key).await
        {
            return Ok(cached);
        }
        let client = self.build_client(profile).await?;
        if profile.revision > 0 {
            self.clients.insert(key, client.clone()).await;
        }
        Ok(client)
    }

    /// Validates SSRF rules dynamically and constructs a configured `aws_sdk_s3::Client`.
    pub async fn build_client(&self, profile: &EffectiveProfile) -> Result<Client, AppError> {
        let p = &profile.stored;
        if let Some(ref endpoint) = p.endpoint_url {
            validate_endpoint_ssrf_async(endpoint, &self.security).await?;
        }

        let http_client = build_http_client(
            p.ca_bundle_path.as_deref(),
            p.allow_insecure_tls,
            Duration::from_secs(p.connect_timeout_secs),
            Duration::from_secs(p.read_timeout_secs),
        )?;

        let timeout_config = TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(p.connect_timeout_secs))
            .read_timeout(Duration::from_secs(p.read_timeout_secs))
            .operation_timeout(Duration::from_secs(p.read_timeout_secs.saturating_mul(4)))
            .build();

        let retry_config =
            RetryConfig::standard().with_max_attempts(p.max_retries.saturating_add(1));

        let mut builder = if p.anonymous {
            let shared = aws_config::defaults(BehaviorVersion::latest())
                .region(Region::new(p.region.clone()))
                .no_credentials()
                .http_client(http_client)
                .load()
                .await;
            aws_sdk_s3::Config::from(&shared).to_builder()
        } else {
            let ak = p.access_key_id.clone().ok_or_else(|| {
                AppError::invalid_credentials("Profile is missing access_key_id.")
            })?;
            let sk = p
                .secret_access_key
                .as_ref()
                .map(|s| s.expose_secret().to_string())
                .ok_or_else(|| {
                    AppError::invalid_credentials("Profile is missing secret_access_key.")
                })?;
            let st = p
                .session_token
                .as_ref()
                .map(|s| s.expose_secret().to_string());

            let creds = Credentials::new(ak, sk, st, None, "s3nav-profile");
            aws_sdk_s3::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new(p.region.clone()))
                .credentials_provider(creds)
                .http_client(http_client)
        };

        builder = builder
            .force_path_style(p.force_path_style)
            .request_checksum_calculation(map_checksum_request(p.request_checksum_calculation))
            .response_checksum_validation(map_checksum_response(p.response_checksum_validation))
            .timeout_config(timeout_config)
            .retry_config(retry_config);

        if let Some(ref endpoint) = p.endpoint_url {
            builder = builder.endpoint_url(endpoint.clone());
        }

        Ok(Client::from_conf(builder.build()))
    }

    /// Probes S3 connectivity cleanly using `ListBuckets` or `HeadBucket(default_bucket)`.
    pub async fn test_connection(&self, profile: &EffectiveProfile) -> ProfileTestResult {
        let p = &profile.stored;
        let started = Instant::now();
        let mut warnings = Vec::new();
        if p.allow_insecure_tls {
            warnings.push(
                "allow_insecure_tls is enabled; TLS certificate verification is skipped."
                    .to_string(),
            );
        }

        let client = match self.build_client(profile).await {
            Ok(c) => c,
            Err(err) => {
                return ProfileTestResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    probe_operation: "config_validation".to_string(),
                    bucket_count: None,
                    resolved_endpoint: p.endpoint_url.clone(),
                    path_style: p.force_path_style,
                    checksum_mode: p.request_checksum_calculation,
                    warnings,
                    error_code: Some(format!("{:?}", err.code)),
                    error_message: Some(err.message.clone()),
                };
            }
        };

        // Anonymous profiles targeting a specific bucket start directly with HeadBucket.
        if p.anonymous
            && let Some(ref bucket) = p.default_bucket
        {
            return match client.head_bucket().bucket(bucket).send().await {
                Ok(_) => ProfileTestResult {
                    ok: true,
                    latency_ms: started.elapsed().as_millis() as u64,
                    probe_operation: "head_bucket".to_string(),
                    bucket_count: Some(1),
                    resolved_endpoint: p.endpoint_url.clone(),
                    path_style: p.force_path_style,
                    checksum_mode: p.request_checksum_calculation,
                    warnings,
                    error_code: None,
                    error_message: None,
                },
                Err(err) => {
                    sdk_err_to_test_result("head_bucket", &err, started.elapsed(), p, warnings)
                }
            };
        }

        match client.list_buckets().send().await {
            Ok(out) => ProfileTestResult {
                ok: true,
                latency_ms: started.elapsed().as_millis() as u64,
                probe_operation: "list_buckets".to_string(),
                bucket_count: Some(out.buckets().len()),
                resolved_endpoint: p.endpoint_url.clone(),
                path_style: p.force_path_style,
                checksum_mode: p.request_checksum_calculation,
                warnings,
                error_code: None,
                error_message: None,
            },
            Err(err) => {
                let (code, msg) = classify_sdk_error(&err);
                if code == "S3_ACCESS_DENIED"
                    && let Some(ref bucket) = p.default_bucket
                {
                    warnings.push(format!(
                        "ListBuckets returned AccessDenied; falling back to HeadBucket('{bucket}')."
                    ));
                    return match client.head_bucket().bucket(bucket).send().await {
                        Ok(_) => ProfileTestResult {
                            ok: true,
                            latency_ms: started.elapsed().as_millis() as u64,
                            probe_operation: "head_bucket".to_string(),
                            bucket_count: Some(1),
                            resolved_endpoint: p.endpoint_url.clone(),
                            path_style: p.force_path_style,
                            checksum_mode: p.request_checksum_calculation,
                            warnings,
                            error_code: None,
                            error_message: None,
                        },
                        Err(head_err) => sdk_err_to_test_result(
                            "head_bucket",
                            &head_err,
                            started.elapsed(),
                            p,
                            warnings,
                        ),
                    };
                }

                ProfileTestResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    probe_operation: "list_buckets".to_string(),
                    bucket_count: None,
                    resolved_endpoint: p.endpoint_url.clone(),
                    path_style: p.force_path_style,
                    checksum_mode: p.request_checksum_calculation,
                    warnings,
                    error_code: Some(code),
                    error_message: Some(msg),
                }
            }
        }
    }
}

fn sdk_err_to_test_result<E: std::fmt::Debug>(
    op: &str,
    err: &aws_sdk_s3::error::SdkError<E>,
    elapsed: Duration,
    p: &crate::config::StoredProfile,
    warnings: Vec<String>,
) -> ProfileTestResult {
    let (code, msg) = classify_sdk_error(err);
    ProfileTestResult {
        ok: false,
        latency_ms: elapsed.as_millis() as u64,
        probe_operation: op.to_string(),
        bucket_count: None,
        resolved_endpoint: p.endpoint_url.clone(),
        path_style: p.force_path_style,
        checksum_mode: p.request_checksum_calculation,
        warnings,
        error_code: Some(code),
        error_message: Some(msg),
    }
}

/// Maps an AWS SDK error without ever exposing raw signed headers or secrets.
pub fn classify_sdk_error<E: std::fmt::Debug>(
    err: &aws_sdk_s3::error::SdkError<E>,
) -> (String, String) {
    use aws_sdk_s3::error::SdkError;
    match err {
        SdkError::ServiceError(svc) => {
            let status = svc.raw().status().as_u16();
            match status {
                403 => (
                    "S3_ACCESS_DENIED".to_string(),
                    "S3 returned 403 Forbidden / AccessDenied.".to_string(),
                ),
                404 => (
                    "S3_NOT_FOUND".to_string(),
                    "Target bucket or resource returned 404 Not Found.".to_string(),
                ),
                400 => (
                    "S3_BAD_REQUEST".to_string(),
                    "S3 rejected the request (400 Bad Request). Check region, path-style, and checksum settings."
                        .to_string(),
                ),
                _ => (
                    format!("S3_HTTP_{status}"),
                    format!("S3 returned HTTP status {status}."),
                ),
            }
        }
        SdkError::TimeoutError(_) => (
            "S3_TIMEOUT".to_string(),
            "S3 request timed out while connecting or reading.".to_string(),
        ),
        SdkError::DispatchFailure(df) => (
            "S3_UNREACHABLE".to_string(),
            format!("Failed to connect to S3 endpoint: {df:?}"),
        ),
        other => (
            "S3_UNREACHABLE".to_string(),
            format!("S3 SDK request failed: {other:?}"),
        ),
    }
}

fn build_http_client(
    ca_bundle_path: Option<&Path>,
    allow_insecure_tls: bool,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<SharedHttpClient, AppError> {
    if allow_insecure_tls {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        config
            .dangerous()
            .set_certificate_verifier(Arc::new(NoCertificateVerification));

        let mut tcp = HyperTcpConnector::new();
        tcp.enforce_http(false);
        tcp.set_connect_timeout(Some(connect_timeout));

        let https = HttpsConnectorBuilder::new()
            .with_tls_config(config)
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(tcp);

        let hyper_client = HyperLegacyClient::builder(TokioExecutor::new())
            .pool_idle_timeout(read_timeout)
            .build(https);

        return Ok(SharedHttpClient::new(InsecureHyperHttpClient {
            inner: hyper_client,
        }));
    }

    let mut tls_ctx_builder = tls::TlsContext::builder();
    if let Some(ca_path) = ca_bundle_path {
        let pem = fs::read(ca_path).map_err(|err| {
            AppError::config_invalid(format!(
                "Failed to read CA bundle '{}': {err}",
                ca_path.display()
            ))
        })?;
        let trust_store = tls::TrustStore::default().with_pem_certificate(pem);
        tls_ctx_builder = tls_ctx_builder.with_trust_store(trust_store);
    }
    let tls_ctx = tls_ctx_builder
        .build()
        .map_err(|err| AppError::config_invalid(format!("Failed to build TLS context: {err}")))?;

    let client = aws_smithy_http_client::Builder::new()
        .tls_provider(tls::Provider::Rustls(CryptoMode::Ring))
        .tls_context(tls_ctx)
        .build_https();

    Ok(client)
}

#[derive(Debug, Clone)]
struct InsecureHyperHttpClient {
    inner: HyperLegacyClient<hyper_rustls::HttpsConnector<HyperTcpConnector>, SdkBody>,
}

impl HttpClient for InsecureHyperHttpClient {
    fn http_connector(
        &self,
        _settings: &HttpConnectorSettings,
        _components: &RuntimeComponents,
    ) -> SharedHttpConnector {
        SharedHttpConnector::new(InsecureHyperConnector {
            inner: self.inner.clone(),
        })
    }

    fn connector_metadata(&self) -> Option<ConnectorMetadata> {
        Some(ConnectorMetadata::new("s3nav-insecure-rustls", None))
    }
}

#[derive(Debug, Clone)]
struct InsecureHyperConnector {
    inner: HyperLegacyClient<hyper_rustls::HttpsConnector<HyperTcpConnector>, SdkBody>,
}

impl HttpConnector for InsecureHyperConnector {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let client = self.inner.clone();
        HttpConnectorFuture::new(async move {
            let http_req = request
                .try_into_http1x()
                .map_err(|err| ConnectorError::other(Box::new(err), None))?;
            let resp = client
                .request(http_req)
                .await
                .map_err(|err| ConnectorError::io(Box::new(err)))?;
            let (parts, body) = resp.into_parts();
            let sdk_resp = http::Response::from_parts(parts, SdkBody::from_body_1_x(body));
            aws_smithy_runtime_api::client::orchestrator::HttpResponse::try_from(sdk_resp)
                .map_err(|err| ConnectorError::other(Box::new(err), None))
        })
    }
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ED25519,
        ]
    }
}
