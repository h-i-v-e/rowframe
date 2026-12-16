#!/bin/sh
set -eu

cd "$(dirname "$0")/.."

case "$*" in
    "") workspace=false ;;
    --workspace) workspace=true ;;
    *) echo "Usage: $0 [--workspace]" >&2; exit 2 ;;
esac

if [ -n "${ROWFRAME_QUERY_POSTGIS_IMAGE:-}" ]; then
    image=$ROWFRAME_QUERY_POSTGIS_IMAGE
    set --
else
    image=postgis/postgis:17-3.6
    set -- --platform linux/amd64
fi

ROWFRAME_QUERY_TEST_PG_PASSWORD=$(openssl rand -hex 24)
export ROWFRAME_QUERY_TEST_PG_PASSWORD
container=$(POSTGRES_PASSWORD="$ROWFRAME_QUERY_TEST_PG_PASSWORD" docker run --rm -d "$@" \
    -p 127.0.0.1::5432 \
    -e POSTGRES_USER=rowframe_query \
    -e POSTGRES_DB=rowframe_query \
    -e POSTGRES_PASSWORD \
    "$image")
trap 'docker stop "$container" >/dev/null 2>&1 || true' 0
trap 'exit 130' INT
trap 'exit 143' TERM

attempt=0
until docker exec "$container" pg_isready -q -h 127.0.0.1 -U rowframe_query -d rowframe_query; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 60 ]; then
        echo "PostgreSQL failed to start in $image" >&2
        exit 1
    fi
    sleep 1
done

psql() {
    docker exec -i "$container" psql -v ON_ERROR_STOP=1 -U rowframe_query "$@"
}

psql -d rowframe_query -c 'CREATE EXTENSION IF NOT EXISTS postgis WITH SCHEMA public'
psql -d rowframe_query -c 'CREATE DATABASE rowframe_query_spatial TEMPLATE template0'
for fixture in postgis_schema postgis_raster_schema postgis_topology_schema postgis_data; do
    psql -d rowframe_query_spatial < "tests/fixtures/$fixture.sql"
done

ROWFRAME_QUERY_TEST_PG_ADDR=$(docker port "$container" 5432/tcp)
case "$ROWFRAME_QUERY_TEST_PG_ADDR" in
    127.0.0.1:*) ;;
    *) echo "Expected a loopback-only PostgreSQL port" >&2; exit 1 ;;
esac
export ROWFRAME_QUERY_TEST_PG_ADDR

cargo test --locked --no-default-features \
    --features postgres-postgis,postgres-postgis-raster,postgres-postgis-topology,postgres-array,serde,chrono,decimal \
    --test postgis --test geography -- --ignored

# The published query crate can still run the tests above on its own.
if [ "$workspace" = true ]; then
    psql -d rowframe_query -c 'CREATE EXTENSION IF NOT EXISTS postgis_raster WITH SCHEMA public'
    export ROWFRAME_PG_USER=rowframe_query ROWFRAME_PG_DATABASE=rowframe_query
    export ROWFRAME_PG_TCP="$ROWFRAME_QUERY_TEST_PG_ADDR"
    export ROWFRAME_PG_PASSWORD="$ROWFRAME_QUERY_TEST_PG_PASSWORD"
    cargo test --locked -p rowframe --no-default-features \
        --features postgres-tcp,postgres-postgis-raster,postgres-array \
        --test postgis_raster -- --ignored

    export SCHEMA_CONFORM_TEST_DATABASE_URL="postgresql://rowframe_query:$ROWFRAME_PG_PASSWORD@$ROWFRAME_PG_TCP/rowframe_query"
    export SCHEMA_CONFORM_TEST_POSTGIS_URL="$SCHEMA_CONFORM_TEST_DATABASE_URL"
    cargo test --locked -p schema_conform --no-default-features --features postgres-catalog \
        --test postgres_native_definitions --test postgres_query_catalog -- --ignored postgis
fi
