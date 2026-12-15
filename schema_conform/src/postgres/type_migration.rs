use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use ::postgres::Transaction;
use sqlparser::{
    ast::{Expr, Value},
    dialect::PostgreSqlDialect,
    parser::Parser,
    tokenizer::Token,
};

use crate::{
    Error,
    model::{QualifiedName, Schema},
};

use super::{
    migration_plan::{
        PostgresMigrationAction, PostgresMigrationOperation, PostgresMigrationOperationKind,
        PostgresMigrationTarget,
    },
    types::{CustomType, CustomTypes, quote_literal},
};

const TYPES: &str = "
    WITH requested AS (
        SELECT *
          FROM ROWS FROM (pg_catalog.unnest($1::text[]), pg_catalog.unnest($2::text[]))
            AS target(schema_name, type_name)
    )
    SELECT t.oid, n.nspname::text AS schema_name, t.typname::text AS type_name,
           t.typtype = 'e' AS is_enum,
           EXISTS (
               SELECT FROM pg_catalog.pg_depend AS d
                WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = t.oid
                  AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
           ) AS extension_owned,
           ARRAY(SELECT e.enumlabel::text FROM pg_catalog.pg_enum AS e
                  WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder) AS labels
      FROM requested AS r
      JOIN pg_catalog.pg_namespace AS n ON n.nspname = r.schema_name
      JOIN pg_catalog.pg_type AS t ON t.typnamespace = n.oid AND t.typname = r.type_name
     WHERE t.typisdefined
";

#[derive(Debug, Default, PartialEq)]
pub(super) struct CatalogTypes(BTreeMap<String, CatalogType>);

#[derive(Default)]
pub(super) struct TypePlan<'a> {
    pub(super) operations: Vec<PostgresMigrationOperation>,
    pub(super) added_labels: Vec<AddedEnumLabel<'a>>,
}

pub(super) struct AddedEnumLabel<'a> {
    pub(super) identity: &'a str,
    pub(super) label: &'a str,
}

#[derive(Debug, PartialEq)]
struct CatalogType {
    oid: u32,
    is_enum: bool,
    extension_owned: bool,
    labels: Vec<String>,
}

impl CatalogTypes {
    #[cfg(feature = "postgres-exceptions")]
    pub(super) fn first_existing_enum<'a>(&self, desired: &'a CustomTypes) -> Option<&'a str> {
        desired.declarations().find_map(|(name, _, kind)| {
            (matches!(kind, CustomType::Enum(_)) && self.0.contains_key(name)).then_some(name)
        })
    }
}

pub(super) fn inspect(
    tx: &mut Transaction<'_>,
    desired: &CustomTypes,
) -> Result<CatalogTypes, Error> {
    let (schemas, names): (Vec<_>, Vec<_>) = desired
        .declarations()
        .map(|(_, name, _)| (name.schema.as_str(), name.name.as_str()))
        .unzip();
    if schemas.is_empty() {
        return Ok(CatalogTypes::default());
    }
    tx.query(TYPES, &[&schemas, &names])?
        .into_iter()
        .map(|row| {
            let schema: &str = row.try_get("schema_name")?;
            let name: &str = row.try_get("type_name")?;
            let catalog_type = CatalogType {
                oid: row.try_get("oid")?,
                is_enum: row.try_get("is_enum")?,
                extension_owned: row.try_get("extension_owned")?,
                labels: row.try_get("labels")?,
            };
            Ok((super::types::canonical_name(schema, name), catalog_type))
        })
        .collect::<Result<_, _>>()
        .map(CatalogTypes)
}

pub(super) fn normalize_external_types<'a>(
    tx: &mut Transaction<'_>,
    desired: &'a Schema,
) -> Result<Cow<'a, Schema>, Error> {
    let registry = &desired.postgres_types;
    let types = desired
        .tables
        .values()
        .flat_map(|table| &table.columns)
        .map(|column| column.data_type.as_str())
        .filter(|name| registry.has_external_modifiers(name))
        .collect::<BTreeSet<_>>();
    let mut replacements = BTreeMap::new();
    for physical in types {
        // Preparation resolves the extension's input modifiers without evaluating a value.
        let statement = tx
            .prepare(&format!("SELECT NULL::{physical}"))
            .map_err(|source| super::database_error(&format!("resolve type {physical}"), source))?;
        let column = &statement.columns()[0];
        let catalog_type: String = tx
            .query_one(
                "SELECT pg_catalog.format_type($1, $2)",
                &[&column.type_().oid(), &column.type_modifier()],
            )?
            .try_get(0)?;
        let (_, canonical) = registry.catalog_column_type(&catalog_type).ok_or_else(|| {
            Error::Unsupported(format!(
                "PostgreSQL returned unsupported column type {catalog_type} for {physical}"
            ))
        })?;
        if physical != canonical {
            replacements.insert(physical, canonical);
        }
    }
    if replacements.is_empty() {
        return Ok(Cow::Borrowed(desired));
    }
    let mut normalized = desired.clone();
    for table in normalized.tables.values_mut() {
        for column in &mut table.columns {
            if let Some(canonical) = replacements.get(column.data_type.as_str()) {
                column.data_type.clone_from(canonical);
            }
        }
    }
    Ok(Cow::Owned(normalized))
}

