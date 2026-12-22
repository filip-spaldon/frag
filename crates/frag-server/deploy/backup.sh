#!/usr/bin/env bash
# Back up the frag-server PostgreSQL database in pg_dump custom format (mode 0600).
# Usage:
#   backup.sh <output-file.dump>
#
# Connection mode:
#   - If FRAG_DATABASE_URL is set, runs local pg_dump against that URL.
#   - Otherwise runs pg_dump inside the Docker Compose `postgres` service
#     (override with COMPOSE_FILE / COMPOSE_SERVICE).
set -euo pipefail

if [[ $# -ne 1 || "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
    echo "usage: $0 <output-file.dump>" >&2
    exit 2
fi

out="$1"
if [[ -e "$out" ]]; then
    echo "error: refusing to overwrite existing file: $out" >&2
    exit 1
fi

out_dir="$(dirname "$out")"
if [[ ! -d "$out_dir" ]]; then
    echo "error: output directory does not exist: $out_dir" >&2
    exit 1
fi

umask 077
tmp="${out}.tmp.$$"
trap 'rm -f -- "$tmp"' EXIT

if [[ -n "${FRAG_DATABASE_URL:-}" ]]; then
    pg_dump --format=custom --no-owner --no-privileges --file="$tmp" --dbname="$FRAG_DATABASE_URL"
    pg_restore --list "$tmp" >/dev/null
else
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    compose_file="${COMPOSE_FILE:-${script_dir}/../docker-compose.yml}"
    service="${COMPOSE_SERVICE:-postgres}"
    docker compose -f "$compose_file" exec -T "$service" \
        sh -eu -c 'pg_dump --format=custom --no-owner --no-privileges -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
        > "$tmp"
    if [[ ! -s "$tmp" ]]; then
        echo "error: backup produced an empty file" >&2
        exit 1
    fi
fi

mv -n -- "$tmp" "$out"
if [[ -e "$tmp" ]]; then
    echo "error: refusing to overwrite existing file: $out" >&2
    exit 1
fi
trap - EXIT
