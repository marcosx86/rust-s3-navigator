pub mod openapi;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderValue, Method, header},
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    trace::TraceLayer,
};

use crate::AppState;
use crate::error::ErrorEnvelope;

pub use openapi::{ApiDoc, export_openapi_json};

/// Builds the full Axum HTTP router and returns the compiled OpenAPI 3.1 document.
pub fn build_router(state: AppState) -> Router {
    let (api_router, openapi_doc) = openapi::openapi_router().split_for_parts();
    let openapi_value = serde_json::to_value(&openapi_doc).expect("OpenAPI serializes cleanly");

    let cors = build_cors_layer(&state.config.global().server.cors_allowed_origins);

    let router: Router<AppState> = api_router.route(
        "/api/openapi.json",
        get(move || {
            let doc = openapi_value.clone();
            async move { Json(doc) }
        }),
    );

    router
        .with_state(state)
        .layer(middleware::from_fn(inject_request_id_into_error_envelope))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &Request<Body>| {
                let req_id = req
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!(
                    "http_request",
                    method = %req.method(),
                    path = %req.uri().path(),
                    request_id = %req_id
                )
            }),
        )
        .layer(cors)
}

fn build_cors_layer(origins: &[String]) -> CorsLayer {
    let layer = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::ACCEPT,
            header::RANGE,
            header::IF_RANGE,
            header::IF_NONE_MATCH,
            header::HeaderName::from_static("x-request-id"),
        ])
        .expose_headers([
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
            header::ETAG,
            header::HeaderName::from_static("x-request-id"),
        ]);

    if origins.iter().any(|o| o == "*") {
        return layer.allow_origin(AllowOrigin::any());
    }

    let parsed: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    layer.allow_origin(parsed)
}

/// Ensures every non-2xx JSON `ErrorEnvelope` body carries the exact `x-request-id` header value.
async fn inject_request_id_into_error_envelope(req: Request<Body>, next: Next) -> Response {
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_default();

    let res = next.run(req).await;
    if res.status().is_success() || request_id.is_empty() {
        return res;
    }

    let is_json = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/json"));
    if !is_json {
        return res;
    }

    let (mut parts, body) = res.into_parts();
    match to_bytes(body, 256 * 1024).await {
        Ok(bytes) => {
            if let Ok(mut envelope) = serde_json::from_slice::<ErrorEnvelope>(&bytes)
                && envelope.error.request_id.is_empty()
            {
                envelope.error.request_id = request_id;
                if let Ok(updated) = serde_json::to_vec(&envelope) {
                    parts.headers.remove(header::CONTENT_LENGTH);
                    return Response::from_parts(parts, Body::from(updated));
                }
            }
            Response::from_parts(parts, Body::from(bytes))
        }
        Err(_) => Response::from_parts(parts, Body::empty()),
    }
}
