//! Proactive Pulsoid OAuth token refresh, run inside pulsoid-ingest.
//!
//! Scans `pulsoid_connections` every [`SCAN_INTERVAL_SECS`] seconds and
//! refreshes any row whose `token_expires_at` is within
//! [`refresh::REFRESH_SAFETY_MARGIN_SECS`] of expiring. Within each scan pass,
//! up to `concurrency` refreshes run in parallel via `FuturesUnordered`.
//! Per-user exclusivity is guaranteed by a Postgres advisory lock inside each
//! `refresh_if_expiring` call, so a brief double-start during a redeploy is
//! safe.
//!
//! A successful refresh bumps `revision` and publishes
//! `pulsoid.connection.changed` over NATS; the subscriber in `main.rs` then
//! swaps the worker, exactly as it does for changes made by api-backend.
//!
//! **Scan-level serialization is still required.** [`run`] awaits each scan
//! pass to completion before sleeping and starting the next one. Never wrap
//! `scan_and_refresh_once` in `tokio::spawn` or `tokio::interval` — if a tick
//! fires before the previous scan finishes, two passes could feed the same
//! user into `FuturesUnordered` concurrently, wasting an advisory lock
//! round-trip and a DB connection for the contended duplicate.

mod refresh;
pub(crate) mod scanner;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::pulsoid_oauth::PulsoidOAuthConfig;
use common::token_encryption::TokenEncryption;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

pub use refresh::REFRESH_SAFETY_MARGIN_SECS;

/// Scan cadence. Must stay well below `REFRESH_SAFETY_MARGIN_SECS` so that a
/// row that barely missed one scan cycle still gets picked up with plenty of
/// headroom on the next one.
const SCAN_INTERVAL_SECS: u64 = 60;

const _: () = assert!(
    (SCAN_INTERVAL_SECS as i64) * 2 < REFRESH_SAFETY_MARGIN_SECS,
    "scan interval must leave room for a missed cycle inside the safety margin"
);

/// Run the scan loop until `shutdown` is cancelled.
///
/// On cancellation the current pass stops feeding new candidates but drains
/// every refresh already in flight (see `scanner` for why dropping one would
/// leave its row stuck in `pending`), then returns.
pub async fn run(
    db: PgPool,
    nats: async_nats::Client,
    encryption: Arc<TokenEncryption>,
    oauth: PulsoidOAuthConfig,
    shutdown: CancellationToken,
    concurrency: usize,
    shard: crate::shard::ShardConfig,
) {
    // Export the counter from the first scrape instead of only after the
    // first refresh, so dashboards and alerts see a 0 rather than no series.
    for outcome in [
        refresh::RefreshOutcome::Refreshed,
        refresh::RefreshOutcome::Skipped,
        refresh::RefreshOutcome::TerminalFailure,
        refresh::RefreshOutcome::TransientFailure,
    ] {
        metrics::counter!("pulsoid_token_refreshes_total", "outcome" => outcome.as_label())
            .increment(0);
    }

    tracing::info!(
        scan_interval_secs = SCAN_INTERVAL_SECS,
        safety_margin_secs = REFRESH_SAFETY_MARGIN_SECS,
        refresh_concurrency = concurrency,
        "Token refresher starting scan loop"
    );

    let scan_interval = Duration::from_secs(SCAN_INTERVAL_SECS);
    loop {
        // IMPORTANT: await the full scan before deciding how long to wait.
        // Serial await-then-(maybe-)sleep makes scan-level overlap
        // structurally impossible. (Intra-scan parallelism is intentional and
        // handled by `FuturesUnordered` inside the scanner.)
        //
        // `SCAN_INTERVAL_SECS` is a *target cadence*, not an added delay.
        // After a fast pass we sleep the remainder of the window; after a
        // pass that ran close to (or over) the window we start the next scan
        // immediately. This closes a blind spot where a long pass combined
        // with a fixed 60s post-sleep could leave rows whose
        // `token_expires_at` fell just outside the initial
        // `<= now() + 300s` cutoff unrefreshed until after they had already
        // expired.
        let loop_start = Instant::now();
        let interrupted = scanner::scan_and_refresh_once(
            &db,
            &nats,
            &encryption,
            &oauth,
            &shutdown,
            concurrency,
            shard,
        )
        .await;
        if interrupted {
            break;
        }
        let remaining = scan_interval.saturating_sub(loop_start.elapsed());
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(remaining) => {}
        }
    }

    tracing::info!("Token refresher stopped");
}
