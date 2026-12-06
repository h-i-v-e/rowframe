#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

extern crate self as rowframe_query;

mod executor;
mod named_binding;

pub use executor::QueryExecutor;
pub use rowframe;
pub use rowframe::{Error, FromRow, Response, Row, RowSource, SingleRow, TypedResponse};
pub use rowframe_query_macros::{FromRow, query_row};

#[doc(hidden)]
pub mod __private {
    pub use crate::executor::Parameter;
    pub use crate::named_binding::{
        BigInt, Boolean, Bytes, DoublePrecision, Integer, Real, SmallInt, Text, bind_named,
    };
}
