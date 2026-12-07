use std::collections::VecDeque;

use tokio::io::{AsyncRead, AsyncWrite};

use super::{
    AsyncPostgresConnection, ParamType, PooledPostgresConnection, PostgresTransactionStatus, types,
};
use crate::{Error, FromSql};

const CACHE_CAPACITY: usize = 32;
const LOOKUP: &str = "SELECT t.oid, t.typarray FROM pg_catalog.pg_type AS t \
    JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace \
    WHERE n.nspname = $1 AND t.typname = $2";

/// PostgreSQL types resolved from the catalog of a particular connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PostgresTypeOids {
    /// The named type's OID.
    pub scalar: ParamType,
    /// The associated array type's OID, if PostgreSQL created one.
    pub array: Option<ParamType>,
}

struct TypeEntry {
    schema: &'static str,
    name: &'static str,
    oids: PostgresTypeOids,
}

#[derive(Default)]
pub(super) struct TypeCache {
    entries: VecDeque<TypeEntry>,
}

impl TypeCache {
    fn get(&self, schema: &str, name: &str) -> Option<PostgresTypeOids> {
        self.entries
            .iter()
            .find_map(|entry| (entry.schema == schema && entry.name == name).then_some(entry.oids))
    }

    fn insert(
        &mut self,
        schema: &'static str,
        name: &'static str,
        oids: PostgresTypeOids,
    ) -> Result<(), Error> {
        if self.entries.len() == CACHE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.try_reserve(1)?;
        self.entries.push_back(TypeEntry { schema, name, oids });
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

pub(super) fn invalidates_type_cache(tag: &[u8]) -> bool {
    tag.starts_with(b"CREATE ")
        || tag.starts_with(b"ALTER ")
        || tag.starts_with(b"DROP ")
        || matches!(tag, b"DISCARD ALL" | b"DISCARD TEMP" | b"DO" | b"CALL")
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncPostgresConnection<'_, S> {
    /// Resolve a schema-qualified scalar and array type on this session.
    ///
    /// Successful lookups are cached while the session is idle. Inside a
    /// transaction the lookup reflects that transaction's catalog, including
    /// changes that might later be rolled back. Reconnect after migrations
    /// on another connection that replace or rename custom PostgreSQL types.
    pub async fn resolve_type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> Result<PostgresTypeOids, Error> {
        let cacheable = self.transaction_status() == Some(PostgresTransactionStatus::Idle);
        if cacheable && let Some(oids) = self.database.type_cache.get(schema, name) {
            return Ok(oids);
        }
        let oids = decode(&self.query(LOOKUP, &[&schema, &name]).await?)?;
        if cacheable {
            self.database.type_cache.insert(schema, name, oids)?;
        }
        Ok(oids)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> PooledPostgresConnection<S> {
    /// Resolve a schema-qualified scalar and array type on this session.
    ///
    /// The cache belongs to the physical connection. See
    /// [AsyncPostgresConnection::resolve_type_oids] for invalidation rules.
    pub async fn resolve_type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> Result<PostgresTypeOids, Error> {
        let cacheable = self.transaction_status() == Some(PostgresTransactionStatus::Idle);
        if cacheable && let Some(oids) = self.database.type_cache.get(schema, name) {
            return Ok(oids);
        }
        let oids = decode(&self.query(LOOKUP, &[&schema, &name]).await?)?;
        if cacheable {
            self.database.type_cache.insert(schema, name, oids)?;
        }
        Ok(oids)
    }
}

fn decode(response: &impl crate::RowSource) -> Result<PostgresTypeOids, Error> {
    let mut rows = response.rows();
    let row = rows.next().ok_or(Error::InvalidInput(
        "registered PostgreSQL type was not found",
    ))?;
    if rows.next().is_some() {
        return Err(Error::TooManyRows);
    }

    let mut fields = row.fields();
    let scalar = fields
        .next()
        .ok_or(Error::Protocol("PostgreSQL type lookup returned no OID"))??;
    let array = fields.next().ok_or(Error::Protocol(
        "PostgreSQL type lookup returned no array OID",
    ))??;

    Ok(PostgresTypeOids {
        scalar: types::from_oid(u32::from_sql(scalar)?),
        array: match u32::from_sql(array)? {
            0 => None,
            oid => Some(types::from_oid(oid)),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_cache_is_bounded_and_uses_qualified_names() {
        let mut cache = TypeCache::default();
        let first = PostgresTypeOids {
            scalar: types::from_oid(40_123),
            array: Some(types::from_oid(40_124)),
        };
        let last = PostgresTypeOids {
            scalar: types::from_oid(40_456),
            array: Some(types::from_oid(40_457)),
        };
        cache.insert("test", "member", first).unwrap();
        cache.insert("other", "member", last).unwrap();
        assert_eq!(cache.get("test", "member"), Some(first));
        assert_eq!(cache.get("other", "member"), Some(last));
        let names = [
            "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q",
            "r", "s", "t", "u", "v", "w", "x", "y", "z", "aa", "ab", "ac", "ad", "ae",
        ];
        for name in names {
            cache.insert("test", name, last).unwrap();
        }
        assert_eq!(cache.entries.len(), CACHE_CAPACITY);
        assert_eq!(cache.get("test", "member"), None);
        assert_eq!(cache.get("other", "member"), Some(last));
        cache.clear();
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn command_tags_identify_catalog_changes_and_session_reset() {
        for tag in [
            b"CREATE TYPE".as_slice(),
            b"DROP EXTENSION",
            b"ALTER SCHEMA",
            b"DISCARD ALL",
            b"DISCARD TEMP",
            b"DO",
            b"CALL",
        ] {
            assert!(invalidates_type_cache(tag));
        }
        for tag in [b"SELECT 2".as_slice(), b"COMMIT", b"DELETE 4", b"SET"] {
            assert!(!invalidates_type_cache(tag));
        }
    }
}
