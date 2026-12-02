use std::fmt::Write as _;

use crate::{
    SqliteArrayStorage, SqliteBooleanStorage, SqliteDateStorage, SqliteDecimalStorage,
    SqliteJsonStorage, SqliteOptions, SqliteSizedText, SqliteTimeStorage, SqliteTimestampStorage,
    SqliteUuidStorage,
};

pub(super) const STORAGE_CONSTRAINT_PREFIX: &str = "__schema_conform_storage_";

pub(super) enum Storage {
    Affinity(&'static str),
    Boolean(SqliteBooleanStorage),
    SizedText(u32),
    JsonText,
    ArrayJsonText,
    DecimalText,
    UuidBlob,
    Temporal(Temporal),
}

impl Storage {
    pub(super) fn for_type(data_type: &str, options: &SqliteOptions) -> Option<Self> {
        use Storage::Affinity;

        if data_type.ends_with("[]") {
            return match options.arrays {
                SqliteArrayStorage::Reject => None,
                SqliteArrayStorage::JsonText => Some(Self::ArrayJsonText),
            };
        }

        let (base, modifier) = data_type
            .split_once('(')
            .map_or((data_type, None), |(base, rest)| (base, Some(rest)));
        Some(match base {
            "smallint" | "integer" | "bigint" => Affinity("INTEGER"),
            "real" | "double precision" => Affinity("REAL"),
            "bytea" => Affinity("BLOB"),
            "boolean" => Self::Boolean(options.boolean),
            "numeric" => match options.decimal {
                SqliteDecimalStorage::NumericAffinity => Affinity("NUMERIC"),
                SqliteDecimalStorage::Text => Self::DecimalText,
                SqliteDecimalStorage::Reject => return None,
            },
            "character" | "character varying" => match (options.sized_text, modifier) {
                (SqliteSizedText::CheckLength, Some(modifier)) => {
                    Self::SizedText(modifier.strip_suffix(')')?.parse().ok()?)
                }
                _ => Affinity("TEXT"),
            },
            "text" => Affinity("TEXT"),
            "uuid" => match options.uuid {
                SqliteUuidStorage::Text => Affinity("TEXT"),
                SqliteUuidStorage::Blob => Self::UuidBlob,
            },
            "json" | "jsonb" => match options.json {
                SqliteJsonStorage::Text => Affinity("TEXT"),
                SqliteJsonStorage::ValidatedText => Self::JsonText,
                SqliteJsonStorage::Reject => return None,
            },
            "date" => Self::Temporal(options.date.into()),
            "time" | "time without time zone" | "time with time zone" => {
                if data_type.ends_with(" with time zone") {
                    Self::Temporal(Temporal::OffsetTimeText)
                } else {
                    Self::Temporal(options.time.into())
                }
            }
            "timestamp" | "timestamp without time zone" | "timestamp with time zone" => {
                let storage = if data_type.ends_with(" with time zone") {
                    options.timestamp_with_time_zone
                } else {
                    options.timestamp
                };
                Self::Temporal(storage.into())
            }
            _ => return None,
        })
    }

    pub(super) fn data_type(&self) -> &'static str {
        match self {
            Self::Affinity(affinity) => affinity,
            Self::Boolean(_) => "INTEGER",
            Self::UuidBlob => "BLOB",
            Self::Temporal(storage) => storage.data_type(),
            Self::SizedText(_) | Self::JsonText | Self::ArrayJsonText | Self::DecimalText => "TEXT",
        }
    }

    pub(super) fn write_default(&self, sql: &mut String, default: &str) {
        match (self, default) {
            (Self::Boolean(_), "TRUE") => sql.push('1'),
            (Self::Boolean(_), "FALSE") => sql.push('0'),
            (Self::DecimalText, _) => write!(sql, "'{default}'").unwrap(),
            (Self::Temporal(storage), _) => sql.push_str(storage.default(default)),
            _ => sql.push_str(default),
        }
    }

    pub(super) fn write_check(&self, sql: &mut String, column: &str) {
        match self {
            Self::Boolean(SqliteBooleanStorage::CheckedInteger) => {
                write!(sql, " CHECK ({column} IN (0, 1))").unwrap();
            }
            Self::SizedText(length) => {
                write!(
                    sql,
                    " CHECK ({column} IS NULL OR (typeof({column}) = 'text' AND \
                     instr({column}, char(0)) = 0 AND length({column}) <= {length}))"
                )
                .unwrap();
            }
            Self::JsonText => {
                write!(
                    sql,
                    " CHECK ({column} IS NULL OR (typeof({column}) = 'text' AND json_valid({column})))"
                )
                .unwrap();
            }
            Self::ArrayJsonText => {
                write_storage_constraint(sql, "array_json_text");
                // CASE only calls json_type on valid JSON, so malformed text fails the CHECK.
                write!(
                    sql,
                    "CASE WHEN typeof({column}) = 'text' AND json_valid({column}) \
                     THEN json_type({column}) = 'array' ELSE {column} IS NULL END)"
                )
                .unwrap();
            }
            Self::DecimalText => {
                write_storage_constraint(sql, "decimal_text");
                write!(sql, "{column} IS NULL OR typeof({column}) = 'text')").unwrap();
            }
            Self::UuidBlob => {
                write_storage_constraint(sql, "uuid_blob");
                write!(
                    sql,
                    "{column} IS NULL OR (typeof({column}) = 'blob' AND length({column}) = 16))"
                )
                .unwrap();
            }
            Self::Temporal(storage) => storage.write_check(sql, column),
            Self::Affinity(_) | Self::Boolean(SqliteBooleanStorage::Integer) => {}
        }
    }
}

