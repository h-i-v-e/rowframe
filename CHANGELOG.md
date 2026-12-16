# Changelog

## Unreleased

## 0.1.2 — 2026-12-16

- **schema_conform** reads PostgreSQL 13 and 14 migration catalogs without
  assuming that foreign key delete column lists or `NULLS NOT DISTINCT`
  exist. On PostgreSQL 13 it recognizes the server's `date_part` spelling
  of the integer epoch default. PostgreSQL 15 and later continue to reject
  unsupported foreign key and index options.

## 0.1.1 — 2026-12-16

- **rowframe** adds ordered pipelines for independent async queries and
  prepared statements, a borrowed `PgArrayRef` parameter and inlining for the
  typed row iterator. Both local examples accept a Unix socket filename.
- **rowframe_query** and **rowframe_query_macros** accept borrowed positional
  slices as binary array parameters with `postgres-array`. Byte slices retain
  their `bytea` encoding.
- The PostgreSQL comparison now reports paired timings, grouped lookups,
  concurrent throughput and time to the first projected row. It can run on
  native TCP and Unix sockets as well as Docker.

## 0.1.0

All four crates require Rust 1.89 or newer. The query crate pins the matching
macro version so generated code and runtime helpers stay in sync.

- **rowframe** reads PostgreSQL rows from reusable buffers. It supports
  blocking and async connections, borrowed projections, prepared statements,
  transactions, TLS, connection pooling and batched reads.
- **rowframe_query** checks PostgreSQL queries against a local schema or
  catalog snapshot. It generates typed async methods and can serialize
  borrowed rows with Serde.
- **rowframe_query_macros** provides the `query_row`, `FromRow` and `PgEnum`
  macros re-exported by `rowframe_query`.
- **schema_conform** plans and applies declarative schema changes for
  PostgreSQL, SQLite and MariaDB. Its offline PostgreSQL analyzer infers
  query types and row bounds without a running server.
