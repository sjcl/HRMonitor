use axum::Extension;
use axum::Json;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, close_code};
use axum::extract::{Path, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{Sink, SinkExt, StreamExt};
use redis::{AsyncCommands, RedisError};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::time::{Duration, Instant, Interval, MissedTickBehavior, Sleep, interval, interval_at};
use tokio_stream::StreamMap;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::WsState;
use crate::hub::{ConnectionPermit, UserSubscription};
use crate::session_events::SessionSignal;
use crate::telemetry::{
    ConnectionMetrics, DisconnectReason, RejectReason, record_lagged, record_rejection,
    record_rollback_suppressed,
};
use common::access::ViewableUserId;

use common::access::{ensure_active_member, ensure_can_view_user};
use common::auth::AuthenticatedUser;
use common::error::AppError;
use common::messages::{HeartRateReceived, PermissionChangeEvent};
use common::redis_keys::{latest_bpm_key, latest_bpm_ttl_secs};
use common::session::{self, AuthSession};
use common::time::unix_now_secs;
use common::visibility::values::PRIVATE;

/// Keepalive Ping cadence. Same design as pulsoid-ingest's upstream worker.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that sends nothing at all — not even the Pong every browser
/// answers our Ping with — for this long is gone (sleeping laptop, dropped
/// NAT mapping). Three Ping intervals, so two lost Pongs are tolerated.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Upper bound on any single write to the client (data, Ping or Close).
///
/// A half-open TCP connection (a phone that lost signal) stops draining our
/// send buffer; once it is full, `send` never completes. Without a bound the
/// whole socket loop would stall inside that write — including the idle check,
/// which only runs between writes — and the task would never end.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Consecutive session checks that may fail (Redis unreachable) before the
/// socket stops streaming. With the 30 s re-check that is about a minute: long
/// enough to ride out a Redis restart, short enough that a session nobody can
/// vouch for does not keep receiving data indefinitely.
const MAX_FAILED_SESSION_CHECKS: u32 = 2;
/// Redis re-read that repairs anything a lagged channel or a warm-up race made
/// us miss.
const SELF_HEAL_INTERVAL: Duration = Duration::from_secs(10);

/// Close frame sent by every WS handler when the shutdown token fires.
/// Shared so production code and tests stay locked on the same 1001 + reason.
pub(crate) fn shutdown_close_frame() -> Message {
    Message::Close(Some(CloseFrame {
        code: close_code::AWAY,
        reason: Utf8Bytes::from_static("server shutting down"),
    }))
}

/// Application close code meaning "the session behind this socket ended":
/// logged out (here or everywhere) or past its 30-day expiry.
///
/// In the 4000-4999 private range, and distinct from the shutdown code so the
/// SPA knows to re-check its session (and go to the login page) rather than
/// simply reconnect.
pub(crate) const CLOSE_SESSION_ENDED: u16 = 4401;

pub(crate) fn session_ended_close_frame() -> Message {
    Message::Close(Some(CloseFrame {
        code: CLOSE_SESSION_ENDED,
        reason: Utf8Bytes::from_static("session ended"),
    }))
}

/// Sent when the session could not be verified for
/// [`MAX_FAILED_SESSION_CHECKS`] checks in a row: 1013 Try Again Later. Says
/// nothing about the session itself; the client backs off and reconnects.
pub(crate) fn session_unverifiable_close_frame() -> Message {
    Message::Close(Some(CloseFrame {
        code: close_code::AGAIN,
        reason: Utf8Bytes::from_static("session store unavailable"),
    }))
}

/// Application close code meaning "you may no longer view this".
///
/// Sent when re-authorization finds the viewer lost access (visibility set
/// to private, sharing turned off, someone left, or the group was deleted).
/// Distinct from 4401: logging in again will not bring access back.
pub(crate) const CLOSE_PERMISSION_REVOKED: u16 = 4403;

pub(crate) fn permission_revoked_close_frame() -> Message {
    Message::Close(Some(CloseFrame {
        code: CLOSE_PERMISSION_REVOKED,
        reason: Utf8Bytes::from_static("permission revoked"),
    }))
}

/// How long this connection may stay open on its session.
///
/// Sessions have an absolute expiry; without this a socket opened on day 29
/// would outlive its session. Saturates at zero so an already-expired session
/// closes immediately rather than wrapping into a long wait.
pub(crate) fn time_until_expiry(exp: i64, now: i64) -> Duration {
    Duration::from_secs(exp.saturating_sub(now).max(0) as u64)
}

/// Keeps an open socket tied to the session it was opened with.
///
/// The upgrade validated the session once. From then on it can end three ways,
/// each of which closes the socket with 4401:
///
/// * a revocation event naming it (logout / logout-all, via Redis Pub/Sub);
/// * its absolute expiry;
/// * a periodic re-read finding it gone — the safety net for a lost event.
///
/// A re-read that *fails* (Redis down) is not an ending; but after
/// [`MAX_FAILED_SESSION_CHECKS`] in a row the socket closes with 1013 rather
/// than stream indefinitely on a session nobody can vouch for.
pub(crate) struct SessionWatch {
    session: AuthSession,
    events: broadcast::Receiver<SessionSignal>,
    deadline: Pin<Box<Sleep>>,
    failed_checks: u32,
}

/// What [`SessionWatch::next_cue`] observed.
pub(crate) enum SessionCue {
    /// The session is over: close with 4401.
    Ended(DisconnectReason),
    /// Events may have been missed: [`SessionWatch::verify`] now.
    Recheck,
    /// An event about some other session.
    Unrelated,
}

impl SessionWatch {
    /// Subscribes to revocations immediately. Call [`Self::verify`] right
    /// after: a revocation published between the upgrade's check and this
    /// subscription would otherwise only be noticed at the periodic re-check.
    pub(crate) fn new(state: &WsState, session: AuthSession) -> Self {
        let deadline = Box::pin(tokio::time::sleep(time_until_expiry(
            session.expires_at,
            unix_now_secs(),
        )));
        Self {
            events: state.session_events.subscribe(),
            session,
            deadline,
            failed_checks: 0,
        }
    }

    /// Resolves when something happened to sessions. Cancel-safe, so it can
    /// sit in a `select!` arm.
    pub(crate) async fn next_cue(&mut self) -> SessionCue {
        tokio::select! {
            _ = &mut self.deadline => SessionCue::Ended(DisconnectReason::SessionExpired),
            ev = self.events.recv() => match ev {
                Ok(SessionSignal::Revoked(ev)) if ev.covers(&self.session) => {
                    SessionCue::Ended(DisconnectReason::SessionRevoked)
                }
                Ok(SessionSignal::Revoked(_)) => SessionCue::Unrelated,
                Ok(SessionSignal::Resync) => SessionCue::Recheck,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    record_lagged("session", n);
                    tracing::warn!("session revocation broadcast lagged by {n} events; re-checking");
                    SessionCue::Recheck
                }
                // The sender lives in WsState for the whole process, so this
                // only happens during teardown. The periodic re-check still runs.
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            },
        }
    }

    /// Re-read the session from Redis. `Some` is the close to send.
    pub(crate) async fn verify(&mut self, state: &WsState) -> Option<(DisconnectReason, Message)> {
        let mut redis = state.redis.clone();
        match session::lookup(&mut redis, &self.session.id, unix_now_secs()).await {
            Ok(Some(_)) => {
                self.failed_checks = 0;
                None
            }
            Ok(None) => Some((
                DisconnectReason::SessionRevoked,
                session_ended_close_frame(),
            )),
            Err(e) => {
                self.failed_checks += 1;
                tracing::warn!(
                    error = %e,
                    failed_checks = self.failed_checks,
                    "WebSocket session re-check failed"
                );
                (self.failed_checks >= MAX_FAILED_SESSION_CHECKS).then(|| {
                    (
                        DisconnectReason::SessionUnverified,
                        session_unverifiable_close_frame(),
                    )
                })
            }
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsServerMessage {
    Snapshot {
        data: HashMap<String, Option<HeartRateReceived>>,
    },
    Update {
        data: HeartRateReceived,
    },
}

/// Takes one of the connecting user's socket slots.
///
/// Must run before `on_upgrade`: once the 101 is sent there is no status code
/// left to refuse with. On `None` answer with [`too_many_connections`].
fn acquire_connection_slot(
    state: &WsState,
    auth_user: &AuthenticatedUser,
) -> Option<ConnectionPermit> {
    let permit = state.conn_limiter.try_acquire(&auth_user.id);
    if permit.is_none() {
        record_rejection(RejectReason::RateLimit);
        tracing::info!(
            user_id = %auth_user.id,
            "WebSocket refused: per-user connection limit reached"
        );
    }
    permit
}

fn too_many_connections() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(serde_json::json!({ "error": "Too many open WebSocket connections" })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// /api/ws/me — own heart rate (session re-check only)
// ---------------------------------------------------------------------------

pub async fn my_heart_rate_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<WsState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Extension(session): Extension<AuthSession>,
) -> Response {
    let Some(permit) = acquire_connection_slot(&state, &auth_user) else {
        return too_many_connections();
    };
    let user_id = auth_user.id.clone();
    ws.on_upgrade(move |socket| {
        handle_single_user_ws(socket, state, "me", user_id, None, session, permit)
    })
}

// ---------------------------------------------------------------------------
// /api/ws/users/{id} — specific user's heart rate (reauth on perm.changed + every WS_REAUTH_INTERVAL_SECS, default 5 min)
// ---------------------------------------------------------------------------

pub async fn user_heart_rate_ws(
    ws: WebSocketUpgrade,
    ViewableUserId(target_id): ViewableUserId,
    State(state): State<Arc<WsState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Extension(session): Extension<AuthSession>,
) -> Response {
    let Some(permit) = acquire_connection_slot(&state, &auth_user) else {
        return too_many_connections();
    };
    let reauth = if auth_user.id == target_id {
        None
    } else {
        Some(auth_user)
    };
    ws.on_upgrade(move |socket| {
        handle_single_user_ws(socket, state, "users", target_id, reauth, session, permit)
    })
}

// ---------------------------------------------------------------------------
// /api/ws/groups/{id} — group heart rates (reauth on perm.changed + every WS_REAUTH_INTERVAL_SECS, default 5 min)
// ---------------------------------------------------------------------------

pub async fn group_heart_rate_ws(
    ws: WebSocketUpgrade,
    Path(group_id): Path<String>,
    State(state): State<Arc<WsState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Extension(session): Extension<AuthSession>,
) -> Result<Response, AppError> {
    ensure_active_member(&state.db, &group_id, &auth_user.id).await?;
    let Some(permit) = acquire_connection_slot(&state, &auth_user) else {
        return Ok(too_many_connections());
    };
    Ok(ws.on_upgrade(move |socket| {
        handle_group_ws(socket, state, auth_user, group_id, session, permit)
    }))
}

// ---------------------------------------------------------------------------
// Internal: single-user WebSocket loop (used by /me and /users/{id})
// ---------------------------------------------------------------------------

async fn handle_single_user_ws(
    socket: WebSocket,
    state: Arc<WsState>,
    endpoint: &'static str,
    target_user_id: String,
    reauth: Option<AuthenticatedUser>, // None = self, skip reauth
    session: AuthSession,
    // Held for the life of the socket; dropping it frees the slot.
    _permit: ConnectionPermit,
) {
    let mut conn = ConnectionMetrics::open(endpoint);
    let (mut sender, mut receiver) = socket.split();
    let mut session = SessionWatch::new(&state, session);
    if let Some((reason, frame)) = session.verify(&state).await {
        conn.set_reason(reason);
        send_close(&mut sender, frame).await;
        return;
    }
    // Subscribe before reading the snapshot so no update falls in between.
    let mut hr_sub = state.hr_hub.subscribe(&target_user_id);
    let mut perm_rx = reauth.as_ref().map(|_| state.perm_broadcast.subscribe());

    // The upgrade handler authorized this view, but a revocation published
    // between that check and the subscription above would otherwise go
    // unnoticed until the periodic re-check.
    if let Some(ref auth_user) = reauth {
        match check_single_view(&state, auth_user, &target_user_id).await {
            Reauth::Allowed => {}
            Reauth::Revoked => {
                conn.set_reason(DisconnectReason::PermRevoked);
                send_close(&mut sender, permission_revoked_close_frame()).await;
                return;
            }
            Reauth::Failed => return,
        }
    }

    let snap = match read_snapshot(&state, std::slice::from_ref(&target_user_id)).await {
        Ok(snap) => snap,
        Err(e) => {
            warn_snapshot_error("single_user initial", &e);
            null_snapshot(std::slice::from_ref(&target_user_id))
        }
    };
    let mut last_sent: Option<HeartRateReceived> =
        snap.get(&target_user_id).and_then(|hr| hr.clone());
    let initial = WsServerMessage::Snapshot { data: snap };
    if let Err(reason) = send_ws_message(&mut sender, &initial).await {
        conn.set_reason(reason);
        return;
    }

    let WsIntervals {
        mut session_check,
        reauth: mut reauth_tick,
        mut self_heal,
    } = WsIntervals::new(&state).await;
    let mut keepalive = Keepalive::new();

    loop {
        // Set by the re-check branches; acted on below so the close handling
        // lives in one place.
        let mut recheck = false;
        let mut check_session = false;

        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => {
                conn.set_reason(DisconnectReason::Shutdown);
                send_close(&mut sender, shutdown_close_frame()).await;
                break;
            }
            cue = session.next_cue() => match cue {
                SessionCue::Ended(reason) => {
                    conn.set_reason(reason);
                    send_close(&mut sender, session_ended_close_frame()).await;
                    break;
                }
                SessionCue::Recheck => check_session = true,
                SessionCue::Unrelated => {}
            },
            // Read and Ping are separate arms so that the Ping write runs in
            // an arm body, which select! never cancels. Nested inside one
            // branch future, a Ping still pending when another arm became
            // ready would be dropped mid-write with its tick already spent.
            msg = receiver.next() => {
                if let Some(reason) = on_client_frame(msg, &mut keepalive) {
                    conn.set_reason(reason);
                    break;
                }
            }
            _ = keepalive.ping_interval.tick() => {
                if let Some(reason) = on_ping_tick(&mut sender, &keepalive).await {
                    conn.set_reason(reason);
                    break;
                }
            }
            signal = next_perm_signal(&mut perm_rx) => {
                if let Some(ref auth_user) = reauth {
                    recheck = match signal {
                        PermSignal::Event(ev) => {
                            affects_single_view(&ev, &auth_user.id, &target_user_id)
                        }
                        // Some events were dropped; any of them could matter.
                        PermSignal::Lagged => true,
                    };
                }
            }
            Some(item) = hr_sub.next() => {
                match item {
                    Ok(update) => {
                        if is_rollback(last_sent.as_ref(), &update) {
                            record_rollback_suppressed("hub");
                            continue;
                        }
                        last_sent = Some(update.clone());
                        let msg = WsServerMessage::Update { data: update };
                        if let Err(reason) = send_ws_message(&mut sender, &msg).await {
                            conn.set_reason(reason);
                            break;
                        }
                    }
                    Err(BroadcastStreamRecvError::Lagged(n)) => warn_lagged(n),
                }
            }
            _ = session_check.tick() => {
                check_session = true;
            }
            _ = reauth_tick.tick(), if reauth.is_some() => {
                recheck = true;
            }
            _ = self_heal.tick() => {
                let snap = match read_snapshot(&state, std::slice::from_ref(&target_user_id)).await {
                    Ok(snap) => snap,
                    Err(e) => {
                        warn_snapshot_error("single_user self_heal", &e);
                        continue;
                    }
                };
                match snap.get(&target_user_id) {
                    Some(Some(hr)) if is_rollback(last_sent.as_ref(), hr) => {
                        record_rollback_suppressed("self_heal");
                    }
                    Some(Some(hr)) => {
                        if last_sent.as_ref() != Some(hr) {
                            last_sent = Some(hr.clone());
                            let msg = WsServerMessage::Update { data: hr.clone() };
                            if let Err(reason) = send_ws_message(&mut sender, &msg).await {
                            conn.set_reason(reason);
                            break;
                        }
                        }
                    }
                    Some(None) | None => {
                        if may_blank(last_sent.as_ref(), unix_now_secs()) {
                            last_sent = None;
                            let mut data: HashMap<String, Option<HeartRateReceived>> =
                                HashMap::with_capacity(1);
                            data.insert(target_user_id.clone(), None);
                            let msg = WsServerMessage::Snapshot { data };
                            if let Err(reason) = send_ws_message(&mut sender, &msg).await {
                            conn.set_reason(reason);
                            break;
                        }
                        }
                    }
                }
            }
        }

        if check_session && let Some((reason, frame)) = session.verify(&state).await {
            conn.set_reason(reason);
            send_close(&mut sender, frame).await;
            break;
        }

        if recheck && let Some(ref auth_user) = reauth {
            match check_single_view(&state, auth_user, &target_user_id).await {
                Reauth::Allowed => {}
                Reauth::Revoked => {
                    conn.set_reason(DisconnectReason::PermRevoked);
                    send_close(&mut sender, permission_revoked_close_frame()).await;
                    break;
                }
                // Fail closed, as before: without an answer we cannot keep
                // streaming someone else's data. The client reconnects.
                Reauth::Failed => break,
            }
        }
    }
}

/// Outcome of re-running an authorization query for an open socket.
#[derive(Debug, PartialEq, Eq)]
enum Reauth {
    Allowed,
    /// The query answered "no" — close with 4403.
    Revoked,
    /// The query itself failed (DB down). Fail closed without claiming the
    /// permission is gone; the client simply reconnects.
    Failed,
}

impl Reauth {
    fn from_denial(e: &AppError) -> Self {
        match e {
            AppError::Forbidden(_) | AppError::NotFound(_) => Reauth::Revoked,
            _ => Reauth::Failed,
        }
    }
}

async fn check_single_view(
    state: &WsState,
    auth_user: &AuthenticatedUser,
    target_user_id: &str,
) -> Reauth {
    match ensure_can_view_user(&state.db, auth_user, target_user_id).await {
        Ok(()) => Reauth::Allowed,
        Err(e) => Reauth::from_denial(&e),
    }
}

/// Whether `event` can change `viewer`'s right to watch `target`.
///
/// Visibility is `target`'s own setting; group access depends on both users'
/// memberships. A deleted group's memberships are already gone, so whether
/// either user was in it can no longer be looked up — always re-check.
fn affects_single_view(event: &PermissionChangeEvent, viewer: &str, target: &str) -> bool {
    match event {
        PermissionChangeEvent::UserVisibilityChanged { user_id } => user_id == target,
        PermissionChangeEvent::GroupMembershipChanged { user_id, .. } => {
            user_id == target || user_id == viewer
        }
        PermissionChangeEvent::GroupDeleted { .. } => true,
    }
}

// ---------------------------------------------------------------------------
// Internal: group WebSocket loop
// ---------------------------------------------------------------------------

/// Live per-member subscriptions of one group socket, keyed by user id.
/// Removing an entry is what releases that member's hub channel.
type MemberStreams = StreamMap<String, UserSubscription>;

async fn handle_group_ws(
    socket: WebSocket,
    state: Arc<WsState>,
    auth_user: AuthenticatedUser,
    group_id: String,
    session: AuthSession,
    // Held for the life of the socket; dropping it frees the slot.
    _permit: ConnectionPermit,
) {
    let mut conn = ConnectionMetrics::open("groups");
    let (mut sender, mut receiver) = socket.split();
    let mut session = SessionWatch::new(&state, session);
    if let Some((reason, frame)) = session.verify(&state).await {
        conn.set_reason(reason);
        send_close(&mut sender, frame).await;
        return;
    }
    // Before the membership read, so no permission change can slip between
    // the read and the subscription.
    let mut perm_rx = Some(state.perm_broadcast.subscribe());

    let mut members: HashSet<String> =
        match fetch_sharing_members(&state.db, &group_id, &auth_user.id).await {
            Ok(m) => m,
            Err(e) => {
                if Reauth::from_denial(&e) == Reauth::Revoked {
                    conn.set_reason(DisconnectReason::PermRevoked);
                    send_close(&mut sender, permission_revoked_close_frame()).await;
                }
                return;
            }
        };

    // Subscribe before reading the snapshot so no update falls in between.
    let mut streams: MemberStreams = StreamMap::with_capacity(members.len());
    for uid in &members {
        streams.insert(uid.clone(), state.hr_hub.subscribe(uid));
    }

    let mut last_sent: HashMap<String, HeartRateReceived> = HashMap::new();

    let user_ids: Vec<String> = members.iter().cloned().collect();
    let snap = match read_snapshot(&state, &user_ids).await {
        Ok(snap) => snap,
        Err(e) => {
            warn_snapshot_error("group initial", &e);
            null_snapshot(&user_ids)
        }
    };
    for (uid, entry) in &snap {
        if let Some(hr) = entry {
            last_sent.insert(uid.clone(), hr.clone());
        }
    }
    let initial = WsServerMessage::Snapshot { data: snap };
    if let Err(reason) = send_ws_message(&mut sender, &initial).await {
        conn.set_reason(reason);
        return;
    }

    let WsIntervals {
        mut session_check,
        reauth: mut reauth_tick,
        mut self_heal,
    } = WsIntervals::new(&state).await;
    let mut keepalive = Keepalive::new();

    loop {
        let mut resync = false;
        let mut check_session = false;

        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => {
                conn.set_reason(DisconnectReason::Shutdown);
                send_close(&mut sender, shutdown_close_frame()).await;
                break;
            }
            cue = session.next_cue() => match cue {
                SessionCue::Ended(reason) => {
                    conn.set_reason(reason);
                    send_close(&mut sender, session_ended_close_frame()).await;
                    break;
                }
                SessionCue::Recheck => check_session = true,
                SessionCue::Unrelated => {}
            },
            // Read and Ping are separate arms so that the Ping write runs in
            // an arm body, which select! never cancels. Nested inside one
            // branch future, a Ping still pending when another arm became
            // ready would be dropped mid-write with its tick already spent.
            msg = receiver.next() => {
                if let Some(reason) = on_client_frame(msg, &mut keepalive) {
                    conn.set_reason(reason);
                    break;
                }
            }
            _ = keepalive.ping_interval.tick() => {
                if let Some(reason) = on_ping_tick(&mut sender, &keepalive).await {
                    conn.set_reason(reason);
                    break;
                }
            }
            signal = next_perm_signal(&mut perm_rx) => {
                resync = match signal {
                    PermSignal::Event(ev) => affects_group_view(&ev, &group_id, &members),
                    PermSignal::Lagged => true,
                };
            }
            Some((_, item)) = streams.next(), if !streams.is_empty() => {
                match item {
                    Ok(update) => {
                        if is_rollback(last_sent.get(&update.user_id), &update) {
                            record_rollback_suppressed("hub");
                            continue;
                        }
                        last_sent.insert(update.user_id.clone(), update.clone());
                        let msg = WsServerMessage::Update { data: update };
                        if let Err(reason) = send_ws_message(&mut sender, &msg).await {
                            conn.set_reason(reason);
                            break;
                        }
                    }
                    Err(BroadcastStreamRecvError::Lagged(n)) => warn_lagged(n),
                }
            }
            _ = session_check.tick() => {
                check_session = true;
            }
            _ = reauth_tick.tick() => {
                resync = true;
            }
            _ = self_heal.tick() => {
                let user_ids: Vec<String> = members.iter().cloned().collect();
                let snap = match read_snapshot(&state, &user_ids).await {
                    Ok(snap) => snap,
                    Err(e) => {
                        warn_snapshot_error("group self_heal", &e);
                        continue;
                    }
                };
                let now = unix_now_secs();
                let mut diffs: HashMap<String, Option<HeartRateReceived>> = HashMap::new();
                for (uid, entry) in snap {
                    match entry {
                        Some(hr) if is_rollback(last_sent.get(&uid), &hr) => {
                            record_rollback_suppressed("self_heal");
                        }
                        Some(hr) => {
                            if last_sent.get(&uid) != Some(&hr) {
                                last_sent.insert(uid.clone(), hr.clone());
                                diffs.insert(uid, Some(hr));
                            }
                        }
                        None => {
                            if may_blank(last_sent.get(&uid), now) {
                                last_sent.remove(&uid);
                                diffs.insert(uid, None);
                            }
                        }
                    }
                }
                if !diffs.is_empty() {
                    let msg = WsServerMessage::Snapshot { data: diffs };
                    if let Err(reason) = send_ws_message(&mut sender, &msg).await {
                            conn.set_reason(reason);
                            break;
                        }
                }
            }
        }

        if check_session && let Some((reason, frame)) = session.verify(&state).await {
            conn.set_reason(reason);
            send_close(&mut sender, frame).await;
            break;
        }

        if resync {
            match resync_group_members(
                &state,
                &group_id,
                &auth_user,
                &mut members,
                &mut streams,
                &mut last_sent,
                &mut sender,
            )
            .await
            {
                GroupResync::Continue => {}
                GroupResync::Revoked => {
                    conn.set_reason(DisconnectReason::PermRevoked);
                    send_close(&mut sender, permission_revoked_close_frame()).await;
                    break;
                }
                GroupResync::Disconnect(reason) => {
                    conn.set_reason(reason);
                    break;
                }
            }
        }
    }
}

/// Whether `event` can change what this group socket may show.
///
/// A `GroupDeleted` for this group is re-checked rather than trusted: the
/// membership query then finds nothing and the socket closes with 4403, so
/// the event alone never decides access either way.
///
/// A visibility change of a user *not* currently shown can only add them
/// (private → group_default); that is left to the periodic re-check rather
/// than costing every open group socket a query on every visibility change.
fn affects_group_view(
    event: &PermissionChangeEvent,
    group_id: &str,
    members: &HashSet<String>,
) -> bool {
    match event {
        PermissionChangeEvent::GroupDeleted { group_id: g }
        | PermissionChangeEvent::GroupMembershipChanged { group_id: g, .. } => g == group_id,
        PermissionChangeEvent::UserVisibilityChanged { user_id } => members.contains(user_id),
    }
}

enum GroupResync {
    Continue,
    /// The viewer is no longer an active member (left, removed, or the group
    /// was deleted).
    Revoked,
    /// The membership query or a send failed; close without a reason.
    Disconnect(DisconnectReason),
}

/// Re-reads who this socket may show and applies the difference: departing
/// members are unsubscribed and blanked out, arriving ones subscribed and
/// sent their current value.
async fn resync_group_members<Si>(
    state: &WsState,
    group_id: &str,
    auth_user: &AuthenticatedUser,
    members: &mut HashSet<String>,
    streams: &mut MemberStreams,
    last_sent: &mut HashMap<String, HeartRateReceived>,
    sender: &mut Si,
) -> GroupResync
where
    Si: Sink<Message> + Unpin,
{
    let new_members = match fetch_sharing_members(&state.db, group_id, &auth_user.id).await {
        Ok(m) => m,
        Err(e) => {
            return match Reauth::from_denial(&e) {
                Reauth::Revoked => GroupResync::Revoked,
                _ => GroupResync::Disconnect(DisconnectReason::Error),
            };
        }
    };

    let removed: Vec<String> = members.difference(&new_members).cloned().collect();
    if !removed.is_empty() {
        let mut removal_data: HashMap<String, Option<HeartRateReceived>> =
            HashMap::with_capacity(removed.len());
        for uid in &removed {
            // Unsubscribe first: nothing more of theirs may reach this socket.
            streams.remove(uid);
            last_sent.remove(uid);
            removal_data.insert(uid.clone(), None);
        }
        let msg = WsServerMessage::Snapshot { data: removal_data };
        if let Err(reason) = send_ws_message(sender, &msg).await {
            return GroupResync::Disconnect(reason);
        }
    }

    let added: Vec<String> = new_members.difference(members).cloned().collect();
    *members = new_members;
    if !added.is_empty() {
        // Subscribe before reading the snapshot so no update falls in between.
        for uid in &added {
            streams.insert(uid.clone(), state.hr_hub.subscribe(uid));
        }
        match read_snapshot(state, &added).await {
            Ok(snap) => {
                for (uid, entry) in &snap {
                    if let Some(hr) = entry {
                        last_sent.insert(uid.clone(), hr.clone());
                    }
                }
                let msg = WsServerMessage::Snapshot { data: snap };
                if let Err(reason) = send_ws_message(sender, &msg).await {
                    return GroupResync::Disconnect(reason);
                }
            }
            Err(e) => warn_snapshot_error("group added_members", &e),
        }
    }

    GroupResync::Continue
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Whether sending `candidate` would move this socket's view of that user
/// backwards: it is strictly older than what the socket last sent.
///
/// `latest_bpm`'s compare-and-set normally keeps `hr.received` and the Redis
/// snapshot monotonic, but while Redis is failing the ingest path publishes
/// without it (the cache is best-effort), so out-of-order or back-filled
/// samples can reach the hub, and a Redis that recovers can hold an older
/// value than the socket already showed. An *equal* `recorded_at` passes: two
/// genuine readings can share a second, and the later one must be shown —
/// the same rule as the compare-and-set.
fn is_rollback(last_sent: Option<&HeartRateReceived>, candidate: &HeartRateReceived) -> bool {
    last_sent.is_some_and(|last| candidate.recorded_at < last.recorded_at)
}

/// Whether the self-heal may blank a user whose `latest_bpm` key is missing.
///
/// The key only disappears legitimately by TTL, so the value this socket last
/// sent must itself have outlived the TTL. Anything younger means Redis lost
/// or never received the write (restart, failed compare-and-set while live
/// updates kept flowing), and blanking would erase a reading the viewer just
/// saw.
fn may_blank(last_sent: Option<&HeartRateReceived>, now: i64) -> bool {
    last_sent.is_some_and(|last| latest_bpm_ttl_secs(now, last.recorded_at).is_none())
}

/// The periodic work of one socket. Every interval starts one period from
/// now (the first, immediate tick is consumed here).
struct WsIntervals {
    /// Session still valid in Redis ([`crate::RECHECK_INTERVAL`]).
    session_check: Interval,
    /// Permission still granted in Postgres ([`crate::DEFAULT_REAUTH_INTERVAL`]).
    /// Only polled by sockets that watch someone else.
    reauth: Interval,
    /// Latest values re-read from Redis.
    self_heal: Interval,
}

impl WsIntervals {
    async fn new(state: &WsState) -> Self {
        let mut session_check = interval(state.recheck_interval);
        session_check.tick().await;
        let mut reauth = interval(state.reauth_interval);
        reauth.tick().await;
        let mut self_heal = interval(SELF_HEAL_INTERVAL);
        self_heal.tick().await;
        Self {
            session_check,
            reauth,
            self_heal,
        }
    }
}

/// Writes one frame, giving up after [`SEND_TIMEOUT`]. `Ok` only if the frame
/// was accepted; on `Err` the caller must drop the socket, and the error says
/// why for `ws_disconnects_total`.
async fn send_with_timeout<Si>(sender: &mut Si, msg: Message) -> Result<(), DisconnectReason>
where
    Si: Sink<Message> + Unpin,
{
    match tokio::time::timeout(SEND_TIMEOUT, sender.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(DisconnectReason::Error),
        Err(_) => {
            tracing::debug!(
                timeout_secs = SEND_TIMEOUT.as_secs(),
                "WebSocket write timed out; disconnecting"
            );
            Err(DisconnectReason::WriteTimeout)
        }
    }
}

/// Best-effort Close frame before the loop ends. Bounded like every other
/// write: a client that cannot take a Close frame is closed anyway.
async fn send_close<Si>(sender: &mut Si, frame: Message)
where
    Si: Sink<Message> + Unpin,
{
    let _ = send_with_timeout(sender, frame).await;
}

/// Serialize `msg` and send it. Returns `Err` iff the socket send failed or
/// timed out — caller should `break` the loop. Returns `Ok` on success and
/// also on `serde_json::to_string` failure, preserving the original
/// `if let Ok(json) = … && sender.send(…).is_err() { break }` semantics that
/// silently skip unsendable messages rather than tearing down the connection.
async fn send_ws_message<Si>(sender: &mut Si, msg: &WsServerMessage) -> Result<(), DisconnectReason>
where
    Si: Sink<Message> + Unpin,
{
    let Ok(json) = serde_json::to_string(msg) else {
        return Ok(());
    };
    send_with_timeout(sender, Message::Text(json.into())).await
}

/// Client liveness tracking for one socket.
struct Keepalive {
    ping_interval: Interval,
    last_activity: Instant,
}

impl Keepalive {
    fn new() -> Self {
        // First Ping one full interval from now, not immediately.
        let mut ping_interval = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
        // A late tick must not be followed by a burst of catch-up Pings.
        ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            ping_interval,
            last_activity: Instant::now(),
        }
    }
}

/// Arm body for `receiver.next()`. Returns `Some(reason)` when the socket
/// should be closed.
///
/// Any Text/Binary/Ping/Pong frame counts as activity. Browsers answer our
/// Ping with a Pong automatically, so a live but silent viewer stays well
/// inside [`IDLE_TIMEOUT`].
fn on_client_frame<E>(
    msg: Option<Result<Message, E>>,
    keepalive: &mut Keepalive,
) -> Option<DisconnectReason> {
    match msg {
        Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_))) => {
            keepalive.last_activity = Instant::now();
            None
        }
        Some(Ok(Message::Close(_))) | None => Some(DisconnectReason::ClientClose),
        Some(Err(_)) => Some(DisconnectReason::Error),
    }
}

