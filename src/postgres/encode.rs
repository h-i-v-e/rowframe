use std::iter::once;

use crate::{
    Error, Param, ParamType, PostgresCredentials, PostgresFormat, PostgresFormats, ResultLayout,
};

const PROTOCOL_VERSION: [u8; 4] = 196_608_u32.to_be_bytes();
const STARTUP_OPTIONS: &[u8] = b"client_encoding\0UTF8\0\0";
const NUL: &[u8] = b"\0";
const UNNAMED: &[u8] = NUL;
const PREPARED_NAME: &[u8] = b"rowframe\0";
const EXECUTE_AND_SYNC: &[u8] = b"E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04";
const SYNC: &[u8] = b"S\0\0\0\x04";

pub(super) enum Part<'a> {
    Inline([u8; 8], usize),
    Borrowed(&'a [u8]),
}

impl Part<'_> {
    pub(super) fn bytes(&self) -> &[u8] {
        match self {
            Self::Inline(bytes, length) => &bytes[..*length],
            Self::Borrowed(bytes) => bytes,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Inline(_, length) => *length,
            Self::Borrowed(bytes) => bytes.len(),
        }
    }

    fn inline<const N: usize>(bytes: [u8; N]) -> Self {
        let mut storage = [0; 8];
        storage[..N].copy_from_slice(&bytes);
        Self::Inline(storage, N)
    }

    fn header(tag: u8, length: i32) -> Self {
        let mut bytes = [0; 8];
        bytes[0] = tag;
        bytes[1..5].copy_from_slice(&length.to_be_bytes());
        Self::Inline(bytes, 5)
    }
}

pub(super) fn startup<'a>(
    credentials: PostgresCredentials<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let user = credentials.user.as_bytes();
    let database = credentials.database.as_bytes();
    check_c_string(user)?;
    check_c_string(database)?;
    let body: [&[u8]; 8] = [
        &PROTOCOL_VERSION,
        b"user\0",
        user,
        NUL,
        b"database\0",
        database,
        NUL,
        STARTUP_OPTIONS,
    ];
    let length = message_length(body.iter().map(|bytes| bytes.len()))?;
    Ok(once(Part::inline(length.to_be_bytes())).chain(body.into_iter().map(Part::Borrowed)))
}

pub(super) fn query<'a>(
    sql: &'a str,
    params: &'a [Param<'a>],
    layout: ResultLayout<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let parse = parse(
        UNNAMED,
        sql,
        params.len(),
        params.iter().copied().map(Param::param_type),
    )?;
    let bind = bind(UNNAMED, params, layout)?;
    Ok(parse
        .chain(bind)
        .chain(once(Part::Borrowed(EXECUTE_AND_SYNC))))
}

pub(super) fn prepare<'a>(
    sql: &'a str,
    parameter_types: &'a [ParamType],
    close_previous: bool,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let close = close_previous.then_some([
        Part::header(b'C', 4 + 1 + PREPARED_NAME.len() as i32),
        Part::Borrowed(b"S"),
        Part::Borrowed(PREPARED_NAME),
    ]);
    let parse = parse(
        PREPARED_NAME,
        sql,
        parameter_types.len(),
        parameter_types.iter().copied(),
    )?;
    Ok(close
        .into_iter()
        .flatten()
        .chain(parse)
        .chain(once(Part::Borrowed(SYNC))))
}

pub(super) fn execute<'a>(
    params: &'a [Param<'a>],
    layout: ResultLayout<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    Ok(bind(PREPARED_NAME, params, layout)?.chain(once(Part::Borrowed(EXECUTE_AND_SYNC))))
}

pub(super) fn password<'a>(
    bytes: &'a [u8],
    nul_terminate: bool,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    if nul_terminate {
        check_c_string(bytes)?;
    }
    let length = message_length([bytes.len(), usize::from(nul_terminate)])?;
    Ok([Part::header(b'p', length), Part::Borrowed(bytes)]
        .into_iter()
        .chain(nul_terminate.then_some(Part::Borrowed(NUL))))
}

pub(super) fn sasl_initial<'a>(
    mechanism: &'a str,
    data: &'a [u8],
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    check_c_string(mechanism.as_bytes())?;
    let length = message_length([mechanism.len(), 1, 4, data.len()])?;
    Ok([
        Part::header(b'p', length),
        Part::Borrowed(mechanism.as_bytes()),
        Part::Borrowed(NUL),
        // The checked message length also bounds the response length.
        Part::inline((data.len() as i32).to_be_bytes()),
        Part::Borrowed(data),
    ]
    .into_iter())
}

fn check_c_string(bytes: &[u8]) -> Result<(), Error> {
    if bytes.contains(&0) {
        return Err(Error::InvalidInput("PostgreSQL string contains a NUL"));
    }
    Ok(())
}

