//! Per-user fan-out of `hr.received` and per-user WebSocket connection caps.
//!
//! [`HrHub`] keeps one `broadcast` channel per *watched* user instead of a
//! single channel every socket listens to. With one shared channel each update
//! woke every connection only for most of them to discard it — O(U × C) work
//! for U updating users and C sockets. Here an update reaches exactly the
//! sockets watching that user, and updates for nobody-watched users stop at a
//! map lookup.
//!
//! The hub also tells the NATS side which users are watched: every time a
//! user's channel is created (`0 → 1` watchers) or removed (`1 → 0`), the
//! user id is sent to the optional watch notifier. The receiver
//! ([`crate::hr_subscriptions`]) subscribes to `hr.received.<user_id>` only
//! for watched users, so updates for everyone else never leave the NATS
//! server.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};

use futures_util::Stream;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use common::messages::HeartRateReceived;

/// Per-user channel depth. One user produces about one reading a second, so
/// this is a minute of slack for a slow socket before it starts lagging.
const PER_USER_CHANNEL_CAPACITY: usize = 64;

type Channels = HashMap<String, broadcast::Sender<HeartRateReceived>>;

/// Routes each heart-rate update to the subscribers of its `user_id` only.
///
/// Uses `std::sync::RwLock`: no lock is ever held across an `.await`, and the
/// critical sections are a map lookup plus a non-blocking `send`.
pub struct HrHub {
    channels: RwLock<Channels>,
    capacity: usize,
    /// Receives a user id after each change to whether that user is watched.
    /// An edge notification only: the receiver must re-read the state with
    /// [`HrHub::is_watched`], never infer it from the event. Sent while the
    /// write lock is held, so the last event for a user always follows the
    /// last change to it.
    watch_notifier: Option<mpsc::UnboundedSender<String>>,
}

impl Default for HrHub {
    fn default() -> Self {
        Self::with_capacity(PER_USER_CHANNEL_CAPACITY)
    }
}

impl HrHub {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            channels: RwLock::new(HashMap::new()),
            capacity,
            watch_notifier: None,
        }
    }

    /// A hub that reports every watched / unwatched transition to `notifier`.
    ///
    /// Unbounded on purpose: the sends happen in [`UserSubscription`]'s
    /// synchronous `Drop` and under the map's lock, where waiting is not an
    /// option. Growth is bounded by socket churn, which the per-user
    /// connection cap already limits, and the receiver only does a map lookup
    /// per event.
    pub fn with_watch_notifier(notifier: mpsc::UnboundedSender<String>) -> Self {
        Self {
            watch_notifier: Some(notifier),
            ..Self::default()
        }
    }

    /// Whether at least one [`UserSubscription`] for `user_id` exists (or is
    /// being dropped right now, in which case a notification follows).
    pub fn is_watched(&self, user_id: &str) -> bool {
        read(&self.channels).contains_key(user_id)
    }

    fn notify_watch_changed(&self, user_id: &str) {
        if let Some(tx) = &self.watch_notifier {
            // Err only if the receiver is gone (shutdown); nothing to tell.
            let _ = tx.send(user_id.to_owned());
        }
    }

    /// Subscribe to `user_id`'s updates. The channel is created on first
    /// subscribe and removed again when the last [`UserSubscription`] for it
    /// is dropped, so the map only ever holds currently watched users.
    pub fn subscribe(self: &Arc<Self>, user_id: &str) -> UserSubscription {
        let rx = {
            let mut channels = write(&self.channels);
            match channels.get(user_id) {
                Some(tx) => tx.subscribe(),
                None => {
                    let (tx, rx) = broadcast::channel(self.capacity);
                    channels.insert(user_id.to_owned(), tx);
                    report_watched_users(&channels);
                    self.notify_watch_changed(user_id);
                    rx
                }
            }
        };
        UserSubscription {
            hub: Arc::clone(self),
            user_id: user_id.to_owned(),
            stream: Some(BroadcastStream::new(rx)),
        }
    }

    /// Deliver `update` to everyone watching `update.user_id`. Returns at once
    /// when nobody is.
    pub fn publish(&self, update: HeartRateReceived) {
        let undelivered = {
            let channels = read(&self.channels);
            let Some(tx) = channels.get(&update.user_id) else {
                return;
            };
            tx.send(update).err()
        };
        // Every receiver went away between a guard's drop and its cleanup
        // taking the write lock. The guard will remove the entry itself; this
        // only covers that window so a dead channel never lingers.
        if let Some(broadcast::error::SendError(update)) = undelivered {
            self.remove_if_unwatched(&update.user_id);
        }
    }

    fn remove_if_unwatched(&self, user_id: &str) {
        let mut channels = write(&self.channels);
        // Re-checked under the write lock: a subscribe() may have attached a
        // new receiver to this very sender since the caller looked.
        if channels
            .get(user_id)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            channels.remove(user_id);
            report_watched_users(&channels);
            self.notify_watch_changed(user_id);
        }
    }

    #[cfg(test)]
    fn watched_users(&self) -> usize {
        read(&self.channels).len()
    }
}

