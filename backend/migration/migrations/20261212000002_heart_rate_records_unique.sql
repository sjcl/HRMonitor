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
-- docker-compose.yml) runs the DELETE below against columnstore chunks,
-- decompressing only the touched segments, and both builds and enforces the
-- unique index over compressed data. No explicit decompress is needed; the
-- columnstore policy recompresses the touched chunks on its next run. Still,
-- on a large database run this once against a copy first: deleting
-- duplicates from old chunks costs time and temporary disk.

-- Block concurrent writers between the dedup and the index build, so a
-- duplicate cannot slip in and fail CREATE UNIQUE INDEX. Readers are not
-- blocked. (In Compose this runs before the hrmonitor service starts anyway.)
LOCK TABLE heart_rate_records IN SHARE ROW EXCLUSIVE MODE;

-- Keep the most recently inserted row of each (user_id, recorded_at): the
-- same "later frame wins" rule the ingest path applies from now on. `id` is an
-- identity column, so a larger id is a later insert. Duplicates share
-- recorded_at and therefore a chunk, so this never joins across chunks.
DELETE FROM heart_rate_records a
USING heart_rate_records b
WHERE a.user_id = b.user_id
  AND a.recorded_at = b.recorded_at
  AND a.id < b.id;

DROP INDEX IF EXISTS idx_hr_user_time;

CREATE UNIQUE INDEX idx_hr_user_time
    ON heart_rate_records (user_id, recorded_at DESC);
