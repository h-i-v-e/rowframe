use chrono::{
    DateTime, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Timelike, Utc,
};

use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, ToSql, types};
use crate::{Error, Field, FieldFormat, FromSql};

const EPOCH_DATE: NaiveDate = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
const EPOCH: NaiveDateTime = EPOCH_DATE.and_time(NaiveTime::MIN);
// PostgreSQL's finite date range, expressed as days from 2000-01-01.
const MIN_DATE: i32 = -2_451_545;
const END_DATE: i32 = 2_145_032_949;
const MIN_TIMESTAMP: i64 = -211_813_488_000_000_000;
const END_TIMESTAMP: i64 = 9_223_371_331_200_000_000;
const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

impl FromSql<'_> for NaiveDate {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        decode(
            field,
            "NaiveDate",
            |text| {
                let (text, bc) = split_era(text);
                let date = parse_date(text, bc)?;
                date_days(date).map(|_| date)
            },
            |bytes| {
                let days = i32::from_be_bytes(bytes.try_into().ok()?);
                if !(MIN_DATE..END_DATE).contains(&days) {
                    return None;
                }
                let duration = Days::new(u64::from(days.unsigned_abs()));
                if days < 0 {
                    EPOCH_DATE.checked_sub_days(duration)
                } else {
                    EPOCH_DATE.checked_add_days(duration)
                }
            },
        )
    }
}

impl ToSql for NaiveDate {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        let days =
            date_days(*self).ok_or(Error::InvalidInput("date is outside PostgreSQL's range"))?;
        Ok(EncodedParameter::inline(
            Self::sql_type(),
            days.to_be_bytes(),
        ))
    }

    fn sql_type() -> ParamType {
        types::Date
    }
}

impl FromSql<'_> for NaiveTime {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        decode(field, "NaiveTime", parse_time, |bytes| {
            let micros = i64::from_be_bytes(bytes.try_into().ok()?);
            if !(0..MICROS_PER_DAY).contains(&micros) {
                return None;
            }
            let seconds = u32::try_from(micros / MICROS_PER_SECOND).ok()?;
            let nanos = u32::try_from(micros % MICROS_PER_SECOND).ok()? * 1_000;
            NaiveTime::from_num_seconds_from_midnight_opt(seconds, nanos)
        })
    }
}

impl ToSql for NaiveTime {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        if self.nanosecond() >= 1_000_000_000 {
            return Err(Error::InvalidInput(
                "PostgreSQL time does not support leap seconds",
            ));
        }
        let micros = i64::from(self.num_seconds_from_midnight()) * MICROS_PER_SECOND
            + i64::from(self.nanosecond() / 1_000);
        Ok(EncodedParameter::inline(
            Self::sql_type(),
            micros.to_be_bytes(),
        ))
    }

    fn sql_type() -> ParamType {
        types::Time
    }
}

impl FromSql<'_> for NaiveDateTime {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        decode(
            field,
            "NaiveDateTime",
            |text| {
                let (date, time) = split_timestamp(text)?;
                let value = date.and_time(parse_time(time)?);
                timestamp_micros(value).ok().map(|_| value)
            },
            decode_timestamp,
        )
    }
}

impl ToSql for NaiveDateTime {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::inline(
            Self::sql_type(),
            timestamp_micros(*self)?.to_be_bytes(),
        ))
    }

    fn sql_type() -> ParamType {
        types::Timestamp
    }
}

impl FromSql<'_> for DateTime<Utc> {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        decode(
            field,
            "DateTime<Utc>",
            |text| {
                let (date, time_and_offset) = split_timestamp(text)?;
                let (time, offset) = split_offset(time_and_offset)?;
                let value = date
                    .and_time(parse_time(time)?)
                    .checked_sub_signed(TimeDelta::seconds(offset))?;
                timestamp_micros(value).ok().map(|_| value.and_utc())
            },
            |bytes| decode_timestamp(bytes).map(|value| value.and_utc()),
        )
    }
}

impl<Tz: TimeZone> ToSql for DateTime<Tz> {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::inline(
            Self::sql_type(),
            timestamp_micros(self.naive_utc())?.to_be_bytes(),
        ))
    }

    fn sql_type() -> ParamType {
        types::TimestampTz
    }
}

