use sqlparser::ast::{CastKind, Expr, UnaryOperator, Value};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

mod native_defaults;

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
pub(crate) use native_defaults::requires_postgres;

#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
use crate::model::QualifiedName;

#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
impl QualifiedName {
    pub(crate) fn quoted(&self) -> String {
        format!(
            "{}.{}",
            quote_identifier(&self.schema),
            quote_identifier(&self.name)
        )
    }
}

#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub(super) fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(super) fn valid_identifier(identifier: &str) -> bool {
    (1..=63).contains(&identifier.len()) && !identifier.contains('\0')
}

pub(super) fn valid_schema(schema: &str) -> bool {
    let lower = schema.to_ascii_lowercase();
    valid_identifier(schema)
        && !lower.starts_with("pg_")
        && lower != "information_schema"
        && schema != "schema_conform_internal"
}

// Match supported built-in types by spelling rather than carrying parser or catalog SQL into DDL.
pub(crate) fn canonical_type(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let mut name = lower.trim();
    let is_array = name.ends_with("[]");
    while let Some(element) = name.strip_suffix("[]") {
        name = element.trim_end();
    }
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let (base, arguments) = match name.split_once('(') {
        Some((prefix, rest)) => {
            let (arguments, suffix) = rest.split_once(')')?;
            let arguments = arguments
                .split(',')
                .map(|part| part.trim().parse::<i32>())
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            (format!("{prefix} {suffix}"), arguments)
        }
        None => (name.to_owned(), Vec::new()),
    };
    let base = base.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    let mut result = match (base.as_str(), arguments.as_slice()) {
        ("smallint" | "int2", []) => "smallint".into(),
        ("integer" | "int" | "int4", []) => "integer".into(),
        ("bigint" | "int8", []) => "bigint".into(),
        ("boolean" | "bool", []) => "boolean".into(),
        ("real" | "float4", []) | ("float", [1..=24]) => "real".into(),
        ("double precision" | "float8" | "float", []) | ("float", [25..=53]) => {
            "double precision".into()
        }
        ("numeric" | "decimal", []) => "numeric".into(),
        ("numeric" | "decimal", [precision @ 1..=1000]) => format!("numeric({precision},0)"),
        ("numeric" | "decimal", [precision @ 1..=1000, scale @ -1000..=1000]) => {
            format!("numeric({precision},{scale})")
        }
        ("char" | "character", []) => "character(1)".into(),
        ("char" | "character", [length]) if *length >= 1 => format!("character({length})"),
        ("varchar" | "character varying", []) => "character varying".into(),
        ("varchar" | "character varying", [length]) if *length >= 1 => {
            format!("character varying({length})")
        }
        ("bit", []) => "bit(1)".into(),
        ("bit", [length]) if *length >= 1 => format!("bit({length})"),
        ("varbit" | "bit varying", []) => "bit varying".into(),
        ("varbit" | "bit varying", [length]) if *length >= 1 => format!("bit varying({length})"),
        ("timestamp" | "timestamp without time zone", args) => time_type("timestamp", false, args)?,
        ("timestamptz" | "timestamp with time zone", args) => time_type("timestamp", true, args)?,
        ("time" | "time without time zone", args) => time_type("time", false, args)?,
        ("timetz" | "time with time zone", args) => time_type("time", true, args)?,
        (
            "text" | "bytea" | "uuid" | "date" | "interval" | "json" | "jsonb" | "inet" | "cidr"
            | "macaddr" | "macaddr8" | "money" | "xml" | "point" | "line" | "lseg" | "box" | "path"
            | "polygon" | "circle" | "tsvector" | "tsquery" | "name",
            [],
        ) => base,
        _ => return None,
    };
    if is_array {
        result.push_str("[]");
    }
    Some(result)
}

fn time_type(name: &str, with_zone: bool, arguments: &[i32]) -> Option<String> {
    let zone = if with_zone { "with" } else { "without" };
    match arguments {
        [] => Some(format!("{name} {zone} time zone")),
        [precision @ 0..=6] => Some(format!("{name}({precision}) {zone} time zone")),
        _ => None,
    }
}

/// Normalize simple literals and temporal defaults from either side of the comparison.
/// Some(None) means PostgreSQL's implicit NULL default.
pub(crate) fn canonical_default(sql: &str, data_type: &str) -> Option<Option<String>> {
    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).ok()?;
    let expression = parser.parse_expr().ok()?;
    if parser.peek_token().token != Token::EOF {
        return None;
    }
    default_expression(&expression, data_type)
}

