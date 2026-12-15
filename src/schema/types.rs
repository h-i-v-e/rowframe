/// Logical width of a signed integer column.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegerWidth {
    /// 16 bits.
    Small,
    /// 32 bits.
    Regular,
    /// 64 bits.
    Big,
}

/// Column types understood by the shared schema model.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ColumnType {
    /// Signed fixed-width integer.
    Integer(IntegerWidth),
    /// Logical boolean.
    Boolean,
    /// Single-precision floating point.
    Real,
    /// Double-precision floating point.
    Double,
    /// Decimal with optional precision and optional fractional scale.
    Decimal {
        /// Maximum significant digits when the declaration specifies a precision.
        precision: Option<u16>,
        /// Digits after the decimal point. A negative scale rounds to the left of it.
        scale: Option<i16>,
    },
    /// Unbounded text.
    Text,
    /// Fixed-length character string.
    Character(u32),
    /// Variable-length character string.
    Varchar(Option<u32>),
    /// Variable-length bytes.
    Bytes,
    /// Calendar date.
    Date,
    /// Time with optional precision and zone offset.
    Time {
        /// Fractional second digits, or `None` for the database default.
        precision: Option<u8>,
        /// Whether the type includes a time zone offset.
        with_time_zone: bool,
    },
    /// Timestamp with optional precision and time-zone semantics.
    Timestamp {
        /// Fractional second digits, or `None` for the database default.
        precision: Option<u8>,
        /// Whether the declaration uses `WITH TIME ZONE` semantics.
        with_time_zone: bool,
    },
    /// Universally unique identifier.
    Uuid,
    /// JSON with optional PostgreSQL binary semantics.
    Json {
        /// `true` for PostgreSQL `jsonb`, `false` for `json`.
        binary: bool,
    },
    /// Array with a declared element type.
    Array(Box<ColumnType>),
    /// A PostgreSQL-native type or a schema-qualified custom type.
    PostgresSpecific(String),
}

/// Column default normalized by the source dialect.
#[derive(Debug, Eq, PartialEq)]
pub enum DefaultValue {
    /// Boolean literal.
    Boolean(bool),
    /// Exact digits kept as text to avoid early rounding.
    Number(String),
    /// Literal text before SQL quoting.
    Text(String),
    /// Current date.
    CurrentDate,
    /// Current time with optional explicit precision and local-clock semantics.
    CurrentTime {
        /// Fractional second digits, or `None` for the database default.
        precision: Option<u8>,
        /// `true` for `LOCALTIME`, `false` for `CURRENT_TIME`.
        local: bool,
    },
    /// Current timestamp with optional explicit precision and local-clock semantics.
    CurrentTimestamp {
        /// Fractional second digits, or `None` for the database default.
        precision: Option<u8>,
        /// `true` for `LOCALTIMESTAMP`, `false` for `CURRENT_TIMESTAMP`.
        local: bool,
    },
    /// Other normalized default expression understood by an adapter.
    Expression(String),
}

impl ColumnType {
    /// Parse a built-in PostgreSQL column type and normalize its aliases.
    pub fn parse_postgres_builtin(sql: &str) -> Option<Self> {
        crate::postgres::sql::canonical_type(sql).map(Self::from_postgres)
    }

    /// Return a PostgreSQL-specific scalar type's identity without its modifiers.
    ///
    /// Qualified names keep their PostgreSQL identifier quoting.
    pub fn postgres_base_type_name(&self) -> Option<&str> {
        let Self::PostgresSpecific(name) = self else {
            return None;
        };
        let mut quoted = false;
        for (index, byte) in name.bytes().enumerate() {
            match byte {
                b'"' => quoted = !quoted,
                b'(' if !quoted => return Some(&name[..index]),
                _ => {}
            }
        }
        Some(name)
    }