/// Arm body for the Ping timer: drops a client that has been silent for
/// [`IDLE_TIMEOUT`], otherwise sends a Ping. Returns `Some(reason)` when the
/// socket should be closed. A vanished client is dropped instead of lingering as a
/// zombie that still costs a hub subscription and periodic DB/Redis work.
async fn on_ping_tick<Si>(sender: &mut Si, keepalive: &Keepalive) -> Option<DisconnectReason>
where
    Si: Sink<Message> + Unpin,
{
    let idle = keepalive.last_activity.elapsed();
    if idle >= IDLE_TIMEOUT {
        tracing::debug!(
            idle_secs = idle.as_secs(),
            "WebSocket client idle; disconnecting"
        );
        return Some(DisconnectReason::IdleTimeout);
    }
    send_with_timeout(sender, Message::Ping(Default::default()))
        .await
        .err()
}

enum PermSignal {
    Event(PermissionChangeEvent),
    /// This socket fell behind on `perm.changed` and missed some events.
    Lagged,
}

/// Next permission signal for this socket; never resolves when `rx` is
/// `None` (a socket that only watches its owner has nothing to re-check).
async fn next_perm_signal(
    rx: &mut Option<broadcast::Receiver<PermissionChangeEvent>>,
) -> PermSignal {
    let Some(rx) = rx else {
        return std::future::pending().await;
    };
    match rx.recv().await {
        Ok(ev) => PermSignal::Event(ev),
        Err(broadcast::error::RecvError::Lagged(n)) => {
            record_lagged("perm", n);
            tracing::warn!("perm.changed broadcast lagged by {n} events; re-checking");
            PermSignal::Lagged
        }
        // The sender lives in WsState for the whole process, so this only
        // happens during teardown. The periodic re-check still runs.
        Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
    }
}