/// `ws_hub_watched_users`: how many distinct users at least one socket is
/// watching. Set (not incremented) under the write lock, so it can never drift
/// from the map. There is one hub per process.
fn report_watched_users(channels: &Channels) {
    metrics::gauge!("ws_hub_watched_users").set(channels.len() as f64);
}

/// A live subscription to one user's updates, and the RAII guard that keeps
/// that user's channel alive.
///
/// Implements [`Stream`] so it can sit directly in a `StreamMap`: removing it
/// from the map is then what releases the channel, and the two can never get
/// out of step.
pub struct UserSubscription {
    hub: Arc<HrHub>,
    user_id: String,
    /// `Option` only so `Drop` can release the receiver *before* checking the
    /// receiver count — otherwise this subscription would count itself.
    stream: Option<BroadcastStream<HeartRateReceived>>,
}

impl Stream for UserSubscription {
    type Item = Result<HeartRateReceived, BroadcastStreamRecvError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.get_mut().stream.as_mut() {
            Some(s) => Pin::new(s).poll_next(cx),
            None => Poll::Ready(None),
        }
    }
}

impl Drop for UserSubscription {
    fn drop(&mut self) {
        drop(self.stream.take());
        self.hub.remove_if_unwatched(&self.user_id);
    }
}

// ---------------------------------------------------------------------------
// Per-user connection cap
// ---------------------------------------------------------------------------

/// Caps how many WebSockets one authenticated user may hold open at once.
///
/// Every socket costs a task, a Redis MGET every 10 s and, for shared views, a
/// DB query every 30 s; without a cap one account could open thousands. Keyed
/// by the *connecting* user, across all three endpoints.
pub struct ConnectionLimiter {
    counts: Mutex<HashMap<String, usize>>,
    max_per_user: usize,
}

impl ConnectionLimiter {
    pub fn new(max_per_user: usize) -> Self {
        Self {
            counts: Mutex::new(HashMap::new()),
            max_per_user,
        }
    }

    /// Take one of `user_id`'s connection slots, or `None` if all are in use.
    /// The slot is returned when the [`ConnectionPermit`] is dropped.
    pub fn try_acquire(self: &Arc<Self>, user_id: &str) -> Option<ConnectionPermit> {
        let mut counts = lock(&self.counts);
        let count = counts.entry(user_id.to_owned()).or_insert(0);
        if *count >= self.max_per_user {
            // Never leave a zero entry behind (max_per_user == 0).
            if *count == 0 {
                counts.remove(user_id);
            }
            return None;
        }
        *count += 1;
        Some(ConnectionPermit {
            limiter: Arc::clone(self),
            user_id: user_id.to_owned(),
        })
    }

    #[cfg(test)]
    fn in_use(&self, user_id: &str) -> usize {
        lock(&self.counts).get(user_id).copied().unwrap_or(0)
    }

    #[cfg(test)]
    fn tracked_users(&self) -> usize {
        lock(&self.counts).len()
    }
}

/// One held connection slot. Move it into the `on_upgrade` closure: it is then
/// released when the socket task ends, or when the upgrade never happens.
pub struct ConnectionPermit {
    limiter: Arc<ConnectionLimiter>,
    user_id: String,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut counts = lock(&self.limiter.counts);
        if let Some(count) = counts.get_mut(&self.user_id) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.user_id);
            }
        }
    }
}

