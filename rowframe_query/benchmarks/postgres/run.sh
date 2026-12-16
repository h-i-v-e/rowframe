#!/usr/bin/env bash
# Run both builds against the same disposable, loopback-only PostgreSQL server.
set -euo pipefail
cd "$(dirname "$0")"
image=${POSTGRES_IMAGE:-postgres:17}
results=$(mktemp -d "${TMPDIR:-/tmp}/rowframe_pg_bench.XXXXXXXX")
echo "CSV output in $results"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    echo "results=$results" >> "$GITHUB_OUTPUT"
fi
unset PGOPTIONS
export ROWFRAME_BENCH_PASSWORD
ROWFRAME_BENCH_PASSWORD=$(openssl rand -hex 18)
id=$(POSTGRES_PASSWORD="$ROWFRAME_BENCH_PASSWORD" docker run --pull=never --rm -d \
    --tmpfs /var/lib/postgresql/data -p 127.0.0.1::5432 \
    -e POSTGRES_PASSWORD -e POSTGRES_USER=rowframe_bench -e POSTGRES_DB=rowframe_bench "$image")
trap 'docker stop --timeout 4 "$id" >/dev/null' EXIT
for _ in {1..60}; do
    if docker exec "$id" pg_isready -q -h 127.0.0.1 -U rowframe_bench -d rowframe_bench; then
        break
    fi
    sleep 0.5
done
docker exec "$id" psql -qAt -h 127.0.0.1 -U rowframe_bench -d rowframe_bench -c 'SELECT version()'
addr=$(docker port "$id" 5432/tcp)
[[ "$addr" = 127.0.0.1:* ]]
export ROWFRAME_BENCH_PORT=${addr##*:}
rustc --version
docker image inspect --format '{{.Id}} {{.Architecture}}' "$image"
cargo run --locked --release > "$results/time.csv"
ROWFRAME_BENCH_ROUNDS=6 cargo run --locked --release --features allocations > "$results/alloc.csv"
python3 summarize.py "$results/time.csv" "$results/alloc.csv" "$@"