fn warn_lagged(n: u64) {
    record_lagged("hr", n);
    tracing::warn!("WebSocket heart-rate subscription lagged by {n} messages");
}

async fn fetch_sharing_members(
    db: &sqlx::PgPool,
    group_id: &str,
    auth_user_id: &str,
) -> Result<HashSet<String>, AppError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT gm.user_id FROM group_members gm \
         JOIN users u ON u.id = gm.user_id \
         WHERE gm.group_id = $1 AND gm.status = 'active' \
           AND (gm.sharing = true OR gm.user_id = $2) \
           AND (u.heart_rate_visibility != $3 OR gm.user_id = $2)",
    )
    .bind(group_id)
    .bind(auth_user_id)
    .bind(PRIVATE)
    .fetch_all(db)
    .await?;

    let set: HashSet<String> = rows.into_iter().map(|(uid,)| uid).collect();

    if !set.contains(auth_user_id) {
        return Err(AppError::NotFound("Group not found".into()));
    }

    Ok(set)
}

async fn read_snapshot(
    state: &WsState,
    user_ids: &[String],
) -> redis::RedisResult<HashMap<String, Option<HeartRateReceived>>> {
    let mut results: HashMap<String, Option<HeartRateReceived>> =
        HashMap::with_capacity(user_ids.len());

    if user_ids.is_empty() {
        return Ok(results);
    }

    let keys: Vec<String> = user_ids.iter().map(|id| latest_bpm_key(id)).collect();
    let mut redis = state.redis.clone();

    let values = redis.mget::<_, Vec<Option<String>>>(&keys).await?;
    for (user_id, value) in user_ids.iter().zip(values) {
        let entry = match value {
            Some(s) => match serde_json::from_str::<HeartRateReceived>(&s) {
                Ok(hr) => Some(hr),
                Err(e) => {
                    tracing::warn!(
                        user_id = %user_id,
                        error = %e,
                        "failed to parse latest_bpm payload; treating as miss"
                    );
                    None
                }
            },
            None => None,
        };
        results.insert(user_id.clone(), entry);
    }

    Ok(results)
}

