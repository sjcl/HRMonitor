//! Session revocations, from Redis Pub/Sub to every open socket.
//!
//! api-backend's logout scripts delete sessions and `PUBLISH` the ids they
//! deleted on [`REVOCATION_CHANNEL`] in the same atomic step. Each ws-gateway
//! instance holds one subscription and fans events out over a broadcast
//! channel; a socket closes with 4401 when an event names its session.
//!
//! Pub/Sub is fire-and-forget: anything published while this subscriber is
//! disconnected is lost. Two things cover that:
//!
//! * every (re)subscription broadcasts [`SessionSignal::Resync`], and every
//!   socket then re-reads its session from Redis;
//! * every socket re-reads its session every 30 s regardless.
//!
//! A subscription can also die silently (a dropped NAT mapping, a Redis that
//! stopped answering): Redis does not ping subscribers. So this end pings, and
//! treats an unanswered ping as a dead connection.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::broadcast;
use tokio::time::{MissedTickBehavior, interval_at};
use tokio_util::sync::CancellationToken;

use common::nats_backoff::{INITIAL_BACKOFF, advance_backoff};
use common::session::{REVOCATION_CHANNEL, SessionRevoked};

/// Bound on connecting and subscribing. Redis is on the internal network; a
/// hang here means it is unreachable, not slow.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the subscription is proven alive.
const PING_INTERVAL: Duration = Duration::from_secs(15);
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// What a socket learns about sessions.
#[derive(Debug, Clone)]
pub enum SessionSignal {
    /// These sessions were deleted.
    Revoked(Arc<SessionRevoked>),
    /// Events may have been missed: re-validate against Redis.
    Resync,
}

/// Subscribe to [`REVOCATION_CHANNEL`] and forward every event to `tx` until
/// `shutdown`, resubscribing with backoff whenever the subscription fails,
/// ends, or stops answering pings.
pub async fn run_revocation_listener(
    client: redis::Client,
    tx: broadcast::Sender<SessionSignal>,
    shutdown: CancellationToken,
) {
    let mut backoff = INITIAL_BACKOFF;
    loop {
        let subscribed = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            r = tokio::time::timeout(SUBSCRIBE_TIMEOUT, subscribe(&client)) => r,
        };
        match subscribed {
            Ok(Ok(pubsub)) => {
                tracing::info!("Subscribed to {REVOCATION_CHANNEL}");
                // Anything published while we were not subscribed is lost;
                // every socket re-checks its session instead.
                let _ = tx.send(SessionSignal::Resync);
                if forward(pubsub, &tx, &shutdown, &mut backoff).await {
                    return;
                }
                tracing::warn!(
                    "{REVOCATION_CHANNEL} subscription lost; resubscribing in {backoff:?}"
                );
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    error = %e,
                    "Failed to subscribe to {REVOCATION_CHANNEL}; retrying in {backoff:?}"
                );
            }
            Err(_) => {
                tracing::warn!(
                    "Subscribing to {REVOCATION_CHANNEL} timed out; retrying in {backoff:?}"
                );
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = advance_backoff(backoff);
    }
}

async fn subscribe(client: &redis::Client) -> redis::RedisResult<redis::aio::PubSub> {
    let mut pubsub = client.get_async_pubsub().await?;
    pubsub.subscribe(REVOCATION_CHANNEL).await?;
    Ok(pubsub)
}

/// Pump one subscription. Returns `true` on shutdown, `false` when the
/// subscription is gone and must be re-established.
async fn forward(
    pubsub: redis::aio::PubSub,
    tx: &broadcast::Sender<SessionSignal>,
    shutdown: &CancellationToken,
    backoff: &mut Duration,
) -> bool {
    let (mut sink, mut stream) = pubsub.split();
    let mut ping = interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return true,
            msg = stream.next() => {
                let Some(msg) = msg else { return false };
                match serde_json::from_slice::<SessionRevoked>(msg.get_payload_bytes()) {
                    // Err only means no socket is open right now.
                    Ok(ev) => { let _ = tx.send(SessionSignal::Revoked(Arc::new(ev))); }
                    Err(e) => tracing::warn!(error = %e, "Unparseable session revocation event"),
                }
            }
            _ = ping.tick() => {
                match tokio::time::timeout(PING_TIMEOUT, sink.ping::<redis::Value>()).await {
                    // A healthy round trip: a later failure starts from the
                    // shortest backoff again.
                    Ok(Ok(_)) => *backoff = INITIAL_BACKOFF,
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "Revocation subscription ping failed");
                        return false;
                    }
                    Err(_) => {
                        tracing::warn!("Revocation subscription ping timed out");
                        return false;
                    }
                }
            }
        }
    }
}
