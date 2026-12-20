# Changelog

## Unreleased

## 0.3.0 — 2026-12-21

- **Breaking change in rowframe_query and rowframe_query_macros**. With the
  `uuid` feature enabled, checked queries infer `uuid::Uuid` for PostgreSQL
  UUID fields, scalar results, parameters and array elements. Remove redundant
  `types("uuid" => Uuid)` declarations. To keep integer UUIDs, use
  `types("uuid" => u128)` or leave the feature disabled.

## 0.2.1 — 2026-12-21

- **rowframe** accepts Chrono time and timestamp parameters with nanosecond
  precision, including `Utc::now()`. The encoder truncates to whole microseconds
  toward midnight for times and toward the PostgreSQL epoch for timestamps.
  You can bind a `DateTime` in any Chrono time zone. Results remain in UTC.
- **rowframe_query** accepts the same time zones for `timestamptz` parameters,
  including named, nullable and array inputs.

## 0.2.0 — 2026-12-18

- **Breaking change in rowframe_query and rowframe_query_macros**. With
  `json` enabled, generated PostgreSQL `json` and `jsonb` fields, scalar
  results, and array elements now borrow `&serde_json::value::RawValue`.
  Use `.get()` for the JSON text or `owned` for `Box<RawValue>`. Single
  rows that borrow JSON now use `SingleRow::project()`.
- To retain parsed fields and equality derives, import
  `rowframe_query::rowframe::codec::JsonValue` and use
  `types("json" => JsonValue, "jsonb" => JsonValue)` or override one
  column with `columns(document => JsonValue)`. Parameters accept borrowed
  and boxed raw JSON as well as `serde_json::Value`.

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
