#[cfg(feature = "postgres")]
use std::collections::BTreeSet;

use sqlparser::ast::CheckConstraint;

#[cfg(feature = "postgres")]
use crate::model::QualifiedName;
use crate::{Error, model::Table};

use super::parser::identifier;

mod expression;

pub(super) use expression::normalize_expression;
#[cfg(feature = "postgres")]
pub(super) use expression::parse_expression;
use expression::{NormalizedExpression, normalize_check};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PostgresCheck {
    pub(crate) name: Option<String>,
    pub(super) validated: bool,
    expression: String,
    normal: NormalizedExpression,
}

#[cfg(feature = "postgres")]
impl PostgresCheck {
    pub(super) fn uses_enum_label(&self, identity: &str, label: &str) -> bool {
        self.normal
            .enum_literals
            .iter()
            .any(|(found_type, found_label)| found_type == identity && found_label == label)
    }
}

pub(super) fn declared(
    check: CheckConstraint,
    table: &Table,
    validated: bool,
) -> Result<PostgresCheck, Error> {
    let name = check.name.map(identifier).transpose()?;
    if check.no_inherit || check.enforced.is_some() {
        return Err(Error::Unsupported("CHECK constraint options".into()));
    }
    let expression = check.expr.to_string();
    let normal = normalize_check(&check.expr, table)?;
    Ok(PostgresCheck {
        name,
        validated,
        expression,
        normal,
    })
}

#[cfg(feature = "postgres")]
pub(super) fn catalogued(
    name: String,
    expression: &str,
    table: &Table,
    validated: bool,
) -> Result<PostgresCheck, Error> {
    let normal = parse_expression(expression)
        .and_then(|expr| normalize_check(&expr, table))
        .map_err(|_| {
            Error::Unsupported(format!(
                "CHECK constraint {name:?} has expression {expression:?}"
            ))
        })?;
    Ok(PostgresCheck {
        name: Some(name),
        validated,
        expression: expression.to_owned(),
        normal,
    })
}

#[cfg(feature = "postgres")]
#[derive(Default)]
pub(super) struct CheckDiff<'a> {
    pub(super) removed: Vec<&'a PostgresCheck>,
    pub(super) added: Vec<&'a PostgresCheck>,
    pub(super) validate: Vec<&'a str>,
}

#[cfg(feature = "postgres")]
pub(super) fn diff<'a>(
    desired: &'a [PostgresCheck],
    existing: &'a [PostgresCheck],
    changed_types: &BTreeSet<&str>,
) -> CheckDiff<'a> {
    let mut retained = vec![false; existing.len()];
    let mut added = Vec::new();
    let mut validate = Vec::new();
    // Reserve explicit names first, then match checks that require validation.
    for wanted in desired
        .iter()
        .filter(|check| check.name.is_some())
        .chain(
            desired
                .iter()
                .filter(|check| check.name.is_none() && check.validated),
        )
        .chain(
            desired
                .iter()
                .filter(|check| check.name.is_none() && !check.validated),
        )
    {
        let found = existing
            .iter()
            .zip(&mut retained)
            .filter(|(check, kept)| {
                !**kept
                    && wanted.normal == check.normal
                    && (wanted.name.is_none() || wanted.name == check.name)
                    && !check
                        .normal
                        .columns
                        .iter()
                        .any(|column| changed_types.contains(column.as_str()))
            })
            .min_by_key(|(check, _)| !check.validated);
        if let Some((check, kept)) = found {
            *kept = true;
            if wanted.validated
                && !check.validated
                && let Some(name) = check.name.as_deref()
            {
                validate.push(name);
            }
        } else {
            added.push(wanted);
        }
    }
    CheckDiff {
        removed: existing
            .iter()
            .zip(retained)
            .filter_map(|(check, kept)| (!kept).then_some(check))
            .collect(),
        added,
        validate,
    }
}

#[cfg(feature = "postgres")]
pub(super) fn add_sql(table: &QualifiedName, check: &PostgresCheck) -> String {
    let table = table.quoted();
    let expression = &check.expression;
    let validation = if check.validated { "" } else { " NOT VALID" };
    match &check.name {
        Some(name) => format!(
            "ALTER TABLE {table} ADD CONSTRAINT {} CHECK ({expression}){validation}",
            super::sql::quote_identifier(name)
        ),
        None => format!("ALTER TABLE {table} ADD CHECK ({expression}){validation}"),
    }
}
