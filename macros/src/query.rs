use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use schema_conform::{
    DescribedColumn, Dialect, QueryDescription, QueryTypeError, QueryTypeOptions, RowBound, Schema,
    postgres::describe_query,
};
use syn::{
    Attribute, Error, ItemStruct, Lifetime, Meta, Result, Token, ext::IdentExt,
    punctuated::Punctuated,
};
use unicode_normalization::UnicodeNormalization;

use crate::{
    input::{LoadedSql, Query, QueryRow},
    named::{self, NamedSql},
};

mod types;
use types::{RustType, named_param_type, postgres_param_type};

pub(crate) fn expand(
    options: &QueryRow,
    item: &ItemStruct,
    runtime: &TokenStream,
) -> Result<TokenStream> {
    if !item.fields.is_empty()
        || !item.generics.params.is_empty()
        || item.generics.where_clause.is_some()
    {
        return Err(Error::new_spanned(
            item,
            "query_row requires a memberless struct without generic parameters",
        ));
    }

    let mut query_names = BTreeSet::new();
    for query in &options.queries {
        insert_name(&mut query_names, &query.name, "query method")?;
    }
    let mut sqlite_queries = BTreeMap::new();
    for sqlite in &options.sqlite_queries {
        let name = sqlite.name.unraw().to_string();
        if !query_names.contains(&name) {
            return Err(Error::new(
                sqlite.name.span(),
                format!("SQLite override {name:?} has no matching query method"),
            ));
        }
        if sqlite_queries.insert(name, &sqlite.sql).is_some() {
            return Err(Error::new(
                sqlite.name.span(),
                "duplicate SQLite query override",
            ));
        }
    }

    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::new(
                item.ident.span(),
                "query_row requires Cargo's CARGO_MANIFEST_DIR",
            )
        })?;
    let schema_input = LoadedSql::file(&options.schema, &manifest_dir)?;
    let schema = Schema::parse(&schema_input.text, Dialect::Postgres)
        .map_err(|error| schema_input.error(error))?;
    let schema_tracking = schema_input.tracking();

    let mut projection = None;
    let mut methods = Vec::with_capacity(options.queries.len());
    for query in &options.queries {
        let name = query.name.unraw().to_string();
        let sql = query.sql.load(&manifest_dir)?;
        let sqlite = sqlite_queries
            .get(&name)
            .map(|sql| sql.load(&manifest_dir))
            .transpose()?;
        let (description, execution) =
            prepare_query(query, &schema, &sql, sqlite.as_ref(), runtime)?;
        let columns = describe_columns(query, &sql, description.columns, options.owned)?;
        let borrows = columns.iter().any(|column| column.ty.borrows());
        if let Some(projection) = &mut projection {
            merge(projection, &columns, &sql)?;
        } else {
            projection = Some(Projection {
                method: name,
                columns,
            });
        }
        methods.push(method(
            query,
            &execution,
            runtime,
            description.row_bound,
            borrows,
        ));
    }

    // The attribute parser guarantees at least one method and therefore a projection.
    let columns = projection.expect("nonempty query list").columns;
    let borrows = columns.iter().any(|column| column.ty.borrows());
    let vis = &item.vis;
    let name = &item.ident;
    let attrs = &item.attrs;
    let cfg_attrs = conditional_attrs(attrs)?;
    let row = Lifetime::new("'__rowframe_row", Span::mixed_site());
    let generics = borrows.then(|| quote!(<#row>));
    let implementor = borrows.then(|| quote!(<'static>));
    let fields = columns.iter().map(|column| {
        let field = &column.field;
        let ty = column.ty.tokens(&row);
        let ty = if column.nullable {
            quote!(::core::option::Option<#ty>)
        } else {
            ty
        };
        quote!(#vis #field: #ty)
    });
    let serde_name = name.unraw().to_string();
    let serde_fields = options.serde.resolve(
        columns
            .iter()
            .map(|column| (&column.field, column.name.as_str(), column.nullable)),
    )?;
    let always_emitted = serde_fields.iter().filter(|field| !field.omit_null).count();
    let serialize_fields = columns
        .iter()
        .zip(&serde_fields)
        .map(|(column, serde_field)| {
            let output_name = &serde_field.name;
            let field = &column.field;
            let guard = serde_field
                .omit_null
                .then(|| quote!(if self.#field.is_some()));
            let bytes = quote!(#runtime::__private::SerializeBytes);
            let value = match (column.ty, column.nullable) {
                (RustType::Bytes | RustType::OwnedBytes, true) => {
                    quote!(&self.#field.as_deref().map(#bytes))
                }
                (RustType::Bytes, false) => quote!(&#bytes(self.#field)),
                (RustType::OwnedBytes, false) => quote!(&#bytes(self.#field.as_slice())),
                _ => quote!(&self.#field),
            };
            quote!(#output_name #guard => #value)
        });

    Ok(quote! {
        #(#attrs)*
        #[derive(#runtime::FromRow)]
        #vis struct #name #generics {
            #(#fields,)*
        }

        #(#cfg_attrs)*
        #runtime::__rowframe_query_serialize! {
            #name #generics, #serde_name, #always_emitted, self {
                #(#serialize_fields,)*
            }
        }

        #(#cfg_attrs)*
        #schema_tracking

        #(#cfg_attrs)*
        impl #name #implementor {
            #(#methods)*
        }
    })
}

fn insert_name(names: &mut BTreeSet<String>, ident: &Ident, role: &str) -> Result<()> {
    let name = ident.unraw().to_string();
    if !names.insert(name) {
        return Err(Error::new(
            ident.span(),
            format!("duplicate {role} `{ident}`"),
        ));
    }
    Ok(())
}

fn conditional_attrs(attrs: &[Attribute]) -> Result<Vec<TokenStream>> {
    let mut conditional = Vec::new();
    for attr in attrs {
        if let Some(meta) = conditional_meta(&attr.meta)? {
            conditional.push(quote!(#[#meta]));
        }
    }
    Ok(conditional)
}

fn conditional_meta(meta: &Meta) -> Result<Option<TokenStream>> {
    if meta.path().is_ident("cfg") {
        return Ok(Some(quote!(#meta)));
    }
    let Meta::List(list) = meta else {
        return Ok(None);
    };
    if !list.path.is_ident("cfg_attr") {
        return Ok(None);
    }
    let args = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    let mut args = args.iter();
    let condition = args.next();
    let nested = args
        .filter_map(|meta| conditional_meta(meta).transpose())
        .collect::<Result<Vec<_>>>()?;
    Ok((!nested.is_empty()).then(|| quote!(cfg_attr(#condition, #(#nested),*))))
}

struct Projection {
    method: String,
    columns: Vec<Column>,
}

struct Column {
    name: String,
    field: Ident,
    ty: RustType,
    nullable: bool,
}

struct Execution {
    postgres: TokenStream,
    sqlite: Option<TokenStream>,
    bindings: TokenStream,
}

fn prepare_query(
    query: &Query,
    schema: &Schema,
    sql: &LoadedSql<'_>,
    sqlite: Option<&LoadedSql<'_>>,
    runtime: &TokenStream,
) -> Result<(QueryDescription, Execution)> {
    let Some(named) = named::rewrite(&sql.text).map_err(|error| sql.error(error))? else {
        let description = describe_positional(query, schema, sql)?;
        let values = query.params.iter().map(|param| &param.name);
        return Ok((
            description,
            Execution {
                postgres: sql.query_tokens(),
                sqlite: sqlite.map(LoadedSql::query_tokens),
                bindings: quote!(#(&#values),*),
            },
        ));
    };

    let (description, bindings) = describe_named(query, schema, sql, &named, runtime)?;
    let sqlite = if let Some(sqlite) = sqlite {
        let rewritten = named
            .rewrite_sqlite(&sqlite.text)
            .map_err(|error| sqlite.error(error))?;
        sqlite.rewritten_query_tokens(&rewritten)
    } else {
        sql.rewritten_query_tokens(&named.sqlite)
    };
    Ok((
        description,
        Execution {
            postgres: sql.rewritten_query_tokens(&named.postgres),
            sqlite: Some(sqlite),
            bindings,
        },
    ))
}

fn describe_positional(
    query: &Query,
    schema: &Schema,
    sql: &LoadedSql<'_>,
) -> Result<QueryDescription> {
    let mut options = QueryTypeOptions::default();
    let mut params = BTreeSet::new();
    for (index, param) in query.params.iter().enumerate() {
        insert_name(&mut params, &param.name, "query parameter")?;
        let ty = postgres_param_type(&param.ty).ok_or_else(|| {
            Error::new_spanned(
                &param.ty,
                "unsupported query parameter type; use bool, i16, i32, i64, f32, f64, text, bytes, or Option<T>",
            )
        })?;
        options
            .parameter_types
            .insert(format!("${}", index + 1), ty);
    }
    let description = describe_query(schema, &sql.text, &options)
        .map_err(|error| analysis_error(sql, error, &options))?;
    let used = description
        .parameters
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if let Some(name) = used
        .iter()
        .find(|&&name| !options.parameter_types.contains_key(name))
    {
        return Err(undeclared_parameter(sql, name, query.params.len()));
    }
    for (index, param) in query.params.iter().enumerate() {
        let name = format!("${}", index + 1);
        if !used.contains(name.as_str()) {
            return Err(sql.error(format!(
                "query parameter `{}` is declared but SQL does not use `{name}`",
                param.name
            )));
        }
    }
    Ok(description)
}

fn describe_named(
    query: &Query,
    schema: &Schema,
    sql: &LoadedSql<'_>,
    named: &NamedSql,
    runtime: &TokenStream,
) -> Result<(QueryDescription, TokenStream)> {
    let Some(param) = query.params.first().filter(|_| query.params.len() == 1) else {
        return Err(Error::new(
            query.name.span(),
            "a query with named SQL parameters requires exactly one Rust argument containing the named fields",
        ));
    };
    let argument = &param.name;
    let mut options = QueryTypeOptions::default();
    let inferred = describe_query(schema, &named.postgres, &options)
        .map_err(|error| named_analysis_error(sql, named, error))?
        .parameter_types;
    let mut bindings = TokenStream::new();
    for (index, name) in named.names.iter().enumerate() {
        let slot = format!("${}", index + 1);
        let ty = inferred
            .get(&slot)
            .ok_or_else(|| unresolved_named_parameter(sql, named, name))?;
        let (ty, marker) = named_param_type(ty).ok_or_else(|| {
            named_error_at_parameter(
                sql,
                named,
                name,
                format_args!(
                    "named SQL parameter `:{name}` has unsupported PostgreSQL type {ty:?}. Add an explicit SQL cast to a supported bind type"
                ),
            )
        })?;
        let field = rust_field(name, argument.span()).ok_or_else(|| {
            named_error_at_parameter(
                sql,
                named,
                name,
                format_args!("named SQL parameter `:{name}` is not a valid Rust field name"),
            )
        })?;
        options.parameter_types.insert(slot, ty);
        bindings.extend(quote!(
            #runtime::__private::bind_named::<#runtime::__private::#marker, _>(&#argument.#field),
        ));
    }
    // PostgreSQL receives rowframe's wire types in the Parse message. Use those
    // exact types for result inference and the proof of the row bound.
    let description = describe_query(schema, &named.postgres, &options)
        .map_err(|error| named_analysis_error(sql, named, error))?;
    Ok((description, bindings))
}

fn describe_columns(
    query: &Query,
    sql: &LoadedSql<'_>,
    description: Vec<DescribedColumn>,
    owned: bool,
) -> Result<Vec<Column>> {
    if description.is_empty() {
        return Err(sql.error("expected a query that returns columns"));
    }

    let mut field_names = BTreeSet::new();
    description.into_iter().enumerate().map(|(index, column)| {
        let position = index + 1;
        let normalized = column.name.nfc().collect::<String>();
        let field = rust_field(&normalized, query.name.span()).ok_or_else(|| {
            sql.error(format!(
                "result column {position} ({:?}) is not a Rust field name; give it a Rust-compatible SQL alias",
                column.name
            ))
        })?;
        if !field_names.insert(normalized) {
            return Err(sql.error(format!(
                "duplicate result column name {:?} at column {position}; give each result a unique SQL alias",
                column.name
            )));
        }
        let ty = RustType::from_column(&column.column_type, owned).ok_or_else(|| {
            sql.error(format!(
                "result column {position} ({:?}) has unsupported PostgreSQL type {:?}; cast it to a type supported by rowframe-query (for example text)",
                column.name, column.column_type
            ))
        })?;
        Ok(Column {name: column.name, field, ty, nullable: column.nullable })
    }).collect()
}

fn analysis_error(sql: &LoadedSql<'_>, error: QueryTypeError, options: &QueryTypeOptions) -> Error {
    match &error {
        QueryTypeError::MissingColumnAlias {
            span: Some(span), ..
        } => sql.error(format!(
            "{error} at SQL line {}, column {}",
            span.start_line, span.start_column
        )),
        QueryTypeError::UnresolvedParameter { name }
            if !options.parameter_types.contains_key(name) =>
        {
            undeclared_parameter(sql, name, options.parameter_types.len())
        }
        _ => sql.error(error),
    }
}

fn named_analysis_error(sql: &LoadedSql<'_>, named: &NamedSql, error: QueryTypeError) -> Error {
    match &error {
        QueryTypeError::MissingColumnAlias {
            span: Some(span), ..
        } => {
            let (line, column) = named.original_location(span.start_line, span.start_column);
            sql.error(format_args!("{error} at SQL line {line}, column {column}"))
        }
        QueryTypeError::UnresolvedParameter { name } => {
            let field = name
                .strip_prefix('$')
                .and_then(|slot| slot.parse::<usize>().ok())
                .and_then(|slot| slot.checked_sub(1))
                .and_then(|index| named.names.get(index));
            match field {
                Some(field) => unresolved_named_parameter(sql, named, field),
                None => sql.error(error),
            }
        }
        QueryTypeError::Parse(_) => {
            let message = error.to_string();
            // sqlparser reports these positions in the display text.
            let position = message
                .rsplit_once(" at Line: ")
                .and_then(|(message, loc)| {
                    let (line, column) = loc.split_once(", Column: ")?;
                    Some((message, line.parse().ok()?, column.parse().ok()?))
                });
            if let Some((message, line, column)) = position {
                let (line, column) = named.original_location(line, column);
                sql.error(format_args!(
                    "{message} at SQL line {line}, column {column}"
                ))
            } else {
                sql.error(message)
            }
        }
        _ if needs_named_operand_cast(&error) => sql.error(format_args!(
            "{error}. Add explicit SQL casts for any ambiguous named operands"
        )),
        _ => sql.error(error),
    }
}

fn needs_named_operand_cast(error: &QueryTypeError) -> bool {
    match error {
        QueryTypeError::AmbiguousFunction { .. } => true,
        QueryTypeError::TypeMismatch { message } => {
            message.starts_with("ambiguous PostgreSQL operator ")
                || message.starts_with("cannot resolve polymorphic arguments to ")
        }
        _ => false,
    }
}

fn unresolved_named_parameter(sql: &LoadedSql<'_>, named: &NamedSql, name: &str) -> Error {
    named_error_at_parameter(
        sql,
        named,
        name,
        format_args!(
            "cannot infer the PostgreSQL type of named SQL parameter `:{name}`. Add an explicit SQL cast to a supported bind type"
        ),
    )
}

fn named_error_at_parameter(
    sql: &LoadedSql<'_>,
    named: &NamedSql,
    name: &str,
    message: std::fmt::Arguments<'_>,
) -> Error {
    if let Some((line, column)) = named.location(name) {
        sql.error(format_args!(
            "{message} at SQL line {line}, column {column}"
        ))
    } else {
        sql.error(message)
    }
}

fn undeclared_parameter(sql: &LoadedSql<'_>, name: &str, count: usize) -> Error {
    let message = format!("SQL parameter `{name}` has no matching Rust argument");
    if count == 0 {
        sql.error(format!(
            "{message}; this query method declares no arguments"
        ))
    } else {
        sql.error(format!(
            "{message}; the method's {count} Rust argument(s) bind placeholders `$1` through `${count}`"
        ))
    }
}

fn rust_field(name: &str, span: Span) -> Option<Ident> {
    let mut ident = syn::parse_str::<Ident>(&format!("r#{name}")).ok()?;
    if ident.unraw() != name {
        return None;
    }
    ident.set_span(span);
    Some(ident)
}

fn merge(projection: &mut Projection, columns: &[Column], sql: &LoadedSql<'_>) -> Result<()> {
    let baseline = &mut projection.columns;
    let first_method = &projection.method;
    if baseline.len() != columns.len() {
        return Err(sql.error(format!(
            "expected {} result columns to match query {first_method:?}, got {}",
            baseline.len(),
            columns.len(),
        )));
    }
    for (index, (expected, column)) in baseline.iter_mut().zip(columns).enumerate() {
        if expected.name != column.name {
            return Err(sql.error(format!(
                "result column {} is named {:?} but query {first_method:?} uses {:?}; every query on this record must use the same result column names and order",
                index + 1, column.name, expected.name,
            )));
        }
        if expected.ty != column.ty {
            return Err(sql.error(format!(
                "result column {:?} has Rust type {} but query {first_method:?} uses {}; cast the SQL projections to compatible types",
                column.name, column.ty.name(), expected.ty.name(),
            )));
        }
        expected.nullable |= column.nullable;
    }
    Ok(())
}

fn method(
    query: &Query,
    execution: &Execution,
    runtime: &TokenStream,
    row_bound: RowBound,
    borrows: bool,
) -> TokenStream {
    let name = &query.name;
    let sql = &execution.postgres;
    let bindings = &execution.bindings;
    let sqlite = execution.sqlite.as_ref().map_or_else(
        || quote!(::core::option::Option::None),
        |sqlite| quote!(::core::option::Option::Some(#sqlite)),
    );
    let args = query.params.iter().map(|param| {
        let name = &param.name;
        let ty = &param.ty;
        quote!(#name: #ty)
    });
    let mut connection_name = "__rowframe_connection".to_owned();
    while query
        .params
        .iter()
        .any(|param| param.name.unraw() == connection_name)
    {
        connection_name.push('_');
    }
    let connection = Ident::new(&connection_name, Span::mixed_site());
    let lifetime = Lifetime::new("'__rowframe_conn", Span::mixed_site());
    let executor = Ident::new("__RowframeQueryExecutor", Span::mixed_site());
    let response_type = quote!(#executor::Response<#lifetime>);
    let (result, convert) = match (row_bound, borrows) {
        (RowBound::AtMostOne, true) => (
            quote!(::core::option::Option<#runtime::rowframe::SingleRow<#response_type, Self>>),
            quote!(response.into_single_row()),
        ),
        (RowBound::AtMostOne, false) => (
            quote!(::core::option::Option<Self>),
            quote!(response.into_optional()),
        ),
        _ => (
            quote!(#runtime::rowframe::TypedResponse<#response_type, Self>),
            quote!(::core::result::Result::Ok(response)),
        ),
    };

    quote! {
        pub async fn #name<#lifetime, #executor: #runtime::QueryExecutor>(
            #connection: &#lifetime mut #executor,
            #(#args),*
        ) -> ::core::result::Result<#result, #runtime::rowframe::Error> {
            let response = #runtime::QueryExecutor::execute(
                #connection, #sql, #sqlite, [#bindings],
            ).await?;
            let response = #runtime::rowframe::TypedResponse::<_, Self>::new(response);
            #convert
        }
    }
}
