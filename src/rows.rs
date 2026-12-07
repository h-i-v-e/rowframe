use std::{iter::FusedIterator, mem};

use crate::field::FieldFormats;
use crate::{Error, Field};

/// A query response that borrows its result bytes.
#[derive(Debug)]
pub struct Response<'a> {
    bytes: &'a [u8],
    formats: FieldFormats<'a>,
}

impl<'a> Response<'a> {
    pub(crate) fn new(bytes: &'a [u8], formats: FieldFormats<'a>) -> Self {
        Self { bytes, formats }
    }

    /// Iterates over the rows in response order.
    pub fn rows(&self) -> Rows<'a> {
        Rows {
            remaining: self.bytes,
            formats: self.formats,
        }
    }

    /// Count the rows on demand without reading their fields.
    pub fn row_count(&self) -> usize {
        self.rows().count()
    }
}

/// An iterator over rows in a query response.
pub struct Rows<'a> {
    remaining: &'a [u8],
    formats: FieldFormats<'a>,
}

impl<'a> Iterator for Rows<'a> {
    type Item = Row<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some((&tag, frame)) = mem::take(&mut self.remaining).split_first() {
            let (length, body) = frame.split_first_chunk::<4>()?;
            let body_length = usize::try_from(i32::from_be_bytes(*length))
                .ok()?
                .checked_sub(length.len())?;
            let (body, remaining) = body.split_at_checked(body_length)?;
            let row = if tag == b'D' {
                let (field_count, payload) = body.split_first_chunk::<2>()?;
                Some(Row {
                    payload,
                    formats: self.formats,
                    field_count: usize::from(u16::from_be_bytes(*field_count)),
                })
            } else {
                None
            };
            self.remaining = remaining;
            if row.is_some() {
                return row;
            }
        }
        None
    }
}

impl FusedIterator for Rows<'_> {}

/// A borrowed view of a single row.
pub struct Row<'a> {
    payload: &'a [u8],
    formats: FieldFormats<'a>,
    field_count: usize,
}

impl<'a> Row<'a> {
    /// Iterates over fields in column order, validating lengths as each field is read.
    pub fn fields(&self) -> Fields<'a> {
        Fields {
            remaining: self.payload,
            formats: self.formats,
            field_count: self.field_count,
            column: 0,
        }
    }

    pub(crate) fn scalar_field(&self) -> Result<Field<'a>, Error> {
        if self.field_count != 1 {
            return Err(Error::ColumnCount {
                expected: 1,
                actual: self.field_count,
            });
        }

        let mut payload = self.payload;
        let value = take_field(&mut payload)?;
        if !payload.is_empty() {
            return Err(Error::Protocol("trailing DataRow bytes"));
        }
        Ok(Field::new(value, self.formats.format(0)))
    }
}

/// An iterator over borrowed [`Field`] values. Invalid field framing ends the iterator.
pub struct Fields<'a> {
    remaining: &'a [u8],
    formats: FieldFormats<'a>,
    field_count: usize,
    column: usize,
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<Field<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let column = self.column;
        if column == self.field_count {
            return (!mem::take(&mut self.remaining).is_empty())
                .then_some(Err(Error::Protocol("trailing DataRow bytes")));
        }
        self.column += 1;

        let value = match take_field(&mut self.remaining) {
            Ok(value) => value,
            Err(error) => {
                self.column = self.field_count;
                self.remaining = &[];
                return Some(Err(error));
            }
        };
        Some(Ok(Field::new(value, self.formats.format(column))))
    }
}

impl FusedIterator for Fields<'_> {}

