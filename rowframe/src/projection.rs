use std::iter::FusedIterator;
use std::marker::PhantomData;

#[cfg(feature = "serde")]
use serde::ser::{Error as _, Serialize, SerializeSeq, Serializer};

use crate::{Error, FromSql, Response, Row, Rows};

/// Decodes a row in SQL column order.
///
/// Tuples of one through twelve owned [`FromSql`] values implement this trait.
/// Each element decodes one column in order, and the row must have exactly
/// as many columns as the tuple has elements.
///
/// # A borrowed projection
///
/// The decoder type identifies the projection. The output lifetime comes
/// from the row passed to [`from_row`](Self::from_row). Check the width before
/// consuming fields so a changed projection fails even when its prefix fits.
///
/// ```
/// use rowframe::{Error, FromRow, Row, RowSource};
///
/// struct Account;
///
/// impl FromRow for Account {
///     type Output<'row> = (i64, Option<&'row str>);
///
///     fn from_row<'row>(row: Row<'row>) -> Result<Self::Output<'row>, Error> {
///         row.require_field_count(2)?;
///         let mut fields = row.fields();
///         let id = fields.decode_next()?;
///         let name = fields.decode_next()?;
///         fields.next().transpose()?;
///         Ok((id, name))
///     }
/// }
///
/// fn print_accounts(source: impl RowSource) -> Result<(), Error> {
///     let accounts = source.into_typed::<Account>();
///     for account in accounts.rows() {
///         let (id, name) = account?;
///         println!("{id} {name:?}");
///     }
///     Ok(())
/// }
/// ```
pub trait FromRow {
    /// The decoded value. Use the row lifetime for fields borrowed from the result.
    /// An owned type can set this to `Self`.
    type Output<'row>;

    /// Decode one row using its original result bytes.
    fn from_row<'row>(row: Row<'row>) -> Result<Self::Output<'row>, Error>;
}

macro_rules! tuple_from_row {
    ($($element:ident),+) => {
        impl<$($element: for<'row> FromSql<'row>),+> FromRow for ($($element,)+) {
            type Output<'row> = Self;

            fn from_row(row: Row<'_>) -> Result<Self, Error> {
                const COLUMN_COUNT: usize = [$(stringify!($element)),+].len();
                row.require_field_count(COLUMN_COUNT)?;
                let mut fields = row.fields();
                let values = ($(fields.decode_next::<$element>()?,)+);
                fields.next().transpose()?;
                Ok(values)
            }
        }
    };
}

tuple_from_row!(A);
tuple_from_row!(A, B);
tuple_from_row!(A, B, C);
tuple_from_row!(A, B, C, D);
tuple_from_row!(A, B, C, D, E);
tuple_from_row!(A, B, C, D, E, F);
tuple_from_row!(A, B, C, D, E, F, G);
tuple_from_row!(A, B, C, D, E, F, G, H);
tuple_from_row!(A, B, C, D, E, F, G, H, I);
tuple_from_row!(A, B, C, D, E, F, G, H, I, J);
tuple_from_row!(A, B, C, D, E, F, G, H, I, J, K);
tuple_from_row!(A, B, C, D, E, F, G, H, I, J, K, L);

/// A response that can lend its rows to a decoder.
pub trait RowSource {
    /// Borrow the rows in response order.
    fn rows(&self) -> Rows<'_>;

    /// Count the rows on demand without reading their fields.
    fn row_count(&self) -> usize {
        self.rows().count()
    }

    /// Wrap the response for typed iteration.
    fn into_typed<T: FromRow>(self) -> TypedResponse<Self, T>
    where
        Self: Sized,
    {
        TypedResponse::new(self)
    }
}

impl RowSource for Response<'_> {
    fn rows(&self) -> Rows<'_> {
        Response::rows(self)
    }
}

/// A response that decodes each row on demand.
///
/// The wrapper holds the original response. Iterating by reference lets each
/// decoded value borrow the response for as long as it is needed.
///
/// With the `serde` feature, serializable projections are written as a sequence
/// of unknown length.
///
/// ```compile_fail,E0505
/// use rowframe::{Error, FromRow, Row, RowSource, TypedResponse};
///
/// struct Name;
///
/// impl FromRow for Name {
///     type Output<'row> = &'row str;
///
///     fn from_row<'row>(row: Row<'row>) -> Result<&'row str, Error> {
///         row.fields().decode_next()
///     }
/// }
///
/// fn release_early<R: RowSource>(results: TypedResponse<R, Name>) {
///     let name = results.rows().next().unwrap().unwrap();
///     drop(results);
///     assert_eq!(name, "Ada");
/// }
/// ```
#[must_use]
pub struct TypedResponse<R, T> {
    response: R,
    projection: PhantomData<fn() -> T>,
}

impl<R: RowSource, T: FromRow> TypedResponse<R, T> {
    /// Wrap a response with the given row decoder.
    pub const fn new(response: R) -> Self {
        Self {
            response,
            projection: PhantomData,
        }
    }