fn write_storage_constraint(sql: &mut String, representation: &str) {
    write!(
        sql,
        " CONSTRAINT \"{STORAGE_CONSTRAINT_PREFIX}{representation}\" CHECK ("
    )
    .unwrap();
}

pub(super) enum Temporal {
    Text,
    OffsetTimeText,
    DateUnixDays,
    DateJulianDay,
    TimeSeconds,
    TimeMilliseconds,
    TimestampUnixSeconds,
    TimestampUnixMilliseconds,
    TimestampJulianDay,
}

impl From<SqliteDateStorage> for Temporal {
    fn from(storage: SqliteDateStorage) -> Self {
        match storage {
            SqliteDateStorage::Iso8601Text => Self::Text,
            SqliteDateStorage::UnixDays => Self::DateUnixDays,
            SqliteDateStorage::JulianDay => Self::DateJulianDay,
        }
    }
}

impl From<SqliteTimeStorage> for Temporal {
    fn from(storage: SqliteTimeStorage) -> Self {
        match storage {
            SqliteTimeStorage::Iso8601Text => Self::Text,
            SqliteTimeStorage::SecondsSinceMidnight => Self::TimeSeconds,
            SqliteTimeStorage::MillisecondsSinceMidnight => Self::TimeMilliseconds,
        }
    }
}

impl From<SqliteTimestampStorage> for Temporal {
    fn from(storage: SqliteTimestampStorage) -> Self {
        match storage {
            SqliteTimestampStorage::Iso8601Text => Self::Text,
            SqliteTimestampStorage::UnixSeconds => Self::TimestampUnixSeconds,
            SqliteTimestampStorage::UnixMilliseconds => Self::TimestampUnixMilliseconds,
            SqliteTimestampStorage::JulianDay => Self::TimestampJulianDay,
        }
    }
}

impl Temporal {
    fn data_type(&self) -> &'static str {
        match self {
            Self::Text | Self::OffsetTimeText => "TEXT",
            Self::DateJulianDay | Self::TimestampJulianDay => "REAL",
            Self::DateUnixDays
            | Self::TimeSeconds
            | Self::TimeMilliseconds
            | Self::TimestampUnixSeconds
            | Self::TimestampUnixMilliseconds => "INTEGER",
        }
    }

    fn default<'a>(&self, default: &'a str) -> &'a str {
        match (self, default) {
            (Self::OffsetTimeText, "CURRENT_TIME") => "(CURRENT_TIME || '+00:00')",
            (Self::DateUnixDays, "CURRENT_DATE") => "(unixepoch(CURRENT_DATE) / 86400)",
            (Self::DateJulianDay, "CURRENT_DATE") => "(julianday(CURRENT_DATE))",
            (Self::TimeSeconds, "LOCALTIME" | "CURRENT_TIME") => {
                "(unixepoch('now') - unixepoch(CURRENT_DATE))"
            }
            (Self::TimeMilliseconds, "LOCALTIME" | "CURRENT_TIME") => {
                "(CAST(round(unixepoch('subsec') * 1000) AS INTEGER) - unixepoch(CURRENT_DATE) * 1000)"
            }
            (Self::TimestampUnixSeconds, "CURRENT_TIMESTAMP") => "(unixepoch('now'))",
            (Self::TimestampUnixMilliseconds, "CURRENT_TIMESTAMP") => {
                "(CAST(round(unixepoch('subsec') * 1000) AS INTEGER))"
            }
            (Self::TimestampJulianDay, "CURRENT_TIMESTAMP") => "(julianday('now'))",
            (Self::Text, "LOCALTIME") => "CURRENT_TIME",
            (_, default) => default,
        }
    }

    fn write_check(&self, sql: &mut String, column: &str) {
        let (representation, value_type) = match self {
            Self::Text | Self::OffsetTimeText => return,
            Self::DateUnixDays => ("date_unix_days", "integer"),
            Self::DateJulianDay => ("date_julian_day", "real"),
            Self::TimeSeconds => ("time_seconds", "integer"),
            Self::TimeMilliseconds => ("time_milliseconds", "integer"),
            Self::TimestampUnixSeconds => ("timestamp_unix_seconds", "integer"),
            Self::TimestampUnixMilliseconds => ("timestamp_unix_milliseconds", "integer"),
            Self::TimestampJulianDay => ("timestamp_julian_day", "real"),
        };
        write_storage_constraint(sql, representation);
        write!(
            sql,
            "{column} IS NULL OR (typeof({column}) = '{value_type}'"
        )
        .unwrap();
        match self {
            Self::TimeSeconds => write!(sql, " AND {column} BETWEEN 0 AND 86400").unwrap(),
            Self::TimeMilliseconds => {
                write!(sql, " AND {column} BETWEEN 0 AND 86400000").unwrap();
            }
            _ => {}
        }
        sql.push_str("))");
    }
}
