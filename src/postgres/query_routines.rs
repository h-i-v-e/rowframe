use std::{collections::BTreeMap, ops::Bound};

use sqlparser::{
    ast::{
        ArgMode, ArrayElemTypeDef, DataType, Ident, OperateFunctionArg,
        UserDefinedTypeCompositeAttributeDef,
    },
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::Token,
};

use crate::{
    model,
    schema::{ColumnType, QualifiedName},
};

use super::{
    objects::Objects,
    parser::identifier,
    sql::canonical_type,
    types::{TypeReference, canonical_name, name_parts},
};

#[derive(Debug, Default)]
pub(crate) struct QueryRoutines {
    by_name: BTreeMap<String, BTreeMap<String, Vec<RoutineSignature>>>,
    pub(super) composites: BTreeMap<String, Vec<RoutineColumn>>,
}

#[derive(Debug)]
pub(crate) struct RoutineSignature {
    pub(crate) returns_set: bool,
    pub(crate) args: Vec<RoutineArgument>,
    pub(crate) result: RoutineResult,
}

#[derive(Debug)]
pub(crate) struct RoutineArgument {
    pub(crate) name: Option<String>,
    pub(crate) data_type: ColumnType,
    pub(crate) defaulted: bool,
    pub(crate) variadic: bool,
}

#[derive(Debug)]
pub(crate) struct RoutineResult {
    pub(crate) data_type: ColumnType,
    pub(crate) columns: Option<Vec<RoutineColumn>>,
}

#[derive(Debug)]
pub(crate) struct RoutineColumn {
    pub(crate) name: String,
    pub(crate) data_type: ColumnType,
}

#[derive(Debug)]
pub(super) struct DeclaredComposite {
    pub(super) name: QualifiedName,
    pub(super) attributes: Vec<UserDefinedTypeCompositeAttributeDef>,
}

#[derive(Debug)]
pub(super) struct DeclaredRoutine {
    returns_set: bool,
    args: Vec<OperateFunctionArg>,
    return_type: Option<DataType>,
    table_columns: Option<Vec<(Ident, DataType)>>,
}

impl DeclaredRoutine {
    pub(super) fn parse(args: Vec<OperateFunctionArg>, suffix: &str) -> Result<Self, ParserError> {
        let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(suffix)?;
        let mut declaration = Self {
            args,
            returns_set: false,
            return_type: None,
            table_columns: None,
        };
        if parser.parse_keyword(Keyword::RETURNS) {
            if parser.parse_keyword(Keyword::TABLE) {
                declaration.returns_set = true;
                parser.expect_token(&Token::LParen)?;
                declaration.table_columns = Some(parser.parse_comma_separated(|parser| {
                    Ok((parser.parse_identifier()?, parser.parse_data_type()?))
                })?);
                parser.expect_token(&Token::RParen)?;
            } else {
                declaration.returns_set = parser.parse_keyword(Keyword::SETOF);
                declaration.return_type = Some(parser.parse_data_type()?);
            }
        }
        Ok(declaration)
    }

    fn signature(
        &self,
        model: &model::Schema,
        routines: &QueryRoutines,
    ) -> Option<RoutineSignature> {
        let data_type = |ty| routine_type(ddl_type(ty, model, routines));
        let args = self
            .args
            .iter()
            .filter(|arg| arg.mode != Some(ArgMode::Out))
            .map(|arg| RoutineArgument {
                name: arg.name.clone().and_then(|name| identifier(name).ok()),
                data_type: data_type(&arg.data_type),
                defaulted: arg.default_expr.is_some(),
                variadic: arg.mode == Some(ArgMode::Variadic),
            })
            .collect();
        let outputs: Vec<_> = match &self.table_columns {
            Some(columns) => columns.iter().map(|(name, ty)| (Some(name), ty)).collect(),
            None => self
                .args
                .iter()
                .filter(|arg| matches!(arg.mode, Some(ArgMode::Out | ArgMode::InOut)))
                .map(|arg| (arg.name.as_ref(), &arg.data_type))
                .collect(),
        };
        let return_type = match (&self.return_type, outputs.as_slice()) {
            (Some(ty), _) => data_type(ty),
            (None, [(_, ty)]) => data_type(ty),
            (None, []) => return None,
            (None, _) => ColumnType::PostgresSpecific("record".into()),
        };
        let columns = match outputs.as_slice() {
            [] | [(None, _)] => None,
            _ => Some(
                outputs
                    .into_iter()
                    .enumerate()
                    .map(|(index, (name, ty))| RoutineColumn {
                        name: name
                            .cloned()
                            .and_then(|name| identifier(name).ok())
                            .unwrap_or_else(|| format!("column{}", index + 1)),
                        data_type: data_type(ty),
                    })
                    .collect(),
            ),
        };
        Some(RoutineSignature {
            returns_set: self.returns_set,
            args,
            result: RoutineResult {
                data_type: return_type,
                columns,
            },
        })
    }
}

impl QueryRoutines {
    pub(crate) fn from_ddl(model: &model::Schema, objects: &Objects) -> Self {
        let mut routines = Self::default();
        for composite in &objects.composites {
            let name = canonical_name(&composite.name.schema, &composite.name.name);
            let columns = composite
                .attributes
                .iter()
                .filter_map(|attr| {
                    Some(RoutineColumn {
                        name: identifier(attr.name.clone()).ok()?,
                        data_type: ddl_type(&attr.data_type, model, &routines),
                    })
                })
                .collect();
            routines.composites.insert(name, columns);
        }
        for routine in &objects.routines {
            if let Some(signature) = routine
                .query
                .as_ref()
                .and_then(|routine| routine.signature(model, &routines))
            {
                routines.overloads_mut(routine.name.clone()).push(signature);
            }
        }
        routines
    }

