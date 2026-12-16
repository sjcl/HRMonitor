//! Logging and metrics setup shared by every long-running service.
//!
//! * [`init_tracing`] replaces the per-service `tracing_subscriber::fmt()`
//!   blocks. `LOG_FORMAT=json` switches to one JSON object per line (for log
//!   shipping in production); unset or `pretty` keeps the human-readable
//!   format. `RUST_LOG` still wins over the per-service default filter.
//! * [`install_metrics_recorder`] installs the process-wide Prometheus
//!   recorder. Call sites record with the `metrics` macros and never see the
//!   exporter.
//! * [`serve_admin`] serves `/metrics` and `/healthz` on a **separate,
//!   internal-only listener** ([`ADMIN_ADDR`], port 9090). It is never routed
//!   by nginx and never published by Compose, so metrics cannot leak through
//!   the public entry point even if an nginx location is later loosened. One
//!   port for all four services also means one scrape convention.

use std::future::Future;
use std::net::SocketAddr;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};

/// Internal admin listener: `/metrics` + `/healthz`. Overridable with
/// `ADMIN_ADDR` for running several services on one host during development.
pub const ADMIN_ADDR: &str = "0.0.0.0:9090";

/// Histogram buckets for request / operation latencies, in seconds. Covers a
/// Redis-only request (~1 ms) up to a slow OAuth round-trip.
pub const LATENCY_BUCKETS_SECS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Buckets for `pulsoid_history_persist_latency_seconds`: receive → committed
/// row. Normally under a few seconds; during a database outage, minutes to the
/// stream's 24 h retention.
pub const PERSIST_LATENCY_BUCKETS_SECS: &[f64] = &[
    0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0, 3600.0, 21600.0, 86400.0,
];

/// Output format selected by `LOG_FORMAT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Pretty,
    Json,
}

impl LogFormat {
    /// Unset, empty or `pretty` → [`LogFormat::Pretty`]; `json` → [`LogFormat::Json`]
    /// (case-insensitive). Anything else is a deployment mistake and panics at
    /// startup rather than silently logging in a format the shipper cannot parse.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") => LogFormat::Pretty,
            Some(v) if v.eq_ignore_ascii_case("pretty") => LogFormat::Pretty,
            Some(v) if v.eq_ignore_ascii_case("json") => LogFormat::Json,
            Some(v) => panic!("LOG_FORMAT must be \"json\" or \"pretty\", got {v:?}"),
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("LOG_FORMAT").ok().as_deref())
    }
}

/// Initialise the global `tracing` subscriber.
///
/// `default_filter` (e.g. `"api_backend=info,common=info"`) applies only when
/// `RUST_LOG` is unset or unparsable.
pub fn init_tracing(default_filter: &str) {
    use tracing_subscriber::EnvFilter;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);

    match LogFormat::from_env() {
        LogFormat::Pretty => builder.init(),
        // Event fields sit at the top level; the enclosing span's fields
        // (e.g. `request_id` from the HTTP trace span) ride along on every
        // event under `span`, so a log query can filter on them.
        LogFormat::Json => builder
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .init(),
    }
}

/// Install the global Prometheus recorder and return the handle that renders
/// it. Call once, early in `main`, before anything records a metric.
pub fn install_metrics_recorder() -> PrometheusHandle {
    PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Suffix("_duration_seconds".to_string()),
            LATENCY_BUCKETS_SECS,
        )
        .expect("latency buckets are non-empty")
        .set_buckets_for_metric(
            Matcher::Full("pulsoid_history_publish_ack_seconds".to_string()),
            LATENCY_BUCKETS_SECS,
        )
        .expect("latency buckets are non-empty")
        .set_buckets_for_metric(
            Matcher::Full("pulsoid_history_persist_latency_seconds".to_string()),
            PERSIST_LATENCY_BUCKETS_SECS,
        )
        .expect("persist buckets are non-empty")
        .install_recorder()
        .expect("metrics recorder must be installed exactly once")
}

/// Router for the admin listener. Exposed separately from [`serve_admin`] so
/// it can be tested without binding a port.
pub fn admin_router(handle: PrometheusHandle) -> Router {
    Router::new()
        .route(
            "/metrics",
            get(move || {
                let handle = handle.clone();
                async move {
                    // Upkeep drains histogram buffers; doing it on scrape keeps
                    // memory flat without a background task.
                    handle.run_upkeep();
                    (
                        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
                        handle.render(),
                    )
                }
            }),
        )
        // Liveness only, like the public `/healthz` of the HTTP services:
        // dependencies reconnect on their own, and failing this check while
        // they do would only make Compose restart a process that is recovering.
        .route(
            "/healthz",
            get(|| async { (StatusCode::OK, "ok").into_response() }),
        )
}

fn admin_addr() -> SocketAddr {
    let raw = std::env::var("ADMIN_ADDR").unwrap_or_else(|_| ADMIN_ADDR.to_string());
    raw.parse()
        .unwrap_or_else(|_| panic!("ADMIN_ADDR must be a socket address, got {raw:?}"))
}

/// Bind the admin listener and serve it until `shutdown` resolves.
///
/// Binding happens before this returns, so a port conflict fails startup
/// instead of surfacing later as a silently missing scrape target.
pub async fn serve_admin<F>(
    handle: PrometheusHandle,
    shutdown: F,
) -> impl Future<Output = ()> + Send + 'static
where
    F: Future<Output = ()> + Send + 'static,
{
    let addr = admin_addr();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("Failed to bind admin listener on {addr}: {e}"));
    tracing::info!("Admin listener (/metrics, /healthz) on {addr}");

    let app = admin_router(handle);
    async move {
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
        {
            tracing::error!("Admin listener error: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_format_defaults_to_pretty() {
        assert_eq!(LogFormat::parse(None), LogFormat::Pretty);
        assert_eq!(LogFormat::parse(Some("")), LogFormat::Pretty);
        assert_eq!(LogFormat::parse(Some("pretty")), LogFormat::Pretty);
    }

    #[test]
    fn log_format_json_is_case_insensitive() {
        assert_eq!(LogFormat::parse(Some("json")), LogFormat::Json);
        assert_eq!(LogFormat::parse(Some(" JSON ")), LogFormat::Json);
    }

    #[test]
    #[should_panic(expected = "LOG_FORMAT")]
    fn unknown_log_format_panics() {
        LogFormat::parse(Some("yaml"));
    }

    #[tokio::test]
    async fn admin_router_renders_metrics_and_health() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        // A local recorder: the global one may already be taken by another test.
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!("test_events_total", "kind" => "a").increment(3);
        });

        let app = admin_router(handle);
        let resp = app
            .clone()
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains(r#"test_events_total{kind="a"} 3"#), "{text}");

        let resp = app
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