fn message_length(parts: impl IntoIterator<Item = usize>) -> Result<i32, Error> {
    parts
        .into_iter()
        .try_fold(4_usize, usize::checked_add)
        .and_then(|length| i32::try_from(length).ok())
        .ok_or(Error::InvalidInput("PostgreSQL message is too large"))
}

fn parameter_count(count: usize) -> Result<u16, Error> {
    u16::try_from(count).map_err(|_| Error::InvalidInput("too many PostgreSQL parameters"))
}

fn parse<'a>(
    name: &'static [u8],
    sql: &'a str,
    count: usize,
    types: impl Iterator<Item = ParamType> + 'a,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let count = parameter_count(count)?;
    let length = message_length([name.len(), sql.len(), 1, 2, usize::from(count) * 4])?;
    Ok([
        Part::header(b'P', length),
        Part::Borrowed(name),
        Part::Borrowed(sql.as_bytes()),
        Part::Borrowed(NUL),
        Part::inline(count.to_be_bytes()),
    ]
    .into_iter()
    .chain(types.map(|ty| Part::inline(ty.oid().to_be_bytes()))))
}

impl PostgresFormat {
    fn parameter(param: &Param<'_>) -> Self {
        match param {
            Param::Null | Param::TypedText { .. } => Self::Text,
            _ => Self::Binary,
        }
    }

    fn bytes(self) -> [u8; 2] {
        match self {
            Self::Text => [0, 0],
            Self::Binary => [0, 1],
        }
    }
}

enum FormatCodes {
    DefaultText,
    AllBinary,
    PerField(u16),
}

impl FormatCodes {
    fn new(count: u16, mut formats: impl Iterator<Item = PostgresFormat>) -> Self {
        match formats.next() {
            Some(first) if formats.any(|format| format != first) => Self::PerField(count),
            Some(PostgresFormat::Binary) => Self::AllBinary,
            _ => Self::DefaultText,
        }
    }

    fn count(&self) -> u16 {
        match self {
            Self::DefaultText => 0,
            Self::AllBinary => 1,
            Self::PerField(count) => *count,
        }
    }

    fn len(&self) -> usize {
        2 + 2 * usize::from(self.count())
    }

    fn parts<'a>(
        self,
        formats: impl Iterator<Item = PostgresFormat> + 'a,
    ) -> impl Iterator<Item = Part<'a>> + 'a {
        let (start, explicit_count) = match self {
            Self::DefaultText => (Part::inline([0, 0]), 0),
            Self::AllBinary => (Part::inline([0, 1, 0, 1]), 0),
            Self::PerField(count) => (Part::inline(count.to_be_bytes()), usize::from(count)),
        };
        once(start).chain(
            formats
                .take(explicit_count)
                .map(|format| Part::inline(format.bytes())),
        )
    }
}

fn bind<'a>(
    name: &'static [u8],
    params: &'a [Param<'a>],
    layout: ResultLayout<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let count = parameter_count(params.len())?;
    let param_formats = FormatCodes::new(count, params.iter().map(PostgresFormat::parameter));
    let column_count = u16::try_from(layout.expected_count().unwrap_or(0))
        .map_err(|_| Error::InvalidInput("too many PostgreSQL result columns"))?;
    let (result_formats, result_column_formats): (_, &[_]) = match layout {
        ResultLayout::Declared([])
        | ResultLayout::Postgres(PostgresFormats::Uniform(PostgresFormat::Text)) => {
            (FormatCodes::DefaultText, &[])
        }
        ResultLayout::Declared(_)
        | ResultLayout::Postgres(PostgresFormats::Uniform(PostgresFormat::Binary)) => {
            (FormatCodes::AllBinary, &[])
        }
        ResultLayout::Postgres(PostgresFormats::PerColumn(formats)) => {
            (FormatCodes::PerField(column_count), formats)
        }
    };

    let parameter_lengths = params
        .iter()
        .copied()
        .map(parameter_value)
        .flat_map(|value| [4, value.as_ref().map_or(0, Part::len)]);
    let length = message_length(
        [
            UNNAMED.len(),
            name.len(),
            param_formats.len(),
            2,
            result_formats.len(),
        ]
        .into_iter()
        .chain(parameter_lengths),
    )?;
    let value_parts = params
        .iter()
        .copied()
        .map(parameter_value)
        .flat_map(|value| {
            // The Bind message length above bounds each individual parameter length.
            let length = value.as_ref().map_or(-1, |value| value.len() as i32);
            once(Part::inline(length.to_be_bytes())).chain(value)
        });

    Ok([
        Part::header(b'B', length),
        Part::Borrowed(UNNAMED),
        Part::Borrowed(name),
    ]
    .into_iter()
    .chain(param_formats.parts(params.iter().map(PostgresFormat::parameter)))
    .chain(once(Part::inline(count.to_be_bytes())))
    .chain(value_parts)
    .chain(result_formats.parts(result_column_formats.iter().copied())))
}

