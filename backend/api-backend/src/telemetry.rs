//! Request correlation and HTTP metrics for the API.
//!
//! [`with_observability`] wraps the whole application in, outermost first:
//!
//! 1. [`sanitize_request_id`] — drops an incoming `X-Request-Id` that is not a
//!    short token, so a client cannot put arbitrary text into every log line.
//!    nginx overwrites the header with its own `$request_id`, so in production
//!    this only ever sees well-formed ids.
//! 2. `SetRequestIdLayer` — keeps the inherited id or generates a UUID v4.
//! 3. `PropagateRequestIdLayer` — echoes the id on the response, so a user's
//!    bug report can carry it.
//! 4. `TraceLayer` — one span per request carrying `request_id`, `method` and
//!    the matched route; every log line inside the request inherits them.
//!
//! Innermost sits [`record_http_metrics`]. Everything is attached with
//! `Router::layer`, which axum applies to each route (and the fallback) after
//! routing, so [`MatchedPath`] is visible to both the span and the metrics.

use std::time::Instant;

use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::Response;
use tower_http::request_id::{
    MakeRequestUuid, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};
use tower_http::trace::TraceLayer;

pub static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Longest inherited request id we keep. nginx's `$request_id` is 32 hex
/// characters and a UUID is 36.
const MAX_REQUEST_ID_LEN: usize = 128;

/// Label for requests that matched no route (404s from scanners and typos).
/// A fixed value: the raw path would make the label set unbounded.
pub const UNMATCHED_ROUTE: &str = "unmatched";

pub fn is_acceptable_request_id(value: &HeaderValue) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_REQUEST_ID_LEN
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

async fn sanitize_request_id(mut req: Request, next: Next) -> Response {
    if req
        .headers()
        .get(&X_REQUEST_ID)
        .is_some_and(|v| !is_acceptable_request_id(v))
    {
        req.headers_mut().remove(&X_REQUEST_ID);
    }
    next.run(req).await
}

/// Route label: the route template (`/api/users/{id}`), never the concrete
/// path, so per-user URLs do not each become a time series.
fn route_label(req: &Request) -> String {
    req.extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| UNMATCHED_ROUTE.to_owned())
}

/// Records `http_requests_total{method, route, status}` and
/// `http_request_duration_seconds{method, route}`.
pub async fn record_http_metrics(req: Request, next: Next) -> Response {
    let method = req.method().as_str().to_owned();
    let route = route_label(&req);
    let started = Instant::now();

    let resp = next.run(req).await;

    let elapsed = started.elapsed().as_secs_f64();
    let status = resp.status().as_u16().to_string();
    metrics::counter!(
        "http_requests_total",
        "method" => method.clone(),
        "route" => route.clone(),
        "status" => status,
    )
    .increment(1);
    metrics::histogram!(
        "http_request_duration_seconds",
        "method" => method,
        "route" => route,
    )
    .record(elapsed);
    resp
}

fn make_span(req: &Request) -> tracing::Span {
    let request_id = req
        .extensions()
        .get::<RequestId>()
        .and_then(|id| id.header_value().to_str().ok())
        .unwrap_or("-");
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or(UNMATCHED_ROUTE);
    tracing::info_span!(
        "http",
        request_id = %request_id,
        method = %req.method(),
        route = %route,
    )
}

/// Wrap a fully assembled router with request ids, tracing and HTTP metrics.
pub fn with_observability(app: Router) -> Router {
    app
        // `Router::layer` wraps every route *and* the fallback after routing,
        // so `MatchedPath` is already in the extensions here and unmatched
        // requests are still counted (as `route="unmatched"`).
        .layer(middleware::from_fn(record_http_metrics))
        // Innermost of the request-id stack: by the time the span is made the
        // id has been set. axum: the last `.layer()` is the outermost.
        .layer(TraceLayer::new_for_http().make_span_with(make_span))
        .layer(PropagateRequestIdLayer::new(X_REQUEST_ID.clone()))
        .layer(SetRequestIdLayer::new(
            X_REQUEST_ID.clone(),
            MakeRequestUuid,
        ))
        .layer(middleware::from_fn(sanitize_request_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    fn app() -> Router {
        with_observability(Router::new().route("/api/users/{id}", get(|| async { "ok" })))
    }

    #[test]
    fn request_id_shape_is_bounded() {
        assert!(is_acceptable_request_id(&HeaderValue::from_static(
            "0f3c9a1e-77aa-4b9e-9a51-2d4c0e1b7f10"
        )));
        assert!(is_acceptable_request_id(&HeaderValue::from_static(
            "a1b2c3d4e5f60718293a4b5c6d7e8f90"
        )));
        assert!(!is_acceptable_request_id(&HeaderValue::from_static("")));
        assert!(!is_acceptable_request_id(&HeaderValue::from_static(
            "has space"
        )));
        assert!(!is_acceptable_request_id(&HeaderValue::from_static(
            "quote\"injection"
        )));
        let long = "a".repeat(MAX_REQUEST_ID_LEN + 1);
        assert!(!is_acceptable_request_id(
            &HeaderValue::from_str(&long).unwrap()
        ));
    }

    #[tokio::test]
    async fn inherits_a_well_formed_request_id() {
        let resp = app()
            .oneshot(
                HttpRequest::get("/api/users/abc")
                    .header("x-request-id", "abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["x-request-id"], "abc123");
    }

    #[tokio::test]
    async fn replaces_a_malformed_request_id_with_a_uuid() {
        let resp = app()
            .oneshot(
                HttpRequest::get("/api/users/abc")
                    .header("x-request-id", "bad id\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let id = resp.headers()["x-request-id"].to_str().unwrap();
        assert_ne!(id, "bad id\"");
        assert_eq!(id.len(), 36, "{id}");
    }

    #[tokio::test]
    async fn generates_a_request_id_when_absent() {
        let resp = app()
            .oneshot(HttpRequest::get("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(resp.headers().contains_key("x-request-id"));
    }

    #[tokio::test]
    async fn http_metrics_use_the_route_template() {
        use metrics_exporter_prometheus::PrometheusBuilder;

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let app = app();
        for path in ["/api/users/a", "/api/users/b", "/unknown/x"] {
            app.clone()
                .oneshot(HttpRequest::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
        }

        let text = handle.render();
        assert!(
            text.contains(
                r#"http_requests_total{method="GET",route="/api/users/{id}",status="200"} 2"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"http_requests_total{method="GET",route="unmatched",status="404"} 1"#),
            "{text}"
        );
        assert!(
            !text.contains("/api/users/a"),
            "concrete path leaked: {text}"
        );
        assert!(text.contains("http_request_duration_seconds"), "{text}");
    }
}
