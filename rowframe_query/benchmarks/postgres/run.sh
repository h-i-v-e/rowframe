#!/usr/bin/env bash
# Use a disposable Docker server by default, or a private native cluster with --native.
set -euo pipefail
cd "$(dirname "$0")"
image=${POSTGRES_IMAGE:-postgres:17}
results=$(mktemp -d "${TMPDIR:-/tmp}/rowframe_pg_bench.XXXXXXXX")
echo "CSV output in $results"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    echo "results=$results" >> "$GITHUB_OUTPUT"
fi
unset PGOPTIONS PGHOST PGHOSTADDR PGSERVICE PGUSER PGPORT PGDATABASE PGPASSWORD ROWFRAME_BENCH_SOCKET_DIR
export ROWFRAME_BENCH_PASSWORD
ROWFRAME_BENCH_PASSWORD=$(openssl rand -hex 18)
run_cases() {
    local label=$1
    shift
    local prefix="$results/$label-"
    echo "Running $label"
    cargo run --locked --release > "${prefix}time.csv"
    cargo run --locked --release -- experiments > "${prefix}experiments.csv"
    ROWFRAME_BENCH_ROUNDS=6 cargo run --locked --release --features allocations > "${prefix}alloc.csv"
    ROWFRAME_BENCH_ROUNDS=6 cargo run --locked --release --features allocations -- experiments > "${prefix}group-alloc-check.csv"
    python3 summarize.py "${prefix}time.csv" "${prefix}alloc.csv" --experiments "${prefix}experiments.csv" "$@"
}

if [[ ${1:-} == --native ]]; then
    shift
    source ./native.sh
    start_native
    run_cases native-tcp "$@"
    export ROWFRAME_BENCH_SOCKET_DIR="$fixture"
    run_cases native-unix "$@"
    exit
fi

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
run_cases docker-tcp "$@"
