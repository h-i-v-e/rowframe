use std::collections::{BTreeMap, BTreeSet};

use ::postgres::{Row, Transaction};

use super::{CatalogComposite, CatalogRoutine, CatalogRoutineArgument, CatalogRoutineColumn};
use crate::Error;

use super::super::{CatalogTypeRef, invalid};

const ROUTINES: &str = r#"
    SELECT n.nspname::text AS schema, p.proname::text AS name,
           p.prorettype AS return_type, p.proretset AS returns_set,
           p.pronargs AS input_count, p.pronargdefaults AS default_count,
           COALESCE(p.proallargtypes, p.proargtypes::oid[]) AS arg_types,
           p.proargnames AS arg_names, p.proargmodes::text[] AS arg_modes
      FROM pg_catalog.pg_proc AS p
      JOIN pg_catalog.pg_namespace AS n ON n.oid = p.pronamespace
     WHERE n.nspname = ANY($1::text[]) AND p.prokind = 'f'
       AND p.prorettype NOT IN ('trigger'::regtype, 'event_trigger'::regtype)
     ORDER BY n.nspname::text COLLATE "C", p.proname::text COLLATE "C",
              pg_catalog.pg_get_function_identity_arguments(p.oid) COLLATE "C"
"#;

const COMPOSITES: &str = r#"
    WITH RECURSIVE composite_oids(oid) AS (
        SELECT t.oid
          FROM pg_catalog.pg_type AS t
          JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
          JOIN pg_catalog.pg_class AS c ON c.oid = t.typrelid
         WHERE t.typtype = 'c'
           AND ((n.nspname = ANY($1::text[]) AND c.relkind = 'c')
                OR t.oid = ANY($2::oid[]) OR t.typarray = ANY($2::oid[]))
        UNION
        SELECT nested.oid
          FROM composite_oids AS parent
          JOIN pg_catalog.pg_type AS t ON t.oid = parent.oid
          JOIN pg_catalog.pg_attribute AS a ON a.attrelid = t.typrelid
              AND a.attnum > 0 AND NOT a.attisdropped
          JOIN pg_catalog.pg_type AS nested ON nested.typtype = 'c'
              AND (nested.oid = a.atttypid OR nested.typarray = a.atttypid)
    )
    SELECT n.nspname::text AS schema, t.typname::text AS name,
           ARRAY(SELECT a.attname::text FROM pg_catalog.pg_attribute AS a
                  WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY a.attnum) AS col_names,
           ARRAY(SELECT a.atttypid FROM pg_catalog.pg_attribute AS a
                  WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY a.attnum) AS col_types,
           ARRAY(SELECT a.atttypmod FROM pg_catalog.pg_attribute AS a
                  WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY a.attnum) AS col_modifiers
      FROM composite_oids
      JOIN pg_catalog.pg_type AS t ON t.oid = composite_oids.oid
      JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
      JOIN pg_catalog.pg_class AS c ON c.oid = t.typrelid
     WHERE NOT (n.nspname = ANY($1::text[]) AND c.relkind IN ('r', 'p', 'v', 'm'))
     ORDER BY n.nspname::text COLLATE "C", t.typname::text COLLATE "C"
"#;

const TYPE_REFS: &str = r#"
    SELECT refs.oid AS declared_oid, refs.typmod, base.oid AS type_oid,
           ns.nspname::text AS type_schema, base.typname::text AS type_name,
           element.oid IS NOT NULL AS is_array,
           CASE WHEN ns.nspname = 'pg_catalog' AND NOT EXISTS (
               SELECT FROM pg_catalog.pg_depend AS d
                WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = base.oid
                  AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
           ) THEN CASE WHEN base.typtype = 'c'
                  THEN 'pg_catalog.' || pg_catalog.quote_ident(base.typname)
                  ELSE pg_catalog.format_type(base.oid, refs.typmod) END
           END AS builtin_spelling,
           CASE WHEN refs.typmod >= 0 THEN pg_catalog.substr(
               pg_catalog.format_type(base.oid, refs.typmod),
               pg_catalog.length(pg_catalog.format_type(base.oid, NULL)) + 1
           ) END AS type_modifiers
      FROM ROWS FROM (pg_catalog.unnest($1::oid[]), pg_catalog.unnest($2::int[]))
           AS refs(oid, typmod)
      JOIN pg_catalog.pg_type AS declared ON declared.oid = refs.oid
      LEFT JOIN pg_catalog.pg_type AS element ON element.oid = declared.typelem
          AND element.typarray = declared.oid
      JOIN pg_catalog.pg_type AS base ON base.oid = COALESCE(element.oid, declared.oid)
      JOIN pg_catalog.pg_namespace AS ns ON ns.oid = base.typnamespace
"#;

type TypeRefKey = (u32, i32);
type TypeRefs = BTreeMap<TypeRefKey, CatalogTypeRef>;

struct RoutineRow {
    schema: String,
    name: String,
    result: u32,
    returns_set: bool,
    input_count: usize,
    default_count: usize,
    arg_types: Vec<u32>,
    arg_names: Option<Vec<String>>,
    arg_modes: Option<Vec<String>>,
}

struct CompositeRow {
    schema: String,
    name: String,
    attr_names: Vec<String>,
    attr_types: Vec<u32>,
    attr_modifiers: Vec<i32>,
}

