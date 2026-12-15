use std::collections::{BTreeMap, BTreeSet};

use ::postgres::{Client, IsolationLevel, Row};

use super::{
    Catalog, CatalogColumn, CatalogKey, CatalogRelation, CatalogType, CatalogTypeRef, KeyKind,
    RelationKind, VERSION, invalid, routines, valid_namespace,
};
use crate::Error;
use crate::postgres::{adapter::require_idle_connection, database_error};

const RELATIONS: &str = r#"
    SELECT c.oid, n.nspname::text AS schema, c.relname::text AS name, c.relkind::text AS kind,
           (c.relkind IN ('r', 'p') AND NOT c.relhasrules) AS direct_mutations
      FROM pg_catalog.pg_class AS c
      JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
     WHERE n.nspname = ANY($1::text[]) AND c.relkind IN ('r', 'p', 'v', 'm')
"#;

const COLUMNS: &str = r#"
    SELECT c.oid AS relation_oid, a.attname::text AS name, base.oid AS type_oid,
           ns.nspname::text AS type_schema, base.typname::text AS type_name,
           element.oid IS NOT NULL AS is_array, base.typtype = 'c' AS is_composite,
           CASE WHEN ns.nspname = 'pg_catalog' AND NOT EXISTS (
               SELECT FROM pg_catalog.pg_depend AS d
                WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = base.oid
                  AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
           ) THEN CASE WHEN base.typtype = 'c'
                  THEN 'pg_catalog.' || pg_catalog.quote_ident(base.typname)
                  ELSE pg_catalog.format_type(base.oid, a.atttypmod) END
           END AS builtin_spelling,
           CASE WHEN a.atttypmod >= 0 THEN pg_catalog.substr(
               pg_catalog.format_type(base.oid, a.atttypmod),
               pg_catalog.length(pg_catalog.format_type(base.oid, NULL)) + 1
           ) END AS type_modifiers,
           (NOT a.attnotnull OR c.relkind IN ('v', 'm')
               -- A legacy inheritance parent can have children with different nullability.
               OR (c.relkind = 'r' AND EXISTS (
                   SELECT FROM pg_catalog.pg_inherits AS i WHERE i.inhparent = c.oid
               ))
               -- In PostgreSQL 18+, attnotnull can also be set by an invalid constraint.
               OR EXISTS (
                   SELECT FROM pg_catalog.pg_constraint AS k
                    WHERE k.conrelid = c.oid AND k.contype = 'n'
                      AND k.conkey = ARRAY[a.attnum]
                      AND (NOT k.convalidated OR
                           NOT COALESCE((pg_catalog.to_jsonb(k)->>'conenforced')::boolean, true))
               )) AS nullable
      FROM pg_catalog.pg_class AS c
      JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
      JOIN pg_catalog.pg_attribute AS a ON a.attrelid = c.oid
      JOIN pg_catalog.pg_type AS declared ON declared.oid = a.atttypid
      -- typelem alone would also identify special vector types such as int2vector.
      LEFT JOIN pg_catalog.pg_type AS element ON element.oid = declared.typelem
          AND element.typarray = declared.oid
      JOIN pg_catalog.pg_type AS base ON base.oid = COALESCE(element.oid, declared.oid)
      JOIN pg_catalog.pg_namespace AS ns ON ns.oid = base.typnamespace
     WHERE n.nspname = ANY($1::text[]) AND c.relkind IN ('r', 'p', 'v', 'm')
       AND a.attnum > 0 AND NOT a.attisdropped
     ORDER BY a.attnum
"#;

const TYPES: &str = r#"
    SELECT n.nspname::text AS schema, t.typname::text AS name,
           e.extname::text AS extension,
           CASE WHEN t.typtype = 'e' THEN ARRAY(
               SELECT e.enumlabel::text FROM pg_catalog.pg_enum AS e
                WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder
           ) END AS enum_labels
      FROM pg_catalog.pg_type AS t
      JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
      LEFT JOIN pg_catalog.pg_depend AS d ON d.classid = 'pg_catalog.pg_type'::regclass
          AND d.objid = t.oid AND d.objsubid = 0
          AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
      LEFT JOIN pg_catalog.pg_extension AS e ON e.oid = d.refobjid
     WHERE t.oid = ANY($2::oid[]) OR (
           n.nspname = ANY($1::text[]) AND t.typisdefined AND t.typtype <> 'p'
           AND NOT EXISTS (
               SELECT FROM pg_catalog.pg_type AS element WHERE element.typarray = t.oid
           )
     )
     ORDER BY n.nspname::text COLLATE "C", t.typname::text COLLATE "C"
