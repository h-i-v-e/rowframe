use crate::executor::Parameter;
use rowframe::postgres::ToSql;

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

/// A value of the mapped Rust type, optionally borrowed or nullable.
pub trait CodecParameter<Mapped>: ToSql + Sync {}

impl<T: ToSql + Sync> CodecParameter<T> for T {}
impl<T: ToSql + Sync> CodecParameter<T> for &T {}
impl<T: ToSql + Sync> CodecParameter<T> for Option<T> {}
impl<T: ToSql + Sync> CodecParameter<T> for Option<&T> {}
impl<T: ToSql + Sync> CodecParameter<T> for &Option<T> {}
impl<T: ToSql + Sync> CodecParameter<T> for &Option<&T> {}

#[cfg(feature = "postgres-array")]
mod array_parameters {
    use super::{CodecParameter, ToSql};
    use rowframe::postgres::PgArray;

    // PostgreSQL arrays can contain NULLs regardless of the column's
    // nullability. Nonnullable elements are also valid when binding.
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for PgArray<T> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for &PgArray<T> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for Option<PgArray<T>> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for Option<&PgArray<T>> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for &Option<PgArray<T>> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for &Option<&PgArray<T>> {}
}

pub fn bind_codec<Mapped, T: CodecParameter<Mapped>>(value: &T) -> &(dyn ToSql + Sync) {
    value
}

#[cfg(feature = "sqlite")]
pub fn bind_portable_codec<Mapped, T: CodecParameter<Mapped> + Parameter>(
    value: &T,
) -> &dyn Parameter {
    value
}
