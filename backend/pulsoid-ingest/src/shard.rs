//! Horizontal sharding of pulsoid-ingest by user.
//!
//! `INGEST_SHARD_COUNT` processes (default 1) each own the users for whom
//!
//! ```sql
//! mod(abs(hashtext(user_id)::bigint), shard_count) = shard_index
//! ```
//!
//! holds. That predicate, evaluated **by Postgres**, is the only definition of
//! ownership: every query that decides what this process works on (the
//! worker manager's spawnable-connection queries, the refresher's candidate
//! scan) embeds it through [`in_shard!`], and no Rust code hashes user ids.
//! A second, Rust-side hash would have to match `hashtext` bit for bit
//! (`DefaultHasher` is even seeded per process); any mismatch means a user
//! served twice or by nobody.
//!
//! * `::bigint` before `abs()`: `hashtext` returns `int4`, and
//!   `abs(-2147483648::int4)` is an out-of-range error.
//! * `shard_count = 1`: `mod(x, 1) = 0` for every row, so results are exactly
//!   those of the unsharded queries.
//! * Because every shard asks the same database, the partition is consistent
//!   at any instant even if `hashtext` itself changes (a Postgres major
//!   upgrade may change it). Ownership then moves once, and the periodic
//!   reconcile (60 s) stops and starts workers to match.
//! * Changing `INGEST_SHARD_COUNT` reassigns most users. Roll it out by
//!   restarting every shard; while old and new layouts overlap a user can
//!   briefly have a worker in two processes or none. Duplicated history is
//!   absorbed by idempotent writes; the per-user advisory lock still
//!   serializes token refreshes across processes.

/// SQL boolean expression: the row's `user_id` belongs to the shard given by
/// the two bind placeholders. Expands to a string literal, so it can be
/// spliced into `const` SQL with `concat!`.
///
/// ```ignore
/// const SQL: &str = concat!("SELECT 1 FROM t WHERE ", in_shard!("$1", "$2"));
/// ```
macro_rules! in_shard {
    ($count:literal, $index:literal) => {
        concat!(
            "mod(abs(hashtext(user_id)::bigint), ",
            $count,
            "::bigint) = ",
            $index,
            "::bigint"
        )
    };
}
pub(crate) use in_shard;

/// Which slice of users this process owns. Bind [`Self::count`] and
/// [`Self::index`] to the placeholders given to [`in_shard!`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardConfig {
    count: i64,
    index: i64,
}

impl ShardConfig {
    /// The whole user set: the behaviour of an unsharded deployment.
    #[cfg(test)]
    pub const SINGLE: Self = Self { count: 1, index: 0 };

    /// Read `INGEST_SHARD_COUNT` (default 1) and `INGEST_SHARD_INDEX`.
    /// An unusable value panics: a shard that silently fell back to a default
    /// would serve the wrong users next to the real shards.
    ///
    /// `INGEST_SHARD_INDEX` may be omitted only when the count is 1. With
    /// more shards a missing index is almost always a typo in the variable
    /// name, and defaulting it to 0 would start two shard-0 processes and
    /// leave the users of the intended shard silently without a worker.
    pub fn from_env() -> Self {
        let count = std::env::var("INGEST_SHARD_COUNT").ok();
        let index = std::env::var("INGEST_SHARD_INDEX").ok();
        Self::parse(count.as_deref(), index.as_deref()).unwrap_or_else(|e| panic!("{e}"))
    }

    fn parse(count: Option<&str>, index: Option<&str>) -> Result<Self, String> {
        let count = match count {
            None => 1,
            Some(raw) => match raw.trim().parse::<i64>() {
                Ok(n) if n >= 1 => n,
                _ => {
                    return Err(format!(
                        "INGEST_SHARD_COUNT must be an integer >= 1, got {raw:?}"
                    ));
                }
            },
        };
        let index = match index {
            None if count == 1 => 0,
            None => {
                return Err(format!(
                    "INGEST_SHARD_INDEX must be set when INGEST_SHARD_COUNT={count} \
                     (an integer in 0..{count})"
                ));
            }
            Some(raw) => match raw.trim().parse::<i64>() {
                Ok(i) if (0..count).contains(&i) => i,
                _ => {
                    return Err(format!(
                        "INGEST_SHARD_INDEX must be an integer in 0..{count} \
                         (INGEST_SHARD_COUNT={count}), got {raw:?}"
                    ));
                }
            },
        };
        Ok(Self { count, index })
    }

    pub fn count(&self) -> i64 {
        self.count
    }

