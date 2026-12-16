# Sourced by run.sh. Keep the Unix socket filename well below platform limits.
stop_native() {
    if [[ -e "$fixture/data/postmaster.pid" ]]; then
        "$pg_bin/pg_ctl" -D "$fixture/data" -m fast -w stop || return
    fi
    rm -rf -- "$fixture"
}

start_native() {
    pg_bin=${ROWFRAME_PG_BIN:-$(pg_config --bindir)}
    "$pg_bin/postgres" --version
    rustc --version
    fixture=$(mktemp -d /tmp/rowframe-native.XXXXXXXX)
    trap stop_native EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    export ROWFRAME_BENCH_PORT
    ROWFRAME_BENCH_PORT=$(python3 -c 'import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])')
    printf '%s\n' "$ROWFRAME_BENCH_PASSWORD" > "$fixture/pw"
    "$pg_bin/initdb" --no-sync --no-locale --encoding=UTF8 -U rowframe_bench \
        --auth-host=scram-sha-256 --auth-local=trust --pwfile="$fixture/pw" \
        -D "$fixture/data" > "$fixture/init.log"
    # Single-user mode also works with minimal distributions without createdb.
    echo 'CREATE DATABASE rowframe_bench;' | "$pg_bin/postgres" --single \
        -D "$fixture/data" postgres > "$fixture/create.log" 2>&1
    "$pg_bin/pg_ctl" -D "$fixture/data" -l "$fixture/postgres.log" \
        -o "-k $fixture -h 127.0.0.1 -p $ROWFRAME_BENCH_PORT" -w start || {
            tail "$fixture/postgres.log"
            return 1
        }
}
