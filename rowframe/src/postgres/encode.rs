use std::iter::once;

use super::{
    EncodedParameter, ParamType, PostgresCredentials, PostgresFormat, PostgresFormats,
    PostgresStartupOptions,
};
use crate::Error;

const PROTOCOL_VERSION: [u8; 4] = 196_608_u32.to_be_bytes();
const STARTUP_ENCODING: &[u8] = b"client_encoding\0UTF8\0";
const NUL: &[u8] = b"\0";
const UNNAMED: &[u8] = NUL;
const PREPARED_NAME: &[u8] = b"rowframe\0";
const EXECUTE_AND_SYNC: &[u8] = b"E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04";
const SYNC: &[u8] = b"S\0\0\0\x04";
#[cfg(feature = "postgres-async")]
const FLUSH: &[u8] = b"H\0\0\0\x04";

#[cfg(feature = "postgres-deadpool")]
pub(super) fn sync() -> impl Iterator<Item = Part<'static>> {
    once(Part::Borrowed(SYNC))
}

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
    startup_with_options(credentials, PostgresStartupOptions::default())
}

pub(super) fn startup_with_options<'a>(
    credentials: PostgresCredentials<'a>,
    options: PostgresStartupOptions<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let user = credentials.user.as_bytes();
    let database = credentials.database.as_bytes();
    check_c_string(user)?;
    check_c_string(database)?;
    let command_options = startup_parameter(b"options\0", options.options)?;
    let application_name = startup_parameter(b"application_name\0", options.application_name)?;
    let body: [&[u8]; 8] = [
        &PROTOCOL_VERSION,
        b"user\0",
        user,
        NUL,
        b"database\0",
        database,
        NUL,
        STARTUP_ENCODING,
    ];
    let body = body
        .into_iter()
        .chain(command_options.into_iter().flatten())
        .chain(application_name.into_iter().flatten())
        .chain(once(NUL));
    let length = message_length(body.clone().map(<[u8]>::len))?;
    Ok(once(Part::inline(length.to_be_bytes())).chain(body.map(Part::Borrowed)))
}

fn startup_parameter<'a>(
    name: &'static [u8],
    value: Option<&'a str>,
) -> Result<Option<[&'a [u8]; 3]>, Error> {
    value
        .map(|value| {
            let bytes = value.as_bytes();
            check_c_string(bytes)?;
            Ok([name, bytes, NUL])
        })
        .transpose()
}

pub(super) fn query<'a>(
    sql: &'a str,
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    Ok(parse_bind(sql, params, buffer, formats)?.chain(once(Part::Borrowed(EXECUTE_AND_SYNC))))
}

pub(super) fn simple_query(sql: &str) -> Result<impl Iterator<Item = Part<'_>>, Error> {
    let bytes = sql.as_bytes();
    check_c_string(bytes)?;
    let length = message_length([bytes.len(), NUL.len()])?;
    Ok([
        Part::header(b'Q', length),
        Part::Borrowed(bytes),
        Part::Borrowed(NUL),
    ]
    .into_iter())
}

fn parse_bind<'a>(
    sql: &'a str,
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let parse = parse(
        UNNAMED,
        sql,
        params.len(),
        params.iter().map(|param| param.ty),
    )?;
    let bind = bind(UNNAMED, params, buffer, formats)?;
    Ok(parse.chain(bind))
}

#[cfg(feature = "postgres-async")]
pub(super) fn query_batch<'a>(
    sql: &'a str,
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
    limit: i32,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    Ok(parse_bind(sql, params, buffer, formats)?.chain(execute_batch(limit)))
}

#[cfg(feature = "postgres-async")]
pub(super) fn execute_batch<'a>(limit: i32) -> impl Iterator<Item = Part<'a>> + 'a {
    [
        Part::Borrowed(b"E\0\0\0\x09\0"),
        Part::inline(limit.to_be_bytes()),
        Part::Borrowed(FLUSH),
    ]
    .into_iter()
}

#[cfg(feature = "postgres-async")]
pub(super) fn close_portal() -> impl Iterator<Item = Part<'static>> {
    // Close the unnamed portal, then synchronize the extended-query exchange.
    once(Part::Borrowed(b"C\0\0\0\x06P\0S\0\0\0\x04"))
}

pub(super) fn prepare<'a>(
    sql: &'a str,
    parameter_types: &'a [ParamType],
    close_previous: bool,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let close = close_previous.then(|| close_statement(PREPARED_NAME));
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

#[cfg(feature = "postgres-async")]
pub(super) fn cached_query<'a>(
    name: &'static [u8],
    sql: Option<&'a str>,
    close_previous: bool,
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let close = close_previous.then(|| close_statement(name));
    let parse = sql
        .map(|sql| parse(name, sql, params.len(), params.iter().map(|param| param.ty)))
        .transpose()?;
    let bind = bind(name, params, buffer, formats)?;
    Ok(close
        .into_iter()
        .flatten()
        .chain(parse.into_iter().flatten())
        .chain(bind)
        .chain(once(Part::Borrowed(EXECUTE_AND_SYNC))))
}

