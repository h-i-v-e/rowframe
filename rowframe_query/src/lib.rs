#![doc = include_str!("guide.md")]
#![forbid(unsafe_code)]

extern crate self as rowframe_query;

mod executor;
mod named_binding;
mod serialization;

pub use executor::QueryExecutor;
/// The runtime used by generated code. Import its PostgreSQL connection and codec types here.
pub use rowframe;
pub use rowframe::postgres::{ExecuteResult, TypedPostgresRowBatches};
pub use rowframe::{Error, FromRow, FromSql, Response, Row, RowSource, SingleRow, TypedResponse};
#[doc(inline)]
pub use rowframe_query_macros::{FromRow, PgEnum, query_row};

#[doc(hidden)]
pub mod __private {
    #[cfg(feature = "postgres-array")]
    pub use crate::named_binding::ArrayParameter;
    #[cfg(feature = "json")]
    pub use crate::named_binding::Json;
    #[cfg(all(feature = "json", feature = "postgres-array"))]
    pub use crate::named_binding::JsonArray;
    #[cfg(feature = "chrono")]
    pub use crate::named_binding::TimestampTz;
    #[cfg(all(feature = "chrono", feature = "postgres-array"))]
    pub use crate::named_binding::TimestampTzArray;
    pub use crate::named_binding::TypedParameter;
    #[cfg(feature = "postgres-postgis")]
    pub use crate::named_binding::spatial;
    pub use crate::named_binding::{
        BigInt, Boolean, Bytes, DoublePrecision, Integer, Real, SmallInt, Text, bind_codec,
        bind_named,
    };
    #[cfg(feature = "serde")]
    pub use crate::serialization::SerializeBytes;
    #[cfg(feature = "serde")]
    pub use serde;
}
