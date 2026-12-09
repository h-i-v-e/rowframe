#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

extern crate self as rowframe_query;

mod executor;
mod named_binding;
mod scalar;
mod serialization;

pub use executor::QueryExecutor;
pub use rowframe;
pub use rowframe::postgres::ExecuteResult;
#[cfg(feature = "sqlite-async")]
pub use rowframe::sqlite::FromNamedRow;
pub use rowframe::{Error, FromRow, FromSql, Response, Row, RowSource, SingleRow, TypedResponse};
#[cfg(feature = "sqlite-async")]
pub use rowframe_query_macros::FromNamedRow;
pub use rowframe_query_macros::{FromRow, PgEnum, query_row};

#[doc(hidden)]
pub mod __private {
    pub use crate::executor::{Parameter, SqlParameterType};
    #[cfg(feature = "sqlite")]
    pub use crate::named_binding::bind_portable_codec;
    #[cfg(feature = "postgres-postgis")]
    pub use crate::named_binding::spatial;
    pub use crate::named_binding::{
        BigInt, Boolean, Bytes, DoublePrecision, Integer, Real, SmallInt, Text, bind_codec,
        bind_named,
    };
    pub use crate::scalar::optional_scalar;
    #[cfg(feature = "serde")]
    pub use crate::serialization::SerializeBytes;
    #[cfg(feature = "serde")]
    pub use serde;
}
