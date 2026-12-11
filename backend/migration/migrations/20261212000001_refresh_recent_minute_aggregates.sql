-- no-transaction
-- One-off catch-up for rows back-filled before the wider policy above existed.
-- Only ranges with pending invalidations are re-materialized. Bounded to the
-- uncompressed week so it never decompresses a chunk.
CALL refresh_continuous_aggregate('heart_rate_1m', now() - INTERVAL '7 days', now() - INTERVAL '1 minute');
