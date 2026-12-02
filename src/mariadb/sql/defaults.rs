use sqlparser::ast::{Expr, UnaryOperator, Value};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

use super::types::{integer_limits, parse_digits, temporal_precision, type_parts};

/// A supported default written using standard single-quoted SQL strings.
/// An outer None is unsupported, and Some(None) represents DEFAULT NULL.
pub(in crate::mariadb) fn canonical_default(sql: &str, data_type: &str) -> Option<Option<String>> {
    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).ok()?;
    let expression = parser.parse_expr().ok()?;
    if parser.peek_token_ref().token != Token::EOF {
        return None;
    }
    default_expression(&expression, data_type)
}

fn default_expression(expression: &Expr, data_type: &str) -> Option<Option<String>> {
    match expression {
        Expr::Nested(inner) => default_expression(inner, data_type),
        Expr::Value(value) => match &value.value {
            Value::Null => Some(None),
            Value::Boolean(value) if integer_limits(data_type).is_some() => {
                Some(Some(if *value { "1" } else { "0" }.into()))
            }
            Value::Number(number, false) => Some(Some(default_number(number, data_type)?)),
            Value::SingleQuotedString(value) => Some(Some(default_string(value, data_type)?)),
            _ => None,
        },
        Expr::UnaryOp {
            op: op @ (UnaryOperator::Plus | UnaryOperator::Minus),
            expr,
        } => {
            let Expr::Value(value) = expr.as_ref() else {
                return None;
            };
            let Value::Number(number, false) = &value.value else {
                return None;
            };
            let value = if *op == UnaryOperator::Minus {
                default_number(&format!("-{number}"), data_type)?
            } else {
                default_number(number, data_type)?
            };
            Some(Some(value))
        }
        Expr::Function(function) => Some(Some(temporal_default(&function.to_string(), data_type)?)),
        _ => None,
    }
}

fn default_number(value: &str, data_type: &str) -> Option<String> {
    if let Some((min, max)) = integer_limits(data_type) {
        let (negative, whole, fraction) = decimal_parts(value)?;
        if !fraction.is_empty() {
            return None;
        }
        let signed = format!("{negative}{whole}");
        return (min..=max)
            .contains(&signed.parse().ok()?)
            .then_some(signed);
    }

    let (base, args) = type_parts(data_type)?;
    let unsigned = data_type.ends_with(" unsigned");
    match base {
        "decimal" => {
            let (precision, scale) = args?;
            let scale = scale?;
            let (sign, whole, fraction) = decimal_parts(value)?;
            let integral_digits = if whole == "0" { 0 } else { whole.len() };
            if (unsigned && sign == "-")
                || integral_digits > (precision - scale) as usize
                || fraction.len() > scale as usize
            {
                return None;
            }
            if fraction.is_empty() {
                Some(format!("{sign}{whole}"))
            } else {
                Some(format!("{sign}{whole}.{fraction}"))
            }
        }
        "float" => {
            let value: f32 = value.parse().ok()?;
            let value = if value == 0.0 { 0.0 } else { value };
            // COLUMN_DEFAULT serializes FLOAT with six significant digits.
            let round_trip = format!("{value:.5e}").parse::<f32>().ok()?;
            (value.is_finite() && (!unsigned || value >= 0.0) && value == round_trip)
                .then(|| format!("{value:e}"))
        }
        "double" => {
            let value: f64 = value.parse().ok()?;
            let value = if value == 0.0 { 0.0 } else { value };
            (value.is_finite() && (!unsigned || value >= 0.0)).then(|| format!("{value:e}"))
        }
        _ => None,
    }
}

