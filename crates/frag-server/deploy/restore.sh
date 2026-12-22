#!/usr/bin/env bash
# Restore a pg_dump custom-format backup into an EMPTY frag-server PostgreSQL database.
# Refuses to run if the target database contains any user tables, views, sequences or functions.
# Usage:
#   restore.sh <backup-file.dump>
#
# Connection mode:
#   - If FRAG_DATABASE_URL is set, uses local psql and pg_restore against that URL.
#   - Otherwise runs psql and pg_restore inside the Docker Compose `postgres` service
#     (stop frag-server first so it does not migrate the empty database before restore).
set -euo pipefail

if [[ $# -ne 1 || "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
    echo "usage: $0 <backup-file.dump>" >&2
    exit 2
fi

dump="$1"
if [[ ! -f "$dump" || ! -r "$dump" || ! -s "$dump" ]]; then
    echo "error: backup file not found, unreadable, or empty: $dump" >&2
    exit 1
fi

empty_check_sql="SELECT count(*) FROM (
    SELECT 1 FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
      AND n.nspname NOT LIKE 'pg_toast%'
      AND n.nspname NOT LIKE 'pg_temp_%'
      AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
    UNION ALL
    SELECT 1 FROM pg_proc p
    JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
      AND NOT EXISTS (
        SELECT 1 FROM pg_depend d
        WHERE d.objid = p.oid AND d.deptype = 'e'
      )
) obj;"

if [[ -n "${FRAG_DATABASE_URL:-}" ]]; then
    count="$(psql --no-psqlrc -v ON_ERROR_STOP=1 -Atq "$FRAG_DATABASE_URL" -c "$empty_check_sql")"
    count="${count//$'\r'/}"
    if [[ "$count" != "0" ]]; then
        echo "error: refusing to restore: target database is not empty (${count:-unknown} object(s) found)" >&2
        exit 1
    fi
    pg_restore --no-owner --no-privileges --single-transaction --exit-on-error \
        --dbname="$FRAG_DATABASE_URL" "$dump"
else
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    compose_file="${COMPOSE_FILE:-${script_dir}/../docker-compose.yml}"
    service="${COMPOSE_SERVICE:-postgres}"
    count="$(docker compose -f "$compose_file" exec -T "$service" \
        sh -eu -c 'psql --no-psqlrc -v ON_ERROR_STOP=1 -Atq -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "$1"' \
        -- "$empty_check_sql")"
    count="${count//$'\r'/}"
    if [[ "$count" != "0" ]]; then
        echo "error: refusing to restore: target database is not empty (${count:-unknown} object(s) found)" >&2
        exit 1
    fi
    docker compose -f "$compose_file" exec -T "$service" \
        sh -eu -c 'pg_restore --no-owner --no-privileges --single-transaction --exit-on-error -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
        < "$dump"
fi