pub(super) fn plan<'a>(desired: &'a Schema, live: &CatalogTypes) -> Result<TypePlan<'a>, Error> {
    let mut plan = TypePlan::default();
    for (identity, name, kind) in desired.postgres_types.declarations() {
        let existing = live.0.get(identity);
        match (kind, existing) {
            (CustomType::External, Some(_)) => {}
            (CustomType::External, None) => {
                return Err(Error::Unsupported(format!(
                    "external PostgreSQL type {identity} must exist before reconciliation"
                )));
            }
            (CustomType::Enum(labels), None) => {
                let labels = labels
                    .iter()
                    .map(|label| quote_literal(label))
                    .collect::<Vec<_>>();
                plan.operations.push(operation(
                    format!(
                        "CREATE TYPE {} AS ENUM ({})",
                        name.quoted(),
                        labels.join(", ")
                    ),
                    name,
                    PostgresMigrationAction::Create,
                ));
            }
            (CustomType::Enum(_), Some(existing)) if !existing.is_enum => {
                return Err(Error::Unsupported(format!(
                    "declared PostgreSQL enum {identity} conflicts with a live non-enum type"
                )));
            }
            (CustomType::Enum(_), Some(existing)) if existing.extension_owned => {
                return Err(Error::Unsupported(format!(
                    "declared PostgreSQL enum {identity} belongs to an extension; declare it as external"
                )));
            }
            (CustomType::Enum(labels), Some(existing)) => {
                let quoted = name.quoted();
                let additions = enum_additions(identity, &existing.labels, labels)?;
                for (label, before) in additions {
                    validate_defaults(desired, identity, &quoted, label)?;
                    plan.added_labels.push(AddedEnumLabel { identity, label });
                    let label = quote_literal(label);
                    let mut sql = format!("ALTER TYPE {quoted} ADD VALUE {label}");
                    if let Some(before) = before {
                        use std::fmt::Write;
                        write!(sql, " BEFORE {}", quote_literal(before))
                            .expect("writing to a String cannot fail");
                    }
                    plan.operations
                        .push(operation(sql, name, PostgresMigrationAction::Add));
                }
            }
        }
    }
    Ok(plan)
}

fn enum_additions<'live, 'desired>(
    name: &str,
    live: &'live [String],
    desired: &'desired [String],
) -> Result<Vec<(&'desired str, Option<&'live str>)>, Error> {
    let mut remaining = live.iter().map(String::as_str);
    let mut next = remaining.next();
    let mut additions = Vec::new();
    for label in desired {
        if next == Some(label) {
            next = remaining.next();
        } else {
            additions.push((label.as_str(), next));
        }
    }
    if next.is_some() {
        return Err(Error::Unsupported(format!(
            "PostgreSQL enum {name} cannot remove or reorder existing labels"
        )));
    }
    Ok(additions)
}

fn validate_defaults(
    desired: &Schema,
    identity: &str,
    quoted_name: &str,
    label: &str,
) -> Result<(), Error> {
    let array = format!("{quoted_name}[]");
    let quoted_label = quote_literal(label);
    for (name, table) in &desired.tables {
        for column in &table.columns {
            let Some(default) = column.default.as_deref() else {
                continue;
            };
            let uses_label = (column.data_type == quoted_name && default == quoted_label)
                || (column.data_type == array && array_uses_label(default, label));
            if uses_label {
                return Err(Error::Unsupported(format!(
                    "default on {}.{} uses new label {quoted_label} of existing PostgreSQL enum {identity}; add and commit the label before using it",
                    name.quoted(),
                    super::sql::quote_identifier(&column.name)
                )));
            }
        }
    }
    Ok(())
}

fn array_uses_label(default: &str, label: &str) -> bool {
    let has_label = || -> Option<bool> {
        let mut parser = Parser::new(&PostgreSqlDialect {})
            .try_with_sql(default)
            .ok()?;
        let expression = parser.parse_expr().ok()?;
        if parser.peek_token_ref().token != Token::EOF {
            return None;
        }
        match expression {
            Expr::Array(array) => Some(array.elem.into_iter().any(|element| {
                matches!(element, Expr::Cast { expr, .. }
                    if matches!(&*expr, Expr::Value(value)
                        if matches!(&value.value, Value::SingleQuotedString(text) if text == label)))
            })),
            Expr::Value(value) => {
                let Value::SingleQuotedString(text) = value.value else {
                    return None;
                };
                Some(array_literal_uses_label(&text, label))
            }
            _ => None,
        }
    };
    has_label().unwrap_or(false)
}

fn array_literal_uses_label(literal: &str, label: &str) -> bool {
    let Some((_, elements)) = literal.split_once('{') else {
        return false;
    };
    let mut chars = elements.chars();
    let mut value = String::new();
    let mut length = 0;
    let mut quoted = false;
    let mut explicit = false;
    while let Some(character) = chars.next() {
        match character {
            '\\' => {
                let Some(escaped) = chars.next() else {
                    return false;
                };
                value.push(escaped);
                length = value.len();
                explicit = true;
            }
            '"' => {
                quoted = !quoted;
                explicit = true;
            }
            ',' | '}' | '{' if !quoted => {
                let element = &value[..length];
                if element == label
                    && (explicit || (!element.is_empty() && !element.eq_ignore_ascii_case("NULL")))
                {
                    return true;
                }
                value.clear();
                length = 0;
                explicit = false;
            }
            whitespace if !quoted && whitespace.is_ascii_whitespace() => {
                if !value.is_empty() || explicit {
                    value.push(whitespace);
                }
            }
            other => {
                value.push(other);
                length = value.len();
            }
        }
    }
    false
}

fn operation(
    sql: String,
    name: &QualifiedName,
    action: PostgresMigrationAction,
) -> PostgresMigrationOperation {
    PostgresMigrationOperation {
        sql,
        kind: PostgresMigrationOperationKind::Ordinary,
        action,
        target: PostgresMigrationTarget::Enum {
            schema: name.schema.clone(),
            name: name.name.clone(),
        },
        implicit_drops: Vec::new(),
    }
}
