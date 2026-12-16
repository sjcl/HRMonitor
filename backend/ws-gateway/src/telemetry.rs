//! Metrics for WebSocket connections: how many are open, why they were
//! refused and why they ended.
//!
//! Every label value is a fixed `&'static str`, so the label sets stay small
//! no matter how many users connect.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;

/// Why an open socket ended. Becomes the `reason` label of
/// `ws_disconnects_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    /// The client sent a Close frame or the stream ended (tab closed,
    /// navigation).
    ClientClose,
    /// The gateway is shutting down (1001).
    Shutdown,
    /// The session reached its absolute expiry (4401).
    SessionExpired,
    /// The session was logged out, here or everywhere (4401).
    SessionRevoked,
    /// The session could not be re-checked (Redis down) for too long (1013).
    SessionUnverified,
    /// Re-authorization found the viewer lost access (4403).
    PermRevoked,
    /// Nothing at all arrived from the client for `IDLE_TIMEOUT`.
    IdleTimeout,
    /// A write did not complete within `SEND_TIMEOUT` (half-open TCP).
    WriteTimeout,
    /// Anything else: a read or write error, or a failed DB re-check.
    Error,
}

impl DisconnectReason {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::ClientClose => "client_close",
            Self::Shutdown => "shutdown",
            Self::SessionExpired => "session_expired_4401",
            Self::SessionRevoked => "session_revoked_4401",
            Self::SessionUnverified => "session_unverified_1013",
            Self::PermRevoked => "perm_revoked_4403",
            Self::IdleTimeout => "idle_timeout",
            Self::WriteTimeout => "write_timeout",
            Self::Error => "error",
        }
    }
}

/// Lives for exactly as long as one upgraded socket.
///
/// Creating it raises `ws_active_connections`; dropping it lowers the gauge
/// and records `ws_disconnects_total{reason}`. Being a drop guard, it counts
/// every exit path — including early returns and panics — with
/// [`DisconnectReason::Error`] unless a more specific reason was set.
pub struct ConnectionMetrics {
    endpoint: &'static str,
    reason: DisconnectReason,
}

impl ConnectionMetrics {
    pub fn open(endpoint: &'static str) -> Self {
        metrics::gauge!("ws_active_connections", "endpoint" => endpoint).increment(1.0);
        Self {
            endpoint,
            reason: DisconnectReason::Error,
        }
    }

    pub fn set_reason(&mut self, reason: DisconnectReason) {
        self.reason = reason;
    }
}

impl Drop for ConnectionMetrics {
    fn drop(&mut self) {
        metrics::gauge!("ws_active_connections", "endpoint" => self.endpoint).decrement(1.0);
        metrics::counter!(
            "ws_disconnects_total",
            "endpoint" => self.endpoint,
            "reason" => self.reason.as_label(),
        )
        .increment(1);
    }
}

/// Why an upgrade request was refused. `reason` label of
/// `ws_connections_rejected_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// Per-user connection cap (429).
    RateLimit,
    /// Missing, invalid, expired or revoked session — or the session store
    /// could not be reached (503).
    Auth,
    /// `Origin` header missing or not `PUBLIC_ORIGIN`.
    Origin,
    /// Authenticated, but not allowed to view that user or group.
    Forbidden,
}

impl RejectReason {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit_429",
            Self::Auth => "auth",
            Self::Origin => "origin",
            Self::Forbidden => "forbidden",
        }
    }
}

pub fn record_rejection(reason: RejectReason) {
    metrics::counter!("ws_connections_rejected_total", "reason" => reason.as_label()).increment(1);
}

pub fn record_lagged(channel: &'static str, missed: u64) {
    metrics::counter!("ws_broadcast_lagged_total", "channel" => channel).increment(1);
    metrics::counter!("ws_broadcast_lagged_messages_total", "channel" => channel).increment(missed);
}

/// A value withheld because the socket already sent a newer `recorded_at`
/// for that user. `source` = `hub` (an `hr.received` update) / `self_heal`
/// (the periodic Redis re-read). Non-zero mostly while Redis is failing and
/// the ingest path publishes without its compare-and-set.
pub fn record_rollback_suppressed(source: &'static str) {
    metrics::counter!("ws_rollback_suppressed_total", "source" => source).increment(1);
}

// ---------------------------------------------------------------------------
// Attributing refusals to the guard that produced them
// ---------------------------------------------------------------------------
//
// The Origin and auth guards live in `common` and answer with ordinary error
// responses; a 403 from the Origin check looks the same as a 403 from the
// view-permission check in the handler. Rather than guess from the status,
// each guard is bracketed: a marker layer *inside* it stamps the response
// "this guard let the request through", and a check layer *outside* it counts
// an unstamped error response as that guard's refusal.

