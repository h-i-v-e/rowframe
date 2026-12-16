# Changelog

## Unreleased

### Initial release candidate for 0.1.0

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
