#!/usr/bin/env bash
# Runs the store tests against a throwaway PostgreSQL server: created in a temporary folder, listening on
# 127.0.0.1 only, deleted afterwards. Skipped when PostgreSQL (initdb, pg_ctl) is not installed.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
if ! command -v initdb >/dev/null 2>&1 || ! command -v pg_ctl >/dev/null 2>&1; then
    echo "PostgreSQL is not installed: PostgreSQL tests skipped."
    exit 0
fi
dir="$(mktemp -d)"
port="${CLEANROOM_TEST_POSTGRES_PORT:-54329}"
cleanup() {
    pg_ctl -D "$dir/data" -m immediate stop >/dev/null 2>&1 || true
    rm -rf "$dir"
}
trap cleanup EXIT
initdb -D "$dir/data" -U cleanroom --auth=trust >/dev/null
pg_ctl -D "$dir/data" -o "-h 127.0.0.1 -p $port -k $dir" -l "$dir/server.log" -w start >/dev/null
export CLEANROOM_TEST_POSTGRES_URL="postgres://cleanroom@127.0.0.1:$port/postgres"
cargo test -p cleanroom-store --quiet -- "${@}"
