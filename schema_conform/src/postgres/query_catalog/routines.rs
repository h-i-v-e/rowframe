use std::collections::{BTreeSet, btree_map::Entry};

use serde::{Deserialize, Serialize};

use crate::{Error, model, schema::ColumnType};

use super::{
    CatalogTypeRef, CustomTypes, QualifiedName, canonical_name, invalid, is_false, valid_identifier,
};
use crate::postgres::query_routines::{
    QueryRoutines, RoutineArgument, RoutineColumn, RoutineResult, RoutineSignature, routine_type,
};

#[cfg(feature = "postgres-catalog")]
mod export;

#[cfg(feature = "postgres-catalog")]
pub(super) use export::export;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CatalogRoutine {
    schema: String,
    name: String,
    result: CatalogTypeRef,
    #[serde(default, skip_serializing_if = "is_false")]
    returns_set: bool,
    args: Vec<CatalogRoutineArgument>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    columns: Vec<CatalogRoutineColumn>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogRoutineArgument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "type")]
    data_type: CatalogTypeRef,
    #[serde(default, skip_serializing_if = "is_false")]
    defaulted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    variadic: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CatalogComposite {
    schema: String,
    name: String,
    columns: Vec<CatalogRoutineColumn>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogRoutineColumn {
    name: String,
    #[serde(rename = "type")]
    data_type: CatalogTypeRef,
}

pub(super) fn import(
    routines: Vec<CatalogRoutine>,
    composites: Vec<CatalogComposite>,
    model: &model::Schema,
) -> Result<QueryRoutines, Error> {
    let types = &model.postgres_types;
    let mut metadata = QueryRoutines::default();
    for composite in composites {
        let name = canonical_name(&composite.schema, &composite.name);
        if !valid_identifier(&composite.schema) || !valid_identifier(&composite.name) {
            return Err(invalid(format!("invalid composite {name}")));
        }
        if model.tables.contains_key(&QualifiedName {
            schema: composite.schema,
            name: composite.name,
        }) {
            return Err(invalid(format!("duplicate composite {name}")));
        }
        match metadata.composites.entry(name) {
            Entry::Vacant(entry) => {
                let mut names = BTreeSet::new();
                for column in &composite.columns {
                    if !names.insert(column.name.as_str()) {
                        return Err(invalid(format!(
                            "duplicate column {:?} in composite {}",
                            column.name,
                            entry.key()
                        )));
                    }
                }
                entry.insert(import_columns(composite.columns, types, |ty| ty)?);
            }
            Entry::Occupied(entry) => {
                return Err(invalid(format!("duplicate composite {}", entry.key())));
            }
        }
    }
    for routine in routines {
        if !model.schemas.contains(&routine.schema) || !valid_identifier(&routine.name) {
            return Err(invalid(format!(
                "invalid routine {:?}.{:?}",
                routine.schema, routine.name
            )));
        }
        let name = QualifiedName {
            schema: routine.schema,
            name: routine.name,
        };
        let signature = RoutineSignature {
            returns_set: routine.returns_set,
            args: routine
                .args
                .into_iter()
                .map(|argument| {
                    if argument
                        .name
                        .as_deref()
                        .is_some_and(|name| !valid_identifier(name))
                    {
                        return Err(invalid(format!("invalid argument of {}", name.quoted())));
                    }
                    Ok(RoutineArgument {
                        name: argument.name,
                        data_type: routine_type(ColumnType::from_postgres(
                            argument.data_type.spelling(types)?,
                        )),
                        defaulted: argument.defaulted,
                        variadic: argument.variadic,
                    })
                })
                .collect::<Result<_, Error>>()?,
            result: RoutineResult {
                data_type: routine_type(ColumnType::from_postgres(routine.result.spelling(types)?)),
                columns: (!routine.columns.is_empty())
                    .then(|| import_columns(routine.columns, types, routine_type))
                    .transpose()?,
            },
        };
        let overloads = metadata.overloads_mut(name);
        if overloads.iter().any(|existing| {
            existing
                .args
                .iter()
                .map(|arg| &arg.data_type)
                .eq(signature.args.iter().map(|arg| &arg.data_type))
        }) {
            return Err(invalid("duplicate routine input signature"));
        }
        overloads.push(signature);
    }
    Ok(metadata)
}

fn import_columns(
    columns: Vec<CatalogRoutineColumn>,
    types: &CustomTypes,
    normalize: impl Fn(ColumnType) -> ColumnType,
) -> Result<Vec<RoutineColumn>, Error> {
    columns
        .into_iter()
        .map(|column| {
            if !valid_identifier(&column.name) {
                return Err(invalid(format!(
                    "invalid routine output column {:?}",
                    column.name
                )));
            }
            Ok(RoutineColumn {
                name: column.name,
                data_type: normalize(ColumnType::from_postgres(column.data_type.spelling(types)?)),
            })
        })
        .collect()
}
