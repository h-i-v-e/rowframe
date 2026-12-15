use sqlparser::ast::{DateTimeField, Expr, ExtractSyntax, Value};

use super::canonical_type;

const EPOCH_DEFAULT: &str = "(EXTRACT(EPOCH FROM CURRENT_TIMESTAMP))::bigint";
const TIME_CAST_SUFFIX: &str = "::time without time zone";
const EMPTY_JSONB_ARRAY: &str = "'[]'::jsonb";
const EMPTY_JSONB_OBJECT: &str = "'{}'::jsonb";

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
pub(crate) fn requires_postgres(default: &str) -> bool {
    matches!(
        default,
        EPOCH_DEFAULT | EMPTY_JSONB_ARRAY | EMPTY_JSONB_OBJECT
    ) || default.ends_with(TIME_CAST_SUFFIX)
}

pub(super) fn cast(expr: &Expr, cast_type: &str, target: &str) -> Option<Option<String>> {
    let expr = unnest(expr);
    if cast_type == "bigint" && target == "bigint" && is_epoch_from_current_timestamp(expr) {
        return Some(Some(EPOCH_DEFAULT.into()));
    }
    if (cast_type == "jsonb" && target == "jsonb"
        || time_precision(cast_type).is_some() && time_precision(target).is_some())
        && let Expr::Value(value) = expr
    {
        if matches!(value.value, Value::Null) {
            return Some(None);
        }
        return string_literal(string_value(&value.value)?, cast_type, target).map(Some);
    }
    None
}

pub(super) fn typed_literal(value: &Value, cast_type: &str, target: &str) -> Option<String> {
    let cast_type = canonical_type(cast_type)?;
    string_literal(string_value(value)?, &cast_type, target)
}

fn string_value(value: &Value) -> Option<&str> {
    match value {
        Value::SingleQuotedString(value) | Value::EscapedStringLiteral(value) => Some(value),
        Value::DollarQuotedString(value) => Some(&value.value),
        _ => None,
    }
}

