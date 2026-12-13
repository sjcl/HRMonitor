//! One NATS subscription to `hr.received.<user_id>` per watched user.
//!
//! [`HrHub`] knows which users are watched, but it learns it in synchronous
//! code: [`crate::hub::UserSubscription`]'s `Drop`, under a `std` lock. NATS
//! subscribe / unsubscribe are async. Firing them straight from there would
//! race: for `0 → 1 → 0 → 1` the stale unsubscribe of the first round can
//! land after the subscribe of the second and leave a watched user deaf.
//!
//! So the hub only sends the user id of each transition down an unbounded
//! channel, and this single task owns every subscription. For each event it
//! re-reads the *current* level with [`HrHub::is_watched`] and makes the set of
//! running subscriptions match it: start one if watched and missing, cancel it
//! if unwatched and present, otherwise nothing. Because it is level-triggered
//! and the only writer, event order, duplicates and bursts cannot leave it
//! wrong — the last event for a user is always sent after the last change.
//!
//! A per-user subscription is a [`crate::run_nats_subscriber`] loop (resubscribe
//! with exponential backoff), so a NATS reconnect is survived exactly as the
//! old single `hr.received` subscription survived it. Cancelling its token
//! drops the `Subscriber`, which sends `UNSUB`; a later subscribe for the same
//! user is a new subscription with its own id, so the two cannot interfere.
//!
//! Between a user becoming watched and their `SUB` reaching the server, an
//! update can be missed. That is harmless: a socket starts from the Redis
//! snapshot and self-heals from it every 10 s.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::hub::HrHub;

/// A running per-user subscription.
struct Running {
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

/// Owns the per-user subscriptions; see the module docs.
///
/// `spawn_subscription(user_id, cancel)` starts the subscription task for one
/// user. It must stop promptly once `cancel` is cancelled. Injected so the
/// reconciliation can be tested without a NATS server.
pub struct HrSubscriptionManager<S> {
    hub: Arc<HrHub>,
    spawn_subscription: S,
    running: HashMap<String, Running>,
}

impl<S> HrSubscriptionManager<S>
where
    S: FnMut(String, CancellationToken) -> JoinHandle<()>,
{
    pub fn new(hub: Arc<HrHub>, spawn_subscription: S) -> Self {
        Self {
            hub,
            spawn_subscription,
            running: HashMap::new(),
        }
    }

    /// Process watch notifications until `shutdown`, then cancel every
    /// subscription and wait for them to end.
    pub async fn run(
        mut self,
        mut watch_events: mpsc::UnboundedReceiver<String>,
        shutdown: CancellationToken,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                event = watch_events.recv() => match event {
                    Some(user_id) => self.reconcile(&user_id, &shutdown),
                    // The hub (the only sender) is gone: nothing will change
                    // any more. Keep what runs until shutdown.
                    None => {
                        shutdown.cancelled().await;
                        break;
                    }
                },
            }
        }
        for (_, r) in self.running.drain() {
            r.cancel.cancel();
            let _ = r.task.await;
        }
        report_subscriptions(0);
    }

    /// Make `user_id`'s subscription match whether the hub says it is watched.
    fn reconcile(&mut self, user_id: &str, shutdown: &CancellationToken) {
        // A subscription whose task ended on its own (it only returns on
        // cancellation, but a panic ends it too) is as good as none.
        if self
            .running
            .get(user_id)
            .is_some_and(|r| r.task.is_finished())
        {
            self.running.remove(user_id);
        }

        let watched = self.hub.is_watched(user_id);
        match (watched, self.running.contains_key(user_id)) {
            (true, false) => {
                // A child of the process-wide token, so shutdown reaches every
                // subscription even before this loop gets to it.
                let cancel = shutdown.child_token();
                let task = (self.spawn_subscription)(user_id.to_owned(), cancel.clone());
                self.running
                    .insert(user_id.to_owned(), Running { cancel, task });
            }
            (false, true) => {
                if let Some(r) = self.running.remove(user_id) {
                    // Not awaited: the task drops its Subscriber (UNSUB) on
                    // its own, and a re-watch meanwhile starts a fresh one.
                    r.cancel.cancel();
                }
            }
            _ => return,
        }
        report_subscriptions(self.running.len());
    }

    #[cfg(test)]
    fn running_users(&self) -> Vec<String> {
        let mut v: Vec<_> = self.running.keys().cloned().collect();
        v.sort();
        v
    }
}