fn take_field<'a>(remaining: &mut &'a [u8]) -> Result<Option<&'a [u8]>, Error> {
    let (length, payload) = remaining
        .split_first_chunk::<4>()
        .ok_or(Error::Protocol("truncated DataRow field length"))?;
    let length = i32::from_be_bytes(*length);
    if length == -1 {
        *remaining = payload;
        return Ok(None);
    }
    let length =
        usize::try_from(length).map_err(|_| Error::Protocol("invalid DataRow field length"))?;
    let (value, rest) = payload
        .split_at_checked(length)
        .ok_or(Error::Protocol("truncated DataRow field value"))?;
    *remaining = rest;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FieldFormat;

    #[test]
    fn fields_alias_wire_bytes_and_distinguish_null_from_empty() {
        let bytes = b"D\0\0\0\x15\0\x03\xff\xff\xff\xff\0\0\0\0\0\0\0\x03abc".to_vec();
        let response = Response::new(&bytes, FieldFormat::Binary.into());
        let row = response.rows().next().unwrap();
        let mut fields = row.fields();

        assert_eq!(fields.next().unwrap().unwrap().as_bytes(), None);
        assert_eq!(fields.next().unwrap().unwrap().as_bytes(), Some(&[][..]));
        let value = fields.next().unwrap().unwrap().as_bytes().unwrap();
        assert_eq!(value, b"abc");
        assert_eq!(value.as_ptr(), bytes[19..].as_ptr());
        assert!(fields.next().is_none());
    }

    #[test]
    fn rows_skip_payloads_and_unrelated_frames_by_frame_length() {
        let bytes = b"D\0\0\0\x06\0\x01C\0\0\0\x05\0D\0\0\0\x0b\0\x01\0\0\0\x01x";
        let response = Response::new(bytes, FieldFormat::Binary.into());
        let mut rows = response.rows();
        let value = rows.nth(1).unwrap().fields().next().unwrap().unwrap();

        assert_eq!(value.as_bytes(), Some(&b"x"[..]));
        assert!(rows.next().is_none());
    }

    #[test]
    fn fields_report_invalid_lengths_and_trailing_payloads() {
        let bytes = b"D\0\0\0\x10\0\x02\0\0\0\x01x\0\0\0\0!D\0\0\0\x0a\0\x02\0\0\0\x08";
        let response = Response::new(bytes, FieldFormat::Binary.into());
        let mut rows = response.rows();
        let mut fields = rows.next().unwrap().fields();

        assert_eq!(fields.next().unwrap().unwrap().as_bytes(), Some(&b"x"[..]));
        assert_eq!(fields.next().unwrap().unwrap().as_bytes(), Some(&[][..]));
        assert!(matches!(fields.next(), Some(Err(Error::Protocol(_)))));
        assert!(fields.next().is_none());

        let mut fields = rows.next().unwrap().fields();
        assert!(matches!(fields.next(), Some(Err(Error::Protocol(_)))));
        assert!(fields.next().is_none());
    }

    #[test]
    fn raw_rows_use_the_field_count_from_each_frame() {
        let bytes = b"D\0\0\0\x13\0\x03\xff\xff\xff\xff\0\0\0\0\0\0\0\x01\x80D\0\0\0\x06\0\0";
        let formats = FieldFormat::Binary.into();
        let response = Response::new(bytes, formats);
        let mut rows = response.rows();
        let mut fields = rows.next().unwrap().fields();

        assert_eq!(fields.next().unwrap().unwrap().as_bytes(), None);
        assert_eq!(fields.next().unwrap().unwrap().as_bytes(), Some(&[][..]));
        let value = fields.next().unwrap().unwrap().as_bytes().unwrap();
        assert_eq!(value, &[0x80]);
        assert_eq!(value.as_ptr(), bytes[19..].as_ptr());
        assert!(fields.next().is_none());
        assert!(rows.next().unwrap().fields().next().is_none());
        assert!(rows.next().is_none());
    }

    #[test]
    fn mixed_rows_attach_each_requested_format_to_its_field() {
        let bytes = b"D\0\0\0\x0f\0\x02\xff\xff\xff\xff\0\0\0\x01\x80";
        let formats = [FieldFormat::Text, FieldFormat::Binary];
        let formats = FieldFormats::PerColumn(&formats);
        let response = Response::new(bytes, formats);
        let mut fields = response.rows().next().unwrap().fields();

        let null = fields.next().unwrap().unwrap();
        assert_eq!(null.format(), FieldFormat::Text);
        assert_eq!(null.as_bytes(), None);
        let binary = fields.next().unwrap().unwrap();
        assert_eq!(binary.format(), FieldFormat::Binary);
        assert_eq!(binary.as_bytes(), Some(&[0x80][..]));
        assert!(fields.next().is_none());
    }
}
