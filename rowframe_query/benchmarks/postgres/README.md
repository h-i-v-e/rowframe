# PostgreSQL client comparison

Run from the repository root with Rust, Bash, Docker, OpenSSL, Python 3.8+
and a local PostgreSQL 17 image. The script uses a temporary database in
memory and a random loopback port. It prints the directory holding the CSV files
and stops its own container on exit.

```sh
docker pull postgres:17
ROWFRAME_BENCH_ROUNDS=24 rowframe_query/benchmarks/postgres/run.sh --check
```

Set `POSTGRES_IMAGE` to use a different local PostgreSQL 17 image. The runner
prints the image ID, server version and Rust version, and never pulls an image.
The nested Cargo workspace pins the comparison clients and keeps them out of
the library dependency graph.

### Compare native TCP and Unix sockets

On a Unix host with PostgreSQL server tools installed, use the same binary
against a fresh local cluster. The runner uses `pg_config --bindir` or the
directory in `ROWFRAME_PG_BIN`. Run as a regular user. It binds only to
loopback, puts the Unix socket in a private directory, then stops and removes
the test cluster. No existing PostgreSQL data directory is used.

```sh
ROWFRAME_BENCH_ROUNDS=24 rowframe_query/benchmarks/postgres/run.sh --native --check
```

Results are prefixed with `native-tcp-`, `native-unix-` or `docker-tcp-`. The
Docker and native runs are separate. Record server versions, platform and
load for each. Multiple runs on shared machines can change the ranking.

## What the measurements cover

Each client gets one connection, an identical session-local table with 8,192
rows, and the same SQL files and key sequence. The original six cases run sequentially on a
single-threaded Tokio runtime over unencrypted loopback TCP or a Unix socket with each driver's
usual socket settings. Rowframe and SQLx reuse cached statements. The
tokio-postgres client holds explicit prepared statements. Each case warms up
for 24 operations per client. The runner rotates all six client orders and
checks matching checksums after each round.

| Case | Work per operation |
| --- | --- |
| Scalar | Read one indexed integer by primary key. |
| Lookup | Fetch and decode one row with two integers, text, a Boolean and 16 bytes of binary data. |
| Scan | Fetch all 1,024 rows, then decode and consume each field. |
| Consume | Read the same rows with SQLx `fetch` and tokio-postgres `query_raw`. Rowframe iterates its fully buffered response as in Scan. |
| Decode | Revisit a retained 1,024-row result and checksum the decoded fields without network or server work. |
| Update | Execute a single-row update on the temporary table and check the affected count. |

The Rust types borrow the text and binary fields. The comparison clients
use checked positional access. Rowframe uses generated projections and a
connection-local cache for one idle result buffer starting at 128 KiB.
The Consume case compares time to finish processing the result. It cannot
establish time to first row or peak memory under bounded streaming.

## Additional experiments

`experiments.csv` records the following workloads separately from the six
serial cases. These use warmed connections, an untimed warmup round and
rotating client or method order. Use multiples of 12 rounds to balance both
three-way and four-way comparisons. SQL and temporary data match across
clients. The setup and connection costs are outside the timed sections.

- **Groups** compares four Rowframe methods for 640 distinct known IDs in
  groups of 16. Serial uses cached individual lookups. Pipeline sends 16
  independent extended queries with their own Parse and Sync. Prepared reuses
  one explicit prepared statement across all sets of 16 bindings. Array sends
  the 16 IDs together with `WHERE id = ANY($1)`. The harness compares sorted
  ID and checksum pairs outside the timed section and verifies input order for
  all methods except Array. Array has different semantics for duplicate or
  missing keys. Timing is per ID and P95 covers the whole group of 16.
- **Concurrent** measures aggregate throughput across four connections per
  driver on a single Tokio runtime thread. Each connection issues 160 serial
  lookups. Wall time per ID is the reciprocal of throughput. P95 measures the
  individual request latency including scheduling delays.
- **FirstRow** records elapsed time to the first projected and checksummed
  row and the time to drain all 1,024 rows. Each round measures 40 scans.
  Rowframe buffers the complete reply. The separate `portal-64` trial uses
  its generated 64-row portal. SQLx and tokio-postgres use streaming APIs.
  First is the median of the per-round mean first-row latencies. P95 measures
  completion of a full scan. Each trial verifies row counts and checksums.

The allocation build also reruns Groups and asserts zero allocator calls,
bytes and peak growth on every warmed round. The `group-alloc-check.csv` file
contains instrumented group timings for diagnostics. Use the uninstrumented
CSV for performance comparisons. Concurrency and first-row tests have no
allocation gate.

## Interpreting the results

For the six original cases, the timing build records intervals between completed operations on one
connection, including decoding and the checksum. It reports the median of
round means for wall time and client process CPU time. The wall-time brackets
show the middle 50% of those means. The P95 column is the median of each
round's nearest-rank 95th percentile. Ops/s is the reciprocal of the median
wall time. This is serial throughput, with one pass over 1,024 rows counting
as one operation for Scan, Consume and Decode.