/// `ws_nats_hr_subscriptions`: per-user `hr.received.<user_id>` subscriptions
/// currently held. Tracks `ws_hub_watched_users` up to the reconcile delay.
fn report_subscriptions(n: usize) {
    metrics::gauge!("ws_nats_hr_subscriptions").set(n as f64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records starts and, per started task, whether it has been cancelled.
    #[derive(Default, Clone)]
    struct Spawned(Arc<Mutex<Vec<(String, CancellationToken)>>>);

    impl Spawned {
        fn spawner(&self) -> impl FnMut(String, CancellationToken) -> JoinHandle<()> + use<> {
            let log = self.0.clone();
            move |user_id, cancel: CancellationToken| {
                log.lock().unwrap().push((user_id, cancel.clone()));
                tokio::spawn(async move { cancel.cancelled().await })
            }
        }

        /// `(user_id, cancelled)` for every start, in order.
        fn starts(&self) -> Vec<(String, bool)> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(u, c)| (u.clone(), c.is_cancelled()))
                .collect()
        }
    }

    type TestSpawner = Box<dyn FnMut(String, CancellationToken) -> JoinHandle<()> + Send>;
    type TestManager = HrSubscriptionManager<TestSpawner>;

    fn setup() -> (
        Arc<HrHub>,
        mpsc::UnboundedReceiver<String>,
        Spawned,
        TestManager,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let hub = Arc::new(HrHub::with_watch_notifier(tx));
        let spawned = Spawned::default();
        let mgr: TestManager = HrSubscriptionManager::new(hub.clone(), Box::new(spawned.spawner()));
        (hub, rx, spawned, mgr)
    }

    fn pump(
        mgr: &mut TestManager,
        rx: &mut mpsc::UnboundedReceiver<String>,
        shutdown: &CancellationToken,
    ) {
        while let Ok(id) = rx.try_recv() {
            mgr.reconcile(&id, shutdown);
        }
    }

    #[tokio::test]
    async fn subscribes_on_first_watcher_and_cancels_after_the_last() {
        let (hub, mut rx, spawned, mut mgr) = setup();
        let shutdown = CancellationToken::new();

        let a1 = hub.subscribe("a");
        let a2 = hub.subscribe("a");
        let b = hub.subscribe("b");
        pump(&mut mgr, &mut rx, &shutdown);
        assert_eq!(mgr.running_users(), ["a", "b"]);

        drop(a1);
        pump(&mut mgr, &mut rx, &shutdown);
        assert_eq!(mgr.running_users(), ["a", "b"], "a is still watched");

        drop(a2);
        pump(&mut mgr, &mut rx, &shutdown);
        assert_eq!(mgr.running_users(), ["b"]);
        assert_eq!(
            spawned.starts(),
            [("a".to_owned(), true), ("b".to_owned(), false)]
        );
        drop(b);
    }

    /// The race this design exists for: `0 → 1 → 0 → 1` queued before the
    /// manager runs must end with exactly one live subscription, not with a
    /// late unsubscribe undoing the re-subscribe.
    #[tokio::test]
    async fn rapid_unwatch_rewatch_ends_subscribed_once() {
        let (hub, mut rx, spawned, mut mgr) = setup();
        let shutdown = CancellationToken::new();

        drop(hub.subscribe("a"));
        let _a = hub.subscribe("a");
        pump(&mut mgr, &mut rx, &shutdown);

        assert_eq!(mgr.running_users(), ["a"]);
        assert_eq!(spawned.starts(), [("a".to_owned(), false)]);
    }

    /// Interleaved with the manager: each round is unsubscribed and replaced
    /// by a fresh subscription, and only the newest one stays live.
    #[tokio::test]
    async fn rewatch_after_processed_unwatch_starts_a_fresh_subscription() {
        let (hub, mut rx, spawned, mut mgr) = setup();
        let shutdown = CancellationToken::new();

        let a = hub.subscribe("a");
        pump(&mut mgr, &mut rx, &shutdown);
        drop(a);
        pump(&mut mgr, &mut rx, &shutdown);
        let _a = hub.subscribe("a");
        pump(&mut mgr, &mut rx, &shutdown);

        assert_eq!(mgr.running_users(), ["a"]);
        assert_eq!(
            spawned.starts(),
            [("a".to_owned(), true), ("a".to_owned(), false)]
        );
    }

    #[tokio::test]
    async fn unwatched_by_the_time_the_event_is_read_starts_nothing() {
        let (hub, mut rx, spawned, mut mgr) = setup();
        let shutdown = CancellationToken::new();

        drop(hub.subscribe("a"));
        pump(&mut mgr, &mut rx, &shutdown);

        assert!(mgr.running_users().is_empty());
        assert!(spawned.starts().is_empty());
    }

    #[tokio::test]
    async fn a_dead_subscription_task_is_restarted_on_the_next_event() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let hub = Arc::new(HrHub::with_watch_notifier(tx));
        let starts = Arc::new(AtomicUsize::new(0));
        let mut mgr: TestManager = HrSubscriptionManager::new(
            hub.clone(),
            Box::new({
                let starts = starts.clone();
                move |_user, _cancel| {
                    starts.fetch_add(1, Ordering::SeqCst);
                    // Ends at once, as a panicked task would.
                    tokio::spawn(async {})
                }
            }),
        );
        let shutdown = CancellationToken::new();

        let _a1 = hub.subscribe("a");
        pump(&mut mgr, &mut rx, &shutdown);
        while !mgr.running["a"].task.is_finished() {
            tokio::task::yield_now().await;
        }
        // The next event for the user (any edge) finds the task dead and
        // starts a new one, since the user is still watched.
        mgr.reconcile("a", &shutdown);
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        assert_eq!(mgr.running_users(), ["a"]);
    }

    #[tokio::test]
    async fn shutdown_cancels_and_joins_every_subscription() {
        let (hub, rx, spawned, mgr) = setup();
        let shutdown = CancellationToken::new();
        let _a = hub.subscribe("a");
        let _b = hub.subscribe("b");

        let run = tokio::spawn(mgr.run(rx, shutdown.clone()));
        // Let the manager consume both events.
        while spawned.starts().len() < 2 {
            tokio::task::yield_now().await;
        }
        shutdown.cancel();
        run.await.unwrap();

        assert!(spawned.starts().iter().all(|(_, cancelled)| *cancelled));
    }
}
