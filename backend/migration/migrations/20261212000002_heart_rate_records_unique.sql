-- =============================================================================
-- heart_rate_records: one row per (user_id, recorded_at)
-- =============================================================================
--
-- Until now every write was a plain INSERT, so re-sending a sample stored it
-- twice: a client retrying POST /api/ingest/heart-rates after a lost response,
-- or pulsoid-ingest's batch writer retrying a flush whose commit had in fact
-- succeeded. Duplicates double-count in heart_rate_1m (avg / sample_count) and
-- so in daily-stats and minute-stats.
--
-- The writes become `INSERT ... ON CONFLICT (user_id, recorded_at)`, which
-- needs a unique index on exactly those columns. idx_hr_user_time already is
-- (user_id, recorded_at DESC), so it is replaced by its UNIQUE twin rather
-- than adding a second index: same size, same read plans. A unique index on a
-- hypertable must include the partitioning column; recorded_at is it.
--
-- Compressed chunks (older than 7 days): TimescaleDB (2.29, as pinned in
-- docker-compose.yml) runs the per-key DELETEs below against columnstore
-- chunks, decompressing only the batch each one touches, and both builds and
-- enforces the unique index over compressed data. No explicit decompress is needed; the
-- columnstore policy recompresses the touched chunks on its next run. Still,
-- on a large database run this once against a copy first: deleting
-- duplicates from old chunks costs time and temporary disk.

-- Belt and braces for the DML below on columnstore chunks. TimescaleDB caps
-- how many tuples one DML statement may decompress (default 100,000). Each
-- DELETE in the loop below touches a single batch (<= 1,000 rows), so the
-- default is enough however many duplicates there are; this only keeps an
-- operator-lowered limit from failing the migration. LOCAL: this
-- transaction only.
SET LOCAL timescaledb.max_tuples_decompressed_per_dml_transaction = 0;

-- Block concurrent writers between the dedup and the index build, so a
-- duplicate cannot slip in and fail CREATE UNIQUE INDEX. Readers are not
-- blocked. (In Compose this runs before the hrmonitor service starts anyway.)
LOCK TABLE heart_rate_records IN SHARE ROW EXCLUSIVE MODE;

-- Keep the most recently inserted row of each (user_id, recorded_at): the
-- same "later frame wins" rule the ingest path applies from now on. `id` is an
-- identity column, so a larger id is a later insert.
--
-- Not a single `DELETE ... USING heart_rate_records` self-join: on columnstore
-- chunks that DML decompresses every chunk it scans, duplicates or not
-- (20M rows on a real database), and trips TimescaleDB's
-- max_tuples_decompressed_per_dml_transaction (default 100,000). Instead the
-- duplicate keys are found with a read-only scan, and each DELETE names one
-- (user_id, recorded_at) by constants, so only the batch holding that
-- user's segment and time range is decompressed.
DO $$
DECLARE
    dup RECORD;
BEGIN
    FOR dup IN
        SELECT user_id, recorded_at, max(id) AS keep_id
        FROM heart_rate_records
        GROUP BY user_id, recorded_at
        HAVING count(*) > 1
    LOOP
        DELETE FROM heart_rate_records
        WHERE user_id = dup.user_id
          AND recorded_at = dup.recorded_at
          AND id < dup.keep_id;
    END LOOP;
END $$;

DROP INDEX IF EXISTS idx_hr_user_time;

CREATE UNIQUE INDEX idx_hr_user_time
    ON heart_rate_records (user_id, recorded_at DESC);
