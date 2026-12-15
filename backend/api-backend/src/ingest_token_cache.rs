//! Process-local cache of valid ingest tokens.
//!
//! A self-hosted client posts every few seconds, and each request used to look
//! its token up in `ingest_tokens`. Tokens almost never change, so a valid
//! lookup is remembered here for [`INGEST_TOKEN_CACHE_TTL`] and the request
//! goes through without touching the database.
//!
//! * **Only valid tokens are cached.** Unknown, revoked and expired tokens
//!   always go to the database, so guessing cannot fill the cache and the
//!   failure metric keeps telling the reasons apart.
//! * **Expiry** is checked on every hit against the cached `expires_at`.
//! * **Revocation** through this process ([`IngestTokenCache::invalidate`])
//!   takes effect at once, including against a lookup that was already in
//!   flight (see [`Lookup::Miss`]'s generation). Revocation through another
//!   api-backend instance is seen here within [`INGEST_TOKEN_CACHE_TTL`].
//! * **`last_used_at`** is still bumped at most every
//!   [`LAST_USED_BUMP_INTERVAL`]; the cache only remembers when, so a hit that
//!   is not due for a bump costs no query at all.
//! * **Bounded** at [`INGEST_TOKEN_CACHE_CAPACITY`] entries: when full, entries
//!   past their TTL are dropped, and if that frees nothing the new token is
//!   simply not cached.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// How long a validated token is trusted without asking the database. Also
/// the worst-case delay for a revocation made through another api-backend
/// instance.
pub const INGEST_TOKEN_CACHE_TTL: Duration = Duration::from_secs(30);

/// Upper bound on cached tokens. Each user has at most 10 live tokens; this is
/// room for a thousand busy users at well under a few MiB.
pub const INGEST_TOKEN_CACHE_CAPACITY: usize = 10_000;

/// Minimum spacing of `last_used_at` writes for one token. Matches the
/// condition in the UPDATE, which is what actually guarantees it across
/// instances.
pub const LAST_USED_BUMP_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// What a valid token resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedToken {
    pub token_id: String,
    pub user_id: String,
    /// Unix seconds; `None` = never expires.
    pub expires_at: Option<i64>,
}

impl CachedToken {
    fn expired(&self, now_unix: i64) -> bool {
        // Same as the SQL: `expires_at <= now()` is expired.
        self.expires_at.is_some_and(|e| e <= now_unix)
    }
}

/// Result of [`IngestTokenCache::get`].
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Valid and fresh. `bump_last_used` is set at most once per
    /// [`LAST_USED_BUMP_INTERVAL`] per token, on the hit that should write it.
    Hit {
        token: CachedToken,
        bump_last_used: bool,
    },
    /// Ask the database. Pass `generation` back to
    /// [`IngestTokenCache::insert`]: an invalidation that happens while the
    /// query runs makes that insert a no-op, so a token revoked mid-lookup is
    /// never cached as valid.
    Miss { generation: u64 },
}

struct Entry {
    token: CachedToken,
    cached_at: Instant,
    /// When `last_used_at` was last known to be written.
    last_used_at: Instant,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    /// Bumped by every invalidation.
    generation: u64,
}

pub struct IngestTokenCache {
    inner: Mutex<Inner>,
    ttl: Duration,
    capacity: usize,
}

impl Default for IngestTokenCache {
    fn default() -> Self {
        Self::new(INGEST_TOKEN_CACHE_TTL, INGEST_TOKEN_CACHE_CAPACITY)
    }
}

