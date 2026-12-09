use rowframe::{Error, FromRow, RowSource};

/// Check the row cardinality and decode an optional owned scalar.
#[doc(hidden)]
pub fn optional_scalar<T, V>(response: impl RowSource) -> Result<Option<V>, Error>
where
    T: for<'row> FromRow<Output<'row> = V>,
{
    let mut rows = response.rows();
    let first = rows.next();
    if rows.next().is_some() {
        return Err(Error::TooManyRows);
    }
    first.map(T::from_row).transpose()
}
