//! Compile-time SQL projections and row decoders for `rowframe-query`.

#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Ident, Span, TokenStream as Tokens};
use quote::quote;
use syn::{DeriveInput, ItemStruct, parse_macro_input};

mod derive;
mod derive_named;
mod input;
mod named;
mod query;

/// Generate a typed record and its query methods from PostgreSQL projections.
///
/// Methods inferred to return at most one row return an optional record or a
/// borrowing row handle. Use `owned` to generate `String` and `Vec<u8>` fields.
/// Register a custom PostgreSQL codec with `types("app.state" => State)`. The
/// mapping applies to projected fields and to named and positional bindings.
/// Use `State<'row>` for a mapped type that borrows from the result.
/// Use `catalog = "db/schema.json"` to analyze an imported catalog snapshot.
/// INSERT, UPDATE, and DELETE without
/// RETURNING generate methods that return PostgreSQL command metadata.
#[proc_macro_attribute]
pub fn query_row(attr: TokenStream, item: TokenStream) -> TokenStream {
    let options = parse_macro_input!(attr as input::QueryRow);
    let item = parse_macro_input!(item as ItemStruct);
    runtime(item.ident.span())
        .and_then(|runtime| query::expand(&options, &item, &runtime))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Decode a struct in its declared field order using `rowframe::FromSql`.
#[proc_macro_derive(FromRow)]
pub fn from_row(item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as DeriveInput);
    runtime(item.ident.span())
        .and_then(|runtime| derive::expand(&item, &runtime))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Decode a struct from SQLite result columns selected by name.
///
/// Use `#[rowframe(rename = "column")]` for an alias, `#[rowframe(flatten)]`
/// to decode a nested struct from the same row, and `#[rowframe(skip)]` to use
/// the field's default value. With `json` and `serde`, use `#[rowframe(json)]`
/// to deserialize a JSON text column into the field.
#[proc_macro_derive(FromNamedRow, attributes(rowframe))]
pub fn from_named_row(item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as DeriveInput);
    runtime(item.ident.span())
        .and_then(|runtime| derive_named::expand(&item, &runtime))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn runtime(span: Span) -> syn::Result<Tokens> {
    match crate_name("rowframe-query") {
        Ok(FoundCrate::Itself) => Ok(quote!(::rowframe_query)),
        Ok(FoundCrate::Name(name)) => {
            let name = Ident::new_raw(&name, Span::call_site());
            Ok(quote!(::#name))
        }
        Err(error) => Err(syn::Error::new(span, error)),
    }
}