fn null_snapshot(user_ids: &[String]) -> HashMap<String, Option<HeartRateReceived>> {
    user_ids
        .iter()
        .map(|user_id| (user_id.clone(), None))
        .collect()
}

fn warn_snapshot_error(context: &str, error: &RedisError) {
    tracing::warn!(
        context,
        error = %error,
        "redis snapshot read failed; preserving last sent values"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::Stream;

    #[test]
    fn shutdown_close_frame_is_1001_going_away() {
        match shutdown_close_frame() {
            Message::Close(Some(cf)) => {
                assert_eq!(cf.code, 1001);
                assert_eq!(&*cf.reason, "server shutting down");
            }
            other => panic!("expected Close(Some(_)), got {other:?}"),
        }
    }

    #[test]
    fn session_ended_close_frame_uses_the_private_4401_code() {
        // The SPA keys "re-check the session" off this exact code, so it must
        // stay distinct from the 1001 shutdown close.
        match session_ended_close_frame() {
            Message::Close(Some(cf)) => {
                assert_eq!(cf.code, CLOSE_SESSION_ENDED);
                assert_eq!(cf.code, 4401);
                assert_eq!(&*cf.reason, "session ended");
            }
            other => panic!("expected Close(Some(_)), got {other:?}"),
        }
        assert_ne!(CLOSE_SESSION_ENDED, close_code::AWAY);
    }

    #[test]
    fn an_unverifiable_session_closes_with_1013() {
        match session_unverifiable_close_frame() {
            Message::Close(Some(cf)) => assert_eq!(cf.code, 1013),
            other => panic!("expected Close(Some(_)), got {other:?}"),
        }
    }

    #[test]
    fn permission_revoked_close_frame_uses_4403() {
        match permission_revoked_close_frame() {
            Message::Close(Some(cf)) => {
                assert_eq!(cf.code, CLOSE_PERMISSION_REVOKED);
                assert_eq!(cf.code, 4403);
                assert_eq!(&*cf.reason, "permission revoked");
            }
            other => panic!("expected Close(Some(_)), got {other:?}"),
        }
        // Must not be mistaken for "log in again".
        assert_ne!(CLOSE_PERMISSION_REVOKED, CLOSE_SESSION_ENDED);
    }

    #[test]
    fn denial_errors_map_to_revoked_and_others_to_failed() {
        assert_eq!(
            Reauth::from_denial(&AppError::Forbidden("x".into())),
            Reauth::Revoked
        );
        assert_eq!(
            Reauth::from_denial(&AppError::NotFound("x".into())),
            Reauth::Revoked
        );
        assert_eq!(
            Reauth::from_denial(&AppError::Internal("db".into())),
            Reauth::Failed
        );
    }

    fn vis(user: &str) -> PermissionChangeEvent {
        PermissionChangeEvent::UserVisibilityChanged {
            user_id: user.into(),
        }
    }
    fn membership(group: &str, user: &str) -> PermissionChangeEvent {
        PermissionChangeEvent::GroupMembershipChanged {
            group_id: group.into(),
            user_id: user.into(),
        }
    }
    fn deleted(group: &str) -> PermissionChangeEvent {
        PermissionChangeEvent::GroupDeleted {
            group_id: group.into(),
        }
    }

    #[test]
    fn single_view_rechecks_on_events_touching_viewer_or_target() {
        let (viewer, target) = ("v", "t");
        assert!(affects_single_view(&vis(target), viewer, target));
        assert!(
            !affects_single_view(&vis(viewer), viewer, target),
            "viewer's own visibility is irrelevant"
        );
        assert!(!affects_single_view(&vis("other"), viewer, target));

        assert!(affects_single_view(
            &membership("g", target),
            viewer,
            target
        ));
        assert!(affects_single_view(
            &membership("g", viewer),
            viewer,
            target
        ));
        assert!(!affects_single_view(
            &membership("g", "other"),
            viewer,
            target
        ));

        // Memberships are gone once a group is deleted; cannot be filtered.
        assert!(affects_single_view(&deleted("g"), viewer, target));
    }

    #[test]
    fn group_view_rechecks_on_its_own_group_and_shown_members_only() {
        let members: HashSet<String> = ["a".to_string(), "b".to_string()].into();

        assert!(affects_group_view(&deleted("g"), "g", &members));
        assert!(!affects_group_view(&deleted("other"), "g", &members));

        assert!(affects_group_view(&membership("g", "zzz"), "g", &members));
        assert!(!affects_group_view(
            &membership("other", "a"),
            "g",
            &members
        ));

        assert!(affects_group_view(&vis("a"), "g", &members));
        assert!(!affects_group_view(&vis("not-shown"), "g", &members));
    }

    // --- keepalive -------------------------------------------------------

    type TestErr = std::convert::Infallible;

    /// In-memory socket halves: `client_tx` feeds what the server reads,
    /// `server_rx` observes what the server sends.
    type ClientTx = futures_channel::mpsc::UnboundedSender<Result<Message, TestErr>>;
    type ServerRead = futures_channel::mpsc::UnboundedReceiver<Result<Message, TestErr>>;
    type ServerWrite = futures_channel::mpsc::UnboundedSender<Message>;
    type ServerSent = futures_channel::mpsc::UnboundedReceiver<Message>;

    /// One iteration of the keepalive arms exactly as the socket loops
    /// wire them: read and Ping timer as separate select! arms, each body run
    /// to completion. Returns `true` when the loop would break.
    async fn keepalive_step<St, Si>(read: &mut St, write: &mut Si, ka: &mut Keepalive) -> bool
    where
        St: Stream<Item = Result<Message, TestErr>> + Unpin,
        Si: Sink<Message> + Unpin,
    {
        keepalive_step_reason(read, write, ka).await.is_some()
    }

    /// Like [`keepalive_step`], but says why the loop would break.
    async fn keepalive_step_reason<St, Si>(
        read: &mut St,
        write: &mut Si,
        ka: &mut Keepalive,
    ) -> Option<DisconnectReason>
    where
        St: Stream<Item = Result<Message, TestErr>> + Unpin,
        Si: Sink<Message> + Unpin,
    {
        tokio::select! {
            msg = read.next() => on_client_frame(msg, ka),
            _ = ka.ping_interval.tick() => on_ping_tick(write, ka).await,
        }
    }

    fn hr_at(bpm: i32, recorded_at: i64) -> HeartRateReceived {
        HeartRateReceived {
            user_id: "u".into(),
            bpm,
            recorded_at,
            received_at: recorded_at,
        }
    }

    #[test]
    fn rollback_guard_drops_only_strictly_older_values() {
        let last = hr_at(70, 100);
        assert!(!is_rollback(None, &hr_at(60, 1)), "nothing sent yet");
        assert!(is_rollback(Some(&last), &hr_at(60, 99)));
        assert!(
            !is_rollback(Some(&last), &hr_at(71, 100)),
            "same second, second reading: must go out"
        );
        assert!(!is_rollback(Some(&last), &hr_at(72, 101)));
    }

    #[test]
    fn missing_key_blanks_only_a_value_past_its_ttl() {
        use common::redis_keys::LATEST_BPM_TTL_SECS;
        let ttl = LATEST_BPM_TTL_SECS as i64;
        let now = 1_000_000;
        assert!(!may_blank(None, now), "nothing to blank");
        assert!(
            !may_blank(Some(&hr_at(70, now - 5)), now),
            "a fresh value missing from Redis is Redis's loss, not expiry"
        );
        assert!(!may_blank(Some(&hr_at(70, now - ttl + 1)), now));
        assert!(may_blank(Some(&hr_at(70, now - ttl)), now));
    }

    /// A sink whose buffer never drains.
    struct Wedged;
    impl Sink<Message> for Wedged {
        type Error = TestErr;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), TestErr>> {
            std::task::Poll::Pending
        }
        fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), TestErr> {
            Ok(())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), TestErr>> {
            std::task::Poll::Pending
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), TestErr>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_data_write_that_never_completes_times_out() {
        let started = Instant::now();
        let msg = WsServerMessage::Update {
            data: HeartRateReceived {
                user_id: "u".into(),
                bpm: 70,
                recorded_at: 1,
                received_at: 1,
            },
        };
        assert_eq!(
            send_ws_message(&mut Wedged, &msg).await,
            Err(DisconnectReason::WriteTimeout)
        );
        assert_eq!(started.elapsed(), SEND_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_close_frame_write_that_never_completes_gives_up() {
        let started = Instant::now();
        send_close(&mut Wedged, permission_revoked_close_frame()).await;
        assert_eq!(started.elapsed(), SEND_TIMEOUT);
    }

    fn fake_socket() -> (ClientTx, ServerRead, ServerWrite, ServerSent) {
        let (client_tx, server_read) = futures_channel::mpsc::unbounded();
        let (server_write, server_rx) = futures_channel::mpsc::unbounded();
        (client_tx, server_read, server_write, server_rx)
    }

    #[tokio::test(start_paused = true)]
    async fn silent_client_is_dropped_after_idle_timeout() {
        let (_client_tx, mut read, mut write, mut sent) = fake_socket();
        let mut ka = Keepalive::new();
        let started = Instant::now();

        // Pings at 30s and 60s keep going; the 90s tick finds 90s of silence.
        let mut pings = 0;
        loop {
            if let Some(reason) = keepalive_step_reason(&mut read, &mut write, &mut ka).await {
                assert_eq!(reason, DisconnectReason::IdleTimeout);
                break;
            }
            pings += 1;
            assert!(matches!(sent.try_recv(), Ok(Message::Ping(_))));
        }
        assert_eq!(pings, 2);
        assert_eq!(started.elapsed(), IDLE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn pong_keeps_the_connection_alive() {
        let (client_tx, mut read, mut write, mut sent) = fake_socket();
        let mut ka = Keepalive::new();

        // Answer every Ping with a Pong for five minutes.
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline {
            assert!(!keepalive_step(&mut read, &mut write, &mut ka).await);
            if let Ok(Message::Ping(p)) = sent.try_recv() {
                client_tx.unbounded_send(Ok(Message::Pong(p))).unwrap();
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn any_client_frame_counts_as_activity() {
        for frame in [
            Message::Text("x".into()),
            Message::Binary(Default::default()),
            Message::Ping(Default::default()),
            Message::Pong(Default::default()),
        ] {
            let (client_tx, mut read, mut write, _sent) = fake_socket();
            let mut ka = Keepalive::new();
            // Nearly idle, but no Ping tick due yet, so the frame is the only
            // ready branch.
            ka.last_activity = Instant::now() - Duration::from_secs(80);
            client_tx.unbounded_send(Ok(frame.clone())).unwrap();
            assert!(!keepalive_step(&mut read, &mut write, &mut ka).await);
            assert!(
                ka.last_activity.elapsed() < Duration::from_secs(1),
                "{frame:?} must refresh last_activity"
            );
        }
    }

    #[tokio::test]
    async fn close_or_end_of_stream_disconnects() {
        let (client_tx, mut read, mut write, _sent) = fake_socket();
        let mut ka = Keepalive::new();
        client_tx.unbounded_send(Ok(Message::Close(None))).unwrap();
        assert_eq!(
            keepalive_step_reason(&mut read, &mut write, &mut ka).await,
            Some(DisconnectReason::ClientClose)
        );

        drop(client_tx);
        assert_eq!(
            keepalive_step_reason(&mut read, &mut write, &mut ka).await,
            Some(DisconnectReason::ClientClose)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_ping_that_cannot_be_written_disconnects() {
        let (_client_tx, mut read, mut write, sent) = fake_socket();
        drop(sent); // the peer's side of our writes is gone
        let mut ka = Keepalive::new();
        assert!(keepalive_step(&mut read, &mut write, &mut ka).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ping_write_that_never_completes_times_out() {
        let (_client_tx, mut read, _write, _sent) = fake_socket();
        let mut ka = Keepalive::new();
        let started = Instant::now();
        assert_eq!(
            keepalive_step_reason(&mut read, &mut Wedged, &mut ka).await,
            Some(DisconnectReason::WriteTimeout)
        );
        assert_eq!(started.elapsed(), PING_INTERVAL + SEND_TIMEOUT);
    }

    #[test]
    fn expiry_deadline_is_the_remaining_session_lifetime() {
        let now = 1_800_000_000;
        assert_eq!(
            time_until_expiry(now + 1800, now),
            Duration::from_secs(1800)
        );
        assert_eq!(time_until_expiry(now + 1, now), Duration::from_secs(1));
    }

    #[test]
    fn an_already_expired_session_closes_immediately() {
        // Must not wrap around into a very long wait.
        let now = 1_800_000_000;
        assert_eq!(time_until_expiry(now, now), Duration::ZERO);
        assert_eq!(time_until_expiry(now - 60, now), Duration::ZERO);
        assert_eq!(time_until_expiry(0, now), Duration::ZERO);
        assert_eq!(time_until_expiry(i64::MIN, now), Duration::ZERO);
    }

    #[test]
    fn null_snapshot_contains_single_user_with_no_value() {
        let user_ids = vec!["user-1".to_string()];

        let snapshot = null_snapshot(&user_ids);

        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot.get("user-1"), Some(&None));
    }

    #[test]
    fn null_snapshot_contains_all_group_users_with_no_values() {
        let user_ids = vec![
            "user-1".to_string(),
            "user-2".to_string(),
            "user-3".to_string(),
        ];

        let snapshot = null_snapshot(&user_ids);

        assert_eq!(snapshot.len(), user_ids.len());
        for user_id in user_ids {
            assert_eq!(snapshot.get(&user_id), Some(&None));
        }
    }

    #[test]
    fn null_snapshot_is_empty_for_empty_input() {
        let user_ids: Vec<String> = Vec::new();

        let snapshot = null_snapshot(&user_ids);

        assert!(snapshot.is_empty());
    }
}