fn default_expression(expression: &Expr, data_type: &str) -> Option<Option<String>> {
    match expression {
        Expr::Nested(inner) => default_expression(inner, data_type),
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            data_type: cast,
            format: None,
            ..
        } => default_cast(expr, &cast.to_string(), data_type),
        Expr::TypedString(literal) if !literal.uses_odbc_syntax => native_defaults::typed_literal(
            &literal.value.value,
            &literal.data_type.to_string(),
            data_type,
        )
        .map(Some),
        Expr::Value(value) => match &value.value {
            Value::Null => Some(None),
            Value::Boolean(value) if data_type == "boolean" => {
                Some(Some(if *value { "TRUE" } else { "FALSE" }.into()))
            }
            Value::Number(number, false) if is_numeric(data_type) => {
                Some(Some(normalize_number(number, data_type)?))
            }
            Value::SingleQuotedString(value) | Value::EscapedStringLiteral(value) => {
                Some(Some(default_string(value, data_type)?))
            }
            Value::DollarQuotedString(value) => {
                Some(Some(default_string(&value.value, data_type)?))
            }
            _ => None,
        },
        Expr::UnaryOp {
            op: op @ (UnaryOperator::Plus | UnaryOperator::Minus),
            expr,
        } if is_numeric(data_type) => {
            let Expr::Value(value) = expr.as_ref() else {
                return None;
            };
            let Value::Number(number, false) = &value.value else {
                return None;
            };
            let value = if *op == UnaryOperator::Minus {
                normalize_number(&format!("-{number}"), data_type)?
            } else {
                normalize_number(number, data_type)?
            };
            Some(Some(value))
        }
        Expr::Function(function) => Some(Some(function_default(&function.to_string(), data_type)?)),
        _ => None,
    }
}

fn function_default(function: &str, data_type: &str) -> Option<String> {
    let is_time = data_type.starts_with("time ") || data_type.starts_with("time(");
    let form = match function.to_ascii_lowercase().as_str() {
        "current_timestamp" | "now()" | "pg_catalog.now()"
            if data_type.starts_with("timestamp") =>
        {
            "CURRENT_TIMESTAMP"
        }
        "current_date" if data_type == "date" => "CURRENT_DATE",
        "current_time" | "localtime" if is_time && data_type.ends_with(" without time zone") => {
            "LOCALTIME"
        }
        "current_time" if is_time && data_type.ends_with(" with time zone") => "CURRENT_TIME",
        _ => return None,
    };
    Some(form.into())
}

fn default_cast(expr: &Expr, cast: &str, target: &str) -> Option<Option<String>> {
    let native_cast = canonical_type(cast);
    if let Some(normalized) = native_cast
        .as_deref()
        .and_then(|cast| native_defaults::cast(expr, cast, target))
    {
        return Some(normalized);
    }
    // A cast to a sized type can truncate text or round numeric values. Treat it as
    // an expression outside the literal subset. The catalog also emits some plain
    // casts just to encode typed constants, such as `'-1'::integer`.
    if cast.contains('(') {
        return None;
    }
    if (cast.eq_ignore_ascii_case("bpchar") && target.starts_with("character("))
        || (cast.eq_ignore_ascii_case("character varying")
            && target.starts_with("character varying("))
    {
        return default_expression(expr, target);
    }
    let native_cast = native_cast?;
    match native_cast.as_str() {
        "smallint" | "integer" | "bigint" | "numeric" if is_numeric(target) => {
            match default_expression(expr, &native_cast)? {
                Some(value) => Some(Some(normalize_number(&value, target)?)),
                None => Some(None),
            }
        }
        "text" | "boolean" | "character varying" if native_cast == target => {
            default_expression(expr, target)
        }
        _ => None,
    }
}

fn is_numeric(data_type: &str) -> bool {
    matches!(
        data_type,
        "smallint" | "integer" | "bigint" | "numeric" | "real" | "double precision"
    ) || (data_type.starts_with("numeric(") && !data_type.ends_with("[]"))
}

fn default_string(value: &str, data_type: &str) -> Option<String> {
    if is_numeric(data_type) {
        return normalize_number(value, data_type);
    }
    let is_text =
        data_type == "text" || (data_type.starts_with("character") && !data_type.ends_with("[]"));
    if is_text && !value.contains('\0') {
        return Some(format!("'{}'", value.replace('\'', "''")));
    }
    native_defaults::string_literal(value, data_type, data_type)
}