    pub fn index(&self) -> i64 {
        self.index
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_a_single_shard() {
        assert_eq!(ShardConfig::parse(None, None), Ok(ShardConfig::SINGLE));
    }

    #[test]
    fn accepts_every_index_below_count() {
        for i in 0..4 {
            let c = ShardConfig::parse(Some("4"), Some(&i.to_string())).unwrap();
            assert_eq!((c.count(), c.index()), (4, i));
        }
        let c = ShardConfig::parse(Some(" 3 "), Some(" 2 ")).unwrap();
        assert_eq!((c.count(), c.index()), (3, 2));
    }

    #[test]
    fn index_defaults_to_zero_only_for_a_single_shard() {
        assert_eq!(ShardConfig::parse(Some("1"), None), Ok(ShardConfig::SINGLE));
        assert_eq!(ShardConfig::parse(None, Some("0")), Ok(ShardConfig::SINGLE));
    }

    #[test]
    fn index_is_required_with_more_than_one_shard() {
        for count in ["2", "8"] {
            let e = ShardConfig::parse(Some(count), None).unwrap_err();
            assert!(e.contains("INGEST_SHARD_INDEX must be set"), "{count}: {e}");
        }
    }

    #[test]
    fn rejects_bad_counts() {
        for bad in ["0", "-1", "", "x", "1.5"] {
            let e = ShardConfig::parse(Some(bad), None).unwrap_err();
            assert!(e.contains("INGEST_SHARD_COUNT"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn rejects_out_of_range_or_malformed_indexes() {
        for (count, bad) in [
            (None, "1"),
            (Some("2"), "2"),
            (Some("2"), "-1"),
            (Some("2"), "a"),
        ] {
            let e = ShardConfig::parse(count, Some(bad)).unwrap_err();
            assert!(e.contains("INGEST_SHARD_INDEX"), "{count:?}/{bad:?}: {e}");
        }
    }

    /// Runs only when `DATABASE_URL` points at a migrated database; inserts
    /// and removes its own users and connections.
    ///
    /// The real queries must split users into disjoint shards that together
    /// cover everyone, with `count = 1` returning exactly the unsharded set.
    #[tokio::test]
    async fn queries_partition_users_across_shards() {
        use std::collections::BTreeSet;

        let url = match std::env::var("DATABASE_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                eprintln!("SKIP: DATABASE_URL is not set.");
                return;
            }
        };
        let db = sqlx::PgPool::connect(&url).await.unwrap();

        // `abs()` on the int4 minimum would raise; the cast must come first.
        let m: i64 = sqlx::query_scalar("SELECT abs((-2147483648)::int4::bigint)")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(m, 2_147_483_648);

        // 40 users with OAuth connections due for refresh, so both the worker
        // and the refresher queries see them.
        let ids: Vec<String> = sqlx::query_scalar(
            "INSERT INTO users (display_name)
             SELECT 'shard test ' || g FROM generate_series(1, 40) g
             RETURNING id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO pulsoid_connections
                 (user_id, source, access_token, refresh_token, token_expires_at, connection_state)
             SELECT u, 'oauth', '\\x00', '\\x00', now(), 'pending' FROM unnest($1::text[]) u",
        )
        .bind(&ids)
        .execute(&db)
        .await
        .unwrap();
        let ours: BTreeSet<String> = ids.iter().cloned().collect();

        async fn spawnable(db: &sqlx::PgPool, s: ShardConfig) -> Vec<String> {
            sqlx::query_as::<_, (String, i32)>(crate::worker_manager::SPAWNABLE_CONNECTIONS_SQL)
                .bind(s.count())
                .bind(s.index())
                .fetch_all(db)
                .await
                .unwrap()
                .into_iter()
                .map(|(u, _)| u)
                .collect()
        }
        async fn candidates(db: &sqlx::PgPool, s: ShardConfig) -> Vec<String> {
            sqlx::query_as::<_, (String, i32)>(crate::refresher::scanner::CANDIDATES_SQL)
                .bind(300.0_f64)
                .bind(s.count())
                .bind(s.index())
                .fetch_all(db)
                .await
                .unwrap()
                .into_iter()
                .map(|(u, _)| u)
                .collect()
        }
        async fn owns(db: &sqlx::PgPool, s: ShardConfig, user: &str) -> bool {
            sqlx::query_scalar::<_, i32>(crate::worker_manager::SPAWNABLE_USER_SQL)
                .bind(user)
                .bind(s.count())
                .bind(s.index())
                .fetch_optional(db)
                .await
                .unwrap()
                .is_some()
        }
        let only_ours = |v: Vec<String>| -> BTreeSet<String> {
            v.into_iter().filter(|u| ours.contains(u)).collect()
        };

        // count = 1: everything, same as without the predicate.
        assert_eq!(only_ours(spawnable(&db, ShardConfig::SINGLE).await), ours);
        assert_eq!(only_ours(candidates(&db, ShardConfig::SINGLE).await), ours);

        for count in [2_i64, 3, 7] {
            let mut seen_spawnable = BTreeSet::new();
            let mut seen_candidates = BTreeSet::new();
            for index in 0..count {
                let s = ShardConfig { count, index };
                let sp = only_ours(spawnable(&db, s).await);
                let ca = only_ours(candidates(&db, s).await);
                assert_eq!(sp, ca, "workers and refresher must agree on ownership");
                for u in &ours {
                    assert_eq!(owns(&db, s, u).await, sp.contains(u), "single-user query");
                }
                assert!(seen_spawnable.is_disjoint(&sp), "a user in two shards");
                seen_spawnable.extend(sp);
                seen_candidates.extend(ca);
            }
            assert_eq!(
                seen_spawnable, ours,
                "every user in some shard (count {count})"
            );
            assert_eq!(seen_candidates, ours);
        }

        sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(&ids)
            .execute(&db)
            .await
            .unwrap();
    }

    #[test]
    fn predicate_is_the_documented_expression() {
        assert_eq!(
            in_shard!("$2", "$3"),
            "mod(abs(hashtext(user_id)::bigint), $2::bigint) = $3::bigint"
        );
    }
}
