use uuid::Uuid;

use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, ToSql, types};
use crate::{Error, Field, FieldFormat, FromSql};

impl FromSql<'_> for Uuid {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        match field.format() {
            FieldFormat::Text => Uuid::try_parse_ascii(bytes),
            FieldFormat::Binary => Uuid::from_slice(bytes),
        }
        .map_err(|_| Error::DecodeField { target: "Uuid" })
    }
}

impl ToSql for Uuid {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::binary(
            Self::sql_type(),
            Some(self.as_bytes()),
        ))
    }

    fn sql_type() -> ParamType {
        types::Uuid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_requires_sixteen_binary_bytes_and_decodes_text() {
        let value = Uuid::from_u128(0x1234_5678_90ab_4cde_8f01_2345_6789_abcd);
        assert_eq!(
            Uuid::from_sql(Field::new(Some(value.as_bytes()), FieldFormat::Binary)).unwrap(),
            value
        );
        assert_eq!(
            Uuid::from_sql(Field::new(
                Some(b"12345678-90ab-4cde-8f01-23456789abcd"),
                FieldFormat::Text,
            ))
            .unwrap(),
            value
        );
        assert!(
            Uuid::from_sql(Field::new(
                Some(&value.as_bytes()[1..]),
                FieldFormat::Binary
            ))
            .is_err()
        );
        assert!(matches!(
            Uuid::from_sql(Field::new(None, FieldFormat::Binary)),
            Err(Error::NullField)
        ));
    }
}
