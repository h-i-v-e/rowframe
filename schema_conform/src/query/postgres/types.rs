use sqlparser::ast::{ArrayElemTypeDef, DataType, ObjectNamePart};

use crate::schema::{ColumnType, IntegerWidth};

use super::catalog::{self, Coercion};
use crate::query::{ExprType, QueryTypeError, error_unsupported, type_mismatch};

pub(super) fn id(ty: &ColumnType) -> Option<&'static str> {
    Some(match ty {
        ColumnType::Integer(IntegerWidth::Small) => "int2",
        ColumnType::Integer(IntegerWidth::Regular) => "int4",
        ColumnType::Integer(IntegerWidth::Big) => "int8",
        ColumnType::Boolean => "bool",
        ColumnType::Real => "float4",
        ColumnType::Double => "float8",
        ColumnType::Decimal { .. } => "numeric",
        ColumnType::Text => "text",
        ColumnType::Character(_) => "bpchar",
        ColumnType::Varchar(_) => "varchar",
        ColumnType::Bytes => "bytea",
        ColumnType::Date => "date",
        ColumnType::Time { with_time_zone, .. } => {
            if *with_time_zone {
                "timetz"
            } else {
                "time"
            }
        }
        ColumnType::Timestamp { with_time_zone, .. } => {
            if *with_time_zone {
                "timestamptz"
            } else {
                "timestamp"
            }
        }
        ColumnType::Uuid => "uuid",
        ColumnType::Json { binary } => {
            if *binary {
                "jsonb"
            } else {
                "json"
            }
        }
        ColumnType::Array(element) => catalog::pg_type(id(element)?)?.array?,
        ColumnType::PostgresSpecific(_) => {
            let base = ty.postgres_base_type_name()?;
            match base {
                "character" => "bpchar",
                "\"char\"" => "char",
                "bit varying" => "varbit",
                _ => match base.strip_prefix("pg_catalog.") {
                    Some(name) => {
                        catalog::pg_type(name)
                            .filter(|ty| ty.category == b'C')?
                            .name
                    }
                    None => catalog::pg_type(base)?.name,
                },
            }
        }
    })
}

pub(super) fn expr_id(ty: &ExprType) -> Result<Option<&'static str>, QueryTypeError> {
    match ty {
        ExprType::Known(ty) => id(ty)
            .map(Some)
            .ok_or_else(|| error_unsupported(format!("PostgreSQL type {ty:?}"))),
        ExprType::Null | ExprType::UnknownString | ExprType::Parameter(_) => Ok(None),
        ExprType::Dynamic => Err(error_unsupported("dynamic PostgreSQL expression")),
    }
}

pub(super) fn is_collatable(ty: &ColumnType) -> bool {
    match ty {
        ColumnType::Array(element) => is_collatable(element),
        _ => matches!(
            id(ty),
            Some(
                "text"
                    | "bpchar"
                    | "varchar"
                    | "name"
                    | "pg_node_tree"
                    | "pg_ndistinct"
                    | "pg_dependencies"
                    | "pg_mcv_list"
                    | "pg_brin_bloom_summary"
                    | "pg_brin_minmax_multi_summary"
            )
        ),
    }
}

pub(crate) fn column(name: &str) -> Result<ColumnType, QueryTypeError> {
    let unsupported = || error_unsupported(format!("PostgreSQL type {name}"));
    let ty = catalog::pg_type(name).ok_or_else(unsupported)?;
    if let Some(element) = ty.element
        && name.starts_with('_')
    {
        return column(element).map(|element| ColumnType::Array(Box::new(element)));
    }
    if ty.pseudo && !matches!(name, "record" | "void") {
        return Err(unsupported());
    }
    let spelling = match name {
        name if ty.category == b'C' => format!("pg_catalog.{name}"),
        "bpchar" => "character".to_owned(),
        "varbit" => "bit varying".to_owned(),
        "char" => "\"char\"".to_owned(),
        "bit" => "bit".to_owned(),
        _ => crate::postgres::sql::canonical_type(name).unwrap_or_else(|| name.to_owned()),
    };
    Ok(ColumnType::from_postgres(spelling))
}

pub(crate) fn is_builtin_composite(name: &str) -> bool {
    catalog::pg_type(name).is_some_and(|ty| ty.category == b'C')
}

pub(super) fn data_type(data_type: &DataType) -> Result<ColumnType, QueryTypeError> {
    match data_type {
        DataType::Array(
            ArrayElemTypeDef::SquareBracket(element, _) | ArrayElemTypeDef::Qualified(element, _),
        ) => {
            let element = self::data_type(element)?;
            if matches!(element, ColumnType::Array(_)) {
                return Ok(element);
            }
            let array = ColumnType::Array(Box::new(element));
            if id(&array).is_some() {
                return Ok(array);
            }
        }
        DataType::Custom(name, modifiers) if modifiers.is_empty() => {
            let parts = name.0.as_slice();
            let unqualified = match parts {
                [ObjectNamePart::Identifier(name)] => Some(name),
                [
                    ObjectNamePart::Identifier(schema),
                    ObjectNamePart::Identifier(name),
                ] if normalized_identifier(schema) == "pg_catalog" => Some(name),
                _ => None,
            };
            if let Some(name) = unqualified {
                let name_value = normalized_identifier(name);
                if let Some(canonical) = catalog::pg_type(&name_value) {
                    return column(canonical.name);
                }
                if name.quote_style.is_some() {
                    return Err(error_unsupported(format!("PostgreSQL type {data_type}")));
                }
            } else {
                return Err(error_unsupported(format!("PostgreSQL type {data_type}")));
            }
        }
        _ => {}
    }
    let canonical = crate::postgres::sql::canonical_type(&data_type.to_string())
        .ok_or_else(|| error_unsupported(format!("PostgreSQL type {data_type}")))?;
    Ok(ColumnType::from_postgres(canonical))
}

