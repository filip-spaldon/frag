#!/usr/bin/env bash
# Restore a pg_dump custom-format backup into a newly created database.
# Usage: restore.sh <backup-file.dump> <new-db-name>
# FRAG_DATABASE_URL selects a PostgreSQL connection for database creation.
# Without it, use the Compose postgres service and its configured role.
set -euo pipefail

if [[ $# -ne 2 || "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
    echo "usage: $0 <backup-file.dump> <new-db-name>" >&2
    exit 2
fi

dump="$1"
new_db="$2"
if [[ ! -f "$dump" || ! -r "$dump" || ! -s "$dump" ]]; then
    echo "error: backup file not found, unreadable, or empty: $dump" >&2
    exit 1
fi
if [[ ! "$new_db" =~ ^[a-zA-Z_][a-zA-Z_0-9]{0,62}$ ]]; then
    echo "error: use a database name of at most 63 ASCII letters, digits or underscores, starting with a letter or underscore" >&2
    exit 2
fi

# Start with connections disabled so no client can slip in before CONNECT is revoked.
# The restore role owns the new database and retains access.
create_sql='CREATE DATABASE :"new_db" TEMPLATE template0 ALLOW_CONNECTIONS false;
REVOKE CONNECT ON DATABASE :"new_db" FROM PUBLIC;
ALTER DATABASE :"new_db" ALLOW_CONNECTIONS true;'

if [[ -n "${FRAG_DATABASE_URL:-}" ]]; then
    case "$FRAG_DATABASE_URL" in
        postgres://*|postgresql://*) ;;
        *)
            echo "error: FRAG_DATABASE_URL must be a PostgreSQL URL" >&2
            exit 2
            ;;
    esac
    separator='?'
    if [[ "$FRAG_DATABASE_URL" == *\?* ]]; then
        separator='&'
    fi
    # The last dbname parameter overrides the URL path and any earlier dbname parameter.
    restore_url="${FRAG_DATABASE_URL}${separator}dbname=${new_db}"
    psql --no-psqlrc --set ON_ERROR_STOP=1 --set "new_db=$new_db" \
        --dbname="$FRAG_DATABASE_URL" <<< "$create_sql"
    pg_restore --no-owner --no-privileges --single-transaction --exit-on-error \
        --dbname="$restore_url" -- "$dump"
    printf 'Restored into %s. Verify it, then set the database name in FRAG_DATABASE_URL to %s.\n' "$new_db" "$new_db"
else
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    compose_file="${COMPOSE_FILE:-${script_dir}/../docker-compose.yml}"
    service="${COMPOSE_SERVICE:-postgres}"
    docker compose -f "$compose_file" exec -T "$service" \
        sh -eu -c 'psql --no-psqlrc --set ON_ERROR_STOP=1 --set "new_db=$1" -U "$POSTGRES_USER" -d postgres' \
        -- "$new_db" <<< "$create_sql"
    docker compose -f "$compose_file" exec -T "$service" \
        sh -eu -c 'pg_restore --no-owner --no-privileges --single-transaction --exit-on-error -U "$POSTGRES_USER" -d "$1"' \
        -- "$new_db" < "$dump"
    printf 'Restored into %s. Verify it, then set FRAG_PG_DB=%s in .env.\n' "$new_db" "$new_db"
fi
