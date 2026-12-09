use std::collections::BTreeSet;

use proc_macro2::TokenStream;
use quote::quote;
use schema_conform::{Schema, schema::ColumnType};
use syn::{Data, DeriveInput, Error, Fields, LitStr, Result, Variant, ext::IdentExt};

use crate::{input::set_once, rename::RenameCase};

pub(crate) fn expand(item: &DeriveInput, runtime: &TokenStream) -> Result<TokenStream> {
    let Data::Enum(data) = &item.data else {
        return Err(Error::new(item.ident.span(), "PgEnum requires an enum"));
    };
    if !item.generics.params.is_empty() || item.generics.where_clause.is_some() {
        return Err(Error::new_spanned(
            &item.generics,
            "PgEnum requires an enum without generic parameters",
        ));
    }
    if data.variants.is_empty() {
        return Err(Error::new(
            item.ident.span(),
            "PgEnum requires at least one variant",
        ));
    }

    let (postgres_name, case) = enum_options(item)?;
    let type_name = postgres_name.value();
    let label_type = match ColumnType::parse_postgres_builtin(&type_name) {
        Some(ColumnType::Text) => "text".to_owned(),
        Some(_) => {
            return Err(Error::new(
                postgres_name.span(),
                "PgEnum requires a PostgreSQL enum type name or `text`",
            ));
        }
        None => Schema::canonical_postgres_custom_type_name(&type_name)
            .map_err(|error| Error::new(postgres_name.span(), error))?,
    };

    let mut seen = BTreeSet::new();
    let labels = data
        .variants
        .iter()
        .map(|variant| {
            let label = variant_label(variant, case)?;
            let value = label.value();
            if value.contains('\0') {
                return Err(Error::new(
                    label.span(),
                    "PostgreSQL labels cannot contain NUL bytes",
                ));
            }
            if !seen.insert(value) {
                return Err(Error::new(
                    label.span(),
                    format!("duplicate PostgreSQL label {:?}", label.value()),
                ));
            }
            Ok(label)
        })
        .collect::<Result<Vec<_>>>()?;
    let name = &item.ident;
    let variants = data.variants.iter().map(|variant| &variant.ident);
    let encode_variants = variants.clone();
    let rowframe = quote!(#runtime::rowframe);
    let postgres = quote!(#rowframe::postgres);
    let parameter_type = if label_type == "text" {
        quote!(#postgres::ParamType::Text)
    } else {
        quote!(#postgres::ParamType::Infer)
    };
    let text_type = [
        "text",
        "character varying",
        "varchar",
        "character",
        "bpchar",
        "name",
    ];
    let accepted_types = text_type
        .into_iter()
        .chain((label_type != "text").then_some(label_type.as_str()));

    Ok(quote! {
        impl #name {
            /// The PostgreSQL label for this value.
            pub const fn as_sql_label(&self) -> &'static ::core::primitive::str {
                match self {
                    #(Self::#encode_variants => #labels,)*
                }
            }

            /// Look up the enum variant for a PostgreSQL label.
            pub fn from_sql_label(label: &::core::primitive::str) -> ::core::option::Option<Self> {
                match label {
                    #(#labels => ::core::option::Option::Some(Self::#variants),)*
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl<'row> #rowframe::FromSql<'row> for #name {
            fn from_sql(field: #rowframe::Field<'row>) -> ::core::result::Result<Self, #rowframe::Error> {
                let label = <&::core::primitive::str as #rowframe::FromSql<'row>>::from_sql(field)?;
                Self::from_sql_label(label).ok_or(#rowframe::Error::DecodeField {
                    target: ::core::stringify!(#name),
                })
            }

            fn from_sql_typed(
                field: #rowframe::Field<'row>,
                postgres_type: &::core::primitive::str,
            ) -> ::core::result::Result<Self, #rowframe::Error> {
                if ::core::matches!(postgres_type, #(#accepted_types)|*) {
                    <Self as #rowframe::FromSql<'row>>::from_sql(field)
                } else {
                    ::core::result::Result::Err(#rowframe::Error::DecodeField {
                        target: ::core::stringify!(#name),
                    })
                }
            }
        }

        impl #postgres::ToSql for #name {
            fn encode<'value>(
                &'value self,
                _: &mut #postgres::ParameterBuffer<'_>,
            ) -> ::core::result::Result<#postgres::EncodedParameter<'value>, #rowframe::Error> {
                ::core::result::Result::Ok(#postgres::EncodedParameter::binary(
                    <Self as #postgres::ToSql>::sql_type(),
                    ::core::option::Option::Some(self.as_sql_label().as_bytes()),
                ))
            }

            fn sql_type() -> #postgres::ParamType {
                #parameter_type
            }
        }
    })
}

fn enum_options(item: &DeriveInput) -> Result<(LitStr, Option<RenameCase>)> {
    let mut name = None;
    let mut case = None;
    for attr in item
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("rowframe"))
    {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let value: LitStr = meta.value()?.parse()?;
                let span = value.span();
                set_once(&mut name, value, span, "name")
            } else if meta.path.is_ident("rename_all") {
                let value: LitStr = meta.value()?.parse()?;
                let style = value.value();
                let rename = RenameCase::parse(&style).ok_or_else(|| {
                    Error::new(
                        value.span(),
                        format!("unknown PostgreSQL enum rename style {style:?}"),
                    )
                })?;
                set_once(&mut case, rename, value.span(), "rename_all")
            } else {
                Err(meta.error("expected `name` or `rename_all`"))
            }
        })?;
    }
    let name = name.ok_or_else(|| {
        Error::new(
            item.ident.span(),
            "PgEnum requires `#[rowframe(name = \"schema.enum_type\")]`",
        )
    })?;
    Ok((name, case))
}

fn variant_label(variant: &Variant, case: Option<RenameCase>) -> Result<LitStr> {
    if !matches!(variant.fields, Fields::Unit) {
        return Err(Error::new_spanned(variant, "PgEnum requires unit variants"));
    }
    let mut rename = None;
    for attr in variant
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("rowframe"))
    {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("rename") {
                return Err(meta.error("expected `rename`"));
            }
            let value: LitStr = meta.value()?.parse()?;
            let span = value.span();
            set_once(&mut rename, value, span, "rename")
        })?;
    }
    Ok(rename.unwrap_or_else(|| {
        let name = variant.ident.unraw().to_string();
        let label = match case {
            Some(case) => case.variant(&name),
            None => name,
        };
        LitStr::new(&label, variant.ident.span())
    }))
}
