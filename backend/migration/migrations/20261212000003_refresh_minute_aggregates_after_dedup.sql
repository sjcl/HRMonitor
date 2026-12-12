-- no-transaction
-- The dedup above deleted raw rows from minutes heart_rate_1m had already
-- materialized, possibly far outside the refresh policy's 25-hour window. The
-- deletes are in the invalidation log; this re-materializes them over the
-- whole history so daily-stats / minute-stats match the raw table again.
-- Only invalidated buckets are recomputed: with no duplicates this is a no-op
-- (milliseconds). Compressed aggregate chunks are handled by TimescaleDB.
-- Separate file because refresh_continuous_aggregate cannot run inside a
-- transaction block.
CALL refresh_continuous_aggregate('heart_rate_1m', NULL, now() - INTERVAL '1 minute');
