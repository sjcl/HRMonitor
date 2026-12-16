#!/usr/bin/env bash
# Upgrade test for the TimescaleDB image: build a database on OLD_IMAGE the
# way production has one (migrations, compressed chunks, a materialized
# continuous aggregate, background jobs), restart the same data volume on
# NEW_IMAGE, run scripts/upgrade-timescaledb.sh exactly as Compose does, apply
# the migrations again, and check that nothing was lost or broke.
#
#   scripts/test-timescaledb-upgrade.sh OLD_IMAGE NEW_IMAGE
#
# MIGRATE_CMD is run (via sh -c) with DATABASE_URL set to apply the SQLx
# migrations; default: `cargo run --locked -p hrmonitor -- migrate` from
# backend/. The same migration set is applied on both images: for a pure
# image bump (the Renovate case) that is exactly the migration set the base
# branch ran.
#
# OLD_IMAGE == NEW_IMAGE is allowed and checks the no-op path.
#
# Needs: docker, jq. Uses host port $PGPORT_HOST (default 55432).
set -euo pipefail

OLD_IMAGE="${1:?usage: $0 OLD_IMAGE NEW_IMAGE}"
NEW_IMAGE="${2:?usage: $0 OLD_IMAGE NEW_IMAGE}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PORT="${PGPORT_HOST:-55432}"
# shellcheck disable=SC2016 # $ROOT expands: the single quotes are inside double quotes.
MIGRATE_CMD="${MIGRATE_CMD:-cd '$ROOT/backend' && cargo run --locked -p hrmonitor -- migrate}"

DB=hrmonitor
NAME="tsdb-upgrade-test-$$"
VOLUME="$NAME-data"
export DATABASE_URL="postgres://hrmonitor:hrmonitor@127.0.0.1:$PORT/$DB"

