-- =============================================================================
-- heart_rate_1m: widen the refresh window to cover back-filled samples
-- =============================================================================
--
-- daily-stats now reads heart_rate_1m instead of the raw table, so the
-- aggregate must see every row the raw table has.
--
-- The original policy (start_offset 5 minutes) only re-materializes the last
-- five minutes. A row inserted further back than that, into a bucket that is
-- already materialized, is recorded in the invalidation log but never
-- processed, so the aggregate keeps the old value for that minute forever.
-- Real-time aggregation does not help: it only covers buckets past the
-- watermark. Late rows do happen:
--   * POST /api/ingest/heart-rates accepts samples up to 24 hours old
--     (MAX_SAMPLE_AGE_SECS) so self-hosted clients can back-fill;
--   * pulsoid-ingest's history writer flushes up to a few seconds late.
--
-- 25 hours = the 24 h back-fill limit plus margin. This does not make each
-- refresh 300x more expensive: a refresh re-materializes only invalidated
-- ranges within the window (plus the newly closed minute), and live rows land
-- past the watermark, where they create no invalidations at all. The window
-- is still far inside the 7-day columnstore boundary, so a refresh never has
-- to rewrite a compressed chunk.

SELECT remove_continuous_aggregate_policy('heart_rate_1m', if_exists => true);

SELECT add_continuous_aggregate_policy('heart_rate_1m',
    start_offset      => INTERVAL '25 hours',
    end_offset        => INTERVAL '1 minute',
    schedule_interval => INTERVAL '1 minute'
);