    pub(super) fn overloads_mut(&mut self, name: QualifiedName) -> &mut Vec<RoutineSignature> {
        self.by_name
            .entry(name.name)
            .or_default()
            .entry(name.schema)
            .or_default()
    }

    pub(crate) fn signatures(
        &self,
        name: &str,
        schema: Option<&str>,
    ) -> impl Iterator<Item = (&str, &[RoutineSignature])> + use<'_> {
        let bound = schema.map_or(Bound::Unbounded, Bound::Included);
        self.by_name
            .get(name)
            .map(|namespaces| namespaces.range::<str, _>((bound, bound)))
            .into_iter()
            .flatten()
            .map(|(namespace, signatures)| (namespace.as_str(), signatures.as_slice()))
    }

    pub(crate) fn composite_columns(&self, identity: &str) -> Option<&[RoutineColumn]> {
        self.composites.get(identity).map(Vec::as_slice)
    }

    pub(crate) fn composite_type(
        &self,
        reference: &TypeReference<'_>,
        schema: &str,
        has_table: &impl Fn(&QualifiedName) -> bool,
    ) -> Option<ColumnType> {
        if reference.has_modifiers() {
            return None;
        }
        let identity = canonical_name(schema, &reference.name);
        (self.composites.contains_key(&identity)
            || has_table(&QualifiedName {
                schema: schema.to_owned(),
                name: reference.name.to_string(),
            }))
        .then(|| {
            let column = ColumnType::PostgresSpecific(identity);
            if reference.array {
                ColumnType::Array(Box::new(column))
            } else {
                column
            }
        })
    }
}

pub(crate) fn qualified_type_name(identity: &str) -> Option<QualifiedName> {
    if !identity.contains('.') {
        return None;
    }
    let mut parser = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(identity)
        .ok()?;
    let name = parser.parse_object_name(false).ok()?;
    let (schema, name) = name_parts(&name)?;
    (parser.peek_token_ref().token == Token::EOF).then_some(QualifiedName {
        schema: schema?,
        name,
    })
}

fn ddl_type(data_type: &DataType, model: &model::Schema, routines: &QueryRoutines) -> ColumnType {
    if let Some(reference) = TypeReference::parse(data_type) {
        for schema in reference.schemas(&[]) {
            if schema == "pg_catalog" && reference.is_builtin() {
                if !reference.has_modifiers()
                    && let Ok(column) = crate::query::postgres_builtin_column(&reference.name)
                {
                    return match (reference.array, column) {
                        (true, column) if !matches!(column, ColumnType::Array(_)) => {
                            ColumnType::Array(Box::new(column))
                        }
                        (_, column) => column,
                    };
                }
                break;
            }
            if let Some(Some(spelling)) = model.postgres_types.query_type(&reference, schema) {
                return ColumnType::from_postgres(spelling);
            }
            if let Some(composite) =
                routines.composite_type(&reference, schema, &|name| model.tables.contains_key(name))
            {
                return composite;
            }
        }
    }
    match data_type {
        DataType::Array(
            ArrayElemTypeDef::SquareBracket(element, _) | ArrayElemTypeDef::Qualified(element, _),
        ) => match ddl_type(element, model, routines) {
            array @ ColumnType::Array(_) => array,
            element => ColumnType::Array(Box::new(element)),
        },
        DataType::Custom(name, modifiers) if modifiers.is_empty() => {
            if let Some((schema, name)) = name_parts(name) {
                let spelling = data_type.to_string();
                return if let Some(schema) = schema.filter(|schema| {
                    schema != "pg_catalog" || super::types::builtin_type_row(&name).is_none()
                }) {
                    ColumnType::PostgresSpecific(canonical_name(&schema, &name))
                } else {
                    ColumnType::from_postgres(canonical_type(&spelling).unwrap_or(name))
                };
            }
            ColumnType::PostgresSpecific(data_type.to_string())
        }
        _ => {
            let spelling = data_type.to_string();
            ColumnType::from_postgres(canonical_type(&spelling).unwrap_or(spelling))
        }
    }
}

pub(super) fn routine_type(data_type: ColumnType) -> ColumnType {
    match data_type {
        ColumnType::Array(element) => ColumnType::Array(Box::new(routine_type(*element))),
        ColumnType::Character(_) => ColumnType::PostgresSpecific("character".into()),
        ColumnType::Varchar(_) => ColumnType::Varchar(None),
        ColumnType::Decimal { .. } => ColumnType::Decimal {
            precision: None,
            scale: None,
        },
        ColumnType::Time { with_time_zone, .. } => ColumnType::Time {
            precision: None,
            with_time_zone,
        },
        ColumnType::Timestamp { with_time_zone, .. } => ColumnType::Timestamp {
            precision: None,
            with_time_zone,
        },
        raw @ ColumnType::PostgresSpecific(_) => {
            let base = raw
                .postgres_base_type_name()
                .expect("PostgreSQL-specific type");
            if matches!(&raw, ColumnType::PostgresSpecific(spelling) if spelling == base) {
                raw
            } else {
                ColumnType::PostgresSpecific(base.to_owned())
            }
        }
        data_type => data_type,
    }
}