// A panic while holding one of these locks cannot leave the map logically
// inconsistent (every critical section is a single insert/remove/update), so
// recover from poisoning rather than cascading the panic into every socket.
fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|e| e.into_inner())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn hr(user_id: &str, bpm: i32) -> HeartRateReceived {
        HeartRateReceived {
            user_id: user_id.into(),
            bpm,
            recorded_at: 1,
            received_at: 1,
        }
    }

    #[tokio::test]
    async fn delivers_only_to_subscribers_of_that_user() {
        let hub = Arc::new(HrHub::default());
        let mut a = hub.subscribe("a");
        let mut b = hub.subscribe("b");

        hub.publish(hr("a", 70));
        hub.publish(hr("b", 80));

        assert_eq!(a.next().await.unwrap().unwrap(), hr("a", 70));
        assert_eq!(b.next().await.unwrap().unwrap(), hr("b", 80));
        // Nothing else queued for either.
        assert!(futures_util::poll!(a.next()).is_pending());
        assert!(futures_util::poll!(b.next()).is_pending());
    }

    #[tokio::test]
    async fn every_subscriber_of_a_user_gets_the_update() {
        let hub = Arc::new(HrHub::default());
        let mut s1 = hub.subscribe("a");
        let mut s2 = hub.subscribe("a");
        assert_eq!(hub.watched_users(), 1);

        hub.publish(hr("a", 70));

        assert_eq!(s1.next().await.unwrap().unwrap(), hr("a", 70));
        assert_eq!(s2.next().await.unwrap().unwrap(), hr("a", 70));
    }

    #[test]
    fn publishing_for_an_unwatched_user_creates_nothing() {
        let hub = Arc::new(HrHub::default());
        hub.publish(hr("nobody", 70));
        assert_eq!(hub.watched_users(), 0);
    }

    #[test]
    fn channel_is_removed_when_the_last_subscriber_drops() {
        let hub = Arc::new(HrHub::default());
        let s1 = hub.subscribe("a");
        let s2 = hub.subscribe("a");
        let other = hub.subscribe("b");
        assert_eq!(hub.watched_users(), 2);

        drop(s1);
        assert_eq!(hub.watched_users(), 2, "s2 still watches a");
        drop(s2);
        assert_eq!(hub.watched_users(), 1, "a's channel must be freed");
        drop(other);
        assert_eq!(hub.watched_users(), 0);
    }

    #[tokio::test]
    async fn resubscribing_after_cleanup_gets_a_working_channel() {
        let hub = Arc::new(HrHub::default());
        drop(hub.subscribe("a"));
        assert_eq!(hub.watched_users(), 0);

        let mut s = hub.subscribe("a");
        hub.publish(hr("a", 99));
        assert_eq!(s.next().await.unwrap().unwrap(), hr("a", 99));
    }

    #[tokio::test]
    async fn a_slow_subscriber_sees_lagged_then_keeps_going() {
        let hub = Arc::new(HrHub::with_capacity(2));
        let mut s = hub.subscribe("a");
        for bpm in 0..5 {
            hub.publish(hr("a", bpm));
        }
        assert!(matches!(
            s.next().await,
            Some(Err(BroadcastStreamRecvError::Lagged(3)))
        ));
        assert_eq!(s.next().await.unwrap().unwrap(), hr("a", 3));
        assert_eq!(s.next().await.unwrap().unwrap(), hr("a", 4));
    }

    #[tokio::test]
    async fn stream_map_removal_releases_the_channel() {
        use tokio_stream::StreamMap;

        let hub = Arc::new(HrHub::default());
        let mut map: StreamMap<String, UserSubscription> = StreamMap::new();
        map.insert("a".into(), hub.subscribe("a"));
        map.insert("b".into(), hub.subscribe("b"));

        hub.publish(hr("b", 61));
        let (key, item) = map.next().await.unwrap();
        assert_eq!(key, "b");
        assert_eq!(item.unwrap(), hr("b", 61));

        map.remove("a");
        assert_eq!(hub.watched_users(), 1);
        drop(map);
        assert_eq!(hub.watched_users(), 0);
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(id) = rx.try_recv() {
            out.push(id);
        }
        out
    }

    #[test]
    fn watch_notifier_fires_on_first_subscribe_and_last_drop_only() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let hub = Arc::new(HrHub::with_watch_notifier(tx));

        let s1 = hub.subscribe("a");
        assert_eq!(drain(&mut rx), ["a"]);
        assert!(hub.is_watched("a"));

        let s2 = hub.subscribe("a");
        drop(s1);
        assert!(drain(&mut rx).is_empty(), "1 → 2 → 1 is not a transition");

        drop(s2);
        assert_eq!(drain(&mut rx), ["a"]);
        assert!(!hub.is_watched("a"));
        assert!(!hub.is_watched("never"));
    }

    #[test]
    fn rapid_resubscribe_leaves_a_watched_state_to_reconcile_to() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let hub = Arc::new(HrHub::with_watch_notifier(tx));

        // 0 → 1 → 0 → 1 before the receiver looks: three edges, and the
        // level it reads for every one of them is the final "watched".
        drop(hub.subscribe("a"));
        let _s = hub.subscribe("a");
        assert_eq!(drain(&mut rx), ["a", "a", "a"]);
        assert!(hub.is_watched("a"));
    }

    #[test]
    fn limiter_caps_per_user_and_releases_on_drop() {
        let limiter = Arc::new(ConnectionLimiter::new(2));
        let p1 = limiter.try_acquire("u").unwrap();
        let p2 = limiter.try_acquire("u").unwrap();
        assert!(limiter.try_acquire("u").is_none(), "third must be refused");
        // Another user's budget is independent.
        let other = limiter.try_acquire("v").unwrap();
        assert_eq!(limiter.in_use("u"), 2);

        drop(p1);
        assert_eq!(limiter.in_use("u"), 1);
        let p3 = limiter.try_acquire("u").expect("a slot was freed");

        drop(p2);
        drop(p3);
        drop(other);
        assert_eq!(limiter.tracked_users(), 0, "no zero entries may linger");
    }

    #[test]
    fn limiter_with_zero_budget_refuses_without_leaking_entries() {
        let limiter = Arc::new(ConnectionLimiter::new(0));
        assert!(limiter.try_acquire("u").is_none());
        assert_eq!(limiter.tracked_users(), 0);
    }
}
