//! Rust types supported by optional PostgreSQL codecs.
//!
//! The `chrono` feature supports finite PostgreSQL dates and timestamps that fit
//! Chrono, and times from `00:00:00` through `23:59:59.999999`. Text decoding of
//! dates and timestamps expects PostgreSQL's ISO DateStyle. Values bound to
//! PostgreSQL must fit its microsecond precision.
//!
//! The `decimal` feature supports finite NUMERIC values representable exactly
//! by `Decimal`. Redundant trailing zeros are dropped when needed to fit
//! its coefficient or scale.
//!
//! The `json` feature accepts PostgreSQL JSON and JSONB results. JSONB is
//! the default parameter type when there is no explicit PostgreSQL type.
//! Decode to `&JsonRawValue` to borrow the original JSON token, including
//! object key order and repeated keys. Use `Box<JsonRawValue>` for owned data.

#[cfg(feature = "chrono")]
pub use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
#[cfg(feature = "decimal")]
pub use rust_decimal::Decimal;
#[cfg(feature = "json")]
pub use serde_json::Value as JsonValue;
#[cfg(feature = "json")]
pub use serde_json::value::RawValue as JsonRawValue;
#[cfg(feature = "uuid")]
pub use uuid::Uuid;