    pub(crate) fn from_postgres(spelling: String) -> Self {
        if let Some(element) = spelling.strip_suffix("[]") {
            return Self::Array(Box::new(Self::from_postgres(element.to_owned())));
        }
        match spelling.as_str() {
            "smallint" => Self::Integer(IntegerWidth::Small),
            "integer" => Self::Integer(IntegerWidth::Regular),
            "bigint" => Self::Integer(IntegerWidth::Big),
            "boolean" => Self::Boolean,
            "real" => Self::Real,
            "double precision" => Self::Double,
            "numeric" => Self::Decimal {
                precision: None,
                scale: None,
            },
            "text" => Self::Text,
            "character varying" => Self::Varchar(None),
            "bytea" => Self::Bytes,
            "date" => Self::Date,
            "uuid" => Self::Uuid,
            "json" | "jsonb" => Self::Json {
                binary: spelling == "jsonb",
            },
            _ => parameterized_type(&spelling).unwrap_or(Self::PostgresSpecific(spelling)),
        }
    }

    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
    pub(super) fn postgres_sql(&self) -> String {
        match self {
            Self::Integer(IntegerWidth::Small) => "smallint".into(),
            Self::Integer(IntegerWidth::Regular) => "integer".into(),
            Self::Integer(IntegerWidth::Big) => "bigint".into(),
            Self::Boolean => "boolean".into(),
            Self::Real => "real".into(),
            Self::Double => "double precision".into(),
            Self::Decimal {
                precision: Some(precision),
                scale: Some(scale),
            } => format!("numeric({precision},{scale})"),
            Self::Decimal {
                precision: Some(precision),
                scale: None,
            } => format!("numeric({precision},0)"),
            Self::Decimal { .. } => "numeric".into(),
            Self::Text => "text".into(),
            Self::Character(length) => format!("character({length})"),
            Self::Varchar(length) => with_precision("character varying", *length),
            Self::Bytes => "bytea".into(),
            Self::Date => "date".into(),
            Self::Time {
                precision,
                with_time_zone,
            } => temporal_name("time", *precision, *with_time_zone),
            Self::Timestamp {
                precision,
                with_time_zone,
            } => temporal_name("timestamp", *precision, *with_time_zone),
            Self::Uuid => "uuid".into(),
            Self::Json { binary: false } => "json".into(),
            Self::Json { binary: true } => "jsonb".into(),
            Self::Array(element) => format!("{}[]", element.postgres_sql()),
            Self::PostgresSpecific(spelling) => spelling.clone(),
        }
    }
}

fn parameterized_type(spelling: &str) -> Option<ColumnType> {
    if let Some((head, zone)) = spelling
        .split_once(" with time zone")
        .map(|(head, _)| (head, true))
        .or_else(|| {
            spelling
                .split_once(" without time zone")
                .map(|(head, _)| (head, false))
        })
    {
        let (base, precision) = head
            .split_once('(')
            .map_or((head, None), |(base, parameter)| {
                (base, parameter.trim_end_matches(')').parse().ok())
            });
        return match base {
            "time" => Some(ColumnType::Time {
                precision,
                with_time_zone: zone,
            }),
            "timestamp" => Some(ColumnType::Timestamp {
                precision,
                with_time_zone: zone,
            }),
            _ => None,
        };
    }
    let (base, parameters) = spelling.strip_suffix(')')?.split_once('(')?;
    match base {
        "numeric" => {
            let (precision, scale) = parameters.split_once(',').unwrap_or((parameters, "0"));
            Some(ColumnType::Decimal {
                precision: Some(precision.parse().ok()?),
                scale: Some(scale.parse().ok()?),
            })
        }
        "character" => Some(ColumnType::Character(parameters.parse().ok()?)),
        "character varying" => Some(ColumnType::Varchar(Some(parameters.parse().ok()?))),
        _ => None,
    }
}

impl DefaultValue {
    pub(super) fn from_postgres(sql: String) -> Self {
        if let Some(inner) = sql
            .strip_prefix('\'')
            .and_then(|quoted| quoted.strip_suffix('\''))
        {
            return Self::Text(inner.replace("''", "'"));
        }
        if sql
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_digit() || matches!(first, b'-' | b'+' | b'.'))
        {
            return Self::Number(sql);
        }
        let (function, precision) = sql
            .split_once('(')
            .map_or((sql.as_str(), None), |(name, precision)| {
                (name, precision.trim_end_matches(')').parse().ok())
            });
        match function {
            "TRUE" => Self::Boolean(true),
            "FALSE" => Self::Boolean(false),
            "CURRENT_DATE" => Self::CurrentDate,
            "CURRENT_TIME" | "LOCALTIME" => Self::CurrentTime {
                precision,
                local: function == "LOCALTIME",
            },
            "CURRENT_TIMESTAMP" | "LOCALTIMESTAMP" => Self::CurrentTimestamp {
                precision,
                local: function == "LOCALTIMESTAMP",
            },
            _ => Self::Expression(sql),
        }
    }

    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
    pub(super) fn postgres_sql(&self) -> String {
        match self {
            Self::Boolean(true) => "TRUE".into(),
            Self::Boolean(false) => "FALSE".into(),
            Self::Number(number) | Self::Expression(number) => number.clone(),
            Self::Text(text) => format!("'{}'", text.replace('\'', "''")),
            Self::CurrentDate => "CURRENT_DATE".into(),
            Self::CurrentTime { precision, local } => with_precision(
                if *local { "LOCALTIME" } else { "CURRENT_TIME" },
                *precision,
            ),
            Self::CurrentTimestamp { precision, local } => with_precision(
                if *local {
                    "LOCALTIMESTAMP"
                } else {
                    "CURRENT_TIMESTAMP"
                },
                *precision,
            ),
        }
    }
}

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
fn with_precision(base: &str, precision: Option<impl std::fmt::Display>) -> String {
    precision.map_or_else(
        || base.to_owned(),
        |precision| format!("{base}({precision})"),
    )
}

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
fn temporal_name(base: &str, precision: Option<u8>, with_time_zone: bool) -> String {
    let zone = if with_time_zone { "with" } else { "without" };
    format!("{} {zone} time zone", with_precision(base, precision))
}
