use std::collections::{BTreeMap, BTreeSet};

use ::postgres::{Row, Transaction};
use sqlparser::ast::{Expr, Ident};

use crate::Error;
use crate::model::{
    Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn,
    QualifiedName, Schema, Table,
};

use super::advanced_indexes::{ParsedIndexKey, PostgresIndex};
use super::sql::{canonical_default, canonical_type};
use super::type_migration::{self, CatalogTypes};
use super::types::CustomTypes;
use super::{checks, migration_plan::PostgresImplicitDrop};

const RELATIONS: &str = r"
    WITH requested AS (
        SELECT *
          FROM ROWS FROM (pg_catalog.unnest($2::text[]), pg_catalog.unnest($3::text[]))
            AS target(schema_name, table_name)
    )
    SELECT c.oid, n.nspname::text AS schema_name, c.relname::text AS table_name,
           c.relkind::text AS kind, (r.table_name IS NOT NULL) AS requested
      FROM pg_catalog.pg_class AS c
      JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
      LEFT JOIN requested AS r ON r.schema_name = n.nspname AND r.table_name = c.relname
     WHERE r.table_name IS NOT NULL OR (
               n.nspname = ANY($1::text[]) AND c.relkind IN ('r', 'p', 'f')
               -- Extensions own their member relations even in managed namespaces.
               AND NOT EXISTS (
                   SELECT FROM pg_catalog.pg_depend AS d
                    WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid
                      AND d.objsubid = 0 AND d.refclassid = 'pg_catalog.pg_extension'::regclass
                      AND d.deptype = 'e'
               )
           )
     ORDER BY n.nspname, c.relname
";

const TABLE_FEATURES: &str = r"
    SELECT feature.name
      FROM pg_catalog.pg_class AS c
      LEFT JOIN pg_catalog.pg_am AS am ON am.oid = c.relam
      CROSS JOIN LATERAL (VALUES
        ('unlogged, temporary, or shared table', c.relpersistence <> 'p' OR c.relisshared),
        ('non-heap access method or typed table', am.amname IS DISTINCT FROM 'heap' OR c.reloftype <> 0),
        ('partitioning or inheritance', c.relispartition OR EXISTS (
            SELECT FROM pg_catalog.pg_inherits AS i WHERE c.oid IN (i.inhrelid, i.inhparent)
        )),
        ('extension membership', EXISTS (
            SELECT FROM pg_catalog.pg_depend AS d
             WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid
               AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
        )),
        ('rewrite rule', EXISTS (
            SELECT FROM pg_catalog.pg_rewrite AS r WHERE r.ev_class = c.oid
        )),
        ('row-level security', c.relrowsecurity OR c.relforcerowsecurity OR EXISTS (
            SELECT FROM pg_catalog.pg_policy AS p WHERE p.polrelid = c.oid
        )),
        ('nondefault replica identity', c.relreplident <> 'd'),
        ('extended statistics', EXISTS (
            SELECT FROM pg_catalog.pg_statistic_ext AS s WHERE s.stxrelid = c.oid
        )),
        ('explicit publication membership', EXISTS (
            SELECT FROM pg_catalog.pg_publication_rel AS p WHERE p.prrelid = c.oid
        ))
      ) AS feature(name, present)
     WHERE c.oid = $1 AND feature.present
     ORDER BY feature.name
";