"#;

const KEYS: &str = r#"
    SELECT c.oid AS relation_oid, COALESCE(k.conname, ix.relname)::text AS name,
           k.contype::text AS kind,
           ARRAY(
               SELECT a.attname::text
                 FROM pg_catalog.generate_series(0, i.indnkeyatts - 1) AS key(position)
                 JOIN pg_catalog.pg_attribute AS a ON a.attrelid = c.oid
                    AND a.attnum = i.indkey[key.position]
                ORDER BY key.position
           ) AS columns
      FROM pg_catalog.pg_class AS c
      JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
      JOIN pg_catalog.pg_index AS i ON i.indrelid = c.oid
      JOIN pg_catalog.pg_class AS ix ON ix.oid = i.indexrelid
      JOIN pg_catalog.pg_am AS am ON am.oid = ix.relam
      LEFT JOIN pg_catalog.pg_constraint AS k ON k.conindid = i.indexrelid
          AND k.conrelid = c.oid AND k.contype IN ('p', 'u')
     WHERE n.nspname = ANY($1::text[]) AND c.relkind IN ('r', 'p')
       AND (c.relkind = 'p' OR NOT EXISTS (
           SELECT FROM pg_catalog.pg_inherits AS h WHERE h.inhparent = c.oid
       ))
       AND i.indisunique AND i.indimmediate AND NOT i.indisexclusion
       AND i.indisvalid AND i.indisready AND i.indislive AND NOT i.indcheckxmin
       AND i.indpred IS NULL AND i.indexprs IS NULL AND am.amname = 'btree'
       AND (k.oid IS NULL OR (
           k.convalidated AND NOT k.condeferrable
           AND COALESCE((pg_catalog.to_jsonb(k)->>'conenforced')::boolean, true)
           AND NOT COALESCE((pg_catalog.to_jsonb(k)->>'conperiod')::boolean, false)
       ))
       AND NOT EXISTS (
           SELECT FROM pg_catalog.generate_series(0, i.indnkeyatts - 1) AS key(position)
             LEFT JOIN pg_catalog.pg_attribute AS a ON a.attrelid = c.oid
                AND a.attnum = i.indkey[key.position] AND a.attnum > 0 AND NOT a.attisdropped
             LEFT JOIN pg_catalog.pg_opclass AS op ON op.oid = i.indclass[key.position]
            WHERE a.attnum IS NULL OR op.opcdefault IS DISTINCT FROM true
               OR op.opcnamespace <> 'pg_catalog'::regnamespace
               OR a.attcollation IS DISTINCT FROM i.indcollation[key.position]
       )
     ORDER BY COALESCE(k.conname, ix.relname)::text COLLATE "C"
"#;