impl IngestTokenCache {
    pub fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            ttl,
            capacity,
        }
    }

    /// Look up a token by its SHA-256 hex digest.
    pub fn get(&self, token_hash: &str, now_unix: i64) -> Lookup {
        let now = Instant::now();
        let mut inner = self.lock();
        let usable = inner.entries.get(token_hash).is_some_and(|e| {
            now.duration_since(e.cached_at) < self.ttl && !e.token.expired(now_unix)
        });
        if !usable {
            // Stale or expired: forget it, the database decides again.
            inner.entries.remove(token_hash);
            let generation = inner.generation;
            drop(inner);
            metrics::counter!("ingest_token_cache_total", "result" => "miss").increment(1);
            return Lookup::Miss { generation };
        }
        let entry = inner.entries.get_mut(token_hash).expect("checked above");
        // Claimed under the lock, so concurrent hits do not all write.
        let bump_last_used = now.duration_since(entry.last_used_at) >= LAST_USED_BUMP_INTERVAL;
        if bump_last_used {
            entry.last_used_at = now;
        }
        let token = entry.token.clone();
        drop(inner);
        metrics::counter!("ingest_token_cache_total", "result" => "hit").increment(1);
        Lookup::Hit {
            token,
            bump_last_used,
        }
    }

    /// Remember a token the database just found valid.
    ///
    /// `last_used_age` is how long ago its `last_used_at` was (after any
    /// write this request made); `None` if it has never been written.
    pub fn insert(
        &self,
        token_hash: &str,
        token: CachedToken,
        generation: u64,
        last_used_age: Option<Duration>,
    ) {
        let now = Instant::now();
        let mut inner = self.lock();
        if inner.generation != generation {
            return;
        }
        if !inner.entries.contains_key(token_hash) && inner.entries.len() >= self.capacity {
            let ttl = self.ttl;
            inner
                .entries
                .retain(|_, e| now.duration_since(e.cached_at) < ttl);
            if inner.entries.len() >= self.capacity {
                return;
            }
        }
        // Never written: due on the next hit.
        let last_used_at = last_used_age
            .and_then(|age| now.checked_sub(age))
            .unwrap_or_else(|| now.checked_sub(LAST_USED_BUMP_INTERVAL).unwrap_or(now));
        inner.entries.insert(
            token_hash.to_owned(),
            Entry {
                token,
                cached_at: now,
                last_used_at,
            },
        );
    }

    /// Forget token `token_id` at once (it was just revoked), and void every
    /// lookup still in flight.
    pub fn invalidate(&self, token_id: &str) {
        let mut inner = self.lock();
        inner.generation = inner.generation.wrapping_add(1);
        inner.entries.retain(|_, e| e.token.token_id != token_id);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().entries.len()
    }

    // A panic under this lock cannot leave the map inconsistent (every
    // critical section is a single map operation), so recover from poisoning.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn tok(id: &str, expires_at: Option<i64>) -> CachedToken {
        CachedToken {
            token_id: id.into(),
            user_id: format!("user-{id}"),
            expires_at,
        }
    }

    fn generation(c: &IngestTokenCache, hash: &str) -> u64 {
        match c.get(hash, NOW) {
            Lookup::Miss { generation } => generation,
            hit => panic!("expected a miss, got {hit:?}"),
        }
    }

    fn just_used() -> Option<Duration> {
        Some(Duration::ZERO)
    }

    #[tokio::test(start_paused = true)]
    async fn a_valid_token_is_served_from_memory_until_its_ttl() {
        let c = IngestTokenCache::default();
        let g = generation(&c, "h");
        c.insert("h", tok("t1", None), g, just_used());

        assert_eq!(
            c.get("h", NOW),
            Lookup::Hit {
                token: tok("t1", None),
                bump_last_used: false
            }
        );
        tokio::time::advance(INGEST_TOKEN_CACHE_TTL - Duration::from_millis(1)).await;
        assert!(matches!(c.get("h", NOW), Lookup::Hit { .. }));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(c.get("h", NOW), Lookup::Miss { .. }));
        assert_eq!(c.len(), 0, "a stale entry is dropped on the miss");
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_token_is_never_a_hit() {
        let c = IngestTokenCache::default();
        let g = generation(&c, "h");
        c.insert("h", tok("t1", Some(NOW + 1)), g, just_used());
        assert!(matches!(c.get("h", NOW), Lookup::Hit { .. }));
        assert!(matches!(c.get("h", NOW + 1), Lookup::Miss { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn invalidation_removes_the_token_at_once() {
        let c = IngestTokenCache::default();
        let g = generation(&c, "h");
        c.insert("h", tok("t1", None), g, just_used());
        let g = generation(&c, "other");
        c.insert("other", tok("t2", None), g, just_used());

        c.invalidate("t1");
        assert!(matches!(c.get("h", NOW), Lookup::Miss { .. }));
        assert!(
            matches!(c.get("other", NOW), Lookup::Hit { .. }),
            "other tokens are untouched"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_in_flight_during_a_revocation_is_not_cached() {
        let c = IngestTokenCache::default();
        // Request reads the row (still valid)...
        let g = generation(&c, "h");
        // ...the token is revoked and invalidated meanwhile...
        c.invalidate("t1");
        // ...and the stale "valid" answer arrives afterwards.
        c.insert("h", tok("t1", None), g, just_used());
        assert!(matches!(c.get("h", NOW), Lookup::Miss { .. }));
        assert_eq!(c.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn last_used_is_bumped_once_per_interval() {
        let c = IngestTokenCache::new(Duration::from_secs(3600), 10);
        let g = generation(&c, "h");
        // Written 4 minutes ago: due in one more minute.
        c.insert("h", tok("t1", None), g, Some(Duration::from_secs(240)));

        let bump = |c: &IngestTokenCache| match c.get("h", NOW) {
            Lookup::Hit { bump_last_used, .. } => bump_last_used,
            miss => panic!("{miss:?}"),
        };
        assert!(!bump(&c));
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(bump(&c), "due now");
        assert!(!bump(&c), "only one hit gets to write");
        tokio::time::advance(LAST_USED_BUMP_INTERVAL - Duration::from_secs(1)).await;
        assert!(!bump(&c));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(bump(&c));
    }

    #[tokio::test(start_paused = true)]
    async fn a_never_used_token_is_bumped_on_the_first_hit() {
        let c = IngestTokenCache::default();
        let g = generation(&c, "h");
        c.insert("h", tok("t1", None), g, None);
        assert!(matches!(
            c.get("h", NOW),
            Lookup::Hit {
                bump_last_used: true,
                ..
            }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_is_respected_and_stale_entries_make_room() {
        let c = IngestTokenCache::new(Duration::from_secs(30), 2);
        for h in ["a", "b"] {
            let g = generation(&c, h);
            c.insert(h, tok(h, None), g, just_used());
        }
        let g = generation(&c, "c");
        c.insert("c", tok("c", None), g, just_used());
        assert_eq!(c.len(), 2, "full of fresh entries: not cached");
        assert!(matches!(c.get("c", NOW), Lookup::Miss { .. }));

        tokio::time::advance(Duration::from_secs(30)).await;
        let g = generation(&c, "c");
        c.insert("c", tok("c", None), g, just_used());
        assert_eq!(c.len(), 1, "expired entries were dropped to make room");
        assert!(matches!(c.get("c", NOW), Lookup::Hit { .. }));
    }
}
