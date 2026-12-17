#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Ident, Span, TokenStream as Tokens};
use quote::quote;
use syn::{DeriveInput, ItemStruct, parse_macro_input};

mod derive;
mod derive_enum;
mod input;
mod named;
mod query;
mod rename;

/// Generate a projection and async methods from schema-checked PostgreSQL statements.
///
/// Apply this attribute to a unit or empty braced struct without generic
/// parameters. Put it before derives that should see the generated fields.
/// The first argument of each generated method is a mutable `QueryExecutor`.
/// The remaining arguments follow the declaration in `queries(...)`.
///
/// # Declaration
///
/// Given a table `account(id bigint PRIMARY KEY, email text)`, this
/// declaration generates `Account<'row>` with `id: i64` and
/// `email: Option<&'row str>`. Both row queries must agree on column
/// names, order and compatible types. A column that may be NULL in any
/// projection becomes optional across the record.
///
/// ```text
/// #[rowframe_query::query_row(
///     schema = "db/schema.sql",
///     queries(
///         all = "SELECT id, email FROM account ORDER BY id",
///         by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1",
///         remove(id: i64) = "DELETE FROM account WHERE id = $1",
///     ),
/// )]
/// pub struct Account;
/// ```
///
/// # Inputs and binding
///
/// - The default input is `db/schema.sql`, falling back to `db/query-catalog.json`
///   when the DDL is absent. Choose one explicitly with `schema = "..."` or
///   `catalog = "..."`. Paths resolve relative to the consumer's `Cargo.toml`.
/// - Use a SQL literal, `file("path.sql")`, or `concat!(...)` of parts. Declare
///   reusable parts with `fragments(NAME = "...")`. Joining adds no spaces.
/// - Bind positional parameters as `$1`, `$2` in declaration order. For named
///   parameters pass one struct reference and use `:field` in the SQL. Repeated
///   names share a bind slot. A SQL cast can supply missing type information.
/// - Use aliases for computed columns. `types("app.state" => State)` registers a
///   codec for both input and output. `columns(state => State)` changes one
///   output. A mapped type may borrow with `State<'row>`.
///
/// # Results
///
/// The explicit modes `-> many`, `-> optional`, and `-> one` require
/// `scalar`. A record query uses its inferred bound or `-> batches`.
///
/// | Declaration | Behavior |
/// | --- | --- |
/// | No explicit mode | Optional for a proven upper bound of one row, otherwise many |
/// | `-> many` | Buffered `TypedResponse` with fallible, lazy `rows()` |
/// | `-> optional` | Zero or one result, rejecting a second row |
/// | `-> one` | Exactly one result, rejecting an empty or multi-row response |
/// | `-> batches` | Reader with a final `NonZeroU32` batch-size argument |
/// | Command without `RETURNING` | `ExecuteResult` with affected-row metadata |
///
/// A borrowed single result uses `SingleRow`. Keep the handle alive while
/// using `project()?`. An owned single result decodes immediately. Use
/// `owned` to request owned text, bytes, and JSON, or `scalar` for methods whose
/// queries each select one column. Row presence and SQL NULL are independent.
/// Scalar declarations cannot use `columns`, `required`, `omit_null`, `rename`
/// or `skip`.
///
/// With the runtime's `serde` feature, use `omit_null`, `rename`, and `skip`
/// to control serialized fields. These options leave the SQL projection intact.
///
/// # Diagnostics
///
/// Invalid SQL, unknown columns, inconsistent projections and unsupported
/// type mappings produce compile-time diagnostics. Server and binding errors
/// are reported when awaiting the method. Decoding can also fail later when
/// iterating or projecting. `required(field)` removes the outer nullable
/// wrapper and reports `Error::NullField` if SQL returns NULL.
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
///
/// Works on named, tuple and unit structs. Each field consumes exactly
/// one column. Field names do not participate in matching. A width mismatch
/// returns `Error::ColumnCount` before any field is decoded.
///
/// Use one unbounded lifetime for borrowed values. Additional generic
/// parameters, lifetime bounds and `where` clauses are unsupported.
/// Choose `Option<T>` to preserve a nullable value.
///
/// ```text
/// #[derive(rowframe_query::FromRow)]
/// struct Account<'row> {
///     id: i64,
///     email: Option<&'row str>,
/// }
/// ```
///
/// Use [`macro@query_row`] when SQL should determine the projection instead.
#[proc_macro_derive(FromRow)]
pub fn from_row(item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as DeriveInput);
    runtime(item.ident.span())
        .and_then(|runtime| derive::expand(&item, &runtime))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implement PostgreSQL codecs for a unit enum with UTF-8 labels.
///
/// Declare the type with `#[rowframe(name = "app.state")]` or use `"text"`
/// for a text-backed enum. Labels default to the variant names. Use
/// `#[rowframe(rename_all = "snake_case")]` for a case convention, and
/// `#[rowframe(rename = "specific label")]` on a variant to override it.
///
/// # Labels and errors
///
/// The enum must be nonempty and have no generics or data-bearing variants.
/// Labels must be distinct after renaming and cannot contain NUL. The derive
/// implements `ToSql` and `FromSql` and adds `as_sql_label()` and
/// `from_sql_label(&str)`. A label lookup returns `None` for unknown input.
/// Reading an unknown label from a SQL field returns `Error::DecodeField`.
///
/// ```text
/// #[derive(rowframe_query::PgEnum)]
/// #[rowframe(name = "app.state", rename_all = "snake_case")]
/// enum State {
///     InProgress,
///     #[rowframe(rename = "done")]
///     Complete,
/// }
/// ```
///
/// Register the type in [`macro@query_row`] with `types("app.state" => State)`.
/// The database must already contain the named enum and its labels.
#[proc_macro_derive(PgEnum, attributes(rowframe))]
pub fn pg_enum(item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as DeriveInput);
    runtime(item.ident.span())
        .and_then(|runtime| derive_enum::expand(&item, &runtime))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn runtime(span: Span) -> syn::Result<Tokens> {
    match crate_name("rowframe_query") {
        Ok(FoundCrate::Itself) => Ok(quote!(::rowframe_query)),
        Ok(FoundCrate::Name(name)) => {
            let name = Ident::new_raw(&name, Span::call_site());
            Ok(quote!(::#name))
        }
        Err(error) => Err(syn::Error::new(span, error)),
    }
}
