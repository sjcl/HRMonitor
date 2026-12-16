#!/bin/sh
# Bring the TimescaleDB extension in every database up to the version the
# running server ships (`ALTER EXTENSION timescaledb UPDATE`).
#
# Why: a new timescale/timescaledb image only replaces the shared libraries.
# The extension inside each existing database keeps its old version until
# someone runs ALTER EXTENSION, and `CREATE EXTENSION IF NOT EXISTS` in the
# first SQLx migration never does (and never runs again anyway).
#
# Runs as the one-shot `timescaledb-upgrade` Compose service, before
# `migration`, on every `docker compose up`. When nothing changed it only
# reads three catalogs and exits 0.
#
# Target version: whatever the server offers as default_version in
# pg_available_extensions, so nothing here needs editing when Renovate bumps
# the image tag.
#
# Refused (exit 1, before any database is touched): a TimescaleDB major
# change, a downgrade, a pre-release version, or a pair with no update path.
# Those need a planned migration (and a backup), not an automatic one.
#
# Every database that accepts connections is checked (the official image
# also creates the extension in `postgres` and `template1`), all of them are
# validated first, and only then updated one by one. ALTER EXTENSION cannot
# span databases in one transaction, so a failure part-way leaves some
# databases updated; re-running the script continues from there.
#
# Connection settings come from the libpq environment (PGHOST, PGPORT,
# PGUSER, PGPASSWORD, PGDATABASE). The role must own the extension
# (in Compose: the bootstrap superuser).
set -eu

: "${PGCONNECT_TIMEOUT:=10}"
export PGCONNECT_TIMEOUT
WAIT_SECS="${TIMESCALEDB_UPGRADE_WAIT_SECS:-60}"

log() {
    echo "timescaledb-upgrade: $1"
}

fail() {
    echo "timescaledb-upgrade: ERROR: $1" >&2
    exit 1
}

# One statement per connection (-X: no ~/.psqlrc). Prints unaligned,
# tuples-only output.
query() {
    psql -X -v ON_ERROR_STOP=1 -At -d "$1" -c "$2"
}

# `depends_on: service_healthy` already waits for pg_isready, but the
# script is also meant to be run by hand and in CI.
waited=0
until pg_isready -q -d "${PGDATABASE:-postgres}"; do
    if [ "$waited" -ge "$WAIT_SECS" ]; then
        fail "server not ready after ${WAIT_SECS}s"
    fi
    sleep 1
    waited=$((waited + 1))
done

# Same answer for every database on the server: it lists the control file.
target="$(query "${PGDATABASE:-postgres}" "
    SELECT default_version FROM pg_available_extensions WHERE name = 'timescaledb'
")"
[ -n "$target" ] || fail "timescaledb is not available on this server"

# template0 does not accept connections and never has the extension.
databases="$(query "${PGDATABASE:-postgres}" "
    SELECT datname FROM pg_database WHERE datallowconn ORDER BY datname
")"

# Database names are split on newlines only (they may contain spaces).
nl='
'
IFS="$nl"

# --- 1. validate every database before changing any ------------------------
pending=""
for db in $databases; do
    current="$(query "$db" "
        SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'
    ")" || fail "[$db] cannot read the installed version. If the image was downgraded, the library for the installed version is missing: go back to the previous image. Nothing was changed."
    if [ -z "$current" ]; then
        log "[$db] not installed, skipping"
        continue
    fi
    if [ "$current" = "$target" ]; then
        log "[$db] $current, up to date"
        continue
    fi

    # Same major, strictly newer, plain X.Y.Z on both sides, and an update
    # script chain that PostgreSQL can follow. Computed by the server so the
    # comparison is numeric, not lexical (2.9.0 < 2.10.0).
    allowed="$(query "$db" "
        SELECT CASE
            -- CASE, not AND: the int[] casts below must not see a
            -- pre-release version like 2.30.0-rc1.
            WHEN e.extversion ~ '^[0-9]+\.[0-9]+\.[0-9]+\$'
             AND a.default_version ~ '^[0-9]+\.[0-9]+\.[0-9]+\$'
            THEN split_part(e.extversion, '.', 1) = split_part(a.default_version, '.', 1)
             AND string_to_array(e.extversion, '.')::int[]
                 < string_to_array(a.default_version, '.')::int[]
             AND EXISTS (
                 SELECT 1
                 FROM pg_extension_update_paths('timescaledb') p
                 WHERE p.source = e.extversion
                   AND p.target = a.default_version
                   AND p.path IS NOT NULL
             )
            ELSE false
        END
        FROM pg_extension e
        JOIN pg_available_extensions a ON a.name = e.extname
        WHERE e.extname = 'timescaledb'
    ")"
    if [ "$allowed" != "t" ]; then
        fail "[$db] refusing to update $current -> $target automatically (major change, downgrade, pre-release or no update path). Nothing was changed. See docs/architecture.md「TimescaleDB の更新」."
    fi
    log "[$db] $current -> $target"
    pending="$pending$db$nl"
done

if [ -z "$pending" ]; then
    log "nothing to do (target $target)"
    exit 0
fi

# --- 2. update ----------------------------------------------------------------
for db in $pending; do
    # ALTER EXTENSION must be the first statement of a fresh session: a
    # session that has already loaded the old library cannot be updated
    # cleanly. Hence its own psql -X connection.
    log "[$db] ALTER EXTENSION timescaledb UPDATE"
    psql -X -v ON_ERROR_STOP=1 -d "$db" -c "ALTER EXTENSION timescaledb UPDATE" \
        || fail "[$db] ALTER EXTENSION failed; databases before it in this run are already updated. Fix and re-run."

    actual="$(query "$db" "
        SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'
    ")"
    [ "$actual" = "$target" ] || fail "[$db] expected $target after update, got $actual"
    log "[$db] updated to $actual"
done

log "done (target $target)"
