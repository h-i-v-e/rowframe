use std::{fs, path::Path};

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{
    Error, Ident, LitStr, Result, Token, Type, parenthesized,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
};

mod serde;
use serde::SerdeOptions;

mod kw {
    syn::custom_keyword!(catalog);
    syn::custom_keyword!(dialect);
    syn::custom_keyword!(file);
    syn::custom_keyword!(omit_null);
    syn::custom_keyword!(owned);
    syn::custom_keyword!(queries);
    syn::custom_keyword!(rename);
    syn::custom_keyword!(schema);
    syn::custom_keyword!(sqlite_queries);
    syn::custom_keyword!(types);
}

pub(crate) struct QueryRow {
    pub schema: SchemaSource,
    pub owned: bool,
    pub queries: Punctuated<Query, Token![,]>,
    #[cfg(feature = "sqlite-test")]
    pub sqlite_queries: Punctuated<SqliteQuery, Token![,]>,
    pub types: Punctuated<TypeMapping, Token![,]>,
    pub(crate) serde: SerdeOptions,
}

pub(crate) enum SchemaSource {
    Sql(LitStr),
    Catalog(LitStr),
}

impl SchemaSource {
    pub fn load(&self, root: &Path) -> Result<LoadedSql<'_>> {
        match self {
            Self::Sql(path) => LoadedSql::file(path, root, "SQL"),
            Self::Catalog(path) => LoadedSql::file(path, root, "PostgreSQL catalog"),
        }
    }
}

impl Parse for QueryRow {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mut schema = None;
        let mut catalog: Option<LitStr> = None;
        let mut dialect = None;
        let mut owned = None;
        let mut queries = None;
        let mut sqlite_queries = None;
        let mut omit_null = None;
        let mut rename = None;
        let mut types = None;
        while !input.is_empty() {
            let option = input.lookahead1();
            if option.peek(kw::schema) {
                let option = input.parse::<kw::schema>()?;
                input.parse::<Token![=]>()?;
                set_once(&mut schema, input.parse()?, option.span, "schema")?;
            } else if option.peek(kw::catalog) {
                let option = input.parse::<kw::catalog>()?;
                input.parse::<Token![=]>()?;
                set_once(&mut catalog, input.parse()?, option.span, "catalog")?;
            } else if option.peek(kw::dialect) {
                let option = input.parse::<kw::dialect>()?;
                input.parse::<Token![=]>()?;
                let value = input.parse::<LitStr>()?;
                if value.value() != "postgres" {
                    return Err(Error::new(
                        value.span(),
                        "query analysis requires `postgres`",
                    ));
                }
                set_once(&mut dialect, value, option.span, "dialect")?;
            } else if option.peek(kw::owned) {
                let option = input.parse::<kw::owned>()?;
                set_once(&mut owned, (), option.span, "owned")?;
            } else if option.peek(kw::omit_null) {
                let option = input.parse::<kw::omit_null>()?;
                input.parse::<Token![=]>()?;
                set_once(&mut omit_null, input.parse()?, option.span, "omit_null")?;
            } else if option.peek(kw::rename) {
                let option = input.parse::<kw::rename>()?;
                input.parse::<Token![=]>()?;
                set_once(&mut rename, input.parse()?, option.span, "rename")?;
            } else if option.peek(kw::queries) {
                let option = input.parse::<kw::queries>()?;
                let content;
                parenthesized!(content in input);
                let value = content.parse_terminated(Query::parse, Token![,])?;
                set_once(&mut queries, value, option.span, "queries")?;
            } else if option.peek(kw::sqlite_queries) {
                let option = input.parse::<kw::sqlite_queries>()?;
                let content;
                parenthesized!(content in input);
                #[cfg(feature = "sqlite-test")]
                let value = content.parse_terminated(SqliteQuery::parse, Token![,])?;
                #[cfg(not(feature = "sqlite-test"))]
                let value = content.parse::<TokenStream>()?;
                set_once(&mut sqlite_queries, value, option.span, "sqlite_queries")?;
            } else if option.peek(kw::types) {
                let option = input.parse::<kw::types>()?;
                let content;
                parenthesized!(content in input);
                let value = content.parse_terminated(TypeMapping::parse, Token![,])?;
                set_once(&mut types, value, option.span, "types")?;
            } else {
                return Err(option.error());
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        let queries = queries
            .filter(|queries| !queries.is_empty())
            .ok_or_else(|| input.error("expected at least one query in `queries(...)`"))?;
        let schema = match (schema, catalog) {
            (Some(_), Some(catalog)) => {
                return Err(Error::new(
                    catalog.span(),
                    "`catalog` and `schema` are mutually exclusive",
                ));
            }
            (None, Some(catalog)) => SchemaSource::Catalog(catalog),
            (schema, None) => SchemaSource::Sql(
                schema.unwrap_or_else(|| LitStr::new("db/schema.sql", Span::call_site())),
            ),
        };
        Ok(Self {
            schema,
            owned: owned.is_some(),
            queries,
            #[cfg(feature = "sqlite-test")]
            sqlite_queries: sqlite_queries.unwrap_or_default(),
            types: types.unwrap_or_default(),
            serde: SerdeOptions { omit_null, rename },
        })
    }
}

pub(crate) struct TypeMapping {
    pub sql: LitStr,
    pub rust: Type,
}

impl Parse for TypeMapping {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let sql = input.parse()?;
        input.parse::<Token![=>]>()?;
        let rust = input.parse()?;
        Ok(Self { sql, rust })
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, span: Span, option: &str) -> Result<()> {
    if slot.is_some() {
        return Err(Error::new(span, format!("duplicate `{option}` option")));
    }
    *slot = Some(value);
    Ok(())
}

pub(crate) struct Query {
    pub name: Ident,
    pub params: Punctuated<Param, Token![,]>,
    pub sql: Sql,
}

impl Parse for Query {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let name = input.parse()?;
        let params = if input.peek(syn::token::Paren) {
            let content;
            parenthesized!(content in input);
            content.parse_terminated(Param::parse, Token![,])?
        } else {
            Punctuated::new()
        };
        input.parse::<Token![=]>()?;
        let sql = input.parse()?;
        Ok(Self { name, params, sql })
    }
}

