use std::{borrow::Cow, collections::BTreeMap, fmt};

use proc_macro2::{Ident, Span, TokenStream};
use quote::{ToTokens, quote};
use schema_conform::{
    Schema,
    schema::{ColumnType, IntegerWidth},
};
use sqlparser::{
    ast::ObjectNamePart, dialect::PostgreSqlDialect, parser::Parser, tokenizer::Token,
};
use syn::{
    Error, GenericArgument, Lifetime, PathArguments, PathSegment, Result, Type, TypePath,
    visit_mut::VisitMut,
};

use crate::input::TypeMapping;

mod postgis;
pub(super) use postgis::EXTENSIONS;
use postgis::{Spatial, SpatialTypes};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum LegacyType {
    I16,
    I32,
    I64,
    F32,
    F64,
    Bool,
    Text,
    OwnedText,
    Bytes,
    OwnedBytes,
    U128,
}

impl LegacyType {
    fn from_column(ty: &ColumnType, owned: bool) -> Option<Self> {
        Some(match ty {
            ColumnType::Integer(IntegerWidth::Small) => Self::I16,
            ColumnType::Integer(IntegerWidth::Regular) => Self::I32,
            ColumnType::Integer(IntegerWidth::Big) => Self::I64,
            ColumnType::Boolean => Self::Bool,
            ColumnType::Real => Self::F32,
            ColumnType::Double => Self::F64,
            ColumnType::Text | ColumnType::Character(_) | ColumnType::Varchar(_) => {
                if owned {
                    Self::OwnedText
                } else {
                    Self::Text
                }
            }
            ColumnType::Bytes => {
                if owned {
                    Self::OwnedBytes
                } else {
                    Self::Bytes
                }
            }
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::Bool => "bool",
            Self::Text => "&str",
            Self::OwnedText => "String",
            Self::Bytes => "&[u8]",
            Self::OwnedBytes => "Vec<u8>",
            Self::U128 => "u128",
        }
    }

    pub(super) fn borrows(self) -> bool {
        matches!(self, Self::Text | Self::Bytes)
    }

    pub(super) fn tokens(self, row: &Lifetime) -> TokenStream {
        match self {
            Self::Text => quote!(&#row ::core::primitive::str),
            Self::OwnedText => quote!(::std::string::String),
            Self::Bytes => quote!(&#row [::core::primitive::u8]),
            Self::OwnedBytes => quote!(::std::vec::Vec<::core::primitive::u8>),
            primitive => {
                let name = Ident::new(primitive.name(), Span::mixed_site());
                quote!(::core::primitive::#name)
            }
        }
    }
}

pub(super) struct Mappings<'a> {
    explicit: BTreeMap<String, Mapping<'a>>,
    spatial: SpatialTypes,
}

struct Mapping<'a> {
    rust: &'a Type,
    external: bool,
}

impl<'a> Mappings<'a> {
    pub(super) fn new(mappings: impl IntoIterator<Item = &'a TypeMapping>) -> Result<Self> {
        let mut types = BTreeMap::new();
        for mapping in mappings {
            let raw = mapping.sql.value();
            let (name, external) = match ColumnType::parse_postgres_builtin(&raw) {
                Some(ty) => (postgres_name(&ty).into_owned(), false),
                None => {
                    let name = Schema::canonical_postgres_custom_type_name(&raw)
                        .map_err(|error| Error::new(mapping.sql.span(), error))?;
                    let external = !name.starts_with("pg_catalog.");
                    (name, external)
                }
            };
            let codec = Mapping {
                rust: &mapping.rust,
                external,
            };
            if types.insert(name, codec).is_some() {
                return Err(Error::new(
                    mapping.sql.span(),
                    "duplicate PostgreSQL type in `types(...)`",
                ));
            }
        }
        Ok(Self {
            explicit: types,
            spatial: SpatialTypes::default(),
        })
    }

    pub(super) fn external(&self) -> Vec<&str> {
        self.explicit
            .iter()
            .filter_map(|(name, mapping)| mapping.external.then_some(name.as_str()))
            .collect()
    }

    pub(super) fn read_extensions(&mut self, schema: &Schema) {
        self.spatial = SpatialTypes::from_schema(schema);
    }

    pub(super) fn needs_text(&self, ty: &ColumnType) -> std::result::Result<bool, TypeError> {
        if let ColumnType::Array(element) = ty
            && self.spatial.get(element).is_some_and(Spatial::text_result)
        {
            return Err(TypeError::SpatialTextArray);
        }
        Ok(self.spatial.get(ty).is_some_and(Spatial::text_result))
    }

    fn get(&self, ty: &ColumnType) -> Option<&'a Type> {
        if self.explicit.is_empty() {
            return None;
        }
        let name = postgres_name(ty);
        self.explicit
            .get(name.as_ref())
            .or_else(|| {
                // Query expressions can use PostgreSQL-specific catalog types such as `name`.
                if matches!(ty, ColumnType::PostgresSpecific(_)) && !name.contains('.') {
                    self.explicit.get(&format!("pg_catalog.{name}"))
                } else {
                    None
                }
            })
            .map(|mapping| mapping.rust)
    }

    fn hint(&self, rust: &Type) -> Option<ColumnType> {
        let rust = unwrapped_type(rust);
        let mut matching = self
            .explicit
            .iter()
            .filter(|(_, mapping)| unwrapped_type(mapping.rust) == rust);
        let (name, _) = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        Some(
            ColumnType::parse_postgres_builtin(name)
                .unwrap_or_else(|| ColumnType::PostgresSpecific(name.clone())),
        )
    }
}

#[derive(Eq, PartialEq)]
pub(super) enum RustType<'a> {
    Legacy(LegacyType),
    Native(Native),
    Json { owned: bool },
    Spatial(Spatial, bool),
    Array(Box<RustType<'a>>),
    Mapped(&'a Type),
}

impl<'a> RustType<'a> {
    pub(super) fn output(
        ty: &ColumnType,
        owned: bool,
        mappings: &Mappings<'a>,
    ) -> std::result::Result<Self, TypeError> {
        if let Some(mapped) = mappings.get(ty) {
            return Ok(Self::Mapped(mapped));
        }
        if let Some(legacy) = LegacyType::from_column(ty, owned) {
            return Ok(Self::Legacy(legacy));
        }
        Self::builtin_codec(ty, owned, mappings)
    }

    pub(super) fn codec(
        ty: &ColumnType,
        mappings: &Mappings<'a>,
    ) -> std::result::Result<Self, TypeError> {
        if let Some(mapped) = mappings.get(ty) {
            return Ok(Self::Mapped(mapped));
        }
        Self::builtin_codec(ty, false, mappings)
    }

    fn builtin_codec(
        ty: &ColumnType,
        owned: bool,
        mappings: &Mappings<'a>,
    ) -> std::result::Result<Self, TypeError> {
        if let Some(spatial) = mappings.spatial.get(ty) {
            if let Some(feature) = spatial.feature() {
                return Err(TypeError::Feature(feature));
            }
            return Ok(Self::Spatial(spatial, owned));
        }
        match ty {
            ColumnType::Uuid if cfg!(feature = "uuid") => Ok(Self::Native(Native::Uuid)),
            ColumnType::Uuid => Ok(Self::Legacy(LegacyType::U128)),
            ColumnType::Array(element) => Self::array(element, owned, mappings),
            ColumnType::Json { .. } if cfg!(feature = "json") => Ok(Self::Json { owned }),
            ColumnType::Json { .. } => Err(TypeError::Feature("json")),
            _ => Native::from_column(ty).map(Self::Native),
        }
    }

    fn array(
        element: &ColumnType,
        owned: bool,
        mappings: &Mappings<'a>,
    ) -> std::result::Result<Self, TypeError> {
        if !cfg!(feature = "postgres-array") {
            return Err(TypeError::Feature("postgres-array"));
        }
        let spatial = mappings.spatial.get(element);
        if builtin(element).is_none() && mappings.get(element).is_none() && spatial.is_none() {
            return Err(TypeError::Unsupported);
        }
        let borrowable = spatial.is_some() || matches!(element, ColumnType::Json { .. });
        let element = Self::output(element, owned || !borrowable, mappings)?;
        Ok(Self::Array(Box::new(element)))
    }

    pub(super) fn metadata(&self, source: &ColumnType) -> Option<String> {
        matches!(
            self,
            Self::Mapped(_) | Self::Array(_) | Self::Json { .. } | Self::Spatial(..)
        )
        .then(|| postgres_name(source).into_owned())
    }

    pub(super) fn name(&self) -> String {
        match self {
            Self::Legacy(ty) => ty.name().into(),
            Self::Native(ty) => ty.name().into(),
            Self::Json { owned: false } => "&JsonRawValue".into(),
            Self::Json { owned: true } => "Box<JsonRawValue>".into(),
            Self::Spatial(ty, owned) => ty.name(*owned).into(),
            Self::Array(element) => format!("PgArray<Option<{}>>", element.name()),
            Self::Mapped(ty) => ty.to_token_stream().to_string(),
        }
    }

    pub(super) fn borrows(&self) -> bool {
        match self {
            Self::Legacy(ty) => ty.borrows(),
            Self::Mapped(ty) => mapped_type(ty, &Lifetime::new("'_", Span::mixed_site())).1,
            Self::Array(element) => element.borrows(),
            Self::Native(_) => false,
            Self::Json { owned } => !owned,
            Self::Spatial(ty, owned) => ty.borrows(*owned),
        }
    }

    pub(super) fn tokens(&self, row: &Lifetime, runtime: &TokenStream) -> TokenStream {
        match self {
            Self::Legacy(ty) => ty.tokens(row),
            Self::Native(ty) => ty.tokens(runtime),
            Self::Json { owned: false } => quote!(&#row #runtime::rowframe::codec::JsonRawValue),
            Self::Json { owned: true } => {
                quote!(::std::boxed::Box<#runtime::rowframe::codec::JsonRawValue>)
            }
            Self::Spatial(ty, owned) => ty.tokens(*owned, row, runtime),
            Self::Mapped(ty) => mapped_type(ty, row).0.into_token_stream(),
            Self::Array(element) => {
                let element = element.tokens(row, runtime);
                quote!(#runtime::rowframe::postgres::PgArray<::core::option::Option<#element>>)
            }
        }
    }

    pub(super) fn parameter_marker(&self, runtime: &TokenStream) -> Option<TokenStream> {
        match self {
            Self::Native(Native::DateTime) => Some(quote!(#runtime::__private::TimestampTz)),
            Self::Array(element) if matches!(**element, Self::Native(Native::DateTime)) => {
                Some(quote!(#runtime::__private::TimestampTzArray))
            }
            Self::Json { .. } => Some(quote!(#runtime::__private::Json)),
            Self::Array(element) if matches!(**element, Self::Json { .. }) => {
                Some(quote!(#runtime::__private::JsonArray))
            }
            _ => None,
        }
    }

    pub(super) fn spatial_parameter(
        &self,
        runtime: &TokenStream,
    ) -> std::result::Result<Option<TokenStream>, TypeError> {
        let (spatial, array) = match self {
            Self::Spatial(spatial, _) => (*spatial, false),
            Self::Array(element) => match element.as_ref() {
                Self::Spatial(spatial, _) => (*spatial, true),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        if !spatial.bindable() || (array && !spatial.binary_parameter()) {
            return Err(TypeError::Unsupported);
        }
        let name = Ident::new(spatial.name(true), Span::mixed_site());
        let family = quote!(#runtime::__private::spatial::#name);
        Ok(Some(if array {
            quote!(#runtime::__private::spatial::Array<#family>)
        } else {
            family
        }))
    }
}

fn mapped_type(ty: &Type, row: &Lifetime) -> (Type, bool) {
    struct RowLifetime<'a> {
        row: &'a Lifetime,
        borrows: bool,
    }

    impl VisitMut for RowLifetime<'_> {
        fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
            if lifetime.ident == "row" || lifetime.ident == "_" {
                self.borrows = true;
                *lifetime = self.row.clone();
            }
        }

        fn visit_type_reference_mut(&mut self, reference: &mut syn::TypeReference) {
            if reference.lifetime.is_none() {
                self.borrows = true;
                reference.lifetime = Some(self.row.clone());
            }
            syn::visit_mut::visit_type_reference_mut(self, reference);
        }
    }

    let mut ty = ty.clone();
    let mut lifetimes = RowLifetime {
        row,
        borrows: false,
    };
    lifetimes.visit_type_mut(&mut ty);
    (ty, lifetimes.borrows)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Native {
    Uuid,
    NaiveDate,
    NaiveTime,
    NaiveDateTime,
    DateTime,
    Decimal,
    PgInterval,
}

impl Native {
    fn from_column(ty: &ColumnType) -> std::result::Result<Self, TypeError> {
        let (codec, feature, enabled) = match ty {
            ColumnType::Date => (Self::NaiveDate, "chrono", cfg!(feature = "chrono")),
            ColumnType::Time {
                with_time_zone: false,
                ..
            } => (Self::NaiveTime, "chrono", cfg!(feature = "chrono")),
            ColumnType::Timestamp { with_time_zone, .. } => (
                if *with_time_zone {
                    Self::DateTime
                } else {
                    Self::NaiveDateTime
                },
                "chrono",
                cfg!(feature = "chrono"),
            ),
            ColumnType::Decimal { .. } => (Self::Decimal, "decimal", cfg!(feature = "decimal")),
            ColumnType::PostgresSpecific(name) if name == "interval" => (
                Self::PgInterval,
                "postgres-interval",
                cfg!(feature = "postgres-interval"),
            ),
            _ => return Err(TypeError::Unsupported),
        };
        if enabled {
            Ok(codec)
        } else {
            Err(TypeError::Feature(feature))
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Uuid => "Uuid",
            Self::NaiveDate => "NaiveDate",
            Self::NaiveTime => "NaiveTime",
            Self::NaiveDateTime => "NaiveDateTime",
            Self::DateTime => "DateTime<Utc>",
            Self::Decimal => "Decimal",
            Self::PgInterval => "PgInterval",
        }
    }

    fn tokens(self, runtime: &TokenStream) -> TokenStream {
        let codec = quote!(#runtime::rowframe::codec);
        if self == Self::DateTime {
            return quote!(#codec::DateTime<#codec::Utc>);
        }
        if self == Self::PgInterval {
            return quote!(#runtime::rowframe::postgres::PgInterval);
        }
        let ty = Ident::new(self.name(), Span::mixed_site());
        quote!(#codec::#ty)
    }
}

pub(super) enum TypeError {
    Unsupported,
    Feature(&'static str),
    SpatialTextArray,
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                f.write_str("add a codec with `types(...)` or cast it to a supported SQL type")
            }
            Self::Feature(feature) => write!(
                f,
                "enable the rowframe_query `{feature}` feature or add a codec with `types(...)`"
            ),
            Self::SpatialTextArray => f.write_str(
                "this PostGIS array requires text wire format; project the individual elements or cast the array to a supported type",
            ),
        }
    }
}

fn builtin(ty: &ColumnType) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match ty {
        ColumnType::Integer(IntegerWidth::Small) => ("smallint", "SmallInt", "SmallIntArray"),
        ColumnType::Integer(IntegerWidth::Regular) => ("integer", "Integer", "IntegerArray"),
        ColumnType::Integer(IntegerWidth::Big) => ("bigint", "BigInt", "BigIntArray"),
        ColumnType::Boolean => ("boolean", "Boolean", "BooleanArray"),
        ColumnType::Real => ("real", "Real", "RealArray"),
        ColumnType::Double => (
            "double precision",
            "DoublePrecision",
            "DoublePrecisionArray",
        ),
        ColumnType::Decimal { .. } => ("numeric", "Numeric", "NumericArray"),
        ColumnType::Text => ("text", "Text", "TextArray"),
        ColumnType::Character(_) => ("character", "BpChar", "BpCharArray"),
        ColumnType::Varchar(_) => ("character varying", "VarChar", "VarCharArray"),
        ColumnType::Bytes => ("bytea", "Bytea", "ByteaArray"),
        ColumnType::Date => ("date", "Date", "DateArray"),
        ColumnType::Time {
            with_time_zone: false,
            ..
        } => ("time without time zone", "Time", "TimeArray"),
        ColumnType::Time {
            with_time_zone: true,
            ..
        } => ("time with time zone", "TimeTz", "TimeTzArray"),
        ColumnType::Timestamp {
            with_time_zone: false,
            ..
        } => ("timestamp without time zone", "Timestamp", "TimestampArray"),
        ColumnType::Timestamp {
            with_time_zone: true,
            ..
        } => (
            "timestamp with time zone",
            "TimestampTz",
            "TimestampTzArray",
        ),
        ColumnType::Uuid => ("uuid", "Uuid", "UuidArray"),
        ColumnType::Json { binary: false } => ("json", "Json", "JsonArray"),
        ColumnType::Json { binary: true } => ("jsonb", "Jsonb", "JsonbArray"),
        ColumnType::PostgresSpecific(_) => match ty.postgres_base_type_name()? {
            "interval" => ("interval", "Interval", "IntervalArray"),
            "bit" => ("bit", "Bit", "BitArray"),
            "bit varying" => ("bit varying", "VarBit", "VarBitArray"),
            "inet" => ("inet", "Inet", "InetArray"),
            "cidr" => ("cidr", "Cidr", "CidrArray"),
            "macaddr" => ("macaddr", "MacAddr", "MacAddrArray"),
            "macaddr8" => ("macaddr8", "MacAddr8", "MacAddr8Array"),
            "money" => ("money", "Money", "MoneyArray"),
            "xml" => ("xml", "Xml", "XmlArray"),
            "point" => ("point", "Point", "PointArray"),
            "line" => ("line", "Line", "LineArray"),
            "lseg" => ("lseg", "LineSegment", "LineSegmentArray"),
            "box" => ("box", "Box", "BoxArray"),
            "path" => ("path", "Path", "PathArray"),
            "polygon" => ("polygon", "Polygon", "PolygonArray"),
            "circle" => ("circle", "Circle", "CircleArray"),
            "tsvector" => ("tsvector", "TsVector", "TsVectorArray"),
            "tsquery" => ("tsquery", "TsQuery", "TsQueryArray"),
            "name" => ("name", "Name", "NameArray"),
            _ => return None,
        },
        _ => return None,
    })
}

fn postgres_name(ty: &ColumnType) -> Cow<'_, str> {
    match ty {
        ColumnType::PostgresSpecific(name) => {
            Cow::Borrowed(ty.postgres_base_type_name().unwrap_or(name))
        }
        ColumnType::Array(element) => Cow::Owned(format!("{}[]", postgres_name(element))),
        builtin_type => Cow::Borrowed(builtin(builtin_type).expect("known PostgreSQL type").0),
    }
}

pub(super) enum ParameterType {
    Builtin(Ident),
    Named {
        schema: String,
        name: String,
        array: bool,
    },
}

pub(super) fn parameter_type(ty: &ColumnType) -> Option<ParameterType> {
    let (element, is_array) = match ty {
        ColumnType::Array(element) => (element.as_ref(), true),
        ty => (ty, false),
    };
    if let Some((_, scalar, array)) = builtin(element) {
        let constant = Ident::new(if is_array { array } else { scalar }, Span::mixed_site());
        return Some(ParameterType::Builtin(constant));
    }
    if !matches!(element, ColumnType::PostgresSpecific(_)) {
        return None;
    }
    let (schema, name) = postgres_namespace(&postgres_name(element))?;
    if is_array && !cfg!(feature = "postgres-array") {
        return None;
    }
    Some(ParameterType::Named {
        schema,
        name,
        array: is_array,
    })
}

fn postgres_namespace(name: &str) -> Option<(String, String)> {
    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(name).ok()?;
    let parsed = parser.parse_object_name(false).ok()?;
    if parser.peek_token().token != Token::EOF {
        return None;
    }
    match parsed.0.as_slice() {
        [ObjectNamePart::Identifier(name)] => Some(("pg_catalog".into(), name.value.clone())),
        [
            ObjectNamePart::Identifier(schema),
            ObjectNamePart::Identifier(name),
        ] => Some((schema.value.clone(), name.value.clone())),
        _ => None,
    }
}

pub(super) fn postgres_param_type(ty: &Type) -> Option<ColumnType> {
    match ty {
        Type::Path(path) => postgres_path_type(path),
        Type::Reference(reference) if reference.mutability.is_none() => match &*reference.elem {
            Type::Path(path) if primitive(path, "str") => Some(ColumnType::Text),
            Type::Slice(slice) if is_byte(&slice.elem) => Some(ColumnType::Bytes),
            ty => postgres_param_type(ty),
        },
        Type::Array(array) if is_byte(&array.elem) => Some(ColumnType::Bytes),
        Type::Paren(paren) => postgres_param_type(&paren.elem),
        Type::Group(group) => postgres_param_type(&group.elem),
        _ => None,
    }
}

pub(super) fn positional_codec_hint(ty: &Type, mappings: &Mappings<'_>) -> Option<ColumnType> {
    if let Some(mapped) = mappings.hint(ty) {
        return Some(mapped);
    }
    if let Type::Reference(reference) = ty
        && let Type::Slice(slice) = &*reference.elem
        && !is_byte(&slice.elem)
    {
        let element = postgres_param_type(&slice.elem)
            .or_else(|| positional_codec_hint(&slice.elem, mappings))?;
        return Some(ColumnType::Array(Box::new(element)));
    }
    let Type::Path(path) = unwrapped_type(ty) else {
        return None;
    };
    let last = path.path.segments.last()?;
    let base = match last.ident.to_string().as_str() {
        "u128" | "Uuid" => "uuid",
        "NaiveDate" => "date",
        "NaiveTime" => "time without time zone",
        "NaiveDateTime" => "timestamp without time zone",
        "DateTime" => "timestamp with time zone",
        "Decimal" => "numeric",
        "JsonValue" | "Value" | "JsonRawValue" | "RawValue" => "jsonb",
        "Box" if standard_path(path, "alloc", "boxed") => {
            let Type::Path(inner) = type_argument(last)? else {
                return None;
            };
            let name = &inner.path.segments.last()?.ident;
            if name != "RawValue" && name != "JsonRawValue" {
                return None;
            }
            "jsonb"
        }
        "PgInterval" => "interval",
        "PgArray" => {
            let element = type_argument(last)?;
            let ty = postgres_param_type(element)
                .or_else(|| positional_codec_hint(element, mappings))?;
            return Some(ColumnType::Array(Box::new(ty)));
        }
        name => return mappings.spatial.rust_hint(name),
    };
    ColumnType::parse_postgres_builtin(base)
}

fn unwrapped_type(ty: &Type) -> &Type {
    match ty {
        Type::Path(path) if standard_path(path, "core", "option") => {
            let Some(option) = path
                .path
                .segments
                .last()
                .filter(|segment| segment.ident == "Option")
            else {
                return ty;
            };
            type_argument(option).map_or(ty, unwrapped_type)
        }
        Type::Reference(reference) if reference.mutability.is_none() => {
            unwrapped_type(&reference.elem)
        }
        Type::Paren(paren) => unwrapped_type(&paren.elem),
        Type::Group(group) => unwrapped_type(&group.elem),
        _ => ty,
    }
}

pub(super) fn named_param_type(ty: &ColumnType) -> Option<(ColumnType, Ident)> {
    use ColumnType::{Boolean, Bytes, Double, Integer, Real, Text, Varchar};
    use IntegerWidth::{Big, Regular, Small};

    let (ty, marker) = match ty {
        Boolean => (Boolean, "Boolean"),
        Integer(Small) => (Integer(Small), "SmallInt"),
        Integer(Regular) => (Integer(Regular), "Integer"),
        Integer(Big) => (Integer(Big), "BigInt"),
        Real => (Real, "Real"),
        Double => (Double, "DoublePrecision"),
        // VARCHAR and text can interchange without changing the wire bytes.
        // Character (bpchar) has different semantics for trailing spaces.
        Text | Varchar(_) => (Text, "Text"),
        Bytes => (Bytes, "Bytes"),
        _ => return None,
    };
    Some((ty, Ident::new(marker, Span::mixed_site())))
}

fn postgres_path_type(ty: &TypePath) -> Option<ColumnType> {
    let last = ty.path.segments.last()?;
    let name = last.ident.to_string();
    match name.as_str() {
        "Option" if standard_path(ty, "core", "option") => {
            postgres_param_type(type_argument(last)?)
        }
        "String" if standard_path(ty, "alloc", "string") && last.arguments.is_empty() => {
            Some(ColumnType::Text)
        }
        "Vec" if standard_path(ty, "alloc", "vec") && is_byte(type_argument(last)?) => {
            Some(ColumnType::Bytes)
        }
        _ if primitive(ty, &name) => Some(match name.as_str() {
            "i16" => ColumnType::Integer(IntegerWidth::Small),
            "i32" => ColumnType::Integer(IntegerWidth::Regular),
            "i64" => ColumnType::Integer(IntegerWidth::Big),
            "f32" => ColumnType::Real,
            "f64" => ColumnType::Double,
            "bool" => ColumnType::Boolean,
            _ => return None,
        }),
        _ => None,
    }
}

fn primitive(path: &TypePath, name: &str) -> bool {
    standard_path(path, "core", "primitive")
        && path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == name && segment.arguments.is_empty())
}

fn standard_path(ty: &TypePath, alternate: &str, module: &str) -> bool {
    if ty.qself.is_some() {
        return false;
    }
    let path = &ty.path;
    match path.segments.len() {
        1 => path.leading_colon.is_none(),
        3 => {
            let prefix = &path.segments[0];
            let middle = &path.segments[1];
            (prefix.ident == "std" || prefix.ident == alternate)
                && middle.ident == module
                && prefix.arguments.is_empty()
                && middle.arguments.is_empty()
        }
        _ => false,
    }
}

fn type_argument(segment: &PathSegment) -> Option<&Type> {
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    match (arguments.args.len(), arguments.args.first()) {
        (1, Some(GenericArgument::Type(ty))) => Some(ty),
        _ => None,
    }
}

fn is_byte(ty: &Type) -> bool {
    matches!(ty, Type::Path(path) if primitive(path, "u8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn mapped_builtins_use_wire_constants_and_preserve_qualified_custom_types() {
        for (sql, expected) in [
            ("pg_catalog.inet", "Inet"),
            ("varbit(32)", "VarBit"),
            ("bit(12)[]", "BitArray"),
            ("lseg[]", "LineSegmentArray"),
            ("tsvector", "TsVector"),
        ] {
            let ty = ColumnType::parse_postgres_builtin(sql).unwrap();
            assert!(
                matches!(parameter_type(&ty), Some(ParameterType::Builtin(name)) if name == expected)
            );
        }
        let custom = ColumnType::PostgresSpecific("app.inet".into());
        assert!(
            matches!(parameter_type(&custom), Some(ParameterType::Named { schema, name, .. })
            if schema == "app" && name == "inet")
        );
    }

    #[test]
    fn normalizes_mapping_names_and_resolves_quoted_custom_parameters() {
        let input: [TypeMapping; 2] = [
            parse_quote!("UUID" => Uuid),
            parse_quote!(r#""Sales.Team"."Booking.State""# => BookingState),
        ];
        let mappings = Mappings::new(&input).unwrap();
        assert_eq!(mappings.external(), [r#""Sales.Team"."Booking.State""#]);
        assert!(mappings.get(&ColumnType::Uuid) == Some(&input[0].rust));
        let name = mappings.external()[0];
        assert_eq!(
            postgres_namespace(name),
            Some(("Sales.Team".into(), "Booking.State".into())),
        );
        let ty = ColumnType::PostgresSpecific(name.to_owned());
        assert!(mappings.get(&ty) == Some(&input[1].rust));
    }

    #[test]
    fn rejects_duplicate_type_aliases() {
        let input: [TypeMapping; 2] = [
            parse_quote!("pg_catalog.int4" => PgInt),
            parse_quote!("INTEGER" => RustInt),
        ];
        assert!(Mappings::new(&input).is_err());
    }

    #[test]
    fn explicit_external_types_without_extension_membership_keep_their_codecs() {
        let mapping: TypeMapping = parse_quote!("public.box2d" => MyBox);
        let mut mappings = Mappings::new([&mapping]).unwrap();
        let sql = "CREATE TABLE example (bounds public.box2d)";
        let ty = ColumnType::PostgresSpecific("public.box2d".into());

        let schema =
            Schema::parse_postgres_for_queries(sql, &mappings.external(), EXTENSIONS).unwrap();
        mappings.read_extensions(&schema);
        assert!(matches!(
            RustType::output(&ty, false, &mappings),
            Ok(RustType::Mapped(_))
        ));
        assert!(matches!(mappings.needs_text(&ty), Ok(false)));

        let sql = format!("CREATE EXTENSION postgis; {sql}");
        let schema =
            Schema::parse_postgres_for_queries(&sql, &mappings.external(), EXTENSIONS).unwrap();
        mappings.read_extensions(&schema);
        assert!(matches!(
            RustType::output(&ty, false, &mappings),
            Ok(RustType::Mapped(_))
        ));
        assert!(matches!(mappings.needs_text(&ty), Ok(true)));
    }

    #[test]
    fn catalog_types_need_extension_membership_for_automatic_spatial_codecs() {
        let catalog = r#"{
            "version": 1, "namespaces": ["public"], "relations": [],
            "types": [
                {"schema": "public", "name": "geometry", "enum_labels": null},
                {"schema": "spatial", "name": "geometry", "enum_labels": null, "extension": "postgis"}
            ]
        }"#;
        let schema = Schema::from_postgres_catalog(catalog).unwrap();
        let mut mappings = Mappings::new([]).unwrap();
        mappings.read_extensions(&schema);
        assert!(
            mappings
                .spatial
                .get(&ColumnType::PostgresSpecific("public.geometry".into()))
                .is_none()
        );
        assert!(
            mappings
                .spatial
                .get(&ColumnType::PostgresSpecific(
                    "spatial.geometry(point,4326)".into()
                ))
                .is_some()
        );
    }

    #[test]
    fn mapped_types_can_borrow_from_the_row() {
        let row = parse_quote!('__rowframe_row);
        for (input, expected, borrows) in [
            (
                parse_quote!(Label<'row>),
                parse_quote!(Label<'__rowframe_row>),
                true,
            ),
            (
                parse_quote!(&Label),
                parse_quote!(&'__rowframe_row Label),
                true,
            ),
            (
                parse_quote!(Label<'static>),
                parse_quote!(Label<'static>),
                false,
            ),
        ] {
            assert!(mapped_type(&input, &row) == (expected, borrows));
        }
    }
}