fn unnest(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

fn is_epoch_from_current_timestamp(expr: &Expr) -> bool {
    let Expr::Extract {
        field,
        syntax: ExtractSyntax::From,
        expr,
    } = expr
    else {
        return false;
    };
    let is_epoch = *field == DateTimeField::Epoch
        || matches!(field, DateTimeField::Custom(name) if name.value.eq_ignore_ascii_case("epoch"));
    is_epoch
        && matches!(unnest(expr), Expr::Function(function) if matches!(
            function.to_string().to_ascii_lowercase().as_str(),
            "current_timestamp" | "now()" | "pg_catalog.now()"
        ))
}

pub(super) fn string_literal(value: &str, cast_type: &str, target: &str) -> Option<String> {
    if cast_type == "jsonb" && target == "jsonb" {
        return empty_jsonb_literal(value);
    }
    let cast_precision = time_precision(cast_type)?;
    let target_precision = time_precision(target)?;
    let micros = parse_time_micros(value)?;
    let micros = round_time_micros(round_time_micros(micros, cast_precision), target_precision);
    let seconds = micros / 1_000_000;
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let fraction = micros % 1_000_000;
    if fraction == 0 {
        Some(format!(
            "'{hour:02}:{minute:02}:{second:02}'{TIME_CAST_SUFFIX}"
        ))
    } else {
        let fraction = format!("{fraction:06}");
        let fraction = fraction.trim_end_matches('0');
        Some(format!(
            "'{hour:02}:{minute:02}:{second:02}.{fraction}'{TIME_CAST_SUFFIX}"
        ))
    }
}

fn empty_jsonb_literal(value: &str) -> Option<String> {
    let json_space = |character| matches!(character, ' ' | '\t' | '\n' | '\r');
    let value = value.trim_matches(json_space);
    let (contents, canonical) = if let Some(contents) = value
        .strip_prefix('[')
        .and_then(|contents| contents.strip_suffix(']'))
    {
        (contents, EMPTY_JSONB_ARRAY)
    } else {
        (
            value.strip_prefix('{')?.strip_suffix('}')?,
            EMPTY_JSONB_OBJECT,
        )
    };
    contents.chars().all(json_space).then(|| canonical.into())
}

fn time_precision(data_type: &str) -> Option<u32> {
    let base = data_type.strip_suffix(" without time zone")?;
    match base {
        "time" => Some(6),
        _ => {
            let precision = base
                .strip_prefix("time(")?
                .strip_suffix(')')?
                .parse()
                .ok()?;
            (precision <= 6).then_some(precision)
        }
    }
}

fn parse_time_micros(value: &str) -> Option<u64> {
    let mut fields = value.trim_ascii().splitn(3, ':');
    let hour = parse_clock_field(fields.next()?)?;
    let minute = parse_clock_field(fields.next()?)?;
    let seconds = fields.next().unwrap_or("00");
    let (seconds, fraction) = match seconds.split_once('.') {
        Some((seconds, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (seconds, fraction.trim_end_matches('0'))
        }
        Some(_) => return None,
        None => (seconds, ""),
    };
    let seconds = parse_clock_field(seconds)?;
    if hour > 24
        || minute >= 60
        || seconds >= 60
        || (hour == 24 && (minute != 0 || seconds != 0 || !fraction.is_empty()))
        || fraction.len() > 6
    {
        return None;
    }
    let micros = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>().ok()? * 10_u64.pow(6 - fraction.len() as u32)
    };
    Some((hour * 3600 + minute * 60 + seconds) * 1_000_000 + micros)
}

fn parse_clock_field(value: &str) -> Option<u64> {
    if value.len() != 2 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn round_time_micros(micros: u64, precision: u32) -> u64 {
    let scale = 10_u64.pow(6 - precision);
    (micros + scale / 2) / scale * scale
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::sql::canonical_default;

    #[test]
    fn normalizes_supported_native_defaults() {
        for (sql, data_type, expected) in [
            (
                "(EXTRACT(epoch FROM CURRENT_TIMESTAMP))::bigint",
                "bigint",
                EPOCH_DEFAULT,
            ),
            (
                "CAST(EXTRACT('epoch' FROM pg_catalog.now()) AS int8)",
                "bigint",
                EPOCH_DEFAULT,
            ),
            ("'[ \n ]'::jsonb", "jsonb", EMPTY_JSONB_ARRAY),
            ("CAST('{ \t }' AS JSONB)", "jsonb", EMPTY_JSONB_OBJECT),
            (
                "'16:05'",
                "time without time zone",
                "'16:05:00'::time without time zone",
            ),
            (
                "TIME '16:05:00.50'",
                "time without time zone",
                "'16:05:00.5'::time without time zone",
            ),
            (
                "'04:05:06.4445'::time(3)",
                "time(2) without time zone",
                "'04:05:06.45'::time without time zone",
            ),
            (
                "'23:59:59.999999'::time",
                "time(0) without time zone",
                "'24:00:00'::time without time zone",
            ),
        ] {
            assert_eq!(
                canonical_default(sql, data_type),
                Some(Some(expected.into())),
                "{sql}"
            );
        }
        assert_eq!(canonical_default("NULL::jsonb", "jsonb"), Some(None));
        assert_eq!(
            canonical_default("NULL::time", "time without time zone"),
            Some(None)
        );
    }

    #[test]
    fn rejects_other_functions_casts_and_literal_forms() {
        for (sql, data_type) in [
            ("EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)", "bigint"),
            ("EXTRACT(EPOCH FROM clock_timestamp())::bigint", "bigint"),
            ("EXTRACT(EPOCH FROM CURRENT_TIMESTAMP(3))::bigint", "bigint"),
            ("EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::integer", "integer"),
            ("EXTRACT(HOUR FROM CURRENT_TIMESTAMP)::bigint", "bigint"),
            (
                "EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::bigint + 1",
                "bigint",
            ),
            ("jsonb_build_array()", "jsonb"),
            ("'[0]'::jsonb", "jsonb"),
            ("'[] -- invalid'::jsonb", "jsonb"),
            ("'{}'::json", "jsonb"),
            ("'24:00:01'", "time without time zone"),
            ("'08:00:00.0000001'", "time without time zone"),
            ("'08:00:00+02'", "time without time zone"),
            ("'08:00:00'::time", "time with time zone"),
        ] {
            assert_eq!(canonical_default(sql, data_type), None, "{sql}");
        }
    }
}