A round contains 240 scalar, lookup or update operations, 36 scans or
consumption passes, or 200 decodes per client. Use a multiple of six timing
rounds for balanced client ordering. To regenerate the summary from the
printed output directory, run the following from the repository root.

```sh
prefix=/path/to/results/native-tcp-
python3 rowframe_query/benchmarks/postgres/summarize.py \
    "${prefix}time.csv" "${prefix}alloc.csv" --experiments "${prefix}experiments.csv" --check
```

The summary also pairs samples by case and round, then reports the median
wall-time difference and number of Rowframe wins. A negative difference
favors Rowframe. Differences of separately calculated medians can disagree
with this paired estimate.

The separate `allocations` build measures six rounds of 20 operations per case.
It counts successful calls to Rust's allocator on the runtime thread and
the requested bytes, including reallocations at their new size. Peak is the
maximum increase in live heap bytes over the start of any measured round.
It accounts for frees and size changes, including frees of storage from
earlier rounds. It excludes allocator overhead, preallocated buffers, the
server and memory on other threads. A zero peak can reflect buffer reuse
and says nothing about total resident memory.

The [benchmark workflow](../../../.github/workflows/benchmarks.yml) runs
`--check` and saves the CSVs. The summary rejects missing or duplicate samples
and mismatched driver checksums or operation counts. With `--check`, it also
requires balanced rounds and fails on **any** allocation in a warm Rowframe
sample, even if the median stays zero. Shared runners can vary substantially
in speed, so elapsed time and throughput are reported without pass/fail
thresholds.

## Grouped lookup measurements

On an Apple M4 Pro with Rust 1.97.0 and PostgreSQL 17.11, 24 timing rounds
gave the following median wall times in µs per ID. Each row compares methods
on one transport. These measurements are specific to this workload.

| Transport | Serial | Pipeline | Prepared pipeline | Array |
| --- | ---: | ---: | ---: | ---: |
| Native TCP | 25.59 | 17.17 | 7.14 | 2.47 |
| Native Unix socket | 12.74 | 13.11 | 4.56 | 1.73 |
| Docker Desktop TCP | 187.71 | 34.15 | 20.20 | 12.73 |

On native TCP, the buffered Rowframe scan delivered its first row in
240.49 µs and finished in 267.37 µs. The 64-row portal delivered its first
row in 67.12 µs and finished in 659.77 µs. The extra fetches favor workloads
that need early rows or bounded memory. In the same run SQLx took 51.87 µs
to the first row and 306.61 µs to finish. The corresponding tokio-postgres
times were 65.27 µs and 283.02 µs.

## Original 0.1.0 reference run

Apple M4 Pro, macOS 27.2.1 arm64, Rust 1.97.0 release build, PostgreSQL 17.11
in an arm64 Docker container (image ID `67f41722b7a8`). All 24 timing and six
allocation rounds passed the checksum and allocation checks. This was a shared
development machine with other build and database activity. Each cell below
gives **median wall time / client CPU time** in microseconds per operation.

| Case | Rowframe | SQLx 0.9.0 | tokio-postgres 0.7.19 |
| --- | ---: | ---: | ---: |
| Scalar | 220.67 / 16.49 | 216.03 / 18.26 | 235.00 / 22.29 |
| Lookup | 197.73 / 13.58 | 191.25 / 16.02 | 212.16 / 19.36 |
| Scan | 848.49 / 125.65 | 972.75 / 320.83 | 934.68 / 247.19 |
| Consume | 940.52 / 125.03 | 889.47 / 297.96 | 835.30 / 219.46 |
| Decode | 25.43 / 25.39 | 88.95 / 88.83 | 28.51 / 28.47 |
| Update | 246.94 / 16.73 | 229.09 / 18.61 | 253.24 / 22.31 |

The clearest difference was decoding a retained 1,024-row result. The middle
50% of the round means spanned 24.96–25.72 µs for Rowframe, 88.46–90.16 µs
for SQLx and 28.11–28.91 µs for tokio-postgres. Timings for operations involving
the network overlapped. Even the two identical Rowframe code paths in Scan
and Consume recorded noticeably different wall times.

| Scan of 1,024 rows | Serial ops/s | P95 (µs) | Calls/op | Peak extra bytes |
| --- | ---: | ---: | ---: | ---: |
| Rowframe | 1,179 | 2,786.40 | 0 | 0 |
| SQLx | 1,028 | 2,122.04 | 1,079 | 310,552 |
| tokio-postgres | 1,070 | 2,468.40 | 1,106.8 | 303,776 |

In this run Rowframe used less client CPU in all six cases, but had the
highest Scan P95. It made no warm allocator requests across the six cases.
All three clients performed Decode without allocations. Repeat on the target
deployment before drawing conclusions about concurrent traffic, remote
latency, TLS or durable writes.