fn decimal_parts(value: &str) -> Option<(&'static str, String, String)> {
    let (sign, magnitude) = if let Some(magnitude) = value.strip_prefix('-') {
        ("-", magnitude)
    } else {
        ("", value.strip_prefix('+').unwrap_or(value))
    };
    let (mantissa, exponent) = match magnitude.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (magnitude, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let digits = format!("{whole}{fraction}");
    let Some(first_nonzero) = digits.bytes().position(|byte| byte != b'0') else {
        return Some(("", "0".into(), String::new()));
    };
    let significant = digits[first_nonzero..].trim_end_matches('0');
    let whole_len = i32::try_from(whole.len()).ok()?.checked_add(exponent)?;
    let position = whole_len.checked_sub(i32::try_from(first_nonzero).ok()?)?;
    if !(-65..=65).contains(&position) || significant.len() > 65 {
        return None;
    }
    match position {
        ..=0 => Some((
            sign,
            "0".into(),
            format!("{}{}", "0".repeat((-position) as usize), significant),
        )),
        _ => {
            let position = position as usize;
            if position >= significant.len() {
                Some((
                    sign,
                    format!("{significant}{}", "0".repeat(position - significant.len())),
                    String::new(),
                ))
            } else {
                let (whole, fraction) = significant.split_at(position);
                Some((sign, whole.into(), fraction.into()))
            }
        }
    }
}

fn default_string(value: &str, data_type: &str) -> Option<String> {
    if value.contains('\0') {
        return None;
    }
    let (base, args) = type_parts(data_type)?;
    match base {
        "char" | "varchar" => {
            let (length, _) = args?;
            // MariaDB strips fixed CHAR padding in the stored default definition.
            let value = if base == "char" {
                value.trim_end_matches(' ')
            } else {
                value
            };
            (value.chars().count() <= length as usize).then(|| quote_string(value))
        }
        "tinytext" | "text" | "mediumtext" | "longtext" => Some(quote_string(value)),
        "uuid" if valid_uuid(value) => Some(quote_string(&value.to_ascii_lowercase())),
        "date" if valid_date(value) => Some(quote_string(value)),
        "datetime" | "timestamp" => {
            let (date, time) = value.split_once([' ', 'T'])?;
            if !valid_date(date) {
                return None;
            }
            let precision = temporal_precision(data_type)?;
            let time = default_time(time, precision, false)?;
            Some(quote_string(&format!("{date} {time}")))
        }
        "time" => {
            let precision = temporal_precision(data_type)?;
            Some(quote_string(&default_time(value, precision, true)?))
        }
        _ => default_number(value, data_type),
    }
}

fn quote_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(position, byte)| {
            if matches!(position, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && !(value.as_bytes()[14].to_ascii_lowercase() >= b'8'
            && matches!(value.as_bytes()[19], b'0'..=b'7'))
}

fn valid_date(date: &str) -> bool {
    if date.len() != 10 {
        return false;
    }
    let Some((year, rest)) = date.split_once('-') else {
        return false;
    };
    let Some((month, day)) = rest.split_once('-') else {
        return false;
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return false;
    }
    let (Some(year), Some(month), Some(day)) =
        (parse_digits(year), parse_digits(month), parse_digits(day))
    else {
        return false;
    };
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => u32::from(leap) + 28,
        _ => return false,
    };
    (1000..=9999).contains(&year) && (1..=days).contains(&day)
}

fn default_time(value: &str, precision: u32, duration: bool) -> Option<String> {
    let (negative, value) = value
        .strip_prefix('-')
        .map_or((false, value), |value| (true, value));
    if negative && !duration {
        return None;
    }
    let (time, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > precision as usize || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (hour, rest) = time.split_once(':')?;
    let (minute, second) = rest.split_once(':')?;
    if !((2..=3).contains(&hour.len()) && minute.len() == 2 && second.len() == 2) {
        return None;
    }
    let hour = parse_digits(hour)?;
    let minute = parse_digits(minute)?;
    let second = parse_digits(second)?;
    if hour > if duration { 838 } else { 23 } || minute > 59 || second > 59 {
        return None;
    }
    let sign = if negative
        && (hour != 0 || minute != 0 || second != 0 || fraction.contains(|digit| digit != '0'))
    {
        "-"
    } else {
        ""
    };
    let mut canonical = format!("{sign}{hour:02}:{minute:02}:{second:02}");
    if precision != 0 {
        canonical.push('.');
        canonical.push_str(fraction);
        canonical.push_str(&"0".repeat(precision as usize - fraction.len()));
    }
    Some(canonical)
}

fn temporal_default(expression: &str, data_type: &str) -> Option<String> {
    let (name, specified) = if let Some((name, args)) = expression.split_once('(') {
        let args = args.strip_suffix(')')?.trim();
        let specified = if args.is_empty() {
            None
        } else {
            Some(parse_digits(args)?)
        };
        (name.trim_end(), specified)
    } else {
        (expression, None)
    };
    let (base, _) = type_parts(data_type)?;
    let matches_name = |names: &[&str]| names.iter().any(|alias| name.eq_ignore_ascii_case(alias));
    match base {
        "date" if matches_name(&["CURRENT_DATE", "CURDATE"]) && specified.is_none() => {
            Some("CURRENT_DATE".into())
        }
        "time" if matches_name(&["CURRENT_TIME", "CURTIME"]) => {
            let precision = specified.unwrap_or(0);
            (precision <= temporal_precision(data_type)?).then(|| current_time_default(precision))
        }
        "datetime" | "timestamp"
            if matches_name(&["CURRENT_TIMESTAMP", "NOW", "LOCALTIMESTAMP", "LOCALTIME"]) =>
        {
            let precision = temporal_precision(data_type)?;
            if specified.is_some_and(|specified| specified != precision) {
                return None;
            }
            Some(with_temporal_precision("CURRENT_TIMESTAMP", precision))
        }
        _ => None,
    }
}

pub(super) fn current_time_default(precision: u32) -> String {
    with_temporal_precision("CURRENT_TIME", precision)
}

fn with_temporal_precision(name: &str, precision: u32) -> String {
    if precision == 0 {
        name.into()
    } else {
        format!("{name}({precision})")
    }
}

#[cfg(test)]
mod tests {
    use super::canonical_default;

    #[test]
    fn normalizes_supported_defaults_without_carrying_sql_through() {
        for (sql, data_type, expected) in [
            ("NULL", "int", None),
            ("'NULL'", "longtext", Some("'NULL'")),
            (
                r"'quote''; back\slash\'",
                "varchar(40)",
                Some(r"'quote''; back\slash\'"),
            ),
            ("(-1.2300e2)", "decimal(8,4)", Some("-123")),
            ("'001.2300'", "decimal(8,4)", Some("1.23")),
            ("'word   '", "char(12)", Some("'word'")),
            ("'word   '", "varchar(12)", Some("'word   '")),
            ("1.2345", "float", Some("1.2345e0")),
            (
                "18446744073709551615",
                "bigint unsigned",
                Some("18446744073709551615"),
            ),
            (
                "CURRENT_TIMESTAMP",
                "timestamp(6)",
                Some("CURRENT_TIMESTAMP(6)"),
            ),
            (
                "current_timestamp(0)",
                "datetime",
                Some("CURRENT_TIMESTAMP"),
            ),
            ("CURRENT_DATE", "date", Some("CURRENT_DATE")),
            ("(curdate())", "date", Some("CURRENT_DATE")),
            ("curtime(6)", "time(6)", Some("CURRENT_TIME(6)")),
            ("curtime()", "time(6)", Some("CURRENT_TIME")),
            (
                "'2024-02-29T00:00:00.25'",
                "datetime(6)",
                Some("'2024-02-29 00:00:00.250000'"),
            ),
        ] {
            assert_eq!(
                canonical_default(sql, data_type),
                Some(expected.map(str::to_owned))
            );
        }

        for (sql, data_type) in [
            ("(SELECT 1)", "int"),
            ("0; SELECT 1", "int"),
            ("1.234", "decimal(8,2)"),
            ("1.25", "smallint"),
            ("1e8", "smallint"),
            ("-1", "int unsigned"),
            ("1.2345678", "float"),
            ("'abcdef'", "varchar(5)"),
            ("'2025-02-29'", "date"),
            ("CURRENT_TIMESTAMP(5)", "timestamp(6)"),
        ] {
            assert_eq!(canonical_default(sql, data_type), None);
        }
    }
}
