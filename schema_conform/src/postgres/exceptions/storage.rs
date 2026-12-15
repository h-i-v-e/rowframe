use std::collections::BTreeMap;
use std::time::SystemTime;

use ::postgres::{Client, IsolationLevel, Row, Transaction};

use crate::Error;

use super::super::{adapter::require_idle_connection, database_error};

const CREATE_LEDGER: &str = r#"
    CREATE SCHEMA IF NOT EXISTS schema_conform_internal;
    CREATE TABLE IF NOT EXISTS schema_conform_internal.migration_exceptions (
        ledger pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
        version pg_catalog.int8 NOT NULL,
        checksum pg_catalog.bytea NOT NULL,
        disposition pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
        recorded_at pg_catalog.timestamptz NOT NULL,
        format_version pg_catalog.int2 NOT NULL,
        PRIMARY KEY (ledger, version),
        CONSTRAINT migration_exceptions_values_v1 CHECK (
            pg_catalog.octet_length(ledger) BETWEEN 1 AND 128
            AND version > 0
            AND pg_catalog.octet_length(checksum) = 32
            AND disposition IN ('applied', 'baselined')
            AND pg_catalog.isfinite(recorded_at)
            AND format_version = 1
        )
    ) USING heap;
"#;

const LEDGER_SHAPE: &str = r#"
    SELECT c.relkind = 'r' AND c.relpersistence = 'p' AND c.relnatts = 6
        AND NOT c.relrowsecurity
        AND c.relam = (SELECT am.oid FROM pg_catalog.pg_am AS am WHERE am.amname = 'heap')
        AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits AS i
                        WHERE i.inhrelid = c.oid OR i.inhparent = c.oid)
        AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger AS t
                        WHERE t.tgrelid = c.oid AND NOT t.tgisinternal)
        AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite AS r WHERE r.ev_class = c.oid)
        AND (SELECT pg_catalog.count(*) = 6
             FROM pg_catalog.pg_attribute AS a
             JOIN (VALUES
                 (1, 'ledger', 'pg_catalog.text'::pg_catalog.regtype,
                     'pg_catalog."C"'::pg_catalog.regcollation::pg_catalog.oid),
                 (2, 'version', 'pg_catalog.int8'::pg_catalog.regtype, 0::pg_catalog.oid),
                 (3, 'checksum', 'pg_catalog.bytea'::pg_catalog.regtype, 0::pg_catalog.oid),
                 (4, 'disposition', 'pg_catalog.text'::pg_catalog.regtype,
                     'pg_catalog."C"'::pg_catalog.regcollation::pg_catalog.oid),
                 (5, 'recorded_at', 'pg_catalog.timestamptz'::pg_catalog.regtype, 0::pg_catalog.oid),
                 (6, 'format_version', 'pg_catalog.int2'::pg_catalog.regtype, 0::pg_catalog.oid)
             ) AS expected(position, name, data_type, collation_oid)
                ON a.attnum = expected.position AND a.attname = expected.name
                AND a.atttypid = expected.data_type AND a.attcollation = expected.collation_oid
             WHERE a.attrelid = c.oid AND a.attnotnull AND NOT a.attisdropped
                AND a.atttypmod = -1 AND NOT a.atthasdef AND a.attgenerated = '' AND a.attidentity = '')
        AND (SELECT pg_catalog.count(*) FILTER (WHERE k.contype = 'p' AND k.convalidated
                        AND NOT k.condeferrable AND k.conkey = ARRAY[1, 2]::pg_catalog.int2[]) = 1
                AND pg_catalog.count(*) FILTER (WHERE k.contype = 'c' AND k.convalidated
                        AND k.conname = 'migration_exceptions_values_v1') = 1
                AND pg_catalog.count(*) FILTER (WHERE k.contype <> 'n' OR NOT k.convalidated) = 2
             FROM pg_catalog.pg_constraint AS k WHERE k.conrelid = c.oid)
    FROM pg_catalog.pg_class AS c
    JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
    WHERE n.nspname = 'schema_conform_internal' AND c.relname = 'migration_exceptions'
"#;

/// How a migration exception was recorded for this database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExceptionDisposition {
    /// An exception ran and passed its check, or an external step was verified.
    Applied,
    /// A fresh installation or an explicit baseline accounted for the exception.
    Baselined,
}

impl ExceptionDisposition {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Baselined => "baselined",
        }
    }
}

/// A committed migration exception for an application ledger.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExceptionRecord {
    /// Application-assigned exception version.
    pub version: i64,
    /// SHA-256 digest of the exception definition.
    pub checksum: [u8; 32],
    /// Whether the library applied the exception or recorded a baseline.
    pub disposition: ExceptionDisposition,
    /// When PostgreSQL wrote the record.
    pub recorded_at: SystemTime,
}

/// Read committed migration exception records in ascending version order.
///
/// Pass an idle connection and the same application ledger identifier used
/// for migrations. The identifier must be 1 to 128 bytes and cannot contain
/// NUL. History is read in a read-only transaction and is empty if the
/// ledger has never been initialized or has no records for this ID.
pub fn exception_history(client: &mut Client, ledger: &str) -> Result<Vec<ExceptionRecord>, Error> {
    validate_ledger(ledger)?;
    require_idle_connection(client, "check migration exception history connection")?;
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(|source| database_error("begin migration exception history", source))?;
    tx.batch_execute("SET LOCAL search_path = pg_catalog, pg_temp")
        .map_err(|source| database_error("configure migration exception history", source))?;
    let records = load_existing(&mut tx, ledger)?.into_values().collect();
    tx.commit()
        .map_err(|source| database_error("finish migration exception history", source))?;
    Ok(records)
}

