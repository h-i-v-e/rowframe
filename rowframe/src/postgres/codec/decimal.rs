use rust_decimal::Decimal;

use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, ToSql, types};
use crate::{Error, Field, FieldFormat, FromSql};

const GROUP_BASE: u16 = 10_000;
const GROUP_WIDTH: u32 = 4;
const POSITIVE: u16 = 0x0000;
const NEGATIVE: u16 = 0x4000;
const MAX_DISPLAY_SCALE: u16 = 0x3fff;

impl FromSql<'_> for Decimal {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        match field.format() {
            FieldFormat::Text => str::from_utf8(bytes).ok().and_then(decode_text),
            FieldFormat::Binary => decode_binary(bytes),
        }
        .ok_or(Error::DecodeField { target: "Decimal" })
    }
}

impl ToSql for Decimal {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        let scale = self.scale();
        let fractional_groups = scale.div_ceil(GROUP_WIDTH);
        let padding = fractional_groups * GROUP_WIDTH - scale;
        // A 96-bit coefficient occupies at most 29 digits, plus up to three padding digits.
        let mut storage = [0_u16; 8];
        let mut coefficient = self.mantissa().unsigned_abs() * 10_u128.pow(padding);
        let mut start = storage.len();
        while coefficient != 0 {
            start -= 1;
            storage[start] = (coefficient % u128::from(GROUP_BASE)) as u16;
            coefficient /= u128::from(GROUP_BASE);
        }

        let groups = &storage[start..];
        let weight = if groups.is_empty() {
            0
        } else {
            groups.len() as i16 - fractional_groups as i16 - 1
        };
        let sign = if self.mantissa() < 0 {
            NEGATIVE
        } else {
            POSITIVE
        };
        let count = groups
            .iter()
            .rposition(|&digit| digit != 0)
            .map_or(0, |last| last + 1);
        out.write(&(count as u16).to_be_bytes())?;
        out.write(&weight.to_be_bytes())?;
        out.write(&sign.to_be_bytes())?;
        out.write(&(scale as u16).to_be_bytes())?;
        for digit in &groups[..count] {
            out.write(&digit.to_be_bytes())?;
        }
        Ok(EncodedParameter::written(
            Self::sql_type(),
            FieldFormat::Binary,
        ))
    }

    fn sql_type() -> ParamType {
        types::Numeric
    }
}

fn decode_text(text: &str) -> Option<Decimal> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let whole = whole.strip_prefix(['-', '+']).unwrap_or(whole);
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let significant = if fraction.is_empty() {
        text.strip_suffix('.').unwrap_or(text)
    } else {
        text.trim_end_matches('0').trim_end_matches('.')
    };
    let mut value = Decimal::from_str_exact(significant).ok()?;
    value.rescale(fraction.len().min(Decimal::MAX_SCALE as usize) as u32);
    Some(value)
}

fn decode_binary(bytes: &[u8]) -> Option<Decimal> {
    let [a, b, c, d, e, f, g, h, digits @ ..] = bytes else {
        return None;
    };
    let count = usize::from(u16::from_be_bytes([*a, *b]));
    let weight = i32::from(i16::from_be_bytes([*c, *d]));
    let sign = u16::from_be_bytes([*e, *f]);
    let display_scale = u16::from_be_bytes([*g, *h]);
    let (groups, remainder) = digits.as_chunks::<2>();
    if groups.len() != count
        || !remainder.is_empty()
        || display_scale > MAX_DISPLAY_SCALE
        || !matches!(sign, POSITIVE | NEGATIVE)
    {
        return None;
    }
    let digits = groups.iter().copied().map(u16::from_be_bytes);
    if digits.clone().any(|digit| digit >= GROUP_BASE) {
        return None;
    }

    let Some((last, last_digit)) = digits.clone().enumerate().rfind(|&(_, digit)| digit != 0)
    else {
        return decimal_with_scale(0, 0, display_scale);
    };
    // Strip trailing zeros before building the coefficient. The wire's 4-digit
    // groups can exceed Decimal's limits even when the represented value fits.
    let zeros = [1_000, 100, 10]
        .into_iter()
        .position(|divisor| last_digit.is_multiple_of(divisor))
        .map_or(0, |position| 3 - position as u32);
    let exponent = (weight - last as i32) * GROUP_WIDTH as i32 + zeros as i32;
    let scale = u32::try_from(-exponent).unwrap_or(0);
    if scale > Decimal::MAX_SCALE || scale > u32::from(display_scale) {
        return None;
    }

    let prefix = digits.take(last).try_fold(0_i128, |value, digit| {
        value
            .checked_mul(i128::from(GROUP_BASE))?
            .checked_add(i128::from(digit))
    })?;
    let last_width = GROUP_WIDTH - zeros;
    let last_digit = i128::from(last_digit / 10_u16.pow(zeros));
    let coefficient = prefix
        .checked_mul(10_i128.pow(last_width))?
        .checked_add(last_digit)?
        .checked_mul(10_i128.checked_pow(u32::try_from(exponent).unwrap_or(0))?)?;
    let mantissa = if sign == NEGATIVE {
        -coefficient
    } else {
        coefficient
    };
    decimal_with_scale(mantissa, scale, display_scale)
}

