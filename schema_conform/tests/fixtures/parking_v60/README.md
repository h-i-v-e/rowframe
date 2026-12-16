# Parking-payment V60 reconciliation fixture

This repository-only integration test needs a separate parking-payment
checkout containing migrations V1 through V60. It also needs Bash, Python
3.10 or later, `shasum`, Docker, Cargo and a PostgreSQL 17 image with PostGIS.
Run the following from the `schema_conform` directory.

```sh
tests/fixtures/parking_v60/run.sh /path/to/parking-payment POSTGIS_17_IMAGE
```

The runner hashes and replays a temporary copy of the migrations on a
disposable PostgreSQL instance, then
generates a declarative schema from a schema-only dump. It previews and
applies reconciliation to the replayed database and checks that rows,
sequences and schema definitions are preserved. It compares a fresh install
with a restore of the same dump so both catalogs reflect newly parsed
definitions. The runner removes temporary files and databases on exit.