fn decode<T>(
    field: Field<'_>,
    target: &'static str,
    text: impl FnOnce(&str) -> Option<T>,
    binary: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T, Error> {
    let bytes = field.as_bytes().ok_or(Error::NullField)?;
    match field.format() {
        FieldFormat::Text => str::from_utf8(bytes).ok().and_then(text),
        FieldFormat::Binary => binary(bytes),
    }
    .ok_or(Error::DecodeField { target })
}

fn date_days(date: NaiveDate) -> Option<i32> {
    let days = i32::try_from(date.signed_duration_since(EPOCH_DATE).num_days()).ok()?;
    (MIN_DATE..END_DATE).contains(&days).then_some(days)
}

fn timestamp_micros(value: NaiveDateTime) -> Result<i64, Error> {
    // The wire value is a signed offset. Truncate toward the PostgreSQL epoch
    // on both sides of 2000, including when Chrono carries a leap second.
    value
        .signed_duration_since(EPOCH)
        .num_microseconds()
        .filter(|micros| (MIN_TIMESTAMP..END_TIMESTAMP).contains(micros))
        .ok_or(Error::InvalidInput(
            "timestamp is outside PostgreSQL's range",
        ))
}

fn decode_timestamp(bytes: &[u8]) -> Option<NaiveDateTime> {
    let micros = i64::from_be_bytes(bytes.try_into().ok()?);
    if !(MIN_TIMESTAMP..END_TIMESTAMP).contains(&micros) {
        return None;
    }
    EPOCH.checked_add_signed(TimeDelta::microseconds(micros))
}

fn split_era(text: &str) -> (&str, bool) {
    text.strip_suffix(" BC")
        .map_or((text, false), |date| (date, true))
}

fn parse_date(text: &str, bc: bool) -> Option<NaiveDate> {
    let (year, rest) = text.split_once('-')?;
    let (month, day) = rest.split_once('-')?;
    let year = year.parse::<i32>().ok().filter(|&year| year > 0)?;
    let year = if bc { 1 - year } else { year };
    NaiveDate::from_ymd_opt(year, month.parse().ok()?, day.parse().ok()?)
}

fn parse_time(text: &str) -> Option<NaiveTime> {
    if text
        .split_once('.')
        .is_some_and(|(_, fraction)| fraction.len() > 6)
    {
        return None;
    }
    let time = NaiveTime::parse_from_str(text, "%H:%M:%S%.f").ok()?;
    (time.nanosecond() < 1_000_000_000).then_some(time)
}

fn split_timestamp(text: &str) -> Option<(NaiveDate, &str)> {
    let (text, bc) = split_era(text);
    let (date, time) = text.split_once([' ', 'T'])?;
    Some((parse_date(date, bc)?, time))
}

fn split_offset(time: &str) -> Option<(&str, i64)> {
    if let Some(time) = time.strip_suffix('Z') {
        return Some((time, 0));
    }
    let (time, offset) = time.split_at(time.find(['+', '-'])?);
    let sign = if offset.starts_with('-') { -1 } else { 1 };
    let mut parts = offset[1..].split(':');
    let mut component = |limit| match parts.next().map(str::as_bytes) {
        Some([tens @ b'0'..=b'9', ones @ b'0'..=b'9']) => {
            let value = i64::from((tens - b'0') * 10 + (ones - b'0'));
            (value < limit).then_some(value)
        }
        Some(_) => None,
        None => Some(0),
    };
    let hours = component(16)?;
    let minutes = component(60)?;
    let seconds = component(60)?;
    parts
        .next()
        .is_none()
        .then_some((time, sign * (hours * 3_600 + minutes * 60 + seconds)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binary(bytes: &[u8]) -> Field<'_> {
        Field::new(Some(bytes), FieldFormat::Binary)
    }

    fn text(bytes: &[u8]) -> Field<'_> {
        Field::new(Some(bytes), FieldFormat::Text)
    }

    #[test]
    fn dates_and_timestamps_decode_offsets_and_iso_text() {
        let date = NaiveDate::from_ymd_opt(1999, 12, 31).unwrap();
        assert_eq!(
            NaiveDate::from_sql(binary(&(-1i32).to_be_bytes())).unwrap(),
            date
        );
        assert_eq!(NaiveDate::from_sql(text(b"1999-12-31")).unwrap(), date);
        assert_eq!(
            NaiveDate::from_sql(text(b"0001-01-01 BC"))
                .unwrap()
                .to_string(),
            "0000-01-01"
        );

        let time = NaiveTime::from_hms_micro_opt(23, 59, 59, 999_999).unwrap();
        let timestamp = date.and_time(time);
        assert_eq!(
            NaiveTime::from_sql(binary(&(MICROS_PER_DAY - 1).to_be_bytes())).unwrap(),
            time
        );
        assert_eq!(NaiveTime::from_sql(text(b"23:59:59.999999")).unwrap(), time);
        assert_eq!(
            NaiveDateTime::from_sql(binary(&(-1i64).to_be_bytes())).unwrap(),
            timestamp
        );
        assert_eq!(
            NaiveDateTime::from_sql(text(b"1999-12-31 23:59:59.999999")).unwrap(),
            timestamp
        );
        assert_eq!(
            DateTime::<Utc>::from_sql(binary(&(-1i64).to_be_bytes())).unwrap(),
            timestamp.and_utc()
        );
        assert_eq!(
            DateTime::<Utc>::from_sql(text(b"2000-01-01 05:29:59.999999+05:30")).unwrap(),
            timestamp.and_utc()
        );
        assert_eq!(
            DateTime::<Utc>::from_sql(text(b"1999-12-31 21:29:29.999999-02:30:30")).unwrap(),
            timestamp.and_utc()
        );
        assert_eq!(timestamp_micros(timestamp).unwrap(), -1);
    }

    #[test]
    fn chrono_parameters_use_whole_microseconds() {
        fn encoded(value: &impl ToSql) -> i64 {
            let mut buffer = Vec::new();
            let parameter = value
                .encode(&mut ParameterBuffer::new(&mut buffer))
                .unwrap();
            i64::from_be_bytes(parameter.bytes(&buffer).unwrap().try_into().unwrap())
        }

        let time = NaiveTime::from_hms_nano_opt(0, 0, 0, 123_456_789).unwrap();
        assert_eq!(encoded(&time), 123_456);
        let offset = DateTime::parse_from_rfc3339("2000-01-01T12:00:00.123456789+12:00").unwrap();
        assert_eq!(encoded(&offset), 123_456);
        for (nanos, expected) in [
            (-1_999, -1),
            (-1_000, -1),
            (-999, 0),
            (0, 0),
            (999, 0),
            (1_000, 1),
            (1_999, 1),
            (123_456_789, 123_456),
        ] {
            let timestamp = EPOCH + TimeDelta::nanoseconds(nanos);
            assert_eq!(encoded(&timestamp), expected);
            assert_eq!(encoded(&timestamp.and_utc()), expected);
        }

        let leap = DateTime::parse_from_rfc3339("2016-12-31T23:59:60.123456789Z").unwrap();
        let next = DateTime::parse_from_rfc3339("2017-01-01T00:00:00.123456Z").unwrap();
        assert_eq!(encoded(&leap), encoded(&next));
    }

    #[test]
    fn rejects_invalid_temporal_values_and_out_of_range_dates() {
        assert!(NaiveDate::from_sql(binary(&i32::MAX.to_be_bytes())).is_err());
        assert!(NaiveDate::from_sql(text(b"0000-01-01")).is_err());
        assert!(NaiveDateTime::from_sql(binary(&i64::MIN.to_be_bytes())).is_err());
        assert!(NaiveDateTime::from_sql(text(b"infinity")).is_err());
        assert!(NaiveTime::from_sql(binary(&MICROS_PER_DAY.to_be_bytes())).is_err());
        assert!(NaiveTime::from_sql(text(b"24:00:00")).is_err());
        assert!(NaiveTime::from_sql(text(b"23:59:60")).is_err());
        assert!(NaiveTime::from_sql(text(b"00:00:00.0000001")).is_err());
        let leap = NaiveTime::from_hms_nano_opt(0, 0, 59, 1_000_000_000).unwrap();
        assert!(
            leap.encode(&mut ParameterBuffer::new(&mut Vec::new()))
                .is_err()
        );
        assert!(timestamp_micros(NaiveDateTime::MIN).is_err());
        assert!(date_days(NaiveDate::MIN).is_none());
    }
}
