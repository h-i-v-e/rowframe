#!/bin/sh
set -eu

cd "$(dirname "$0")/.."

if [ -n "${ROWFRAME_QUERY_POSTGIS_IMAGE:-}" ]; then
    image=$ROWFRAME_QUERY_POSTGIS_IMAGE
    set --
else
    image=postgis/postgis:17-3.6
    set -- --platform linux/amd64
fi

export ROWFRAME_QUERY_TEST_PG_PASSWORD=rowframe-query-test
container=$(docker run --rm -d "$@" \
    -p 127.0.0.1::5432 \
    -e POSTGRES_USER=rowframe_query \
    -e POSTGRES_DB=rowframe_query \
    -e POSTGRES_PASSWORD="$ROWFRAME_QUERY_TEST_PG_PASSWORD" \
    "$image")
trap 'docker stop "$container" >/dev/null 2>&1 || true' 0
trap 'exit 130' INT
trap 'exit 143' TERM

attempt=0
until docker exec "$container" pg_isready -q -h 127.0.0.1 -U rowframe_query -d rowframe_query; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 60 ]; then
        docker logs "$container"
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
export ROWFRAME_QUERY_TEST_PG_ADDR

cargo test --no-default-features \
    --features postgres-postgis,postgres-postgis-raster,postgres-postgis-topology,postgres-array,serde,chrono,decimal \
    --test postgis --test geography -- --ignored
