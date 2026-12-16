//! Reproducible decoder checks using only synthetic wire data.

use super::{Exchange, Phase, Reader, ResultMode};
use crate::{Error, Field, FieldFormat, FromSql, Response, projection};

// BindComplete, a single binary OID with value 42, CommandComplete, ReadyForQuery.
const REPLY: &[u8] = b"2\0\0\0\x04\
    D\0\0\0\x0e\0\x01\0\0\0\x04\0\0\0\x2a\
    C\0\0\0\x0dSELECT 1\0Z\0\0\0\x05I";

fn read_oid(input: &[u8], chunk_size: usize) -> Result<Option<u32>, Error> {
    // Leave the entire reply in storage, but expose it to the reader one chunk
    // at a time. Bytes beyond the last read must never complete a frame.
    let mut storage = input.to_vec();
    let mut reader = Reader::new(&mut storage, 0..0);
    let mut exchange = Exchange::new(Phase::Bind, ResultMode::Rows(Some(1)));
    for chunk in input.chunks(chunk_size) {
        reader.advance(chunk.len());
        while let Some(end) = reader.frame_end()? {
            let frame = reader.take_frame(end);
            if let Some(done) = exchange.accept(frame)? {
                let rows = &storage[done.result?.rows];
                let response = Response::new(rows, FieldFormat::Binary.into());
                return projection::scalar(response.rows()).map(Some);
            }
        }
    }
    Ok(None)
}

#[test]
fn truncated_replies_never_yield_partial_results() {
    for chunk in 1..=REPLY.len() {
        for end in 0..REPLY.len() {
            assert_eq!(read_oid(&REPLY[..end], chunk).unwrap(), None);
        }
        assert_eq!(read_oid(REPLY, chunk).unwrap(), Some(42));
    }
}

#[test]
fn single_bit_mutations_are_independent_of_read_boundaries() {
    // A flipped payload bit can be a valid value. Both reads must return the
    // same value, require more bytes, or report the same error.
    let mut input = REPLY.to_vec();
    for bit in 0..REPLY.len() * 8 {
        input[bit / 8] ^= 1 << (bit % 8);
        let read = |chunk| read_oid(&input, chunk).map_err(|error| error.to_string());
        let whole = read(input.len());
        assert_eq!(read(1), whole, "mutated bit {bit}");
        // The DataRow contains a two-byte column count and one four-byte length.
        // Neither can change while retaining a single four-byte OID.
        if (10..16).contains(&(bit / 8)) {
            assert!(whole.is_err(), "accepted invalid framing at bit {bit}");
        }
        input[bit / 8] = REPLY[bit / 8];
    }
}

#[test]
fn binary_fields_respect_width_and_value_constraints() {
    // Exhaust every Boolean byte and vary the suffix with a fixed xorshift seed.
    let mut seed = 0x726f_7766_u32;
    let mut bytes = [0_u8; 32];
    for first in 0..=u8::MAX {
        bytes[0] = first;
        for byte in &mut bytes[1..] {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        for len in 0..=bytes.len() {
            let value = &bytes[..len];
            let field = Field::new(Some(value), FieldFormat::Binary);
            assert_eq!(
                bool::from_sql(field).ok(),
                match value {
                    [0] => Some(false),
                    [1] => Some(true),
                    _ => None,
                }
            );
            assert_eq!(
                u32::from_sql(field).ok(),
                value.try_into().ok().map(u32::from_be_bytes)
            );
            assert_eq!(
                u128::from_sql(field).ok(),
                value.try_into().ok().map(u128::from_be_bytes)
            );
            assert_eq!(<&str>::from_sql(field).ok(), str::from_utf8(value).ok());
        }
    }
}

#[cfg(feature = "postgres-array")]
#[test]
fn binary_arrays_require_the_last_element_even_when_null() {
    use crate::postgres::PgArray;

    // One int4 dimension, two elements, lower bound one, then 42 and NULL.
    let bytes: Vec<_> = [1, 1, 23, 2, 1, 4, 42, -1]
        .into_iter()
        .flat_map(i32::to_be_bytes)
        .collect();
    let decode = |end| {
        let field = Field::new(Some(&bytes[..end]), FieldFormat::Binary);
        PgArray::<Option<i32>>::from_sql(field)
    };
    for end in 0..bytes.len() {
        assert!(decode(end).is_err(), "accepted only {end} bytes");
    }
    assert_eq!(decode(bytes.len()).unwrap().elements(), &[Some(42), None]);
}