pub(super) fn implicitly_casts(source: &str, target: &str) -> bool {
    casts(source, target, Coercion::Implicit)
}

pub(super) fn assignment_casts(source: &str, target: &str) -> bool {
    casts(source, target, Coercion::Assignment)
}

pub(super) fn explicitly_casts(source: &str, target: &str) -> bool {
    casts(source, target, Coercion::Explicit)
}

pub(super) fn can_cast(source: &ColumnType, target: &ColumnType) -> bool {
    if same_type(source, target) {
        return true;
    }
    match (id(source), id(target)) {
        (Some(source), Some(target)) => explicitly_casts(source, target),
        (Some(builtin), None) | (None, Some(builtin)) => {
            catalog::pg_type(builtin).is_some_and(|ty| ty.category == b'S')
        }
        (None, None) => false,
    }
}

pub(super) fn without_custom_modifiers(ty: &ColumnType) -> ColumnType {
    match ty {
        ColumnType::Array(element) => {
            ColumnType::Array(Box::new(without_custom_modifiers(element)))
        }
        ColumnType::PostgresSpecific(_) => ty
            .postgres_base_type_name()
            .filter(|name| name.contains('.'))
            .map_or_else(
                || ty.clone(),
                |name| ColumnType::PostgresSpecific(name.to_owned()),
            ),
        _ => ty.clone(),
    }
}

pub(super) fn same_type(left: &ColumnType, right: &ColumnType) -> bool {
    match (left, right) {
        (ColumnType::Array(left), ColumnType::Array(right)) => same_type(left, right),
        (ColumnType::PostgresSpecific(_), ColumnType::PostgresSpecific(_)) => {
            left.postgres_base_type_name() == right.postgres_base_type_name()
        }
        _ => left == right,
    }
}

fn casts(source: &str, target: &str, context: Coercion) -> bool {
    if source == target {
        return true;
    }
    if let Some((required, _)) = catalog::cast(source, target) {
        return context >= required;
    }
    let (Some(source), Some(target)) = (catalog::pg_type(source), catalog::pg_type(target)) else {
        return false;
    };
    if let (Some(source), Some(target)) = (source.element, target.element)
        && casts(source, target, context)
    {
        return true;
    }
    !target.pseudo
        && ((context >= Coercion::Assignment && target.category == b'S')
            || (context == Coercion::Explicit && source.category == b'S'))
}

pub(super) fn binary_cast(source: &str, target: &str) -> bool {
    source == target || catalog::cast(source, target).is_some_and(|(_, binary)| binary)
}

pub(super) fn common_id<'a>(mut types: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let Some(first) = types.next() else {
        return Some("text");
    };
    let first_type = catalog::pg_type(first)?;
    let mut preferred = first_type.preferred;
    let mut candidate = first;
    for next in types {
        if next == candidate {
            continue;
        }
        let ty = catalog::pg_type(next)?;
        if ty.category != first_type.category {
            return None;
        }
        if !preferred && implicitly_casts(candidate, next) && !implicitly_casts(next, candidate) {
            candidate = next;
            preferred = ty.preferred;
        }
    }
    Some(candidate)
}

pub(in crate::query) fn common_type(types: &[ExprType]) -> Result<ExprType, QueryTypeError> {
    if let Some(ExprType::Known(first)) = types.iter().find(|ty| matches!(ty, ExprType::Known(_))) {
        if types
            .iter()
            .all(|other| matches!(other, ExprType::Known(ty) if ty == first))
        {
            return Ok(ExprType::Known(first.clone()));
        }
        if id(first).is_none()
            && types.iter().all(|other| match other {
                ExprType::Known(ty) => same_type(ty, first),
                ExprType::Null | ExprType::UnknownString | ExprType::Parameter(_) => true,
                ExprType::Dynamic => false,
            })
        {
            return Ok(ExprType::Known(without_custom_modifiers(first)));
        }
    }
    let ids = types.iter().map(expr_id).collect::<Result<Vec<_>, _>>()?;
    let candidate = common_id(ids.iter().flatten().copied())
        .filter(|candidate| {
            ids.iter()
                .flatten()
                .all(|id| implicitly_casts(id, candidate))
        })
        .ok_or_else(|| type_mismatch(format!("no PostgreSQL common type for {types:?}")))?;
    column(candidate).map(ExprType::Known)
}

fn normalized_identifier(name: &sqlparser::ast::Ident) -> String {
    if name.quote_style.is_some() {
        name.value.clone()
    } else {
        name.value.to_ascii_lowercase()
    }
}