pub(crate) struct Param {
    pub name: Ident,
    pub ty: Type,
}

impl Parse for Param {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let name = input.parse()?;
        input.parse::<Token![:]>()?;
        let ty = input.parse()?;
        Ok(Self { name, ty })
    }
}

#[cfg(feature = "sqlite-test")]
pub(crate) struct SqliteQuery {
    pub name: Ident,
    pub sql: Sql,
}

#[cfg(feature = "sqlite-test")]
impl Parse for SqliteQuery {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let name = input.parse()?;
        input.parse::<Token![=]>()?;
        let sql = input.parse()?;
        Ok(Self { name, sql })
    }
}

pub(crate) enum Sql {
    Inline(LitStr),
    File(LitStr),
}

impl Parse for Sql {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let value = input.lookahead1();
        if value.peek(LitStr) {
            Ok(Self::Inline(input.parse()?))
        } else if value.peek(kw::file) {
            input.parse::<kw::file>()?;
            let content;
            parenthesized!(content in input);
            let path = content.parse()?;
            if !content.is_empty() {
                return Err(content.error("expected exactly one SQL file path"));
            }
            Ok(Self::File(path))
        } else {
            Err(value.error())
        }
    }
}

pub(crate) struct LoadedSql<'a> {
    origin: &'a LitStr,
    include: Option<LitStr>,
    pub text: String,
}

impl Sql {
    pub fn load(&self, root: &Path) -> Result<LoadedSql<'_>> {
        let sql = match self {
            Self::Inline(origin) => LoadedSql {
                origin,
                include: None,
                text: origin.value(),
            },
            Self::File(path) => LoadedSql::file(path, root, "SQL")?,
        };
        if sql.text.trim().is_empty() || sql.text.contains('\0') {
            return Err(sql.error("expected nonempty SQL without NUL bytes"));
        }
        Ok(sql)
    }
}

impl<'a> LoadedSql<'a> {
    fn file(origin: &'a LitStr, root: &Path, kind: &str) -> Result<Self> {
        let path = origin.value();
        let full_path = root.join(&path);
        let text = fs::read_to_string(&full_path).map_err(|error| {
            Error::new(
                origin.span(),
                format!(
                    "could not read {kind} file {}: {error}",
                    full_path.display()
                ),
            )
        })?;
        let include = full_path.to_str().ok_or_else(|| {
            Error::new(
                origin.span(),
                format!("the full {kind} file path must be valid UTF-8"),
            )
        })?;
        Ok(Self {
            origin,
            include: Some(LitStr::new(include, origin.span())),
            text,
        })
    }

    pub fn error(&self, message: impl std::fmt::Display) -> Error {
        let message = if self.include.is_some() {
            format!("{}: {message}", self.origin.value())
        } else {
            message.to_string()
        };
        Error::new(self.origin.span(), message)
    }

    pub fn tracking(&self) -> TokenStream {
        self.include.as_ref().map_or_else(TokenStream::new, |path| {
            quote!(
                const _: &::core::primitive::str = ::core::include_str!(#path);
            )
        })
    }

    pub fn query_tokens(&self) -> TokenStream {
        if self.include.is_none() {
            let literal = self.origin;
            return quote!(#literal);
        }
        self.rewritten_query_tokens(&self.text)
    }

    pub fn rewritten_query_tokens(&self, text: &str) -> TokenStream {
        // Execute the same bytes that were checked, even if an edit races this build.
        let literal = LitStr::new(text, self.origin.span());
        if self.include.is_none() {
            return quote!(#literal);
        }
        let tracking = self.tracking();
        quote!({ #tracking #literal })
    }
}
