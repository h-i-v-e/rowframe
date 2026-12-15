use std::io::{self, Write};

use serde_json::Value;
use serde_json::value::RawValue;

use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, ToSql, types};
use crate::{Error, Field, FieldFormat, FromSql};

const JSONB_VERSION: u8 = 1;
const DECODE_ERROR: Error = Error::DecodeField {
    target: "JsonValue",
};

impl FromSql<'_> for Value {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        Self::from_sql_typed(field, "")
    }

    fn from_sql_typed(field: Field<'_>, postgres_type: &str) -> Result<Self, Error> {
        serde_json::from_slice(json_bytes(field, postgres_type)?).map_err(|_| DECODE_ERROR)
    }
}

impl<'row> FromSql<'row> for &'row RawValue {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        Self::from_sql_typed(field, "")
    }

    fn from_sql_typed(field: Field<'row>, postgres_type: &str) -> Result<Self, Error> {
        serde_json::from_slice(json_bytes(field, postgres_type)?).map_err(|_| DECODE_ERROR)
    }
}

impl FromSql<'_> for Box<RawValue> {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        Self::from_sql_typed(field, "")
    }

    fn from_sql_typed(field: Field<'_>, postgres_type: &str) -> Result<Self, Error> {
        serde_json::from_slice(json_bytes(field, postgres_type)?).map_err(|_| DECODE_ERROR)
    }
}

fn json_bytes<'row>(field: Field<'row>, postgres_type: &str) -> Result<&'row [u8], Error> {
    let bytes = field.as_bytes().ok_or(Error::NullField)?;
    match (field.format(), postgres_type) {
        (FieldFormat::Text, _) | (FieldFormat::Binary, "json") => Ok(bytes),
        (FieldFormat::Binary, "jsonb") => bytes.strip_prefix(&[JSONB_VERSION]).ok_or(DECODE_ERROR),
        // The JSON text grammar excludes the binary JSONB version byte.
        (FieldFormat::Binary, _) => Ok(bytes.strip_prefix(&[JSONB_VERSION]).unwrap_or(bytes)),
    }
}

impl ToSql for Value {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        self.encode_for(Self::sql_type(), out)
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        let ty = start_json(ty, out)?;
        serde_json::to_writer(JsonBuffer(out), self).map_err(io::Error::from)?;
        Ok(EncodedParameter::written(ty, FieldFormat::Binary))
    }

    fn sql_type() -> ParamType {
        types::Jsonb
    }
}

macro_rules! raw_json_parameter {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl ToSql for $ty {
                fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
                    self.encode_for(Self::sql_type(), out)
                }

                fn encode_for<'a>(
                    &'a self,
                    ty: ParamType,
                    out: &mut ParameterBuffer<'_>,
                ) -> Result<EncodedParameter<'a>, Error> {
                    let ty = start_json(ty, out)?;
                    let json = self.get().as_bytes();
                    if ty == types::Json {
                        return Ok(EncodedParameter::binary(ty, Some(json)));
                    }
                    out.write(json)?;
                    Ok(EncodedParameter::written(ty, FieldFormat::Binary))
                }

                fn sql_type() -> ParamType {
                    types::Jsonb
                }
            }
        )+
    };
}

raw_json_parameter!(&RawValue, Box<RawValue>);

fn start_json(ty: ParamType, out: &mut ParameterBuffer<'_>) -> Result<ParamType, Error> {
    match ty {
        types::Json => Ok(ty),
        ParamType::Infer | types::Jsonb => {
            out.write(&[JSONB_VERSION])?;
            Ok(types::Jsonb)
        }
        _ => Err(Error::InvalidInput(
            "JSON values require a JSON or JSONB parameter",
        )),
    }
}

struct JsonBuffer<'out, 'buffer>(&'out mut ParameterBuffer<'buffer>);

impl Write for JsonBuffer<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes).map_err(io::Error::other)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_and_jsonb_have_distinct_wire_formats() {
        let json = br#"{"n":123456789012345678901234567890.12345678901234567890}"#;
        let value = Value::from_sql(Field::new(Some(json), FieldFormat::Text)).unwrap();
        let mut bytes = Vec::new();
        let encoded = value
            .encode_for(types::Json, &mut ParameterBuffer::new(&mut bytes))
            .unwrap();
        assert_eq!(encoded.ty, types::Json);
        assert_eq!(encoded.format, FieldFormat::Binary);
        assert_eq!(bytes, json);
        let text = Field::new(Some(&bytes), FieldFormat::Binary);
        assert_eq!(Value::from_sql_typed(text, "json").unwrap(), value);
        assert!(Value::from_sql_typed(text, "jsonb").is_err());

        bytes.clear();
        let encoded = value.encode(&mut ParameterBuffer::new(&mut bytes)).unwrap();
        assert_eq!(encoded.ty, types::Jsonb);
        assert_eq!(encoded.format, FieldFormat::Binary);
        assert_eq!(bytes[0], JSONB_VERSION);
        assert_eq!(&bytes[1..], json);
        let versioned = Field::new(Some(&bytes), FieldFormat::Binary);
        assert_eq!(Value::from_sql(versioned).unwrap(), value);
        assert_eq!(Value::from_sql_typed(versioned, "jsonb").unwrap(), value);
        assert!(Value::from_sql_typed(versioned, "json").is_err());
        bytes[0] = 2;
        assert!(
            Value::from_sql_typed(Field::new(Some(&bytes), FieldFormat::Binary), "jsonb").is_err()
        );
    }

    #[test]
    fn json_null_is_distinct_from_sql_null() {
        let wire_null = Field::new(Some(b"null"), FieldFormat::Text);
        let sql_null = Field::new(None, FieldFormat::Text);
        assert_eq!(
            Option::<Value>::from_sql(wire_null).unwrap(),
            Some(Value::Null)
        );
        assert_eq!(Option::<Value>::from_sql(sql_null).unwrap(), None);
        assert!(matches!(Value::from_sql(sql_null), Err(Error::NullField)));
    }

    #[test]
    fn raw_json_borrows_the_token_and_preserves_key_order_and_repetition() {
        let bytes = br#"{"$serde_json::private::Number":"5", "x":1, "x":2}"#;
        let field = Field::new(Some(bytes), FieldFormat::Binary);
        let borrowed = <&RawValue>::from_sql_typed(field, "json").unwrap();
        assert!(std::ptr::eq(borrowed.get().as_bytes(), bytes));
        let owned = Box::<RawValue>::from_sql_typed(field, "json").unwrap();
        assert_eq!(owned.get().as_bytes(), bytes);

        let mut buffer = Vec::new();
        let mut out = ParameterBuffer::new(&mut buffer);
        let encoded = borrowed.encode_for(types::Json, &mut out).unwrap();
        assert!(std::ptr::eq(encoded.bytes(&[]).unwrap(), bytes));
        assert!(buffer.is_empty());

        owned
            .encode(&mut ParameterBuffer::new(&mut buffer))
            .unwrap();
        assert_eq!(buffer[0], JSONB_VERSION);
        assert_eq!(&buffer[1..], bytes);
    }
}