const COLUMNS: &str = r"
    SELECT a.attname::text AS name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
           NOT a.attnotnull AS nullable, a.attidentity::text AS identity,
           a.attgenerated <> '' AS generated,
           a.attcollation <> t.typcollation AS custom_collation,
           -- Before 14, EXTRACT was parsed and deparsed as date_part.
           -- Later releases distinguish the two functions by result type.
           CASE WHEN pg_catalog.current_setting('server_version_num')::integer < 140000
                     AND expr.default_expr = $sql$(date_part('epoch'::text, CURRENT_TIMESTAMP))::bigint$sql$
                THEN '(EXTRACT(epoch FROM CURRENT_TIMESTAMP))::bigint'
                ELSE expr.default_expr
           END AS default_expr, COALESCE(owned.serial, false) AS serial,
           (COALESCE(owned.custom, false) OR owned.quantity <> CASE
               WHEN owned.serial OR a.attidentity <> '' THEN 1 ELSE 0 END) AS unsupported_sequences
      FROM pg_catalog.pg_attribute AS a
      JOIN pg_catalog.pg_type AS t ON t.oid = a.atttypid
      LEFT JOIN pg_catalog.pg_attrdef AS ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
      CROSS JOIN LATERAL (SELECT pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_expr) AS expr
      CROSS JOIN LATERAL (
          SELECT count(*) AS quantity,
                 -- pg_get_expr quotes regclass literals with doubled apostrophes under our session settings.
                 bool_or(owner.deptype = 'a' AND expr.default_expr = pg_catalog.format(
                     'nextval(''%s''::regclass)', pg_catalog.replace(seq.oid::regclass::text, '''', '''''')
                 ) AND EXISTS (
                     SELECT FROM pg_catalog.pg_depend AS used
                      WHERE used.classid = 'pg_catalog.pg_attrdef'::regclass AND used.objid = ad.oid
                        AND used.refclassid = 'pg_catalog.pg_class'::regclass AND used.refobjid = seq.oid
                        AND used.deptype = 'n'
                 )) AS serial,
                 bool_or(seq.relpersistence <> 'p' OR s.seqtypid <> a.atttypid OR s.seqstart <> 1
                     OR s.seqincrement <> 1 OR s.seqmin <> 1 OR s.seqcache <> 1 OR s.seqcycle
                     OR s.seqmax IS DISTINCT FROM CASE s.seqtypid
                         WHEN 'pg_catalog.int2'::regtype THEN 32767::bigint
                         WHEN 'pg_catalog.int4'::regtype THEN 2147483647::bigint
                         WHEN 'pg_catalog.int8'::regtype THEN 9223372036854775807::bigint
                     END OR EXISTS (
                         SELECT FROM pg_catalog.pg_depend AS d
                          WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = seq.oid
                            AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
                     )) AS custom
            FROM pg_catalog.pg_depend AS owner
            JOIN pg_catalog.pg_class AS seq ON seq.oid = owner.objid AND seq.relkind = 'S'
            JOIN pg_catalog.pg_sequence AS s ON s.seqrelid = seq.oid
           WHERE owner.classid = 'pg_catalog.pg_class'::regclass AND owner.objsubid = 0
             AND owner.refclassid = 'pg_catalog.pg_class'::regclass
             AND owner.refobjid = a.attrelid AND owner.refobjsubid = a.attnum
             AND owner.deptype IN ('a', 'i')
      ) AS owned
     WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
     ORDER BY a.attnum
";

const CONSTRAINTS: &str = r"
    SELECT k.conname::text AS name, k.contype::text AS kind, k.convalidated AS validated,
           ((k.contype = 'c' OR k.convalidated) AND NOT k.condeferrable AND NOT k.condeferred
               AND k.conislocal AND k.coninhcount = 0 AND k.conparentid = 0
               AND COALESCE((pg_catalog.to_jsonb(k)->>'conenforced')::boolean, true)
               AND NOT COALESCE((pg_catalog.to_jsonb(k)->>'conperiod')::boolean, false)
               -- PostgreSQL before 15 only supports actions on the full foreign key.
               AND (k.contype <> 'f' OR (k.confmatchtype = 's'
                    AND pg_catalog.to_jsonb(k)->>'confdelsetcols' IS NULL))
               AND (k.contype NOT IN ('c', 'n') OR NOT k.connoinherit)
               AND (k.contype <> 'c' OR NOT EXISTS (
                   SELECT FROM pg_catalog.pg_depend AS d
                    WHERE d.classid = 'pg_catalog.pg_constraint'::regclass AND d.objid = k.oid
                      AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
               ))
           ) AS supported_options,
           CASE WHEN k.contype = 'c' THEN pg_catalog.pg_get_expr(k.conbin, k.conrelid) END
               AS check_expression,
           ARRAY(SELECT a.attname::text
                   FROM pg_catalog.unnest(k.conkey) WITH ORDINALITY AS names(attnum, position)
                   LEFT JOIN pg_catalog.pg_attribute AS a ON a.attrelid = k.conrelid
                      AND a.attnum = names.attnum AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY names.position) AS columns,
           n.nspname::text AS referenced_schema, ref.relname::text AS referenced_table,
           ARRAY(SELECT a.attname::text
                   FROM pg_catalog.unnest(k.confkey) WITH ORDINALITY AS names(attnum, position)
                   LEFT JOIN pg_catalog.pg_attribute AS a ON a.attrelid = k.confrelid
                      AND a.attnum = names.attnum AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY names.position) AS referenced_columns,
           k.confupdtype::text AS on_update, k.confdeltype::text AS on_delete
      FROM pg_catalog.pg_constraint AS k
      LEFT JOIN pg_catalog.pg_class AS ref ON ref.oid = k.confrelid
      LEFT JOIN pg_catalog.pg_namespace AS n ON n.oid = ref.relnamespace
     WHERE k.conrelid = $1
     ORDER BY k.conname, k.oid
";

const INDEXES: &str = r"
    SELECT c.relname::text AS name, i.indisunique AS is_unique,
           -- A foreign key's conindid points to its target, which can be a standalone unique index.
           EXISTS (SELECT FROM pg_catalog.pg_constraint AS k
                    WHERE k.conindid = i.indexrelid AND k.contype IN ('p', 'u', 'x')) AS constrained,
           (am.amname = 'btree' AND i.indnatts = i.indnkeyatts
               -- PostgreSQL before 15 always treats nulls as distinct.
               AND NOT COALESCE((pg_catalog.to_jsonb(i)->>'indnullsnotdistinct')::boolean, false)
               AND i.indisvalid AND i.indisready AND i.indislive
               AND NOT i.indisclustered AND NOT i.indisreplident
               AND c.reloptions IS NULL AND c.reltablespace = 0
               AND NOT EXISTS (
                   SELECT FROM pg_catalog.pg_depend AS d
                    WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid
                      AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
               )
               AND NOT EXISTS (
                   SELECT FROM pg_catalog.generate_series(0, i.indnkeyatts - 1) AS key(position)
                    LEFT JOIN pg_catalog.pg_attribute AS a ON a.attrelid = i.indrelid
                       AND a.attnum = i.indkey[key.position] AND a.attnum > 0 AND NOT a.attisdropped
                    LEFT JOIN pg_catalog.pg_attribute AS index_key ON index_key.attrelid = i.indexrelid
                       AND index_key.attnum = key.position + 1
                    LEFT JOIN pg_catalog.pg_type AS result_type ON result_type.oid = index_key.atttypid
                    LEFT JOIN pg_catalog.pg_opclass AS op ON op.oid = i.indclass[key.position]
                    WHERE (i.indkey[key.position] <> 0 AND a.attnum IS NULL)
                       OR op.opcdefault IS DISTINCT FROM true
                       OR index_key.attoptions IS NOT NULL
                       -- Supported expressions derive their collation from default-collated inputs.
                       OR (CASE WHEN i.indkey[key.position] = 0 THEN result_type.typcollation
                                ELSE a.attcollation END) IS DISTINCT FROM i.indcollation[key.position]
                       OR i.indoption[key.position] NOT BETWEEN 0 AND 3
               )
           ) AS supported,
           ARRAY(SELECT a.attname::text
                   FROM pg_catalog.generate_series(0, i.indnkeyatts - 1) AS key(position)
                   LEFT JOIN pg_catalog.pg_attribute AS a ON a.attrelid = i.indrelid
                      AND a.attnum = i.indkey[key.position] AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY key.position) AS columns,
           (i.indexprs IS NOT NULL OR i.indpred IS NOT NULL) AS advanced,
           pg_catalog.pg_get_expr(i.indpred, i.indrelid) AS predicate,
           ARRAY(SELECT CASE WHEN i.indkey[key.position] = 0
                             THEN pg_catalog.pg_get_indexdef(i.indexrelid, key.position + 1, false)
                         END
                   FROM pg_catalog.generate_series(0, i.indnkeyatts - 1) AS key(position)
                  ORDER BY key.position) AS expressions,
           i.indoption::smallint[] AS options
      FROM pg_catalog.pg_index AS i
      JOIN pg_catalog.pg_class AS c ON c.oid = i.indexrelid
      JOIN pg_catalog.pg_am AS am ON am.oid = c.relam
     WHERE i.indrelid = $1
     ORDER BY c.relname
";

const DROP_DEPENDENCIES: &str = r"
    WITH tables AS (
        SELECT c.oid, n.nspname::text AS schema_name, c.relname::text AS table_name
          FROM pg_catalog.pg_class AS c
          JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
         WHERE c.oid = ANY($1::oid[])
    )
    SELECT t.schema_name, t.table_name, k.conname::text AS name, 'constraint'::text AS kind,
           NULL::text AS owning_constraint, a.attname::text AS owning_column
      FROM tables AS t
      JOIN pg_catalog.pg_constraint AS k ON k.conrelid = t.oid
      LEFT JOIN pg_catalog.pg_attribute AS a ON k.contype = 'n' AND a.attrelid = t.oid
                 AND a.attnum = k.conkey[1]
    UNION ALL
    SELECT t.schema_name, t.table_name, c.relname::text, 'index',
           k.conname::text, NULL::text
      FROM tables AS t
      JOIN pg_catalog.pg_index AS i ON i.indrelid = t.oid
      JOIN pg_catalog.pg_class AS c ON c.oid = i.indexrelid
      LEFT JOIN pg_catalog.pg_constraint AS k ON k.conrelid = t.oid
                 AND k.conindid = i.indexrelid AND k.contype IN ('p', 'u', 'x')
    UNION ALL
    SELECT t.schema_name, t.table_name, s.relname::text, 'sequence',
           NULL::text, a.attname::text
      FROM tables AS t
      JOIN pg_catalog.pg_depend AS d ON d.refclassid = 'pg_catalog.pg_class'::regclass
                 AND d.refobjid = t.oid AND d.refobjsubid > 0
                 AND d.classid = 'pg_catalog.pg_class'::regclass AND d.deptype IN ('a', 'i')
      JOIN pg_catalog.pg_class AS s ON s.oid = d.objid AND s.relkind = 'S'
      JOIN pg_catalog.pg_attribute AS a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
    UNION ALL
    SELECT t.schema_name, t.table_name, g.tgname::text, 'trigger',
           NULL::text, NULL::text
      FROM tables AS t
      JOIN pg_catalog.pg_trigger AS g ON g.tgrelid = t.oid AND NOT g.tgisinternal
     ORDER BY schema_name, table_name, kind, name
";

#[derive(Default)]
pub(super) struct ImplicitDrops(BTreeMap<QualifiedName, Vec<DropDependency>>);

struct DropDependency {
    name: String,
    kind: DropDependencyKind,
    owning_constraint: Option<String>,
    owning_column: Option<String>,
}

#[derive(PartialEq)]
enum DropDependencyKind {
    Constraint,
    Index,
    Sequence,
    Trigger,
}

impl ImplicitDrops {
    pub(super) fn for_table<'a>(
        &'a self,
        table: &'a QualifiedName,
    ) -> impl Iterator<Item = PostgresImplicitDrop> + 'a {
        self.matching(table, |_| true)
    }

    pub(super) fn for_constraint(
        &self,
        table: &QualifiedName,
        constraint: &str,
    ) -> Vec<PostgresImplicitDrop> {
        self.matching(table, |item| {
            item.owning_constraint.as_deref() == Some(constraint)
        })
        .collect()
    }

    pub(super) fn for_not_null(
        &self,
        table: &QualifiedName,
        column: &str,
    ) -> Vec<PostgresImplicitDrop> {
        self.matching(table, |item| {
            item.kind == DropDependencyKind::Constraint
                && item.owning_column.as_deref() == Some(column)
        })
        .collect()
    }

    pub(super) fn for_column(
        &self,
        table: &QualifiedName,
        column: &str,
    ) -> Vec<PostgresImplicitDrop> {
        self.matching(table, |item| item.owning_column.as_deref() == Some(column))
            .collect()
    }

    fn matching<'a>(
        &'a self,
        table: &'a QualifiedName,
        predicate: impl Fn(&DropDependency) -> bool + 'a,
    ) -> impl Iterator<Item = PostgresImplicitDrop> + 'a {
        self.0
            .get(table)
            .into_iter()
            .flatten()
            .filter_map(move |item| {
                if !predicate(item) {
                    return None;
                }
                let schema = table.schema.clone();
                let table = table.name.clone();
                let name = item.name.clone();
                Some(match item.kind {
                    DropDependencyKind::Constraint => PostgresImplicitDrop::Constraint {
                        schema,
                        table,
                        name,
                    },
                    DropDependencyKind::Index => PostgresImplicitDrop::Index {
                        schema,
                        table,
                        name,
                    },
                    DropDependencyKind::Sequence => PostgresImplicitDrop::Sequence {
                        schema,
                        table,
                        name,
                    },
                    DropDependencyKind::Trigger => PostgresImplicitDrop::Trigger {
                        schema,
                        table,
                        name,
                    },
                })
            })
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct LiveSchema {
    pub schema: Schema,
    pub(super) postgres_types: CatalogTypes,
    table_names_by_oid: BTreeMap<u32, String>,
}

impl LiveSchema {
    pub(super) fn inspect_implicit_drops(
        &self,
        tx: &mut Transaction<'_>,
    ) -> Result<ImplicitDrops, Error> {
        let mut drops = ImplicitDrops::default();
        let table_oids = self.table_names_by_oid.keys().copied().collect::<Vec<_>>();
        if table_oids.is_empty() {
            return Ok(drops);
        }
        for row in tx.query(DROP_DEPENDENCIES, &[&table_oids])? {
            let table = QualifiedName {
                schema: row.try_get("schema_name")?,
                name: row.try_get("table_name")?,
            };
            let kind = match row.try_get::<_, &str>("kind")? {
                "constraint" => DropDependencyKind::Constraint,
                "index" => DropDependencyKind::Index,
                "sequence" => DropDependencyKind::Sequence,
                "trigger" => DropDependencyKind::Trigger,
                kind => {
                    return Err(Error::Unsupported(format!(
                        "unknown drop dependency {kind:?}"
                    )));
                }
            };
            drops.0.entry(table).or_default().push(DropDependency {
                name: row.try_get("name")?,
                kind,
                owning_constraint: row.try_get("owning_constraint")?,
                owning_column: row.try_get("owning_column")?,
            });
        }
        Ok(drops)
    }

    pub(super) fn lock_tables(&self, tx: &mut Transaction<'_>) -> Result<(), Error> {
        for name in self.table_names_by_oid.values() {
            let statement = format!("LOCK TABLE ONLY {name} IN SHARE UPDATE EXCLUSIVE MODE");
            tx.batch_execute(&statement)
                .map_err(|source| super::database_error(&statement, source))?;
        }
        Ok(())
    }
}

pub(super) fn inspect(
    tx: &mut Transaction<'_>,
    desired: &Schema,
    allow_drops: bool,
) -> Result<LiveSchema, Error> {
    let (table_schemas, table_names): (Vec<_>, Vec<_>) = desired
        .tables
        .keys()
        .map(|name| (name.schema.as_str(), name.name.as_str()))
        .unzip();
    let explicit_schemas: Vec<_> = desired.schemas.iter().map(String::as_str).collect();
    let namespaces: Vec<_> = explicit_schemas
        .iter()
        .chain(&table_schemas)
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let schemas = tx
        .query(
            "SELECT nspname::text FROM pg_catalog.pg_namespace WHERE nspname = ANY($1::text[])",
            &[&namespaces],
        )?
        .into_iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let mut existing = Schema {
        schemas,
        ..Schema::default()
    };
    let mut table_names_by_oid = BTreeMap::new();
    for relation in tx.query(
        RELATIONS,
        &[&explicit_schemas, &table_schemas, &table_names],
    )? {
        let qualified = QualifiedName {
            schema: relation.try_get("schema_name")?,
            name: relation.try_get("table_name")?,
        };
        let mut table = Table::default();
        if relation.try_get::<_, bool>("requested")? || allow_drops {
            let kind: &str = relation.try_get("kind")?;
            if kind == "r" {
                let oid: u32 = relation.try_get("oid")?;
                inspect_table(tx, oid, &mut table, &desired.postgres_types)?;
                table_names_by_oid.insert(oid, qualified.quoted());
            } else {
                table.unsupported.push(format!(
                    "existing relation is {}",
                    match kind {
                        "p" => "a partitioned table",
                        "f" => "a foreign table",
                        "v" => "a view",
                        "m" => "a materialized view",
                        "S" => "a sequence",
                        "i" | "I" => "an index",
                        "c" => "a composite type",
                        _ => "a non-table relation",
                    }
                ));
            }
        }
        existing.tables.insert(qualified, table);
    }
    Ok(LiveSchema {
        schema: existing,
        postgres_types: type_migration::inspect(tx, &desired.postgres_types)?,
        table_names_by_oid,
    })
}

fn inspect_table(
    tx: &mut Transaction<'_>,
    oid: u32,
    table: &mut Table,
    types: &CustomTypes,
) -> Result<(), Error> {
    for row in tx.query(TABLE_FEATURES, &[&oid])? {
        table.unsupported.push(row.try_get(0)?);
    }
    for row in tx.query(COLUMNS, &[&oid])? {
        read_column(&row, table, types)?;
    }
    for row in tx.query(CONSTRAINTS, &[&oid])? {
        read_constraint(&row, table)?;
    }
    for row in tx.query(INDEXES, &[&oid])? {
        read_index(&row, table)?;
    }
    Ok(())
}

fn read_column(row: &Row, table: &mut Table, types: &CustomTypes) -> Result<(), Error> {
    let name: String = row.try_get("name")?;
    let raw_type: String = row.try_get("data_type")?;
    let (logical, data_type) = match types.catalog_column_type(&raw_type) {
        Some((logical, physical)) => (Some(logical), physical),
        None => {
            let physical = canonical_type(&raw_type).unwrap_or_else(|| {
                table
                    .unsupported
                    .push(format!("column {name:?} uses type {raw_type:?}"));
                raw_type
            });
            (None, physical)
        }
    };
    let serial = row.try_get("serial")?;
    let generation = match row.try_get::<_, &str>("identity")? {
        "" if serial => Generation::Serial,
        "" => Generation::None,
        "a" => Generation::IdentityAlways,
        "d" => Generation::IdentityByDefault,
        _ => {
            table
                .unsupported
                .push(format!("column {name:?} uses an unknown identity mode"));
            Generation::None
        }
    };
    if row.try_get("generated")? {
        table
            .unsupported
            .push(format!("column {name:?} is a generated expression"));
    }
    if row.try_get("custom_collation")? {
        table
            .unsupported
            .push(format!("column {name:?} uses a nondefault collation"));
    }
    if row.try_get("unsupported_sequences")? {
        table
            .unsupported
            .push(format!("column {name:?} owns unsupported sequences"));
    }
    let mut default = None;
    if generation == Generation::None
        && let Some(expression) = row.try_get::<_, Option<String>>("default_expr")?
    {
        default = canonical_default(&expression, &data_type)
            .or_else(|| types.catalog_default(&expression, logical.as_deref()?))
            .unwrap_or_else(|| {
                table
                    .unsupported
                    .push(format!("column {name:?} uses default {expression:?}"));
                Some(expression)
            });
    }
    table.columns.push(Column {
        name,
        data_type,
        nullable: row.try_get("nullable")?,
        default,
        generation,
    });
    Ok(())
}

fn read_constraint(row: &Row, table: &mut Table) -> Result<(), Error> {
    let name: String = row.try_get("name")?;
    let kind: &str = row.try_get("kind")?;
    let options_supported = row.try_get("supported_options")?;
    if kind == "n" && options_supported {
        // PostgreSQL 18+ also records NOT NULL in pg_constraint. attnotnull already covers it.
        return Ok(());
    }
    if !options_supported {
        table
            .unsupported
            .push(format!("constraint {name:?} uses unsupported options"));
        return Ok(());
    }
    if kind == "c" {
        let Some(expression) = row.try_get::<_, Option<&str>>("check_expression")? else {
            table
                .unsupported
                .push(format!("CHECK constraint {name:?} has no expression"));
            return Ok(());
        };
        match checks::catalogued(name, expression, table, row.try_get("validated")?) {
            Ok(check) => table.postgres_checks.push(check),
            Err(error) => table.unsupported.push(error.to_string()),
        }
        return Ok(());
    }
    let columns = key_columns(row, "columns")?;
    let constraint = match (kind, columns) {
        ("p", Some(columns)) => Some(ConstraintKind::PrimaryKey(columns)),
        ("u", Some(columns)) => Some(ConstraintKind::Unique(columns)),
        ("f", Some(columns)) => read_foreign_key(row, columns)?,
        _ => None,
    };
    match constraint {
        Some(kind) => table.constraints.push(Constraint {
            name: Some(name),
            kind,
        }),
        None => table
            .unsupported
            .push(format!("constraint {name:?} has an unsupported definition")),
    }
    Ok(())
}

fn read_foreign_key(row: &Row, columns: Vec<String>) -> Result<Option<ConstraintKind>, Error> {
    let Some(schema) = row.try_get("referenced_schema")? else {
        return Ok(None);
    };
    let Some(name) = row.try_get("referenced_table")? else {
        return Ok(None);
    };
    let Some(referenced_columns) = key_columns(row, "referenced_columns")? else {
        return Ok(None);
    };
    let Some(on_update) = foreign_key_action(row.try_get("on_update")?) else {
        return Ok(None);
    };
    let Some(on_delete) = foreign_key_action(row.try_get("on_delete")?) else {
        return Ok(None);
    };
    Ok(Some(ConstraintKind::ForeignKey {
        columns,
        referenced_table: QualifiedName { schema, name },
        referenced_columns,
        on_update,
        on_delete,
    }))
}

fn foreign_key_action(action: &str) -> Option<ForeignKeyAction> {
    match action {
        "a" => Some(ForeignKeyAction::NoAction),
        "r" => Some(ForeignKeyAction::Restrict),
        "c" => Some(ForeignKeyAction::Cascade),
        "n" => Some(ForeignKeyAction::SetNull),
        "d" => Some(ForeignKeyAction::SetDefault),
        _ => None,
    }
}

fn read_index(row: &Row, table: &mut Table) -> Result<(), Error> {
    let name: String = row.try_get("name")?;
    let constrained = row.try_get("constrained")?;
    let supported: bool = row.try_get("supported")?;
    let advanced: bool = row.try_get("advanced")?;
    let options: Vec<i16> = row.try_get("options")?;
    if !supported || (constrained && (advanced || options.iter().any(|&option| option != 0))) {
        table
            .unsupported
            .push(format!("index {name:?} has an unsupported definition"));
        return Ok(());
    }
    if !constrained {
        if advanced {
            return read_advanced_index(row, table, name, &options);
        }
        let Some(columns) = key_columns(row, "columns")? else {
            table
                .unsupported
                .push(format!("index {name:?} does not use plain columns"));
            return Ok(());
        };
        table.indexes.push(Index {
            name,
            columns: columns
                .into_iter()
                .zip(options)
                .map(|(name, option)| IndexColumn {
                    name,
                    descending: option & 1 != 0,
                    nulls_first: option & 2 != 0,
                })
                .collect(),
            unique: row.try_get("is_unique")?,
        });
    }
    Ok(())
}

fn read_advanced_index(
    row: &Row,
    table: &mut Table,
    name: String,
    options: &[i16],
) -> Result<(), Error> {
    let columns: Vec<Option<String>> = row.try_get("columns")?;
    let expressions: Vec<Option<String>> = row.try_get("expressions")?;
    let predicate: Option<String> = row.try_get("predicate")?;
    let unique = row.try_get("is_unique")?;
    let keys = columns
        .into_iter()
        .zip(expressions)
        .zip(options)
        .map(|((column, expression), option)| {
            let expression = match (column, expression) {
                (Some(column), None) => Expr::Identifier(Ident::with_quote('"', column)),
                (None, Some(expression)) => checks::parse_expression(&expression)?,
                _ => return Err(Error::Unsupported("could not read index key".into())),
            };
            Ok(ParsedIndexKey::new(
                expression,
                option & 1 != 0,
                option & 2 != 0,
            ))
        })
        .collect::<Result<Vec<_>, _>>();
    let predicate = predicate
        .as_deref()
        .map(checks::parse_expression)
        .transpose();
    match keys.and_then(|keys| predicate.map(|predicate| (keys, predicate))) {
        Ok((keys, predicate)) => match PostgresIndex::new(name, unique, keys, predicate, table) {
            Ok(index) => table.postgres_indexes.push(index),
            Err(error) => table.unsupported.push(error.to_string()),
        },
        Err(error) => table.unsupported.push(format!(
            "index {name:?} has an unsupported definition: {error}"
        )),
    }
    Ok(())
}

fn key_columns(row: &Row, column: &str) -> Result<Option<Vec<String>>, Error> {
    let names = row.try_get::<_, Vec<Option<String>>>(column)?;
    Ok(names.into_iter().collect())
}
