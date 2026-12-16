-- =============================================================================
-- heart_rate_1m: refresh window 25 h → 48 h for JetStream-delayed history
-- =============================================================================
--
-- Pulsoid history now reaches heart_rate_records through a JetStream work
-- queue (HR_HISTORY) that keeps an unprocessed message up to 24 hours
-- (HISTORY_STREAM_MAX_AGE_SECS, capped to 24 h at startup). During a database
-- outage, rows are therefore inserted up to ~24 h after they were measured,
-- on top of the HTTP ingest's 24 h back-fill. A row inserted into an already
-- materialized minute is only picked up if the refresh policy's window still
-- covers it, so the window must exceed the longest normal delay:
--
--   48 h = 24 h stream retention + 24 h margin (Pulsoid's own delay, time in
--          the publisher's queue, writer processing, time for the policy to
--          catch up after the database recovers).
--
-- Rows that arrive even later (a publisher cut off from JetStream for more
-- than a day, a DLQ re-injection) are re-materialized explicitly by
-- history-writer, which calls refresh_continuous_aggregate for exactly their
-- minutes before acking them.
--
-- Cost: a refresh only re-materializes invalidated ranges inside the window
-- (plus the newly closed minute), so widening it does not make each run
-- proportionally more expensive. 48 h is still far inside the 7-day
-- columnstore boundary, so the policy never rewrites a compressed chunk.
-- Existing materialized data is untouched: only the policy is replaced.

SELECT remove_continuous_aggregate_policy('heart_rate_1m', if_exists => true);

SELECT add_continuous_aggregate_policy('heart_rate_1m',
    start_offset      => INTERVAL '48 hours',
    end_offset        => INTERVAL '1 minute',
    schedule_interval => INTERVAL '1 minute'
);
