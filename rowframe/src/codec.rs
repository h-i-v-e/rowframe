//! Rust types supported by optional PostgreSQL codecs.
//!
//! Each feature adds [`FromSql`](crate::FromSql) and
//! [`ToSql`](crate::postgres::ToSql) implementations. The re-exports here
//! let you use the same Rust types as the driver without choosing a second
//! version of the codec dependency.
//!
//! | Feature | PostgreSQL type | Rust type |
//! | --- | --- | --- |
//! | `uuid` | `uuid` | `Uuid` |
//! | `chrono` | `date`, `time` | `NaiveDate`, `NaiveTime` |
//! | `chrono` | `timestamp`, `timestamptz` | `NaiveDateTime`, `DateTime<Utc>` |
//! | `decimal` | `numeric` | `Decimal` |
//! | `json` | `json`, `jsonb` | `JsonValue`, `&JsonRawValue`, `Box<JsonRawValue>` |
//!
//! # Precision and representation
//!
//! The `chrono` feature supports finite PostgreSQL dates and timestamps that fit
//! Chrono, and times from `00:00:00` through `23:59:59.999999`. Text decoding of
//! dates and timestamps expects PostgreSQL's ISO DateStyle. You can bind
//! `DateTime<Tz>` in any Chrono time zone. Results use `DateTime<Utc>`.
//! Parameters discard fractional microseconds toward midnight for times and
//! toward 2000-01-01 00:00:00 UTC for timestamps. A leap second in a timestamp
//! rolls into the next second. A standalone time cannot encode a leap second.
//!
//! The `decimal` feature supports finite NUMERIC values representable exactly
//! by `Decimal`. Redundant trailing zeros are dropped when needed to fit
//! its coefficient or scale.
//!
//! The `json` feature accepts PostgreSQL JSON and JSONB results. JSONB is
//! the default parameter type when there is no explicit PostgreSQL type.
//! Decode to `&JsonRawValue` to borrow the JSON representation returned by
//! the server without constructing a value tree. Any normalization performed
//! by PostgreSQL when storing JSONB has already happened. Use
//! `Box<JsonRawValue>` for owned data.
//!
//! # Borrow a JSON field
//!
//! With the `json` feature, use `get()` to read the JSON text before the
//! response buffer is reused.
//!
//! ```
//! # #[cfg(feature = "json")]
//! # {
//! use rowframe::{Error, Row, codec::JsonRawValue};
//!
//! fn document<'row>(row: Row<'row>) -> Result<&'row str, Error> {
//!     let raw: &JsonRawValue = row.fields().decode_next()?;
//!     Ok(raw.get())
//! }
//! # }
//! ```

#[cfg(feature = "chrono")]
#[doc(no_inline)]
pub use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
#[cfg(feature = "decimal")]
#[doc(no_inline)]
pub use rust_decimal::Decimal;
#[cfg(feature = "json")]
#[doc(no_inline)]
pub use serde_json::Value as JsonValue;
#[cfg(feature = "json")]
#[doc(no_inline)]
pub use serde_json::value::RawValue as JsonRawValue;
#[cfg(feature = "uuid")]
#[doc(no_inline)]
pub use uuid::Uuid;