    /// Decode the rows in response order.
    pub fn rows(&self) -> TypedRows<'_, T> {
        self.response.rows().decode()
    }

    /// Count the rows on demand without running the row decoder.
    pub fn row_count(&self) -> usize {
        self.response.rows().count()
    }

    /// Check for at most one row and retain the response for a borrowing projection.
    ///
    /// Returns `Ok(None)` for an empty response or [`Error::TooManyRows`] for
    /// multiple rows. The decoder runs when [`SingleRow::project`] is called.
    pub fn into_single_row(self) -> Result<Option<SingleRow<R, T>>, Error> {
        let has_row = optional_row(self.response.rows())?.is_some();
        Ok(has_row.then_some(SingleRow { response: self }))
    }

    /// Decode an optional owned row after checking that the response has at most one.
    ///
    /// Returns `Ok(None)` for an empty response or [`Error::TooManyRows`] for
    /// multiple rows.
    pub fn into_optional<V>(self) -> Result<Option<V>, Error>
    where
        T: for<'row> FromRow<Output<'row> = V>,
    {
        optional_row(self.response.rows())?
            .map(T::from_row)
            .transpose()
    }

    /// Recover the original response.
    pub fn into_inner(self) -> R {
        self.response
    }
}

#[cfg(feature = "serde")]
impl<R: RowSource, T: FromRow> Serialize for TypedResponse<R, T>
where
    for<'row> T::Output<'row>: Serialize,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(None)?;
        for row in self.rows() {
            sequence.serialize_element(&row.map_err(S::Error::custom)?)?;
        }
        sequence.end()
    }
}

pub(crate) fn scalar<T: for<'row> FromSql<'row>>(rows: Rows<'_>) -> Result<T, Error> {
    optional_scalar(rows)?.ok_or(Error::NoRows)
}

pub(crate) fn optional_scalar<T: for<'row> FromSql<'row>>(
    rows: Rows<'_>,
) -> Result<Option<T>, Error> {
    optional_row(rows)?
        .map(|row| T::from_sql(row.scalar_field()?))
        .transpose()
}

fn optional_row(mut rows: Rows<'_>) -> Result<Option<Row<'_>>, Error> {
    let first = rows.next();
    if rows.next().is_some() {
        return Err(Error::TooManyRows);
    }
    Ok(first)
}

/// A response checked to contain a single row.
///
/// Borrowed output must be used while the response is retained.
///
/// With the `serde` feature, serializable projections are written as one value.
///
/// ```compile_fail,E0505
/// use rowframe::{Error, FromRow, Row, RowSource, SingleRow};
///
/// struct Name;
/// impl FromRow for Name {
///     type Output<'row> = &'row str;
///
///     fn from_row<'row>(row: Row<'row>) -> Result<&'row str, Error> {
///         row.fields().decode_next()
///     }
/// }
///
/// fn release_early<R: RowSource>(result: SingleRow<R, Name>) {
///     let name = result.project().unwrap();
///     drop(result);
///     assert_eq!(name, "Ada");
/// }
/// ```
#[must_use]
pub struct SingleRow<R, T> {
    response: TypedResponse<R, T>,
}

impl<R: RowSource, T: FromRow> SingleRow<R, T> {
    /// Decode the row, borrowing from the retained response as needed.
    pub fn project(&self) -> Result<T::Output<'_>, Error> {
        self.response
            .rows()
            .next()
            .ok_or(Error::Protocol("checked row no longer available"))?
    }
}

#[cfg(feature = "serde")]
impl<R: RowSource, T: FromRow> Serialize for SingleRow<R, T>
where
    for<'row> T::Output<'row>: Serialize,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.project()
            .map_err(S::Error::custom)?
            .serialize(serializer)
    }
}

impl<'row, R: RowSource, T: FromRow> IntoIterator for &'row TypedResponse<R, T> {
    type Item = Result<T::Output<'row>, Error>;
    type IntoIter = TypedRows<'row, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows()
    }
}

/// An iterator that applies a decoder to each row.
pub struct TypedRows<'row, T> {
    rows: Rows<'row>,
    projection: PhantomData<fn() -> T>,
}

impl<'row> Rows<'row> {
    /// Decode this iterator's rows using `T`.
    pub fn decode<T: FromRow>(self) -> TypedRows<'row, T> {
        TypedRows {
            rows: self,
            projection: PhantomData,
        }
    }
}

impl<'row, T: FromRow> Iterator for TypedRows<'row, T> {
    type Item = Result<T::Output<'row>, Error>;

    // Keep the generated decoder in the consuming loop. An out-of-line
    // adapter otherwise materializes a Result for each borrowed row.
    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(T::from_row)
    }
}

