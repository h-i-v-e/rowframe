use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use serde::{Deserialize, Serialize};

use crate::{
    Error,
    model::{self, Constraint, ConstraintKind, Index, IndexColumn, QualifiedName},
    query::is_builtin_composite,
};

use super::{
    query_routines::QueryRoutines,
    sql::{canonical_type, valid_identifier},
    types::{CustomTypes, canonical_name},
};

#[cfg(feature = "postgres-catalog")]
mod export;
mod routines;

#[cfg(feature = "postgres-catalog")]
pub use export::export_query_catalog;

use routines::{CatalogComposite, CatalogRoutine};

const VERSION: u32 = 2;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u32,
    namespaces: BTreeSet<String>,
    types: Vec<CatalogType>,
    relations: Vec<CatalogRelation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    routines: Vec<CatalogRoutine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    composites: Vec<CatalogComposite>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogType {
    schema: String,
    name: String,
    enum_labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extension: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogRelation {
    schema: String,
    name: String,
    kind: RelationKind,
    #[serde(default, skip_serializing_if = "is_false")]
    direct_mutations: bool,
    columns: Vec<CatalogColumn>,
    keys: Vec<CatalogKey>,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RelationKind {
    Table,
    PartitionedTable,
    View,
    MaterializedView,
}

impl RelationKind {
    fn is_view(self) -> bool {
        matches!(self, Self::View | Self::MaterializedView)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogColumn {
    name: String,
    nullable: bool,
    #[serde(rename = "type")]
    data_type: CatalogTypeRef,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum CatalogTypeRef {
    Builtin {
        name: String,
        spelling: String,
        array: bool,
    },
    Custom {
        schema: String,
        name: String,
        array: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modifiers: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogKey {
    name: String,
    kind: KeyKind,
    columns: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KeyKind {
    PrimaryKey,
    UniqueConstraint,
    UniqueIndex,
}

pub(crate) fn import(
    snapshot: &str,
) -> Result<(model::Schema, BTreeSet<QualifiedName>, QueryRoutines), Error> {
    let catalog: Catalog =
        serde_json::from_str(snapshot).map_err(|error| invalid(error.to_string()))?;
    if catalog.version == 1 {
        if !catalog.routines.is_empty() || !catalog.composites.is_empty() {
            return Err(invalid("routine and composite metadata requires version 2"));
        }
    } else if catalog.version != VERSION {
        return Err(invalid(format!("unsupported version {}", catalog.version)));
    }
    if catalog.namespaces.is_empty() || catalog.namespaces.iter().any(|name| !valid_namespace(name))
    {
        return Err(invalid("invalid or empty namespace selection"));
    }
    let mut custom_types = CustomTypes::default();
    for ty in catalog.types {
        if !valid_identifier(&ty.schema)
            || !valid_identifier(&ty.name)
            || ty
                .extension
                .as_deref()
                .is_some_and(|name| !valid_identifier(name))
        {
            return Err(invalid(format!(
                "invalid custom type {:?}.{:?}",
                ty.schema, ty.name
            )));
        }
        let name = canonical_name(&ty.schema, &ty.name);
        if custom_types.contains(&name) {
            return Err(invalid(format!("duplicate type {name}")));
        }
        custom_types.register_catalog_type(&ty.schema, &ty.name, ty.enum_labels, ty.extension)?;
    }

    let mut tables = BTreeMap::new();
    let mut mutation_targets = BTreeSet::new();
    for relation in catalog.relations {
        if !catalog.namespaces.contains(&relation.schema) || !valid_identifier(&relation.name) {
            return Err(invalid(format!(
                "invalid relation {:?}.{:?}",
                relation.schema, relation.name
            )));
        }
        let direct_mutations = relation.direct_mutations && !relation.kind.is_view();
        let (name, table) = relation.into_model(&custom_types)?;
        if direct_mutations {
            mutation_targets.insert(name.clone());
        }
        match tables.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(table);
            }
            Entry::Occupied(entry) => {
                return Err(invalid(format!(
                    "duplicate relation {}",
                    entry.key().quoted()
                )));
            }
        }
    }

    let model = model::Schema {
        schemas: catalog.namespaces,
        tables,
        postgres_types: custom_types,
    };
    let routines = routines::import(catalog.routines, catalog.composites, &model)?;
    Ok((model, mutation_targets, routines))
}

impl CatalogRelation {
    fn into_model(self, types: &CustomTypes) -> Result<(QualifiedName, model::Table), Error> {
        let mut column_names = BTreeSet::new();
        for column in &self.columns {
            if !valid_identifier(&column.name) || !column_names.insert(column.name.as_str()) {
                return Err(invalid(format!(
                    "invalid or duplicate column {:?} in {:?}",
                    column.name, self.name
                )));
            }
        }
        let mut key_names = BTreeSet::new();
        for key in &self.keys {
            if self.kind.is_view()
                || !valid_identifier(&key.name)
                || key.columns.is_empty()
                || !key
                    .columns
                    .iter()
                    .all(|name| column_names.contains(name.as_str()))
                || !key_names.insert(key.name.as_str())
            {
                return Err(invalid(format!(
                    "invalid or duplicate key {:?} in {:?}",
                    key.name, self.name
                )));
            }
        }
        let columns = self
            .columns
            .into_iter()
            .map(|column| {
                Ok(model::Column {
                    name: column.name,
                    data_type: column.data_type.spelling(types)?,
                    nullable: self.kind.is_view() || column.nullable,
                    default: None,
                    generation: model::Generation::None,
                })
            })
            .collect::<Result<_, Error>>()?;
        let mut table = model::Table {
            columns,
            ..Default::default()
        };
        for key in self.keys {
            key.apply(&mut table);
        }
        let name = QualifiedName {
            schema: self.schema,
            name: self.name,
        };
        Ok((name, table))
    }
}

impl CatalogTypeRef {
    fn spelling(self, custom_types: &CustomTypes) -> Result<String, Error> {
        let (mut spelling, array) = match self {
            Self::Builtin {
                name,
                spelling,
                array,
            } => {
                if !valid_identifier(&name) || spelling.is_empty() || spelling.contains('\0') {
                    return Err(invalid(format!("invalid built-in type {name:?}")));
                }
                let spelling = match (name.as_str(), spelling.as_str()) {
                    // A bare bpchar catalog type has no length typmod.
                    ("bpchar", "character" | "bpchar") => "character".into(),
                    ("char", _) => "\"char\"".into(),
                    ("varbit", _) => {
                        canonical_type(&spelling).unwrap_or_else(|| "bit varying".into())
                    }
                    _ => canonical_type(&spelling).unwrap_or_else(|| {
                        // Match system row types to their namespace-qualified field definitions.
                        if is_builtin_composite(&name) {
                            return canonical_name("pg_catalog", &name);
                        }
                        if spelling.starts_with("pg_catalog.")
                            && spelling == canonical_name("pg_catalog", &name)
                        {
                            return spelling;
                        }
                        name
                    }),
                };
                (spelling, array)
            }
            Self::Custom {
                schema,
                name,
                array,
                modifiers,
            } => {
                let mut qualified = canonical_name(&schema, &name);
                if !custom_types.contains(&qualified) {
                    return Err(invalid(format!("unknown custom type {qualified}")));
                }
                if let Some(modifiers) = modifiers {
                    if !modifiers.starts_with('(') || !modifiers.ends_with(')') {
                        return Err(invalid(format!("invalid type modifiers for {qualified}")));
                    }
                    let modified = format!("{qualified}{modifiers}");
                    qualified = custom_types.logical_column_type(&modified).ok_or_else(|| {
                        invalid(format!("invalid type modifiers for {qualified}"))
                    })?;
                }
                (qualified, array)
            }
        };
        if array {
            spelling.push_str("[]");
        }
        Ok(spelling)
    }
}

impl CatalogKey {
    fn apply(self, table: &mut model::Table) {
        let kind = match self.kind {
            KeyKind::PrimaryKey => ConstraintKind::PrimaryKey(self.columns),
            KeyKind::UniqueConstraint => ConstraintKind::Unique(self.columns),
            KeyKind::UniqueIndex => {
                table.indexes.push(Index {
                    name: self.name,
                    columns: self
                        .columns
                        .into_iter()
                        .map(|name| IndexColumn {
                            name,
                            descending: false,
                            nulls_first: false,
                        })
                        .collect(),
                    unique: true,
                });
                return;
            }
        };
        table.constraints.push(Constraint {
            name: Some(self.name),
            kind,
        });
    }
}

fn valid_namespace(name: &str) -> bool {
    valid_identifier(name) && !name.starts_with("pg_")
}

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::InvalidSchema(format!("PostgreSQL query catalog: {message}"))
}
