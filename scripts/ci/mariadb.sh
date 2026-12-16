#!/usr/bin/env bash
# The migration suite creates and drops databases. Always give it a fresh server.
set -euo pipefail
cd "$(dirname "$0")/../.."

image=${MARIADB_IMAGE:-mariadb:11.8}
password=$(openssl rand -hex 24)
container=$(MARIADB_ROOT_PASSWORD="$password" docker run -d --rm \
    --publish 127.0.0.1::3306 --env MARIADB_ROOT_PASSWORD \
    "$image" --explicit-defaults-for-timestamp=ON)
trap 'docker stop --time 5 "$container" >/dev/null' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

SECONDS=0
until docker exec "$container" healthcheck.sh --connect --innodb_initialized >/dev/null 2>&1; do
    if (( SECONDS >= 120 )); then
        echo "MariaDB failed to start in $image" >&2
        exit 1
    fi
    sleep 1
done

address=$(docker port "$container" 3306/tcp)
[[ $address = 127.0.0.1:* ]]
export SCHEMA_CONFORM_TEST_MARIADB_URL="mysql://root:$password@$address/"
cargo test --locked -p schema_conform --no-default-features \
    --features mariadb,sqlite --test mariadb_migration -- --ignored
