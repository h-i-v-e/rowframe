# Contributing to Rowframe

Run these checks from the repository root with stable Rust, Clippy and rustfmt.

```sh
cargo fetch --locked
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
RUSTDOCFLAGS="-D warnings -D missing_docs" cargo doc --locked --workspace --all-features --no-deps
```

The initial fetch makes optional codecs available to the offline compile tests.
Start with `cargo test --locked -p rowframe_query` or the equivalent for the
crate you changed. Check the affected crate with its default features and
with the specific optional features your change uses. Testing only the whole
workspace can hide a missing dependency or feature.

## Decoder and dependency checks

The all-features suite exercises truncated messages, fragmented reads, mutated
frames and binary field decoders. Run those deterministic cases in isolation
with `cargo test --locked -p rowframe --lib --all-features robustness`.

CI checks both lockfiles against RustSec on every push to main and weekly.
To reproduce the checks with `cargo-audit` installed, run the following.

```sh
cargo audit --deny yanked
cargo audit --deny yanked --no-fetch --file rowframe_query/benchmarks/postgres/Cargo.lock
```

## Database tests

With Docker, Bash and OpenSSL you can run the same disposable databases as CI.
Run only the suites relevant to your changes.

```sh
scripts/ci/postgres.sh 17
scripts/ci/mariadb.sh
rowframe_query/tests/run-postgis.sh --workspace
```

The PostgreSQL runner accepts versions 15 through 18. Set `MARIADB_IMAGE`
to select a MariaDB image. SQLite runs in the normal all-features suite.

Some tests create databases, replace objects and exercise destructive migrations.
Use disposable instances for manual runs too. Read the instructions for
[Rowframe](rowframe/README.md), [query generation](rowframe_query/README.md)
or [schema migrations](schema_conform/README.md) before running ignored tests.
Keep real data, database URLs and credentials out of fixtures and logs.

The optional [migration replay](schema_conform/tests/fixtures/parking_v60/)
requires a separate application checkout. It is excluded from public CI and
the crate archive.

## Pull requests

- Describe the behavior change and include a regression test for each fix.
- Keep SQL examples reproducible against the checked-in fixtures. Document
  new public APIs, feature requirements and changes to generated code.
- For performance changes, use the [benchmark procedure](rowframe_query/benchmarks/postgres/)
  and report the workload, hardware, software versions and before/after results.
- Record user-visible changes in the [changelog](CHANGELOG.md). List the checks
  you ran and any database or platform combinations you could not test.

Report vulnerabilities [privately](SECURITY.md). Maintainers can follow
the [release guide](RELEASING.md) to verify and publish the crates.
