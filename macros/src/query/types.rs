use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use schema_conform::schema::{ColumnType, IntegerWidth};
use syn::{GenericArgument, Lifetime, PathArguments, PathSegment, Type, TypePath};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RustType {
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
    Uuid,
}

impl RustType {
    pub(super) fn from_column(ty: &ColumnType, owned: bool) -> Option<Self> {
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
            ColumnType::Uuid => Self::Uuid,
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
            Self::Uuid => "u128",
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