fn decimal_with_scale(mantissa: i128, scale: u32, display_scale: u16) -> Option<Decimal> {
    let mut value = Decimal::try_from_i128_with_scale(mantissa, scale).ok()?;
    value.rescale(u32::from(display_scale).min(Decimal::MAX_SCALE));
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::param::Parameters;

    #[test]
    fn numeric_binary_preserves_sign_scale_and_group_alignment() {
        let value = Decimal::from_str_exact("-10001.234500").unwrap();
        let expected = [0, 3, 0, 1, 0x40, 0, 0, 6, 0, 1, 0, 1, 0x09, 0x29];
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&value], Some(&[types::Numeric]), &mut buffer).unwrap();
        assert_eq!(
            parameters.as_slice()[0].bytes(&buffer),
            Some(expected.as_slice())
        );
        let decoded = decode_binary(&expected).unwrap();
        assert_eq!(decoded, value);
        assert_eq!(decoded.scale(), value.scale());
    }

    #[test]
    fn numeric_round_trips_at_decimal_limits() {
        for value in [
            Decimal::MAX,
            Decimal::MIN,
            Decimal::try_from_i128_with_scale(1, Decimal::MAX_SCALE).unwrap(),
            Decimal::try_from_i128_with_scale(0, Decimal::MAX_SCALE).unwrap(),
            Decimal::try_from_i128_with_scale(10_000_000_000, 3).unwrap(),
        ] {
            let mut buffer = Vec::new();
            let parameters =
                Parameters::new(&[&value], Some(&[types::Numeric]), &mut buffer).unwrap();
            let bytes = parameters.as_slice()[0].bytes(&buffer).unwrap();
            let decoded = decode_binary(bytes).unwrap();
            assert_eq!(decoded.mantissa(), value.mantissa());
            assert_eq!(decoded.scale(), value.scale());
        }
        let max_with_scale = "79228162514264337593543950335.000000";
        assert_eq!(decode_text(max_with_scale), Some(Decimal::MAX));
        let trailing_zeroes = "0.01000000000000000000000000000000";
        let decoded = decode_text(trailing_zeroes).unwrap();
        assert_eq!(decoded, Decimal::from_str_exact("0.01").unwrap());
        assert_eq!(decoded.scale(), Decimal::MAX_SCALE);
    }

    #[test]
    fn numeric_rejects_malformed_unsupported_or_inexact_values() {
        assert_eq!(decode_text("79228162514264337593543950336"), None);
        assert_eq!(decode_text("0.00000000000000000000000000001"), None);
        assert_eq!(decode_text("NaN"), None);
        assert_eq!(decode_binary(&[0, 0, 0, 0, 0xc0, 0, 0, 0]), None);
        assert_eq!(decode_binary(&[0, 1, 0, 0, 0, 0, 0, 0, 0x27, 0x10]), None);
        assert_eq!(decode_binary(&[0, 1, 0, 0, 0, 0, 0, 0]), None);
        // 1e-29 cannot fit rust_decimal's maximum scale.
        assert_eq!(
            decode_binary(&[0, 1, 0xff, 0xf8, 0, 0, 0, 29, 0x03, 0xe8]),
            None
        );
        // A nonzero digit beyond the declared display scale is a malformed result.
        assert_eq!(decode_binary(&[0, 1, 0xff, 0xff, 0, 0, 0, 2, 0, 1]), None);
    }
}
