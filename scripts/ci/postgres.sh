#!/usr/bin/env bash
# Run the public, non-spatial PostgreSQL suites on a fresh loopback-only server.
set -euo pipefail
cd "$(dirname "$0")/../.."
case ${1:-} in
    13|14|15|16|17|18) version=$1 ;;
    *) echo "Usage: $0 {13|14|15|16|17|18}" >&2; exit 2 ;;
esac

umask 077
fixture=$(mktemp -d /tmp/rowframe-pg.XXXXXXXX)
container=
cleanup() {
    if [[ -n "$container" ]]; then
        docker stop --timeout 5 "$container" >/dev/null || true
    fi
    rm -rf -- "$fixture"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Exercise both certificate-chain and hostname rejection with ephemeral roots.
export ROWFRAME_PG_TLS_NAME=postgres.test
export ROWFRAME_PG_CA="$fixture/ca.pem"
export ROWFRAME_PG_WRONG_CA="$fixture/other.pem"
for root in ca other; do
    openssl req -new -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=Rowframe $root" \
        -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign' \
        -keyout "$fixture/$root.key" -out "$fixture/$root.pem" 2>/dev/null
done
mkdir "$fixture/server"
openssl req -new -newkey rsa:2048 -nodes -subj "/CN=$ROWFRAME_PG_TLS_NAME" \
    -keyout "$fixture/server/server.key" -out "$fixture/server.csr" 2>/dev/null
printf 'subjectAltName=DNS:%s\nextendedKeyUsage=serverAuth\n' "$ROWFRAME_PG_TLS_NAME" > "$fixture/ext"
openssl x509 -req -in "$fixture/server.csr" -CA "$ROWFRAME_PG_CA" -CAkey "$fixture/ca.key" \
    -CAcreateserial -extfile "$fixture/ext" -days 1 -out "$fixture/server/server.crt"

# Docker Desktop on macOS cannot share a container Unix socket with the host.
mounts=(--volume "$fixture/server:/certs:ro")
targets=(network batches codec named_queries parking_codecs postgres_cache queries scalar serde
    transactions postgres_exceptions postgres_migration postgres_native_definitions
    postgres_query_catalog postgres_system_composite postgres_table_functions query_inference)
if [[ $(uname -s) == Linux ]]; then
    mkdir "$fixture/socket"
    mounts+=(--volume "$fixture/socket:/var/run/postgresql")
    export ROWFRAME_PG_SOCKET="$fixture/socket/.s.PGSQL.5432"
    targets+=(behavior)
fi

export POSTGRES_PASSWORD
POSTGRES_PASSWORD=$(openssl rand -hex 24)
container=$(docker run --rm -d -p 127.0.0.1::5432 \
    -e POSTGRES_PASSWORD -e POSTGRES_USER=rowframe_query -e POSTGRES_DB=rowframe_query \
    -e POSTGRES_INITDB_ARGS="--auth-host=scram-sha-256 --auth-local=trust" \
    -e POSTGRES_HOST_AUTH_METHOD=scram-sha-256 \
    "${mounts[@]}" \
    --entrypoint sh "postgres:$version" -ec '
        install -o postgres -m 600 /certs/server.key /tmp/server.key
        install -o postgres -m 600 /certs/server.crt /tmp/server.crt
        exec docker-entrypoint.sh postgres -c ssl=on \
            -c ssl_key_file=/tmp/server.key -c ssl_cert_file=/tmp/server.crt
    ')
for _ in {1..60}; do
    if docker exec "$container" pg_isready -q -h 127.0.0.1 -U rowframe_query; then
        break
    fi
    sleep 1
done
docker exec "$container" pg_isready -h 127.0.0.1 -U rowframe_query
docker exec "$container" psql -XAt -U rowframe_query -c 'SELECT version()'

address=$(docker port "$container" 5432/tcp)
[[ $address == 127.0.0.1:* ]]
export ROWFRAME_PG_TCP="$address" ROWFRAME_PG_USER=rowframe_query ROWFRAME_PG_DATABASE=rowframe_query
export ROWFRAME_PG_PASSWORD="$POSTGRES_PASSWORD"
export ROWFRAME_QUERY_TEST_PG_ADDR="$address" ROWFRAME_QUERY_TEST_PG_PASSWORD="$POSTGRES_PASSWORD"
export SCHEMA_CONFORM_TEST_DATABASE_URL="postgresql://rowframe_query:$POSTGRES_PASSWORD@$address/rowframe_query"

if (( version < 15 )); then
    cargo test --locked -p schema_conform --no-default-features --features postgres \
        --test postgres_migration migration_catalog_ -- --ignored --test-threads=1
    exit 0
fi

# Serial execution keeps tests that share a schema or inspect pg_stat_activity isolated.
# PostGIS, MariaDB and the private parking migration replay use separate fixtures.
tests=()
for target in "${targets[@]}"; do tests+=(--test "$target"); done
cargo test --workspace --locked --all-features "${tests[@]}" -- \
    --include-ignored --skip preserves_external_postgis_type_modifiers \
    --skip exports_postgis_membership_and_typmods_for_offline_analysis --test-threads=1

cargo run --locked -p rowframe --features postgres-tcp --example borrowed_rows
cargo run --locked -p rowframe_query --example checked_query

# Exercise both examples against the disposable server's shared Unix socket.
if [[ $(uname -s) == Linux ]]; then
    unset ROWFRAME_PG_TCP
    cargo run --locked -p rowframe --features postgres-tcp --example borrowed_rows
    cargo run --locked -p rowframe_query --example checked_query
fi