fn close_statement(name: &'static [u8]) -> [Part<'static>; 3] {
    [
        Part::header(b'C', 4 + 1 + name.len() as i32),
        Part::Borrowed(b"S"),
        Part::Borrowed(name),
    ]
}

pub(super) fn execute<'a>(
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    Ok(bind(PREPARED_NAME, params, buffer, formats)?.chain(once(Part::Borrowed(EXECUTE_AND_SYNC))))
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
    .chain(types.map(|ty| Part::inline(super::types::oid(ty).to_be_bytes()))))
}

impl PostgresFormat {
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
    fn parameters(count: u16, params: &[EncodedParameter<'_>]) -> Result<(Self, usize), Error> {
        let first = params.first().map(|param| param.format);
        let mut mixed = false;
        // Each length prefix occupies four bytes, including for SQL NULL.
        let mut length = 4 * usize::from(count);
        for param in params {
            mixed |= Some(param.format) != first;
            length = length
                .checked_add(param.payload_len())
                .ok_or(Error::InvalidInput("PostgreSQL message is too large"))?;
        }
        let codes = match first {
            _ if mixed => Self::PerField(count),
            Some(PostgresFormat::Binary) => Self::AllBinary,
            _ => Self::DefaultText,
        };
        Ok((codes, length))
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
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
) -> Result<impl Iterator<Item = Part<'a>> + 'a, Error> {
    let count = parameter_count(params.len())?;
    let (param_formats, parameter_length) = FormatCodes::parameters(count, params)?;
    let (result_formats, result_column_formats): (_, &[_]) = match formats {
        PostgresFormats::Uniform(PostgresFormat::Text) => (FormatCodes::DefaultText, &[]),
        PostgresFormats::Uniform(PostgresFormat::Binary) => (FormatCodes::AllBinary, &[]),
        PostgresFormats::PerColumn(formats) => {
            let column_count = u16::try_from(formats.len())
                .map_err(|_| Error::InvalidInput("too many PostgreSQL result columns"))?;
            (FormatCodes::PerField(column_count), formats)
        }
    };

    let length = message_length([
        UNNAMED.len(),
        name.len(),
        param_formats.len(),
        2,
        parameter_length,
        result_formats.len(),
    ])?;
    let value_parts = params.iter().flat_map(|param| {
        let value = param.bytes(buffer);
        // The Bind message length above bounds each individual parameter length.
        let length = value.map_or(-1, |bytes| bytes.len() as i32);
        once(Part::inline(length.to_be_bytes())).chain(value.map(Part::Borrowed))
    });

    // The unnamed portal is a single NUL immediately after the Bind header.
    let [a, b, c, d] = length.to_be_bytes();
    Ok([Part::inline([b'B', a, b, c, d, 0]), Part::Borrowed(name)]
        .into_iter()
        .chain(param_formats.parts(params.iter().map(|param| param.format)))
        .chain(once(Part::inline(count.to_be_bytes())))
        .chain(value_parts)
        .chain(result_formats.parts(result_column_formats.iter().copied())))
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
    fn startup_encodes_optional_settings_and_rejects_nul_bytes() {
        let credentials = PostgresCredentials {
            user: "usr",
            database: "db",
            password: None,
        };
        let options = PostgresStartupOptions {
            options: Some("-c statement_timeout=5000"),
            application_name: Some("parking-payment"),
        };
        let message = wire_bytes(startup_with_options(credentials, options).unwrap());
        assert_eq!(message[..4], (message.len() as i32).to_be_bytes());
        assert_eq!(
            &message[4..],
            b"\0\x03\0\0user\0usr\0database\0db\0client_encoding\0UTF8\0options\0-c statement_timeout=5000\0application_name\0parking-payment\0\0"
        );

        for options in [
            PostgresStartupOptions {
                options: Some("-c x=a\0b"),
                ..options
            },
            PostgresStartupOptions {
                application_name: Some("a\0b"),
                ..options
            },
        ] {
            assert!(matches!(
                startup_with_options(credentials, options),
                Err(Error::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn extended_query_encodes_oids_mixed_formats_and_typed_nulls() {
        let params = [
            EncodedParameter::text(super::super::types::Numeric, Some("1.2")),
            EncodedParameter::binary(ParamType::Boolean, Some(b"\x01")),
            EncodedParameter::text(ParamType::Text, None),
            EncodedParameter::binary(ParamType::Blob, None),
        ];
        let formats = [
            PostgresFormat::Text,
            PostgresFormat::Binary,
            PostgresFormat::Text,
        ];
        let formats = PostgresFormats::PerColumn(&formats);
        let bytes = wire_bytes(query("select $1, $2, $3, $4", &params, &[], formats).unwrap());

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

        let mut buffer = Vec::new();
        let params = super::super::param::Parameters::new(&[&42_i16], None, &mut buffer).unwrap();
        let formats = PostgresFormat::Binary.into();
        let bytes = wire_bytes(execute(params.as_slice(), &buffer, formats).unwrap());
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
