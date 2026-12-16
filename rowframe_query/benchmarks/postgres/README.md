# PostgreSQL client comparison

Run from the repository root with Rust, Bash, Docker, OpenSSL, Python 3.8+
and a local PostgreSQL 17 image. The script uses a temporary database in
memory and a random loopback port. It prints the path to both CSV files
and stops its own container on exit.

```sh
docker pull postgres:17
ROWFRAME_BENCH_ROUNDS=24 rowframe_query/benchmarks/postgres/run.sh --check
```

Set `POSTGRES_IMAGE` to use a different local PostgreSQL 17 image. The runner
prints the image ID, server version and Rust version, and never pulls an image.
The nested Cargo workspace pins the comparison clients and keeps them out of
the library dependency graph.

## What the measurements cover

Each client gets one connection, an identical session-local table with 8,192
rows, and the same SQL files and key sequence. Queries run sequentially on a
single-threaded Tokio runtime over unencrypted loopback TCP with each driver's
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

## Interpreting the results

The timing build records intervals between completed operations on one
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
python3 rowframe_query/benchmarks/postgres/summarize.py /path/to/time.csv /path/to/alloc.csv --check
```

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

## Local reference run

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
