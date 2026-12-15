use super::{EncodedParameter, ParamType, ParameterBuffer, ToSql, types};
use crate::{Error, Field, FieldFormat, FromSql};

const INVALID_WIRE: Error = Error::DecodeField {
    target: "PgInterval",
};

/// The three independent, signed components of a binary PostgreSQL `interval`.
///
/// Request binary results to decode this type. Months, days, and microseconds
/// are preserved exactly as sent by PostgreSQL, including mixed signs.
/// With `serde`, the components serialize as named fields.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct PgInterval {
    /// Calendar months, including any years as multiples of twelve.
    pub months: i32,
    /// Calendar days.
    pub days: i32,
    /// Elapsed time in microseconds.
    pub microseconds: i64,
}

impl PgInterval {
    /// Create an interval with the specified independent components.
    pub const fn new(months: i32, days: i32, microseconds: i64) -> Self {
        Self {
            months,
            days,
            microseconds,
        }
    }
}

impl ToSql for PgInterval {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.microseconds.to_be_bytes());
        bytes[8..12].copy_from_slice(&self.days.to_be_bytes());
        bytes[12..].copy_from_slice(&self.months.to_be_bytes());
        out.write(&bytes)?;
        Ok(EncodedParameter::written(
            Self::sql_type(),
            FieldFormat::Binary,
        ))
    }

    fn sql_type() -> ParamType {
        types::Interval
    }
}

impl FromSql<'_> for PgInterval {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        if field.format() != FieldFormat::Binary {
            return Err(Error::Unsupported("PostgreSQL text interval decoding"));
        }
        let (microseconds, rest) = bytes.split_first_chunk().ok_or(INVALID_WIRE)?;
        let (days, months) = rest.split_first_chunk().ok_or(INVALID_WIRE)?;
        Ok(Self::new(
            i32::from_be_bytes(months.try_into().map_err(|_| INVALID_WIRE)?),
            i32::from_be_bytes(*days),
            i64::from_be_bytes(*microseconds),
        ))
    }
}

impl TryFrom<Field<'_>> for PgInterval {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for PgInterval {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut interval = serializer.serialize_struct("PgInterval", 3)?;
        interval.serialize_field("months", &self.months)?;
        interval.serialize_field("days", &self.days)?;
        interval.serialize_field("microseconds", &self.microseconds)?;
        interval.end()
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<chrono::TimeDelta> for PgInterval {
    type Error = Error;

    /// Store a fixed duration entirely in microseconds. Both calendar fields
    /// are zero. Sub-microsecond values and out-of-range durations return an error.
    fn try_from(duration: chrono::TimeDelta) -> Result<Self, Self::Error> {
        if duration.subsec_nanos() % 1_000 != 0 {
            return Err(Error::InvalidInput(
                "PostgreSQL interval precision is one microsecond",
            ));
        }
        let microseconds = duration.num_microseconds().ok_or(Error::InvalidInput(
            "duration is outside PostgreSQL's interval microsecond range",
        ))?;
        Ok(Self::new(0, 0, microseconds))
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<PgInterval> for chrono::TimeDelta {
    type Error = Error;

    /// Convert to a fixed duration using 24 hours per day. Intervals with a
    /// nonzero calendar month component return an error.
    fn try_from(interval: PgInterval) -> Result<Self, Self::Error> {
        if interval.months != 0 {
            return Err(Error::InvalidInput(
                "calendar months cannot be converted to a fixed duration",
            ));
        }
        Self::try_days(i64::from(interval.days))
            .and_then(|days| days.checked_add(&Self::microseconds(interval.microseconds)))
            .ok_or(Error::InvalidInput("interval is outside chrono's range"))
    }
}

#[cfg(test)]
mod tests {
    use super::super::param::Parameters;
    use super::*;

    #[test]
    fn interval_binds_and_decodes_independent_components_in_wire_order() {
        let interval = PgInterval::new(-14, 3, -5_000_006);
        let expected = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xb3, 0xb4, 0xba, 0, 0, 0, 3, 0xff, 0xff, 0xff, 0xf2,
        ];
        let mut buffer = Vec::new();
        let parameters =
            Parameters::new(&[&interval], Some(&[types::Interval]), &mut buffer).unwrap();
        let encoded = &parameters.as_slice()[0];
        assert_eq!(encoded.ty, types::Interval);
        assert_eq!(encoded.format, FieldFormat::Binary);
        assert_eq!(encoded.bytes(&buffer), Some(expected.as_slice()));
        assert_eq!(
            PgInterval::try_from(Field::new(Some(&expected), FieldFormat::Binary)).unwrap(),
            interval
        );
        assert!(Parameters::new(&[&interval], Some(&[types::Bytea]), &mut buffer).is_err());
        assert!(buffer.is_empty());
    }

    #[test]
    fn interval_requires_binary_wire_payload_and_preserves_null() {
        for size in [0, 15, 17] {
            assert!(matches!(
                PgInterval::from_sql(Field::new(Some(&[0; 17][..size]), FieldFormat::Binary)),
                Err(Error::DecodeField { .. })
            ));
        }
        assert!(matches!(
            PgInterval::from_sql(Field::new(
                Some(b"-1 mon +2 days 00:00:00"),
                FieldFormat::Text
            )),
            Err(Error::Unsupported(_))
        ));
        let null = Field::new(None, FieldFormat::Binary);
        assert!(matches!(PgInterval::from_sql(null), Err(Error::NullField)));
        assert_eq!(Option::<PgInterval>::from_sql(null).unwrap(), None);
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&None::<PgInterval>], None, &mut buffer).unwrap();
        let encoded = &parameters.as_slice()[0];
        assert_eq!(encoded.ty, types::Interval);
        assert_eq!(encoded.bytes(&buffer), None);
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn interval_converts_only_exact_fixed_durations() {
        use chrono::TimeDelta;

        let duration = TimeDelta::days(1) - TimeDelta::microseconds(1);
        assert_eq!(
            PgInterval::try_from(duration).unwrap(),
            PgInterval::new(0, 0, 86_399_999_999)
        );
        assert_eq!(
            TimeDelta::try_from(PgInterval::new(0, 1, -1)).unwrap(),
            duration
        );
        for microseconds in [i64::MIN, -1, 0, i64::MAX] {
            let duration = TimeDelta::microseconds(microseconds);
            assert_eq!(
                PgInterval::try_from(duration).unwrap(),
                PgInterval::new(0, 0, microseconds)
            );
        }
        assert!(TimeDelta::try_from(PgInterval::new(1, -30, 0)).is_err());
        assert!(PgInterval::try_from(TimeDelta::nanoseconds(-1)).is_err());
        assert!(PgInterval::try_from(TimeDelta::MAX).is_err());
    }

    #[cfg(all(feature = "serde", feature = "json"))]
    #[test]
    fn interval_serializes_the_three_fields() {
        let interval = PgInterval::new(-14, 3, i64::MAX);
        let json = serde_json::json!({"months":-14,"days":3,"microseconds":i64::MAX});
        assert_eq!(serde_json::to_value(interval).unwrap(), json);
    }
}
