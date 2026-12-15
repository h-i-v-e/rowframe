/// Settings for applying a schema and for projecting types across database engines.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MigrationOptions {
    /// Permit removal of omitted columns and of omitted tables in explicitly managed namespaces.
    pub allow_drops: bool,
    /// Choices used when translating a schema to SQLite.
    pub sqlite: SqliteOptions,
    /// Choices used when translating a schema to MariaDB.
    pub mariadb: MariaDbOptions,
}

/// Policy for an identity that disallows explicit values on the source engine.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IdentityAlways {
    /// Use the target generator, which permits explicit values.
    #[default]
    AllowExplicitValues,
    /// Require the target to enforce generated-only writes.
    Reject,
}

/// Policy for a target whose indexes order NULLs differently from the source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IndexNullOrdering {
    /// Use the target engine's native NULL ordering.
    #[default]
    UseTargetDefault,
    /// Reject differences on nullable indexed columns.
    RejectDifferences,
}

/// Storage and compatibility choices for translated SQLite schemas.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SqliteOptions {
    /// Representation of a calendar date.
    pub date: SqliteDateStorage,
    /// Representation of a time without an offset. Times with an offset use text.
    pub time: SqliteTimeStorage,
    /// Representation of a timestamp without a time zone. Numeric encodings use a UTC epoch.
    pub timestamp: SqliteTimestampStorage,
    /// Representation of a timestamp with a time zone. Numeric encodings express a UTC instant.
    pub timestamp_with_time_zone: SqliteTimestampStorage,
    /// Representation of array values.
    pub arrays: SqliteArrayStorage,
    /// Storage and validation for JSON values.
    pub json: SqliteJsonStorage,
    /// Representation of fixed- or arbitrary-precision numeric values.
    pub decimal: SqliteDecimalStorage,
    /// Storage and validation for booleans.
    pub boolean: SqliteBooleanStorage,
    /// Enforcement of character lengths.
    pub sized_text: SqliteSizedText,
    /// Representation of UUID values.
    pub uuid: SqliteUuidStorage,
    /// Policy for generated-only identity columns.
    pub identity_always: IdentityAlways,
    /// Policy for differing index NULL ordering.
    pub index_null_ordering: IndexNullOrdering,
}

/// SQLite representation of a calendar date.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteDateStorage {
    /// ISO 8601 `YYYY-MM-DD` text.
    #[default]
    Iso8601Text,
    /// Integer days since 1970-01-01.
    UnixDays,
    /// Real-valued Julian day at midnight.
    JulianDay,
}

/// SQLite representation of a time without an offset.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteTimeStorage {
    /// ISO 8601 time text.
    #[default]
    Iso8601Text,
    /// Integer seconds since midnight.
    SecondsSinceMidnight,
    /// Integer milliseconds since midnight.
    MillisecondsSinceMidnight,
}

/// SQLite representation of a timestamp.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteTimestampStorage {
    /// ISO 8601-compatible text.
    #[default]
    Iso8601Text,
    /// Integer seconds since 1970-01-01 at midnight UTC.
    UnixSeconds,
    /// Integer milliseconds since 1970-01-01 at midnight UTC.
    UnixMilliseconds,
    /// Real-valued Julian day.
    JulianDay,
}

/// SQLite representation of non-native arrays.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteArrayStorage {
    /// Decline array columns.
    #[default]
    Reject,
    /// Use validated JSON array text. Element types and PostgreSQL array bounds are application concerns.
    JsonText,
}

/// SQLite representation of JSON.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteJsonStorage {
    /// Use text with application-managed JSON validation.
    #[default]
    Text,
    /// Check that column values contain valid JSON text.
    ValidatedText,
    /// Decline JSON columns.
    Reject,
}

/// SQLite representation of a decimal value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteDecimalStorage {
    /// Use SQLite numeric affinity, including its precision limits.
    #[default]
    NumericAffinity,
    /// Store decimal digits as text, with arithmetic and validation managed by the application.
    Text,
    /// Decline decimal columns.
    Reject,
}

/// SQLite representation of a boolean value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteBooleanStorage {
    /// Use SQLite integer affinity.
    #[default]
    Integer,
    /// Enforce a value of 0 or 1 for non-NULL values.
    CheckedInteger,
}

/// SQLite enforcement of character length declarations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteSizedText {
    /// Store text without a length constraint.
    #[default]
    Unconstrained,
    /// Enforce the declared maximum character count.
    CheckLength,
}

/// SQLite representation of a UUID value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqliteUuidStorage {
    /// Use UUID text.
    #[default]
    Text,
    /// Store the 16 UUID bytes in network order.
    Blob,
}

/// Compatibility choices for translated MariaDB schemas.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MariaDbOptions {
    /// Policy for source `NUMERIC` columns without a precision or scale.
    pub unbounded_numeric: MariaDbUnboundedNumeric,
    /// Representation of timestamps with time zones.
    pub timestamp_with_time_zone: MariaDbTimestampWithTimeZone,
    /// Policy for generated-only identity columns.
    pub identity_always: IdentityAlways,
    /// Policy for differing index NULL ordering.
    pub index_null_ordering: IndexNullOrdering,
}

/// MariaDB conversion of a numeric type without declared bounds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MariaDbUnboundedNumeric {
    /// Require an explicit precision in the source schema.
    #[default]
    Reject,
    /// Use an explicitly bounded MariaDB `DECIMAL`.
    Decimal {
        /// Total number of decimal digits, including fractional digits.
        precision: u8,
        /// Number of digits to the right of the decimal point.
        scale: u8,
    },
}

/// MariaDB conversion of a timestamp with a time zone.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MariaDbTimestampWithTimeZone {
    /// Use MariaDB `TIMESTAMP` and its supported range.
    #[default]
    Timestamp,
    /// Decline the conversion.
    Reject,
}
