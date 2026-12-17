# rowframe_query_macros

Compile-time PostgreSQL projections and codecs for `rowframe_query`.

Use the macros through the `rowframe_query` crate. It re-exports the
macros alongside the executor, response types and codecs that the
expansions reference. A renamed Cargo dependency is supported.

| Macro | Input | Generated API |
| --- | --- | --- |
| `#[query_row]` | Empty struct and SQL declarations | Async methods and inferred projection fields |
| `#[derive(FromRow)]` | Struct with an explicit layout | Positional row decoder |
| `#[derive(PgEnum)]` | Unit variants with PostgreSQL labels | Parameter encoder, field decoder and label conversion |

Query checking reads files from the consuming crate and runs offline.
The field and enum derives need no schema files.

Add `rowframe_query` to your application. It selects matching macro features
when you enable additional codecs.

```toml
[dependencies]
rowframe_query = "0.2"
```

See the [query guide](https://docs.rs/rowframe_query/) for complete declarations
and the [macro reference](https://docs.rs/rowframe_query_macros/) for attribute syntax.

## License

This crate is licensed under [Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd).
The full text is in `LICENSE`.