pub(in crate::postgres::query_catalog) fn export(
    tx: &mut Transaction<'_>,
    namespaces: &[&str],
    column_composite_oids: BTreeSet<u32>,
    custom_oids: &mut BTreeSet<u32>,
) -> Result<(Vec<CatalogRoutine>, Vec<CatalogComposite>), Error> {
    let routines = tx
        .query(ROUTINES, &[&namespaces])?
        .into_iter()
        .map(RoutineRow::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    let routine_types: BTreeSet<_> = routines
        .iter()
        .flat_map(|routine| {
            std::iter::once(routine.result).chain(routine.arg_types.iter().copied())
        })
        .collect();
    let composite_roots: Vec<_> = routine_types
        .union(&column_composite_oids)
        .copied()
        .collect();
    let composites = tx
        .query(COMPOSITES, &[&namespaces, &composite_roots])?
        .into_iter()
        .map(CompositeRow::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    let keys: BTreeSet<_> = routine_types
        .into_iter()
        .map(|oid| (oid, -1))
        .chain(composites.iter().flat_map(|composite| {
            composite
                .attr_types
                .iter()
                .copied()
                .zip(composite.attr_modifiers.iter().copied())
        }))
        .collect();
    let (type_oids, modifiers): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
    let mut types = BTreeMap::new();
    for row in tx.query(TYPE_REFS, &[&type_oids, &modifiers])? {
        let key = (row.try_get("declared_oid")?, row.try_get("typmod")?);
        types.insert(key, CatalogTypeRef::from_row(&row, custom_oids)?);
    }
    let routines = routines
        .into_iter()
        .map(|routine| routine.into_catalog(&types))
        .collect::<Result<_, _>>()?;
    let composites = composites
        .into_iter()
        .map(|composite| composite.into_catalog(&types))
        .collect::<Result<_, _>>()?;
    Ok((routines, composites))
}

impl RoutineRow {
    fn from_row(row: Row) -> Result<Self, ::postgres::Error> {
        Ok(Self {
            schema: row.try_get("schema")?,
            name: row.try_get("name")?,
            result: row.try_get("return_type")?,
            returns_set: row.try_get("returns_set")?,
            input_count: row.try_get::<_, i16>("input_count")? as usize,
            default_count: row.try_get::<_, i16>("default_count")? as usize,
            arg_types: row.try_get("arg_types")?,
            arg_names: row.try_get("arg_names")?,
            arg_modes: row.try_get("arg_modes")?,
        })
    }

    fn into_catalog(self, types: &TypeRefs) -> Result<CatalogRoutine, Error> {
        let mut args = Vec::with_capacity(self.input_count);
        let mut outputs = Vec::new();
        for (index, oid) in self.arg_types.into_iter().enumerate() {
            let mode = self
                .arg_modes
                .as_ref()
                .map_or("i", |modes| modes[index].as_str());
            let name = self
                .arg_names
                .as_ref()
                .map(|names| &names[index])
                .filter(|name| !name.is_empty())
                .cloned();
            let data_type = type_ref(types, oid, -1)?;
            if mode == "b" {
                outputs.push((name.clone(), data_type.clone()));
            }
            if matches!(mode, "i" | "b" | "v") {
                args.push(CatalogRoutineArgument {
                    name,
                    data_type,
                    defaulted: args.len() >= self.input_count - self.default_count,
                    variadic: mode == "v",
                });
            } else if matches!(mode, "o" | "t") {
                outputs.push((name, data_type));
            }
        }
        let columns = match outputs.as_slice() {
            [(None, _)] => Vec::new(),
            _ => outputs
                .into_iter()
                .enumerate()
                .map(|(index, (name, data_type))| CatalogRoutineColumn {
                    name: name.unwrap_or_else(|| format!("column{}", index + 1)),
                    data_type,
                })
                .collect(),
        };
        Ok(CatalogRoutine {
            schema: self.schema,
            name: self.name,
            result: type_ref(types, self.result, -1)?,
            returns_set: self.returns_set,
            args,
            columns,
        })
    }
}

impl CompositeRow {
    fn from_row(row: Row) -> Result<Self, ::postgres::Error> {
        Ok(Self {
            schema: row.try_get("schema")?,
            name: row.try_get("name")?,
            attr_names: row.try_get("col_names")?,
            attr_types: row.try_get("col_types")?,
            attr_modifiers: row.try_get("col_modifiers")?,
        })
    }

    fn into_catalog(self, types: &TypeRefs) -> Result<CatalogComposite, Error> {
        let columns = self
            .attr_names
            .into_iter()
            .zip(self.attr_types)
            .zip(self.attr_modifiers)
            .map(|((name, oid), modifiers)| {
                Ok(CatalogRoutineColumn {
                    name,
                    data_type: type_ref(types, oid, modifiers)?,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(CatalogComposite {
            schema: self.schema,
            name: self.name,
            columns,
        })
    }
}

fn type_ref(types: &TypeRefs, oid: u32, modifiers: i32) -> Result<CatalogTypeRef, Error> {
    types
        .get(&(oid, modifiers))
        .cloned()
        .ok_or_else(|| invalid(format!("unknown routine type OID {oid}")))
}