step() { printf '\n=== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

cleanup() {
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker volume rm "$VOLUME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

start_db() {
    docker run -d --name "$NAME" \
        -e POSTGRES_USER=hrmonitor -e POSTGRES_PASSWORD=hrmonitor -e POSTGRES_DB=$DB \
        -v "$VOLUME:/var/lib/postgresql" \
        -p "127.0.0.1:$PORT:5432" \
        "$1" >/dev/null
    # TCP, not the socket: during first-start initialisation the entrypoint's
    # temporary server listens on the Unix socket only.
    for _ in $(seq 1 120); do
        if docker exec "$NAME" pg_isready -q -h 127.0.0.1 -U hrmonitor -d $DB \
            && docker exec "$NAME" psql -X -q -h 127.0.0.1 -U hrmonitor -d $DB -c 'SELECT 1' >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    docker logs "$NAME" >&2
    fail "database did not become ready on $1"
}

stop_db() {
    docker stop -t 60 "$NAME" >/dev/null
    docker rm "$NAME" >/dev/null
}

# psql inside the container (the host may not have a client). -X, ON_ERROR_STOP.
sql() {
    docker exec -i "$NAME" psql -X -v ON_ERROR_STOP=1 -At -h 127.0.0.1 -U hrmonitor -d "${2:-$DB}" -c "$1"
}

# The database's own background jobs run during the test (as in production),
# so the heart_rate_1m refresh policy can hold the same window as a refresh or
# run_job issued here. TimescaleDB refuses the second one ("due to a
# concurrent refresh") instead of waiting; try again shortly.
sql_job() {
    local out
    for _ in $(seq 1 30); do
        if out="$(sql "$1" 2>&1)"; then
            printf '%s\n' "$out"
            return 0
        fi
        grep -q 'concurrent refresh' <<<"$out" || { printf '%s\n' "$out" >&2; return 1; }
        echo "busy (concurrent refresh), retrying: $1" >&2
        sleep 1
    done
    printf '%s\n' "$out" >&2
    return 1
}

upgrade() {
    docker run --rm --network "container:$NAME" \
        -e PGHOST=127.0.0.1 -e PGPORT=5432 -e PGUSER=hrmonitor -e PGPASSWORD=hrmonitor -e PGDATABASE=$DB \
        -v "$ROOT/scripts/upgrade-timescaledb.sh:/scripts/upgrade-timescaledb.sh:ro" \
        --entrypoint /bin/sh "$NEW_IMAGE" /scripts/upgrade-timescaledb.sh
}

migrate() {
    sh -c "$MIGRATE_CMD"
}

# Everything that must survive the upgrade unchanged. Compressed-chunk
# counts are checked separately: the columnstore policy may compress one more
# day while the test runs.
snapshot() {
    sql "
    SELECT json_build_object(
      'raw', (SELECT json_agg(r ORDER BY r.user_id) FROM (
                SELECT user_id, count(*) AS n, sum(bpm) AS bpm_sum,
                       min(recorded_at) AS first, max(recorded_at) AS last,
                       sum(extract(epoch FROM received_at))::numeric(30,6) AS received_sum
                FROM heart_rate_records GROUP BY user_id) r),
      'cagg', (SELECT json_agg(c ORDER BY c.user_id) FROM (
                SELECT user_id, count(*) AS buckets, sum(sample_count) AS samples,
                       sum(min_bpm) AS min_sum, sum(max_bpm) AS max_sum,
                       round(sum(avg_bpm * sample_count)::numeric, 3) AS bpm_sum
                FROM heart_rate_1m GROUP BY user_id) c),
      'daily', (SELECT json_agg(d ORDER BY d.day, d.user_id) FROM (
                SELECT user_id, time_bucket('1 day', bucket) AS day,
                       sum(sample_count) AS samples, min(min_bpm) AS min, max(max_bpm) AS max
                FROM heart_rate_1m GROUP BY 1, 2) d),
      'hypertables', (SELECT json_agg(h ORDER BY h.hypertable_name) FROM (
                SELECT hypertable_name, compression_enabled
                FROM timescaledb_information.hypertables) h),
      'caggs', (SELECT json_agg(v ORDER BY v.view_name) FROM (
                SELECT view_name, materialized_only, compression_enabled
                FROM timescaledb_information.continuous_aggregates) v),
      'jobs', (SELECT json_agg(j ORDER BY j.proc_name, j.hypertable_name) FROM (
                SELECT proc_name, hypertable_name, schedule_interval, scheduled
                FROM timescaledb_information.jobs WHERE job_id >= 1000) j),
      'indexes', (SELECT json_agg(indexdef ORDER BY indexname) FROM pg_indexes
                  WHERE tablename = 'heart_rate_records')
    )"
}

compressed_chunks() {
    sql "SELECT count(*) FROM timescaledb_information.chunks WHERE is_compressed"
}

check_versions() {
    local target db v
    target="$(sql "SELECT default_version FROM pg_available_extensions WHERE name = 'timescaledb'")"
    for db in $(sql "SELECT datname FROM pg_database WHERE datallowconn ORDER BY 1"); do
        v="$(sql "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'" "$db")"
        [ -z "$v" ] || [ "$v" = "$target" ] || fail "[$db] extension is $v, server ships $target"
        echo "[$db] ${v:-not installed}"
    done
}

# --------------------------------------------------------------------------
step "old image: $OLD_IMAGE"
start_db "$OLD_IMAGE"
OLD_VERSION="$(sql "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'")"
echo "extension $OLD_VERSION"
migrate

step "seed: 21 days, 2 users, one sample per 5 minutes"
sql "
INSERT INTO heart_rate_records (user_id, recorded_at, bpm, received_at)
SELECT u, t, 60 + (extract(epoch FROM t)::bigint / 300 + length(u)) % 90, t + interval '1.5 seconds'
FROM unnest(ARRAY['upgrade-test-a', 'upgrade-test-bb']) AS u,
     generate_series(date_trunc('hour', now()) - interval '21 days',
                     date_trunc('hour', now()) - interval '1 hour',
                     interval '5 minutes') AS t"
sql_job "CALL refresh_continuous_aggregate('heart_rate_1m', NULL, NULL)"
sql "SELECT count(compress_chunk(c, if_not_compressed => true))
     FROM show_chunks('heart_rate_records', older_than => interval '7 days') c"
sql "SELECT count(compress_chunk(c, if_not_compressed => true))
     FROM show_chunks('heart_rate_1m', older_than => interval '7 days') c"
BEFORE="$(snapshot)"
COMPRESSED_BEFORE="$(compressed_chunks)"
[ "$COMPRESSED_BEFORE" -gt 0 ] || fail "seed produced no compressed chunks"
echo "compressed chunks: $COMPRESSED_BEFORE"

step "swap image on the same volume: $NEW_IMAGE"
stop_db
start_db "$NEW_IMAGE"

step "timescaledb-upgrade"
upgrade
check_versions
NEW_VERSION="$(sql "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'")"
echo "extension $OLD_VERSION -> $NEW_VERSION"

step "migrations on the new image"
migrate

step "data and catalog unchanged"
AFTER="$(snapshot)"
if [ "$BEFORE" != "$AFTER" ]; then
    diff <(jq -S . <<<"$BEFORE") <(jq -S . <<<"$AFTER") || true
    fail "snapshot changed across the upgrade"
fi
COMPRESSED_AFTER="$(compressed_chunks)"
[ "$COMPRESSED_AFTER" -ge "$COMPRESSED_BEFORE" ] \
    || fail "compressed chunks went from $COMPRESSED_BEFORE to $COMPRESSED_AFTER"
echo "ok (compressed chunks $COMPRESSED_BEFORE -> $COMPRESSED_AFTER)"

step "writes into compressed chunks (the ingest upsert)"
# Same statement shape as common::ingest (ON_CONFLICT_LATER_RECEIVED_WINS).
OLD_TS="$(sql "SELECT date_trunc('hour', now()) - interval '14 days'")"
UPSERT="INSERT INTO heart_rate_records (user_id, recorded_at, bpm, received_at)
        VALUES (\$1, \$2::timestamptz, \$3, \$4::timestamptz)
        ON CONFLICT (user_id, recorded_at) DO UPDATE
          SET bpm = EXCLUDED.bpm, received_at = EXCLUDED.received_at
          WHERE EXCLUDED.received_at > heart_rate_records.received_at"
upsert() {
    docker exec -i "$NAME" psql -X -v ON_ERROR_STOP=1 -At -h 127.0.0.1 -U hrmonitor -d $DB <<SQL
PREPARE up(text, text, int, text) AS $UPSERT;
EXECUTE up('$1', '$2', $3, '$4');
SQL
}
is_compressed="$(sql "SELECT bool_or(is_compressed) FROM timescaledb_information.chunks
                      WHERE hypertable_name = 'heart_rate_records'
                        AND '$OLD_TS'::timestamptz >= range_start AND '$OLD_TS'::timestamptz < range_end")"
[ "$is_compressed" = "t" ] || fail "test row is not in a compressed chunk"
# newer received_at wins
upsert upgrade-test-a "$OLD_TS" 199 "$(date -u +%FT%TZ)" >/dev/null
[ "$(sql "SELECT bpm FROM heart_rate_records WHERE user_id = 'upgrade-test-a' AND recorded_at = '$OLD_TS'")" = 199 ] \
    || fail "late update into a compressed chunk was not applied"
# an older received_at is a no-op
upsert upgrade-test-a "$OLD_TS" 42 "2000-01-01T00:00:00Z" >/dev/null
[ "$(sql "SELECT bpm FROM heart_rate_records WHERE user_id = 'upgrade-test-a' AND recorded_at = '$OLD_TS'")" = 199 ] \
    || fail "an older write overwrote a newer one"
# a new key in a compressed chunk
NEW_TS="$(sql "SELECT '$OLD_TS'::timestamptz + interval '30 seconds'")"
upsert upgrade-test-a "$NEW_TS" 77 "$(date -u +%FT%TZ)" >/dev/null
[ "$(sql "SELECT count(*) FROM heart_rate_records WHERE user_id = 'upgrade-test-a'
          AND recorded_at = '$NEW_TS'")" = 1 ] \
    || fail "late insert into a compressed chunk was not stored"
# the unique index still holds over compressed data
[ "$(sql "SELECT count(*) FROM (SELECT 1 FROM heart_rate_records GROUP BY user_id, recorded_at HAVING count(*) > 1) d")" = 0 ] \
    || fail "duplicate (user_id, recorded_at) rows"
echo ok

step "continuous aggregate refresh over the rewritten (compressed) range"
sql_job "CALL refresh_continuous_aggregate('heart_rate_1m',
        '$OLD_TS'::timestamptz - interval '1 day', '$OLD_TS'::timestamptz + interval '1 day')"
MISMATCH="$(sql "
    SELECT count(*) FROM (
        SELECT user_id, time_bucket('1 minute', recorded_at) AS bucket,
               count(*) AS n, min(bpm) AS lo, max(bpm) AS hi, avg(bpm)::float8 AS av
        FROM heart_rate_records GROUP BY 1, 2
    ) r FULL JOIN heart_rate_1m c USING (user_id, bucket)
    WHERE r.n IS DISTINCT FROM c.sample_count OR r.lo IS DISTINCT FROM c.min_bpm
       OR r.hi IS DISTINCT FROM c.max_bpm OR abs(r.av - c.avg_bpm) > 1e-9
       OR r.av IS NULL OR c.avg_bpm IS NULL")"
[ "$MISMATCH" = 0 ] || fail "heart_rate_1m differs from the raw data in $MISMATCH buckets"
echo ok

step "background jobs run on the new version"
for job in $(sql "SELECT job_id FROM timescaledb_information.jobs WHERE job_id >= 1000 ORDER BY 1"); do
    sql_job "CALL run_job($job)" >/dev/null
    echo "job $job ok"
done

step "upgrade is idempotent"
OUT="$(upgrade)"
echo "$OUT"
grep -q 'nothing to do' <<<"$OUT" || fail "second run was not a no-op"
check_versions

printf '\nPASS: %s (%s) -> %s (%s)\n' "$OLD_IMAGE" "$OLD_VERSION" "$NEW_IMAGE" "$NEW_VERSION"
