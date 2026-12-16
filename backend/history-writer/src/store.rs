//! Where history rows are written. A trait so failure handling can be tested
//! against a store that fails on demand; production is [`PgStore`].

use std::future::Future;

use common::history::HistoryRow;
use common::ingest::insert_samples_multi;
use sqlx::PgPool;

pub trait RowStore: Clone + Send + Sync + 'static {
    /// Upsert `rows` in one statement (`common::ingest::insert_samples_multi`).
    fn insert(&self, rows: &[HistoryRow]) -> impl Future<Output = Result<u64, sqlx::Error>> + Send;

    /// Re-materialize `heart_rate_1m` over `[from, to)` (unix seconds,
    /// minute-aligned) for rows older than the refresh policy reaches.
    fn refresh_aggregate(
        &self,
        from: i64,
        to: i64,
    ) -> impl Future<Output = Result<(), sqlx::Error>> + Send;

    /// Cheap reachability check used while backing off, so a database outage
    /// does not turn into a fetch / NAK / re-delivery loop.
    fn ping(&self) -> impl Future<Output = Result<(), sqlx::Error>> + Send;
}

#[derive(Clone)]
pub struct PgStore(pub PgPool);

impl RowStore for PgStore {
    async fn insert(&self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        insert_samples_multi(&self.0, rows).await
    }

    async fn refresh_aggregate(&self, from: i64, to: i64) -> Result<(), sqlx::Error> {
        // Outside a transaction (the pool runs it in autocommit), as
        // refresh_continuous_aggregate requires. Only invalidated buckets in
        // the range are recomputed.
        sqlx::query(
            "CALL refresh_continuous_aggregate('heart_rate_1m', to_timestamp($1), to_timestamp($2))",
        )
        .bind(from)
        .bind(to)
        .execute(&self.0)
        .await
        .map(|_| ())
    }

    async fn ping(&self) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1").execute(&self.0).await.map(|_| ())
    }
}