/// Response extension: the request got past the Origin check.
#[derive(Clone, Copy)]
struct PassedOrigin;
/// Response extension: the request got past authentication.
#[derive(Clone, Copy)]
struct PassedAuth;

/// Which guard a [`stamp`] / [`count_unstamped`] pair brackets.
#[derive(Clone, Copy)]
pub enum Guard {
    Origin,
    Auth,
}

/// Inner half: runs only for requests the guard let through.
pub async fn stamp(State(guard): State<Guard>, req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    match guard {
        Guard::Origin => {
            resp.extensions_mut().insert(PassedOrigin);
        }
        Guard::Auth => {
            resp.extensions_mut().insert(PassedAuth);
        }
    }
    resp
}

/// Outer half: an error response without the stamp came from the guard.
pub async fn count_unstamped(State(guard): State<Guard>, req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    let passed = match guard {
        Guard::Origin => resp.extensions().get::<PassedOrigin>().is_some(),
        Guard::Auth => resp.extensions().get::<PassedAuth>().is_some(),
    };
    if !passed && is_error(resp.status()) {
        record_rejection(match guard {
            Guard::Origin => RejectReason::Origin,
            Guard::Auth => RejectReason::Auth,
        });
    }
    resp
}

/// Innermost: an error that got past both guards was the handler refusing to
/// show that user or group (403/404). 429 is counted where it is produced.
pub async fn count_handler_refusals(req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    if matches!(resp.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
        record_rejection(RejectReason::Forbidden);
    }
    resp
}

fn is_error(status: StatusCode) -> bool {
    status.is_client_error() || status.is_server_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::middleware::{self, from_fn_with_state};
    use axum::routing::get;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use tower::ServiceExt;

    async fn deny_unless(header: &'static str, req: Request, next: Next) -> Response {
        if req.headers().contains_key(header) {
            next.run(req).await
        } else {
            axum::response::IntoResponse::into_response(StatusCode::FORBIDDEN)
        }
    }

    /// Same layering as `main.rs`, with stand-in guards that both answer 403.
    fn app() -> Router {
        Router::new()
            .route(
                "/ok",
                get(|| async { axum::response::IntoResponse::into_response(StatusCode::OK) }),
            )
            .route(
                "/denied",
                get(|| async {
                    axum::response::IntoResponse::into_response(StatusCode::FORBIDDEN)
                }),
            )
            .layer(middleware::from_fn(count_handler_refusals))
            .layer(from_fn_with_state(Guard::Auth, stamp))
            .layer(middleware::from_fn(|r, n| deny_unless("x-auth", r, n)))
            .layer(from_fn_with_state(Guard::Auth, count_unstamped))
            .layer(from_fn_with_state(Guard::Origin, stamp))
            .layer(middleware::from_fn(|r, n| deny_unless("x-origin", r, n)))
            .layer(from_fn_with_state(Guard::Origin, count_unstamped))
    }

    async fn call(path: &str, headers: &[&str]) {
        let mut req = HttpRequest::get(path);
        for h in headers {
            req = req.header(*h, "1");
        }
        app()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refusals_are_attributed_to_the_guard_that_made_them() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);

        call("/ok", &[]).await; // origin
        call("/ok", &["x-origin"]).await; // auth
        call("/denied", &["x-origin", "x-auth"]).await; // handler
        call("/ok", &["x-origin", "x-auth"]).await; // allowed

        let text = handle.render();
        for reason in ["origin", "auth", "forbidden"] {
            assert!(
                text.contains(&format!(
                    "ws_connections_rejected_total{{reason=\"{reason}\"}} 1"
                )),
                "{reason}: {text}"
            );
        }
    }

    #[test]
    fn connection_guard_records_the_last_reason_on_drop() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let mut a = ConnectionMetrics::open("me");
            let _b = ConnectionMetrics::open("me");
            a.set_reason(DisconnectReason::SessionRevoked);
            drop(a);
        });
        let text = handle.render();
        assert!(
            text.contains(r#"ws_disconnects_total{endpoint="me",reason="session_revoked_4401"} 1"#),
            "{text}"
        );
        // `_b` dropped at the end of the closure with the default reason.
        assert!(
            text.contains(r#"ws_disconnects_total{endpoint="me",reason="error"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"ws_active_connections{endpoint="me"} 0"#),
            "{text}"
        );
    }
}