/// Export selected PostgreSQL namespaces as a deterministic UTF-8 JSON query catalog.
///
/// Pass exact, case-sensitive namespace names and an idle client. The exporter uses a
/// read-only, repeatable-read transaction. It captures relation columns, enum labels,
/// custom type identities, keys suitable for query row bounds, function overloads, and
/// composite field definitions used by the selected namespaces.
/// Include `information_schema` explicitly to capture its relations.
///
/// # Errors
///
/// Returns an error for an empty selection, an invalid, unknown, or `pg_*` namespace,
/// or a PostgreSQL error. The catalog can be imported by [`crate::Schema::from_postgres_catalog`].
pub fn export_query_catalog(client: &mut Client, namespaces: &[&str]) -> Result<String, Error> {
    if namespaces.is_empty() || namespaces.iter().any(|name| !valid_namespace(name)) {
        return Err(invalid(
            "a nonempty list of PostgreSQL namespaces outside pg_* is required",
        ));
    }
    require_idle_connection(client, "check query catalog connection")?;
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(|source| database_error("begin read-only query catalog export", source))?;
    tx.batch_execute("SET LOCAL search_path = pg_catalog, pg_temp")
        .map_err(|source| database_error("configure query catalog export", source))?;

    let found: BTreeSet<String> = tx
        .query(
            "SELECT nspname::text FROM pg_catalog.pg_namespace WHERE nspname = ANY($1::text[])",
            &[&namespaces],
        )?
        .into_iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    if let Some(name) = namespaces.iter().find(|name| !found.contains(**name)) {
        return Err(invalid(format!("unknown namespace {name:?}")));
    }

    let mut relations = BTreeMap::new();
    for row in tx.query(RELATIONS, &[&namespaces])? {
        let kind = match row.try_get::<_, &str>("kind")? {
            "r" => RelationKind::Table,
            "p" => RelationKind::PartitionedTable,
            "v" => RelationKind::View,
            "m" => RelationKind::MaterializedView,
            kind => return Err(invalid(format!("unknown relation kind {kind:?}"))),
        };
        relations.insert(
            row.try_get::<_, u32>("oid")?,
            CatalogRelation {
                schema: row.try_get("schema")?,
                name: row.try_get("name")?,
                kind,
                direct_mutations: row.try_get("direct_mutations")?,
                columns: Vec::new(),
                keys: Vec::new(),
            },
        );
    }
    let mut custom_oids = BTreeSet::new();
    let mut column_composite_oids = BTreeSet::new();
    for row in tx.query(COLUMNS, &[&namespaces])? {
        let relation = relations
            .get_mut(&row.try_get::<_, u32>("relation_oid")?)
            .ok_or_else(|| invalid("column references an unknown relation"))?;
        let data_type = CatalogTypeRef::from_row(&row, &mut custom_oids)?;
        if row.try_get("is_composite")? {
            column_composite_oids.insert(row.try_get("type_oid")?);
        }
        relation.columns.push(CatalogColumn {
            name: row.try_get("name")?,
            nullable: row.try_get("nullable")?,
            data_type,
        });
    }
    for row in tx.query(KEYS, &[&namespaces])? {
        let relation = relations
            .get_mut(&row.try_get::<_, u32>("relation_oid")?)
            .ok_or_else(|| invalid("key references an unknown relation"))?;
        relation.keys.push(CatalogKey {
            name: row.try_get("name")?,
            kind: match row.try_get::<_, Option<&str>>("kind")? {
                Some("p") => KeyKind::PrimaryKey,
                Some("u") => KeyKind::UniqueConstraint,
                None => KeyKind::UniqueIndex,
                Some(kind) => return Err(invalid(format!("unknown key kind {kind:?}"))),
            },
            columns: row.try_get("columns")?,
        });
    }
    let (routines, composites) =
        routines::export(&mut tx, namespaces, column_composite_oids, &mut custom_oids)?;
    let custom_oids: Vec<_> = custom_oids.into_iter().collect();
    let types = tx
        .query(TYPES, &[&namespaces, &custom_oids])?
        .into_iter()
        .map(|row| {
            Ok(CatalogType {
                schema: row.try_get("schema")?,
                name: row.try_get("name")?,
                enum_labels: row.try_get("enum_labels")?,
                extension: row.try_get("extension")?,
            })
        })
        .collect::<Result<_, ::postgres::Error>>()?;
    tx.commit()
        .map_err(|source| database_error("finish read-only query catalog export", source))?;

    let mut relations: Vec<_> = relations.into_values().collect();
    relations.sort_unstable_by(|left, right| {
        (&left.schema, &left.name).cmp(&(&right.schema, &right.name))
    });
    let catalog = Catalog {
        version: VERSION,
        namespaces: found,
        types,
        relations,
        routines,
        composites,
    };
    let mut json =
        serde_json::to_string_pretty(&catalog).map_err(|error| invalid(error.to_string()))?;
    json.push('\n');
    Ok(json)
}

impl CatalogTypeRef {
    pub(super) fn from_row(
        row: &Row,
        custom_oids: &mut BTreeSet<u32>,
    ) -> Result<Self, ::postgres::Error> {
        Ok(
            match row.try_get::<_, Option<String>>("builtin_spelling")? {
                Some(spelling) => Self::Builtin {
                    spelling,
                    name: row.try_get("type_name")?,
                    array: row.try_get("is_array")?,
                },
                None => {
                    custom_oids.insert(row.try_get("type_oid")?);
                    Self::Custom {
                        schema: row.try_get("type_schema")?,
                        name: row.try_get("type_name")?,
                        array: row.try_get("is_array")?,
                        modifiers: row
                            .try_get::<_, Option<String>>("type_modifiers")?
                            .filter(|modifiers| !modifiers.is_empty()),
                    }
                }
            },
        )
    }
}