pub(super) fn validate_ledger(ledger: &str) -> Result<(), Error> {
    if !(1..=128).contains(&ledger.len()) || ledger.contains('\0') {
        return Err(Error::InvalidExceptionLedger(
            "the application ledger identifier must be 1 to 128 bytes without NUL".into(),
        ));
    }
    Ok(())
}

pub(super) fn initialize(tx: &mut Transaction<'_>) -> Result<(), Error> {
    if !ledger_exists(tx)? {
        tx.batch_execute(CREATE_LEDGER)
            .map_err(|source| database_error("initialize migration exception ledger", source))?;
        if !ledger_exists(tx)? {
            return Err(Error::InvalidExceptionLedger(
                "schema_conform_internal.migration_exceptions is missing after initialization"
                    .into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn load_existing(
    tx: &mut Transaction<'_>,
    ledger: &str,
) -> Result<BTreeMap<i64, ExceptionRecord>, Error> {
    if ledger_exists(tx)? {
        load(tx, ledger)
    } else {
        Ok(BTreeMap::new())
    }
}

fn ledger_exists(tx: &mut Transaction<'_>) -> Result<bool, Error> {
    const OPERATION: &str = "inspect migration exception ledger";
    let shape = tx
        .query_opt(LEDGER_SHAPE, &[])
        .map_err(|source| database_error(OPERATION, source))?;
    let Some(row) = shape else {
        return Ok(false);
    };
    if row
        .try_get(0)
        .map_err(|source| database_error(OPERATION, source))?
    {
        return Ok(true);
    }
    Err(Error::InvalidExceptionLedger(
        "schema_conform_internal.migration_exceptions has an incompatible definition".into(),
    ))
}

pub(super) fn load(
    tx: &mut Transaction<'_>,
    ledger: &str,
) -> Result<BTreeMap<i64, ExceptionRecord>, Error> {
    let rows = tx
        .query(
            "SELECT version, checksum, disposition, recorded_at, format_version,
                    pg_catalog.isfinite(recorded_at)
             FROM schema_conform_internal.migration_exceptions WHERE ledger = $1",
            &[&ledger],
        )
        .map_err(|source| database_error("read migration exception ledger", source))?;
    let mut records = BTreeMap::new();
    for row in rows {
        let record = decode_record(&row)?;
        let version = record.version;
        if records.insert(version, record).is_some() {
            return Err(invalid_record(version, "duplicate version"));
        }
    }
    Ok(records)
}

fn decode_record(row: &Row) -> Result<ExceptionRecord, Error> {
    let read_error = |source| database_error("decode migration exception record", source);
    let version = row.try_get(0).map_err(read_error)?;
    if version <= 0 {
        return Err(invalid_record(version, "version must be positive"));
    }
    let format_version: i16 = row.try_get(4).map_err(read_error)?;
    if format_version != 1 {
        return Err(invalid_record(version, "unsupported record format version"));
    }
    let checksum: &[u8] = row.try_get(1).map_err(read_error)?;
    let checksum = checksum
        .try_into()
        .map_err(|_| invalid_record(version, "SHA-256 checksum must contain 32 bytes"))?;
    let disposition = match row.try_get(2).map_err(read_error)? {
        "applied" => ExceptionDisposition::Applied,
        "baselined" => ExceptionDisposition::Baselined,
        _ => return Err(invalid_record(version, "unknown disposition")),
    };
    if !row.try_get::<_, bool>(5).map_err(read_error)? {
        return Err(invalid_record(version, "recorded timestamp must be finite"));
    }
    let recorded_at = row.try_get(3).map_err(read_error)?;
    Ok(ExceptionRecord {
        version,
        checksum,
        disposition,
        recorded_at,
    })
}

fn invalid_record(version: i64, reason: &str) -> Error {
    Error::InvalidExceptionLedger(format!("exception version {version}: {reason}"))
}

pub(super) fn insert(
    tx: &mut Transaction<'_>,
    ledger: &str,
    version: i64,
    checksum: &[u8; 32],
    disposition: ExceptionDisposition,
) -> Result<ExceptionRecord, Error> {
    const OPERATION: &str = "record migration exception";
    let recorded_at = tx
        .query_one(
            "INSERT INTO schema_conform_internal.migration_exceptions
                (ledger, version, checksum, disposition, recorded_at, format_version)
             VALUES ($1, $2, $3, $4, pg_catalog.clock_timestamp(), 1)
             RETURNING recorded_at",
            &[
                &ledger,
                &version,
                &checksum.as_slice(),
                &disposition.as_str(),
            ],
        )
        .and_then(|row| row.try_get(0))
        .map_err(|source| database_error(OPERATION, source))?;
    Ok(ExceptionRecord {
        version,
        checksum: *checksum,
        disposition,
        recorded_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ledger_identifier_by_byte_length() {
        assert!(validate_ledger("app").is_ok());
        assert!(validate_ledger(&"é".repeat(64)).is_ok());
        for invalid in ["", "app\0name", &"é".repeat(65)] {
            assert!(matches!(
                validate_ledger(invalid),
                Err(Error::InvalidExceptionLedger(_))
            ));
        }
    }
}