fn parameter_value(param: Param<'_>) -> Option<Part<'_>> {
    Some(match param {
        Param::Null
        | Param::TypedText { value: None, .. }
        | Param::TypedBinary { value: None, .. } => return None,
        Param::I16(value) => Part::inline(value.to_be_bytes()),
        Param::I32(value) => Part::inline(value.to_be_bytes()),
        Param::I64(value) => Part::inline(value.to_be_bytes()),
        Param::F32(value) => Part::inline(value.to_be_bytes()),
        Param::F64(value) => Part::inline(value.to_be_bytes()),
        Param::Bool(value) => Part::inline([u8::from(value)]),
        Param::Text(value)
        | Param::TypedText {
            value: Some(value), ..
        } => Part::Borrowed(value.as_bytes()),
        Param::Blob(value)
        | Param::TypedBinary {
            value: Some(value), ..
        } => Part::Borrowed(value),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_bytes<'a>(parts: impl Iterator<Item = Part<'a>>) -> Vec<u8> {
        let mut bytes = Vec::new();
        for part in parts {
            bytes.extend_from_slice(part.bytes());
        }
        bytes
    }

    #[test]
    fn startup_encodes_protocol_three_and_requests_utf8() {
        let credentials = PostgresCredentials {
            user: "usr",
            database: "db",
            password: Some(b"secret"),
        };
        assert_eq!(
            wire_bytes(startup(credentials).unwrap()),
            b"\0\0\0\x33\0\x03\0\0user\0usr\0database\0db\0client_encoding\0UTF8\0\0".as_slice()
        );
        assert!(matches!(
            startup(PostgresCredentials {
                user: "invalid\0user",
                ..credentials
            }),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn extended_query_encodes_oids_mixed_formats_and_typed_nulls() {
        let params = [
            Param::TypedText {
                ty: ParamType::Numeric,
                value: Some("1.2"),
            },
            Param::TypedBinary {
                ty: ParamType::Boolean,
                value: Some(b"\x01"),
            },
            Param::TypedText {
                ty: ParamType::Text,
                value: None,
            },
            Param::TypedBinary {
                ty: ParamType::Bytea,
                value: None,
            },
        ];
        let formats = [
            PostgresFormat::Text,
            PostgresFormat::Binary,
            PostgresFormat::Text,
        ];
        let layout = ResultLayout::Postgres(PostgresFormats::PerColumn(&formats));
        let bytes = wire_bytes(query("select $1, $2, $3, $4", &params, layout).unwrap());

        assert_eq!(
            bytes,
            b"P\0\0\0\x2d\0select $1, $2, $3, $4\0\0\x04\0\0\x06\xa4\0\0\0\x10\0\0\0\x19\0\0\0\x11\
              B\0\0\0\x2e\0\0\0\x04\0\0\0\x01\0\0\0\x01\0\x04\
              \0\0\0\x031.2\0\0\0\x01\x01\xff\xff\xff\xff\xff\xff\xff\xff\
              \0\x03\0\0\0\x01\0\0E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04"
                .as_slice()
        );
    }

    #[test]
    fn prepared_statement_closes_and_reuses_the_same_name() {
        let types = [ParamType::SmallInt];
        let bytes = wire_bytes(prepare("SELECT $1", &types, true).unwrap());
        assert_eq!(
            bytes,
            b"C\0\0\0\x0eSrowframe\0P\0\0\0\x1drowframe\0SELECT $1\0\0\x01\0\0\0\x15S\0\0\0\x04"
                .as_slice()
        );

        let params = [Param::I16(42)];
        let layout = ResultLayout::Postgres(PostgresFormats::Uniform(PostgresFormat::Binary));
        let bytes = wire_bytes(execute(&params, layout).unwrap());
        assert_eq!(
            bytes,
            b"B\0\0\0\x1e\0rowframe\0\0\x01\0\x01\0\x01\0\0\0\x02\0\x2a\0\x01\0\x01\
              E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04"
                .as_slice()
        );
    }

    #[test]
    fn password_and_sasl_messages_encode_distinct_payload_shapes() {
        assert_eq!(
            wire_bytes(password(b"secret", true).unwrap()),
            b"p\0\0\0\x0bsecret\0".as_slice()
        );
        assert!(matches!(
            password(b"x\0y", true),
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(
            wire_bytes(password(b"x\0y", false).unwrap()),
            b"p\0\0\0\x07x\0y".as_slice()
        );
        assert_eq!(
            wire_bytes(sasl_initial("SCRAM-SHA-256", b"n,,").unwrap()),
            b"p\0\0\0\x19SCRAM-SHA-256\0\0\0\0\x03n,,".as_slice()
        );
    }
}
