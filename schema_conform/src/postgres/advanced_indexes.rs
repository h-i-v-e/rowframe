use std::collections::BTreeSet;

use sqlparser::ast::{CastKind, DataType, Expr, Ident, Value};

#[cfg(feature = "postgres")]
use crate::model::QualifiedName;
use crate::{Error, model::Table};

use super::checks::normalize_expression;
use super::parser::identifier;
use super::sql::canonical_type;
#[cfg(feature = "postgres")]
use super::sql::quote_identifier;
use super::types::canonical_external_name;

pub(super) struct ParsedIndexKey {
    pub(super) expression: Expr,
    pub(super) descending: bool,
    pub(super) nulls_first: bool,
}

impl ParsedIndexKey {
    pub(super) fn new(mut expression: Expr, descending: bool, nulls_first: bool) -> Self {
        // PostgreSQL stores a parenthesized plain column as an ordinary index key.
        while let Expr::Nested(inner) = expression {
            expression = *inner;
        }
        Self {
            expression,
            descending,
            nulls_first,
        }
    }

    pub(super) fn collapse_identity_cast(&mut self, table: &Table) {
        if matches!(self.expression, Expr::Cast { .. })
            && let Some((ident, _)) = unchanged_column(&self.expression, table)
        {
            self.expression = Expr::Identifier(ident.clone());
        }
    }
}

fn unchanged_column<'e, 't>(expr: &'e Expr, table: &'t Table) -> Option<(&'e Ident, &'t str)> {
    match expr {
        Expr::Nested(inner) => unchanged_column(inner, table),
        Expr::Identifier(ident) => {
            let name = identifier(ident.clone()).ok()?;
            let column = table.columns.iter().find(|column| column.name == name)?;
            Some((ident, &column.data_type))
        }
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            data_type,
            format: None,
        } => {
            let (ident, column_type) = unchanged_column(expr, table)?;
            let sql = data_type.to_string();
            let cast_type = canonical_type(&sql).or_else(|| canonical_external_name(&sql).ok())?;
            (cast_type == column_type).then_some((ident, column_type))
        }
        _ => None,
    }
}

pub(super) fn canonical_predicate(predicate: Option<Expr>) -> Option<Expr> {
    // PostgreSQL drops a constant true predicate before storing the index.
    match predicate.as_ref().and_then(boolean_constant) {
        Some(BooleanConstant::True) => None,
        Some(BooleanConstant::False) => Some(Expr::Value(Value::Boolean(false).into())),
        Some(BooleanConstant::Null) => Some(Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(Expr::Value(Value::Null.into())),
            data_type: DataType::Boolean,
            format: None,
        }),
        None => predicate,
    }
}

enum BooleanConstant {
    True,
    False,
    Null,
}

fn boolean_constant(expression: &Expr) -> Option<BooleanConstant> {
    let value = match expression {
        Expr::Nested(inner) => return boolean_constant(inner),
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            data_type,
            format: None,
        } if canonical_type(&data_type.to_string()).as_deref() == Some("boolean") => {
            return boolean_constant(expr);
        }
        Expr::TypedString(value)
            if canonical_type(&value.data_type.to_string()).as_deref() == Some("boolean") =>
        {
            &value.value.value
        }
        Expr::Value(value) => &value.value,
        _ => return None,
    };
    let text = match value {
        Value::Boolean(true) => return Some(BooleanConstant::True),
        Value::Boolean(false) => return Some(BooleanConstant::False),
        Value::Null => return Some(BooleanConstant::Null),
        Value::SingleQuotedString(value) | Value::EscapedStringLiteral(value) => value,
        Value::DollarQuotedString(value) => &value.value,
        _ => return None,
    };
    match text.trim_ascii().to_ascii_lowercase().as_str() {
        "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" | "1" => {
            Some(BooleanConstant::True)
        }
        "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0" => {
            Some(BooleanConstant::False)
        }
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PostgresIndex {
    pub(crate) name: String,
    unique: bool,
    keys: Vec<IndexKey>,
    predicate: Option<IndexExpression>,
    columns: BTreeSet<String>,
    enum_literals: BTreeSet<(String, String)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IndexKey {
    expression: IndexExpression,
    plain_column: bool,
    descending: bool,
    nulls_first: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IndexExpression {
    sql: String,
    key: String,
}

impl PostgresIndex {
    pub(super) fn new(
        name: String,
        unique: bool,
        keys: Vec<ParsedIndexKey>,
        predicate: Option<Expr>,
        table: &Table,
    ) -> Result<Self, Error> {
        let mut columns = BTreeSet::new();
        let mut enum_literals = BTreeSet::new();
        let mut expression = |expression: &Expr| {
            let normalized = normalize_expression(expression, table).map_err(|error| {
                Error::Unsupported(format!(
                    "index {name:?} has an unsupported definition: {error}"
                ))
            })?;
            columns.extend(normalized.columns);
            enum_literals.extend(normalized.enum_literals);
            Ok::<_, Error>(IndexExpression {
                sql: expression.to_string(),
                key: normalized.key,
            })
        };
        let keys = keys
            .into_iter()
            .map(|key| {
                Ok(IndexKey {
                    expression: expression(&key.expression)?,
                    plain_column: matches!(key.expression, Expr::Identifier(_)),
                    descending: key.descending,
                    nulls_first: key.nulls_first,
                })
            })
            .collect::<Result<_, Error>>()?;
        let predicate = predicate.as_ref().map(expression).transpose()?;
        Ok(Self {
            name,
            unique,
            keys,
            predicate,
            columns,
            enum_literals,
        })
    }

    #[cfg(feature = "postgres")]
    pub(super) fn equivalent(&self, other: &Self) -> bool {
        self.name == other.name
            && self.unique == other.unique
            && self.keys.len() == other.keys.len()
            && self.keys.iter().zip(&other.keys).all(|(left, right)| {
                left.expression.key == right.expression.key
                    && left.plain_column == right.plain_column
                    && left.descending == right.descending
                    && left.nulls_first == right.nulls_first
            })
            && self.predicate.as_ref().map(|expr| &expr.key)
                == other.predicate.as_ref().map(|expr| &expr.key)
    }

    #[cfg(feature = "postgres")]
    pub(super) fn references_any(&self, names: &BTreeSet<&str>) -> bool {
        self.columns
            .iter()
            .any(|column| names.contains(column.as_str()))
    }

    #[cfg(feature = "postgres")]
    pub(super) fn uses_enum_label(&self, identity: &str, label: &str) -> bool {
        self.enum_literals
            .iter()
            .any(|(candidate, value)| candidate == identity && value == label)
    }

    #[cfg(feature = "postgres")]
    pub(super) fn create_sql(&self, table: &QualifiedName) -> String {
        use std::fmt::Write;

        let unique = if self.unique { "UNIQUE " } else { "" };
        let mut sql = format!(
            "CREATE {unique}INDEX {} ON {} (",
            quote_identifier(&self.name),
            table.quoted()
        );
        for (position, key) in self.keys.iter().enumerate() {
            if position > 0 {
                sql.push_str(", ");
            }
            if key.plain_column {
                sql.push_str(&key.expression.sql);
            } else {
                write!(sql, "({})", key.expression.sql).unwrap();
            }
            let direction = if key.descending { "DESC" } else { "ASC" };
            let nulls = if key.nulls_first { "FIRST" } else { "LAST" };
            write!(sql, " {direction} NULLS {nulls}").unwrap();
        }
        sql.push(')');
        if let Some(predicate) = &self.predicate {
            write!(sql, " WHERE {}", predicate.sql).unwrap();
        }
        sql
    }
}
