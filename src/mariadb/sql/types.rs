use crate::MariaDbTimestampWithTimeZone;

pub(in crate::mariadb) fn canonical_type(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let sql = lower.trim();
    let (sql, unsigned) = sql
        .strip_suffix(" unsigned")
        .map_or((sql, false), |name| (name.trim_end(), true));
    let (name, args) = type_parts(sql)?;
    let canonical = match (name, args) {
        ("tinyint" | "int1", None | Some((1..=255, None))) => "tinyint".into(),
        ("smallint" | "int2", None | Some((1..=255, None))) => "smallint".into(),
        ("mediumint" | "int3", None | Some((1..=255, None))) => "mediumint".into(),
        ("int" | "integer" | "int4", None | Some((1..=255, None))) => "int".into(),
        ("bigint" | "int8", None | Some((1..=255, None))) => "bigint".into(),
        ("bool" | "boolean", None) if !unsigned => "tinyint".into(),
        ("float", None | Some((0..=24, None))) => "float".into(),
        ("float", Some((25..=53, None))) | ("double" | "double precision", None) => "double".into(),
        ("decimal" | "dec" | "numeric" | "fixed", None) => "decimal(10,0)".into(),
        ("decimal" | "dec" | "numeric" | "fixed", Some((precision, scale))) => {
            decimal_type(precision, scale.unwrap_or(0))?
        }
        ("char" | "character", None) if !unsigned => "char(1)".into(),
        ("char" | "character", Some((length @ 1..=255, None))) if !unsigned => {
            format!("char({length})")
        }
        ("varchar" | "character varying", Some((length @ 1..=16_383, None))) if !unsigned => {
            format!("varchar({length})")
        }
        ("binary", None) if !unsigned => "binary(1)".into(),
        ("binary", Some((length @ 1..=255, None))) if !unsigned => format!("binary({length})"),
        ("varbinary", Some((length @ 1..=65_532, None))) if !unsigned => {
            format!("varbinary({length})")
        }
        ("bit", None) if !unsigned => "bit(1)".into(),
        ("bit", Some((length @ 1..=64, None))) if !unsigned => format!("bit({length})"),
        ("datetime" | "timestamp" | "time", None | Some((0, None))) if !unsigned => name.into(),
        ("datetime" | "timestamp" | "time", Some((precision @ 1..=6, None))) if !unsigned => {
            format!("{name}({precision})")
        }
        (
            "tinytext" | "text" | "mediumtext" | "longtext" | "tinyblob" | "blob" | "mediumblob"
            | "longblob" | "uuid" | "date",
            None,
        ) if !unsigned => name.into(),
        _ => return None,
    };

    Some(if unsigned {
        format!("{canonical} unsigned")
    } else {
        canonical
    })
}

pub(super) fn decimal_type(precision: u32, scale: u32) -> Option<String> {
    ((1..=65).contains(&precision) && scale <= precision && scale <= 38)
        .then(|| format!("decimal({precision},{scale})"))
}

type TypeArguments = Option<(u32, Option<u32>)>;

pub(super) fn type_parts(sql: &str) -> Option<(&str, TypeArguments)> {
    let sql = sql.strip_suffix(" unsigned").unwrap_or(sql);
    let Some((name, args)) = sql.split_once('(') else {
        return Some((sql, None));
    };
    let args = args.strip_suffix(')')?;
    let (first, second) = if let Some((first, second)) = args.split_once(',') {
        (first, Some(parse_digits(second.trim())?))
    } else {
        (args, None)
    };
    Some((name.trim_end(), Some((parse_digits(first.trim())?, second))))
}

pub(super) fn parse_digits(value: &str) -> Option<u32> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

pub(super) fn integer_limits(data_type: &str) -> Option<(i128, i128)> {
    let (name, unsigned) = data_type
        .strip_suffix(" unsigned")
        .map_or((data_type, false), |name| (name, true));
    let bits = match name {
        "tinyint" => 8,
        "smallint" => 16,
        "mediumint" => 24,
        "int" => 32,
        "bigint" => 64,
        _ => return None,
    };

    if unsigned {
        Some((0, (1_i128 << bits) - 1))
    } else {
        let limit = 1_i128 << (bits - 1);
        Some((-limit, limit - 1))
    }
}

pub(super) fn temporal_precision(data_type: &str) -> Option<u32> {
    match type_parts(data_type)? {
        ("timestamp" | "datetime" | "time", precision) => {
            Some(precision.map_or(0, |(precision, _)| precision))
        }
        _ => None,
    }
}

pub(super) fn postgres_temporal(
    data_type: &str,
    timestamp_with_time_zone: MariaDbTimestampWithTimeZone,
) -> Option<String> {
    let (definition, zone) = data_type.split_once(' ')?;
    let (kind, precision) = match definition.split_once('(') {
        Some((kind, precision)) => (kind, parse_digits(precision.strip_suffix(')')?)?),
        None => (definition, 6),
    };
    let target = match (kind, zone) {
        ("timestamp", "without time zone") => "datetime",
        ("timestamp", "with time zone")
            if timestamp_with_time_zone == MariaDbTimestampWithTimeZone::Timestamp =>
        {
            "timestamp"
        }
        ("time", "without time zone") => "time",
        _ => return None,
    };
    match precision {
        0 => Some(target.into()),
        1..=6 => Some(format!("{target}({precision})")),
        _ => None,
    }
}