pub(super) fn normalize_number(number: &str, data_type: &str) -> Option<String> {
    let (negative, number) = number
        .strip_prefix('-')
        .map_or((false, number), |rest| (true, rest));
    let number = number.strip_prefix('+').unwrap_or(number);
    let (mantissa, exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (number, 0),
    };
    let (integral, fractional) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if mantissa.is_empty()
        || !integral
            .bytes()
            .chain(fractional.bytes())
            .all(|byte| byte.is_ascii_digit())
        || (integral.is_empty() && fractional.is_empty())
    {
        return None;
    }

    // PostgreSQL numeric supports more digits than common Rust number types. Keep exact digits.
    let mut digits = format!("{integral}{fractional}");
    let decimal_position = i32::try_from(integral.len()).ok()?.checked_add(exponent)?;
    if !(-16_383..=131_072).contains(&decimal_position) {
        return None;
    }
    let sign = if negative && digits.bytes().any(|digit| digit != b'0') {
        "-"
    } else {
        ""
    };
    let fractional = if decimal_position <= 0 {
        let fraction = format!("{}{digits}", "0".repeat((-decimal_position) as usize));
        digits.clear();
        fraction
    } else {
        let position = decimal_position as usize;
        if position > digits.len() {
            digits.push_str(&"0".repeat(position - digits.len()));
        }
        digits.split_off(position)
    };
    let integral = digits.trim_start_matches('0');
    let integral = if integral.is_empty() { "0" } else { integral };
    let whole = format!("{sign}{integral}");
    match data_type {
        "smallint" | "integer" | "bigint" => {
            if fractional.bytes().any(|digit| digit != b'0') {
                return None;
            }
            match data_type {
                "smallint" => whole.parse::<i16>().ok().map(|_| whole),
                "integer" => whole.parse::<i32>().ok().map(|_| whole),
                _ => whole.parse::<i64>().ok().map(|_| whole),
            }
        }
        _ if fractional.is_empty() => Some(whole),
        // Keep the scale for numeric values, including trailing zeroes.
        _ => Some(format!("{whole}.{fractional}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_postgresql_type_spellings() {
        assert_eq!(canonical_type("INT4[]"), Some("integer[]".into()));
        assert_eq!(canonical_type("DECIMAL(6)"), Some("numeric(6,0)".into()));
        assert_eq!(
            canonical_type("TIMESTAMP(3) WITH TIME ZONE"),
            Some("timestamp(3) with time zone".into())
        );
        assert_eq!(
            canonical_type("varchar(128)"),
            Some("character varying(128)".into())
        );
        assert_eq!(canonical_type("integer; SELECT 1"), None);
    }

    #[test]
    fn normalizes_literals_and_rejects_expressions_outside_the_subset() {
        assert_eq!(canonical_default("NULL::text", "text"), Some(None));
        assert_eq!(
            canonical_default("'O''Connor'::text", "text"),
            Some(Some("'O''Connor'".into()))
        );
        assert_eq!(
            canonical_default("-2.00e-2", "numeric"),
            Some(Some("-0.0200".into()))
        );
        assert_eq!(
            canonical_default("'-2'::integer", "integer"),
            Some(Some("-2".into()))
        );
        assert_eq!(
            canonical_default("CURRENT_TIMESTAMP", "timestamp with time zone"),
            Some(Some("CURRENT_TIMESTAMP".into()))
        );
        assert_eq!(
            canonical_default("current_date", "date"),
            Some(Some("CURRENT_DATE".into()))
        );
        assert_eq!(
            canonical_default("CURRENT_TIME", "time(6) without time zone"),
            Some(Some("LOCALTIME".into()))
        );
        assert_eq!(
            canonical_default("CURRENT_TIME", "time(6) with time zone"),
            Some(Some("CURRENT_TIME".into()))
        );
        assert_eq!(
            canonical_default("LOCALTIME", "time(6) with time zone"),
            None
        );
        assert_eq!(canonical_default("(SELECT 1)", "integer"), None);
        assert_eq!(canonical_default("1; SELECT 2", "integer"), None);
        assert_eq!(
            canonical_default("CAST('abc' AS varchar(2))", "character varying(2)"),
            None
        );
        assert_eq!(
            canonical_default("'-1'::integer", "smallint"),
            Some(Some("-1".into()))
        );
    }
}
