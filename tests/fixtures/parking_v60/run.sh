#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# -ne 2 ]]; then
    printf 'Usage: %s PARKING_PAYMENT_CHECKOUT POSTGIS_17_IMAGE\n' "$0" >&2
    exit 2
fi
fixture=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(cd -- "$fixture/../../.." && pwd -P)
migrations=$(cd -- "$1/api/migrations" && pwd -P)
image=$2
scratch=$(mktemp -d "${TMPDIR:-/tmp}/schema-conform-parking-v60.XXXXXX")
container="schema-conform-parking-v60-${scratch##*.}"
started=false
cleanup() {
    if [[ "$started" = true ]]; then
        docker stop --timeout 5 "$container" >/dev/null 2>&1 || true
    fi
    for artifact in "$scratch"/*; do
        if [[ -f "$artifact" ]]; then
            rm -- "$artifact"
        fi
    done
    rmdir -- "$scratch"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Snapshot the exact bytes scheduled for replay so the manifest identifies the input.
for ((version = 1; version <= 60; version++)); do
    files=("$migrations"/V"${version}"__*.sql)
    if [[ ${#files[@]} -ne 1 || ! -f ${files[0]} ]]; then
        printf 'Expected exactly one V%s migration file\n' "$version" >&2
        exit 1
    fi
    cp -- "${files[0]}" "$scratch/"
done
(
    cd -- "$scratch"
    for ((version = 1; version <= 60; version++)); do
        shasum -a 256 V"${version}"__*.sql
    done
) > "$scratch/migrations.sha256"
printf 'V1–V60 input manifest SHA-256 %s\n' "$(shasum -a 256 "$scratch/migrations.sha256" | cut -d ' ' -f 1)"

# A private Docker server on an ephemeral loopback port. The app checkout is never mounted.
password=$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')
POSTGRES_PASSWORD="$password" docker run --rm --detach --name "$container" \
    --env POSTGRES_PASSWORD --env POSTGRES_DB=parking_v60_replay \
    --publish 127.0.0.1::5432 --tmpfs /var/lib/postgresql/data "$image" >/dev/null
started=true
for ((attempt = 0; attempt < 60; attempt++)); do
    if docker exec "$container" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1; then
        break
    fi
    sleep 0.5
done
docker exec "$container" pg_isready -h 127.0.0.1 -U postgres >/dev/null

psql_in() {
    docker exec -i "$container" psql -X -q -A -t -v ON_ERROR_STOP=1 \
        -v VERBOSITY=sqlstate -U postgres "$@"
}
server_version=$(psql_in -d parking_v60_replay -c 'SHOW server_version_num')
if [[ "$server_version" != 17???? ]]; then
    printf 'Expected PostgreSQL 17, server_version_num is %s\n' "$server_version" >&2
    exit 1
fi

for ((version = 1; version <= 60; version++)); do
    files=("$scratch"/V"${version}"__*.sql)
    if ! psql_in -d parking_v60_replay --single-transaction -f - < "${files[0]}" >/dev/null 2>&1; then
        printf 'Migration V%s failed on disposable PostgreSQL\n' "$version" >&2
        exit 1
    fi
done
printf 'Replayed all 60 migrations on PostgreSQL %s\n' "$server_version"

dump_schema() {
    docker exec "$container" pg_dump -U postgres -d "$1" --schema=public \
        --schema-only --no-owner --no-acl --no-comments
}
dump_schema parking_v60_replay > "$scratch/replay.sql"
python3 "$fixture/catalog.py" declare "$scratch/replay.sql" "$scratch/declared.sql"

docker exec "$container" createdb -U postgres parking_v60_fresh
psql_in -d parking_v60_fresh -c 'CREATE EXTENSION IF NOT EXISTS postgis' >/dev/null
printf 'PostGIS %s\n' "$(psql_in -d parking_v60_fresh -c 'SELECT postgis_lib_version()')"

# Restore the replayed schema into another empty server database. PostgreSQL can
# deparse an expression differently after parsing it again, such as the placement
# of binary-compatible casts within a constant array. Use PostgreSQL's own restore
# to obtain comparable definitions without masking expression differences.
docker exec "$container" createdb -U postgres parking_v60_reference
psql_in -d parking_v60_reference -c 'CREATE EXTENSION IF NOT EXISTS postgis' >/dev/null
if ! sed 's/^CREATE SCHEMA public;$/CREATE SCHEMA IF NOT EXISTS public;/' "$scratch/replay.sql" |
    psql_in -d parking_v60_reference --single-transaction -f - >/dev/null 2>&1; then
    printf 'Could not restore the schema-only PostgreSQL reference\n' >&2
    exit 1
fi
dump_schema parking_v60_reference > "$scratch/reference.sql"
address=$(docker port "$container" 5432/tcp)
SCHEMA_CONFORM_PARKING_V60_PORT=${address##*:} \
SCHEMA_CONFORM_PARKING_V60_DDL="$scratch/declared.sql" \
SCHEMA_CONFORM_PARKING_V60_PASSWORD="$password" \
    cargo test --manifest-path "$repo/Cargo.toml" --no-default-features \
    --features postgres-exceptions --test postgres_parking_v60 -- --ignored --nocapture

dump_schema parking_v60_replay > "$scratch/adopted.sql"
dump_schema parking_v60_fresh > "$scratch/fresh.sql"
printf 'Replay before and after adoption\n'
python3 "$fixture/catalog.py" compare "$scratch/replay.sql" "$scratch/adopted.sql"
printf 'PostgreSQL restored reference and declarative fresh installation\n'
python3 "$fixture/catalog.py" compare "$scratch/reference.sql" "$scratch/fresh.sql"
