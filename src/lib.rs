#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

extern crate self as rowframe_query;

mod executor;
mod named_binding;
mod serialization;

pub use executor::QueryExecutor;
pub use rowframe;
pub use rowframe::postgres::{ExecuteResult, TypedPostgresRowBatches};
pub use rowframe::{Error, FromRow, FromSql, Response, Row, RowSource, SingleRow, TypedResponse};
pub use rowframe_query_macros::{FromRow, PgEnum, query_row};

#[doc(hidden)]
pub mod __private {
    #[cfg(feature = "postgres-array")]
    pub use crate::named_binding::ArrayParameter;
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