impl<T: FromRow> FusedIterator for TypedRows<'_, T> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Field, FieldFormat};

    const NAME: &[u8] = b"D\0\0\0\x0d\0\x01\0\0\0\x03Ada";
    const INVALID_NAME: &[u8] = b"D\0\0\0\x0b\0\x01\0\0\0\x01\xff";

    struct BorrowedName;

    impl FromRow for BorrowedName {
        type Output<'row> = &'row str;

        fn from_row<'row>(row: Row<'row>) -> Result<&'row str, Error> {
            first_field(row)?.try_into()
        }
    }

    struct OwnedName;

    impl FromRow for OwnedName {
        type Output<'row> = String;

        fn from_row(row: Row<'_>) -> Result<String, Error> {
            first_field(row)?.try_into()
        }
    }

    fn first_field(row: Row<'_>) -> Result<Field<'_>, Error> {
        row.fields().next().ok_or(Error::Protocol("missing name"))?
    }

    fn response(bytes: &[u8]) -> Response<'_> {
        Response::new(bytes, FieldFormat::Text.into())
    }

    #[test]
    fn owned_scalars_outlive_the_response_buffer() {
        let (name, bytes) = {
            let buffer = NAME.to_vec();
            let result = response(&buffer);
            (
                scalar::<String>(result.rows()).unwrap(),
                optional_scalar::<Vec<u8>>(result.rows()).unwrap(),
            )
        };
        assert_eq!(name, "Ada");
        assert_eq!(bytes.as_deref(), Some(b"Ada".as_slice()));
        assert_eq!(
            optional_scalar::<String>(response(&[]).rows()).unwrap(),
            None
        );
        assert!(matches!(
            scalar::<String>(response(INVALID_NAME).rows()),
            Err(Error::DecodeField { .. })
        ));
    }

    #[test]
    fn checked_single_row_retains_borrowed_fields() {
        let bytes = NAME.to_vec();
        let expected = bytes[11..].as_ptr();
        let row = response(&bytes)
            .into_typed::<BorrowedName>()
            .into_single_row()
            .unwrap()
            .unwrap();

        let name = row.project().unwrap();
        assert_eq!(name, "Ada");
        assert_eq!(name.as_ptr(), expected);
        assert_eq!(row.project().unwrap(), name);

        let row = response(INVALID_NAME)
            .into_typed::<BorrowedName>()
            .into_single_row()
            .unwrap()
            .unwrap();
        assert!(matches!(row.project(), Err(Error::DecodeField { .. })));
    }

    #[test]
    fn checked_optional_row_returns_owned_fields() {
        let name = {
            let bytes = NAME.to_vec();
            response(&bytes).into_typed::<OwnedName>().into_optional()
        };
        assert_eq!(name.unwrap().unwrap(), "Ada");
        assert!(matches!(
            response(INVALID_NAME)
                .into_typed::<OwnedName>()
                .into_optional(),
            Err(Error::DecodeField { .. })
        ));
    }

    #[test]
    fn owned_tuples_decode_positionally_and_check_column_count() {
        let bytes = b"D\0\0\0\x16\0\x03\0\0\0\x03Ada\0\0\0\x01\x37\xff\xff\xff\xff";
        assert_eq!(
            response(bytes)
                .into_typed::<(String, i32, Option<String>)>()
                .into_optional()
                .unwrap(),
            Some(("Ada".to_owned(), 7, None))
        );
        assert!(matches!(
            response(bytes)
                .into_typed::<(String, i32)>()
                .into_optional(),
            Err(Error::ColumnCount {
                expected: 2,
                actual: 3
            })
        ));
        assert!(matches!(
            response(NAME).into_typed::<(String, i32)>().into_optional(),
            Err(Error::ColumnCount {
                expected: 2,
                actual: 1
            })
        ));
        assert!(matches!(
            response(INVALID_NAME)
                .into_typed::<(String,)>()
                .into_optional(),
            Err(Error::DecodeField { .. })
        ));
        let trailing = b"D\0\0\0\x0e\0\x01\0\0\0\x03Ada!";
        assert!(matches!(
            response(trailing).into_typed::<(String,)>().into_optional(),
            Err(Error::Protocol("trailing DataRow bytes"))
        ));
    }

    #[test]
    fn checks_row_count_before_decoding() {
        struct UnexpectedDecode;

        impl FromRow for UnexpectedDecode {
            type Output<'row> = Self;

            fn from_row(_: Row<'_>) -> Result<Self, Error> {
                panic!("decoder ran without a single row")
            }
        }

        let empty = response(&[]);
        assert!(
            empty
                .into_typed::<UnexpectedDecode>()
                .into_single_row()
                .unwrap()
                .is_none()
        );
        assert!(
            response(&[])
                .into_typed::<UnexpectedDecode>()
                .into_optional()
                .unwrap()
                .is_none()
        );

        let bytes = [NAME, NAME].concat();
        assert_eq!(response(&[]).row_count(), 0);
        assert_eq!(response(&bytes).row_count(), 2);
        assert_eq!(
            response(&bytes)
                .into_typed::<UnexpectedDecode>()
                .row_count(),
            2
        );
        assert!(matches!(
            response(&bytes)
                .into_typed::<UnexpectedDecode>()
                .into_single_row(),
            Err(Error::TooManyRows)
        ));
        assert!(matches!(
            response(&bytes)
                .into_typed::<UnexpectedDecode>()
                .into_optional(),
            Err(Error::TooManyRows)
        ));
    }
}
