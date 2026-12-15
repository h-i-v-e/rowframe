# PostgreSQL client comparison

Run from the repository root with Rust, Bash, Docker, OpenSSL, Python 3.8+
and a local PostgreSQL 17 image. The script uses a temporary database in
memory and a random loopback port. It prints the path to both CSV files
and stops its own container on exit.

```sh
docker pull postgres:17
ROWFRAME_BENCH_ROUNDS=24 benchmarks/postgres/run.sh
```

Set `POSTGRES_IMAGE` to use a different local PostgreSQL 17 image. The runner
never pulls an image. The nested Cargo workspace pins the comparison clients
and keeps them out of the library dependency graph.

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

The timing build reports elapsed and client process CPU time per operation.
The summary gives the median of the round means and the middle 50% of the
wall times. Each round includes 240 scalar, lookup or update operations,
36 scans or consumption passes, or 200 decodes per client. Use a multiple
of six rounds for balanced ordering. To regenerate the summary, run
`python3 benchmarks/postgres/summarize.py /path/to/time.csv /path/to/alloc.csv`.

A separate `allocations` build measures six rounds of 20 operations per case.
It counts requests to Rust's allocator on the runtime thread, including
reallocations at their new size. Warm-up, connection setup and retained
buffers are outside these counts. Bytes requested do not measure peak or
resident memory.

## Local reference run

Apple M4 Pro, macOS arm64, Rust 1.97.0 release build, PostgreSQL 17.11
in an arm64 Docker container, 24 timing rounds. Each cell gives **wall
time / client CPU time** in microseconds per operation.

| Case | Rowframe | SQLx 0.9.0 | tokio-postgres 0.7.19 |
| --- | ---: | ---: | ---: |
| Scalar | 208.47 / 14.51 | 211.34 / 17.31 | 227.45 / 20.57 |
| Lookup | 210.92 / 15.33 | 209.82 / 17.69 | 227.04 / 20.67 |
| Scan | 810.36 / 136.93 | 835.66 / 334.94 | 894.40 / 256.14 |
| Consume | 856.64 / 159.99 | 922.40 / 418.25 | 857.49 / 265.75 |
| Decode | 24.72 / 24.73 | 87.19 / 86.97 | 28.04 / 27.94 |
| Update | 213.68 / 14.59 | 213.01 / 17.37 | 232.11 / 19.96 |

The clearest change was buffered decoding. With this harness, the previous
Rowframe revisions (`af921af` and query macros at `4c98b14`) took 52.81 µs
per pass. The updated decoder took 24.72 µs, with a middle 50% range of
24.20–25.47 µs. The corresponding ranges were 86.53–88.26 µs for SQLx and
27.75–28.75 µs for tokio-postgres.

Rowframe recorded zero allocator calls during the measured warm operations.
For Scan, SQLx averaged about 1,077 calls per operation and tokio-postgres
about 1,102. All three reused retained rows without allocations in Decode.

Network timings were much more variable. For example, the middle 50% of
lookup times spanned 204–217 µs for Rowframe and 202–216 µs for SQLx.
The small differences between these two on point queries are inconclusive.
For Scan, the ranges were 635–840, 728–1,003 and 805–962 µs respectively.
Repeat on the target deployment before drawing conclusions about throughput
under concurrency, remote latency, TLS or durable writes.
