use crate::executor::Parameter;

/// A Rust value whose native encoder supplies the inferred PostgreSQL type.
pub trait NamedParameter<Kind>: Parameter {}

macro_rules! named_parameters {
    ($($kind:ident => $($value:ty),+;)*) => {
        $(
            pub struct $kind;
            $(impl NamedParameter<$kind> for $value {})+
        )*
    };
}

named_parameters! {
    Boolean => bool;
    SmallInt => i16;
    Integer => i32;
    BigInt => i64;
    Real => f32;
    DoublePrecision => f64;
    Text => String, &str;
    Bytes => Vec<u8>, &[u8];
}

impl<const N: usize> NamedParameter<Bytes> for [u8; N] {}
impl<Kind, T: NamedParameter<Kind>> NamedParameter<Kind> for &T {}
impl<Kind, T: NamedParameter<Kind>> NamedParameter<Kind> for Option<T> {}

pub fn bind_named<Kind, T: NamedParameter<Kind>>(value: &T) -> &dyn Parameter {
    value
}
