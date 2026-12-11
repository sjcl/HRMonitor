-- =============================================================================
-- TimescaleDB policies: compress chunks older than 7 days
--   heart_rate_records (raw samples) and heart_rate_1m (minute aggregate)
-- =============================================================================
--
-- Columnstore is TimescaleDB's current name for native compression
-- (`timescaledb.compress` / add_compression_policy are the deprecated aliases).
--
-- segmentby user_id: every read filters on a single user_id (or a group's
--   member list) and a time range, so each compressed segment holds one user's
--   rows and a query only decompresses the users it asks for.
-- orderby recorded_at DESC: matches idx_hr_user_time and the range scans in the
--   heart-rate handlers, and keeps per-segment min/max metadata tight so time
--   filters can skip whole batches.
--
-- 7 days: chunks are 1 day wide (initial_schema), so the newest week stays
-- uncompressed for the hot paths: live ingest, the period queries (<= 24h),
-- ws-gateway's 6h latest_bpm warm-up and the heart_rate_1m refresh window
-- (5 min). Older days are only read via by-date / daily-stats queries.
--
-- Ingest only INSERTs with recorded_at close to now. A late row for an old day
-- would still work, since TimescaleDB accepts DML into compressed chunks.

ALTER TABLE heart_rate_records SET (
    timescaledb.enable_columnstore = true,
    timescaledb.segmentby = 'user_id',
    timescaledb.orderby = 'recorded_at DESC'
);

CALL add_columnstore_policy(
    'heart_rate_records',
    after => INTERVAL '7 days',
    if_not_exists => true
);

-- -----------------------------------------------------------------------------
-- heart_rate_1m (continuous aggregate)
-- -----------------------------------------------------------------------------
--
-- One row per user per minute, kept forever, read by the minute-stats
-- endpoints with user_id + bucket range filters: same layout as the raw table.
--
-- 7 days is far outside the refresh policy's window (start_offset 5 minutes),
-- so a refresh never has to rewrite a compressed chunk. The view's chunks are
-- 10 days wide (TimescaleDB's default: 10x the raw chunk interval), so a chunk
-- is compressed once its whole range is older than 7 days. Real-time
-- aggregation (materialized_only = false) only reads past the watermark, which
-- is always in the newest, uncompressed chunk.

ALTER MATERIALIZED VIEW heart_rate_1m SET (
    timescaledb.enable_columnstore = true,
    timescaledb.segmentby = 'user_id',
    timescaledb.orderby = 'bucket DESC'
);

CALL add_columnstore_policy(
    'heart_rate_1m',
    after => INTERVAL '7 days',
    if_not_exists => true
);
