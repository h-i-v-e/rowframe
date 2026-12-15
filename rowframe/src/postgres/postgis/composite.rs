#[cfg(feature = "postgres-postgis-raster")]
use std::borrow::Cow;
use std::fmt;

use crate::{Error, Field, FieldFormat};

use super::super::{EncodedParameter, ParamType, ParameterBuffer};

pub(super) struct Composite<'row> {
    bytes: &'row [u8],
    format: FieldFormat,
    remaining: usize,
    target: &'static str,
}

struct RecordValue<'row> {
    bytes: Option<&'row [u8]>,
    escaped: bool,
}

impl<'row> Composite<'row> {
    pub(super) fn new(
        field: Field<'row>,
        expected_count: usize,
        target: &'static str,
    ) -> Result<Self, Error> {
        let mut bytes = field.as_bytes().ok_or(Error::NullField)?;
        let error = || Error::DecodeField { target };
        match field.format() {
            FieldFormat::Binary => {
                let count = u32::from_be_bytes(read_word(&mut bytes).ok_or_else(error)?);
                if count as usize != expected_count {
                    return Err(error());
                }
            }
            FieldFormat::Text => {
                bytes = bytes
                    .strip_prefix(b"(")
                    .and_then(|bytes| bytes.strip_suffix(b")"))
                    .ok_or_else(error)?;
            }
        }
        Ok(Self {
            bytes,
            format: field.format(),
            remaining: expected_count,
            target,
        })
    }

    pub(super) fn next(&mut self, expected_oid: Option<u32>) -> Result<Field<'row>, Error> {
        let (oid, field) = self.next_with_oid()?;
        self.check_oid(expected_oid, oid)?;
        Ok(field)
    }

    pub(super) fn next_with_oid(&mut self) -> Result<(Option<u32>, Field<'row>), Error> {
        let (oid, value) = self.next_value()?;
        if value.escaped {
            return Err(self.error());
        }
        Ok((oid, Field::new(value.bytes, self.format)))
    }

    #[cfg(feature = "postgres-postgis-raster")]
    pub(super) fn next_owned(
        &mut self,
        expected_oid: Option<u32>,
    ) -> Result<Option<Cow<'row, [u8]>>, Error> {
        let (oid, value) = self.next_value()?;
        self.check_oid(expected_oid, oid)?;
        match value.bytes {
            Some(bytes) if value.escaped => {
                let mut unescaped = Vec::new();
                unescaped.try_reserve_exact(bytes.len())?;
                let mut bytes = bytes.iter().copied();
                while let Some(byte) = bytes.next() {
                    let byte = if matches!(byte, b'\\' | b'"') {
                        bytes.next().ok_or_else(|| self.error())?
                    } else {
                        byte
                    };
                    unescaped.push(byte);
                }
                Ok(Some(Cow::Owned(unescaped)))
            }
            bytes => Ok(bytes.map(Cow::Borrowed)),
        }
    }

    pub(super) fn finish(self) -> Result<(), Error> {
        if self.remaining == 0 && self.bytes.is_empty() {
            Ok(())
        } else {
            Err(self.error())
        }
    }

    fn check_oid(&self, expected_oid: Option<u32>, actual_oid: Option<u32>) -> Result<(), Error> {
        if let (Some(expected), Some(actual)) = (expected_oid, actual_oid)
            && expected != actual
        {
            return Err(self.error());
        }
        Ok(())
    }

    fn error(&self) -> Error {
        Error::DecodeField {
            target: self.target,
        }
    }

    fn next_value(&mut self) -> Result<(Option<u32>, RecordValue<'row>), Error> {
        self.remaining = self.remaining.checked_sub(1).ok_or_else(|| self.error())?;
        match self.format {
            FieldFormat::Binary => {
                let oid =
                    u32::from_be_bytes(read_word(&mut self.bytes).ok_or_else(|| self.error())?);
                if oid == 0 {
                    return Err(self.error());
                }
                let len =
                    i32::from_be_bytes(read_word(&mut self.bytes).ok_or_else(|| self.error())?);
                let value = if len == -1 {
                    None
                } else {
                    let len = usize::try_from(len).map_err(|_| self.error())?;
                    let (value, rest) = self
                        .bytes
                        .split_at_checked(len)
                        .ok_or_else(|| self.error())?;
                    self.bytes = rest;
                    Some(value)
                };
                Ok((
                    Some(oid),
                    RecordValue {
                        bytes: value,
                        escaped: false,
                    },
                ))
            }
            FieldFormat::Text => {
                let (value, rest) = text_value(self.bytes).ok_or_else(|| self.error())?;
                self.bytes = if self.remaining == 0 && rest.is_empty() {
                    rest
                } else if self.remaining > 0 {
                    rest.strip_prefix(b",").ok_or_else(|| self.error())?
                } else {
                    return Err(self.error());
                };
                Ok((None, value))
            }
        }
    }
}

fn text_value(bytes: &[u8]) -> Option<(RecordValue<'_>, &[u8])> {
    if let Some(quoted) = bytes.strip_prefix(b"\"") {
        let mut escaped = false;
        let mut index = 0;
        while let Some(&byte) = quoted.get(index) {
            match byte {
                b'"' if quoted.get(index + 1) != Some(&b'"') => {
                    return Some((
                        RecordValue {
                            bytes: Some(&quoted[..index]),
                            escaped,
                        },
                        &quoted[index + 1..],
                    ));
                }
                b'\\' | b'"' => {
                    escaped = true;
                    index += 2;
                }
                _ => index += 1,
            }
        }
        return None;
    }

    let end = bytes
        .iter()
        .position(|&byte| byte == b',')
        .unwrap_or(bytes.len());
    let (value, rest) = bytes.split_at(end);
    if value
        .iter()
        .any(|&byte| matches!(byte, b'(' | b')' | b'"' | b'\\'))
    {
        return None;
    }
    Some((
        RecordValue {
            bytes: (!value.is_empty()).then_some(value),
            escaped: false,
        },
        rest,
    ))
}

pub(super) fn read_word(bytes: &mut &[u8]) -> Option<[u8; 4]> {
    let (word, remainder) = bytes.split_first_chunk()?;
    *bytes = remainder;
    Some(*word)
}

pub(super) fn write_display(
    out: &mut ParameterBuffer<'_>,
    value: &impl fmt::Display,
) -> Result<(), Error> {
    struct Writer<'buffer, 'data> {
        out: &'buffer mut ParameterBuffer<'data>,
        error: Option<Error>,
    }

    impl fmt::Write for Writer<'_, '_> {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.out.write(text.as_bytes()).map_err(|error| {
                self.error = Some(error);
                fmt::Error
            })
        }
    }

    let mut writer = Writer { out, error: None };
    fmt::write(&mut writer, format_args!("{value}")).map_err(|_| {
        writer
            .error
            .unwrap_or(Error::InvalidInput("could not format PostGIS parameter"))
    })
}

pub(super) fn encode_text(
    value: &impl fmt::Display,
    out: &mut ParameterBuffer<'_>,
) -> Result<EncodedParameter<'static>, Error> {
    let start = out.position();
    if let Err(error) = write_display(out, value) {
        out.truncate(start);
        return Err(error);
    }
    Ok(EncodedParameter::written(
        ParamType::Infer,
        FieldFormat::Text,
    ))
}
