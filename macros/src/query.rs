#[cfg(feature = "sqlite")]
use std::collections::BTreeMap;
use std::{collections::BTreeSet, path::PathBuf};

use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use schema_conform::{
    DescribedColumn, QueryDescription, QueryTypeError, QueryTypeOptions, RowBound, Schema,
    postgres::describe_query,
};
use syn::{
    Attribute, Error, ItemStruct, Lifetime, Meta, Result, Token, ext::IdentExt,
    punctuated::Punctuated,
};
use unicode_normalization::UnicodeNormalization;

use crate::{
    derive::Decoder,
    input::{ColumnOptions, LoadedSql, Query, QueryRow, SchemaInput},
    named::{self, NamedSql},
};

mod scalar;
mod types;
use scalar::Scalar;
use types::{
    EXTENSIONS, LegacyType, Mappings, RustType, named_param_type, parameter_tokens,
    positional_codec_hint, postgres_param_type,
};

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
    #[cfg(feature = "sqlite")]
    let sqlite_queries = {
        let mut overrides = BTreeMap::new();
        for sqlite in &options.sqlite_queries {
            let name = sqlite.name.unraw().to_string();
            if !query_names.contains(&name) {
                return Err(Error::new(
                    sqlite.name.span(),
                    format!("SQLite override {name:?} has no matching query method"),
                ));
            }
            if overrides.insert(name, &sqlite.sql).is_some() {
                return Err(Error::new(
                    sqlite.name.span(),
                    "duplicate SQLite query override",
                ));
            }
        }
        overrides
    };

    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::new(
                item.ident.span(),
                "query_row requires Cargo's CARGO_MANIFEST_DIR",
            )
        })?;
    let mut mappings = Mappings::new(&options.types)?;
    let (schema, source) = match options.schema.load(&manifest_dir)? {
        SchemaInput::Sql(source) => {
            let schema =
                Schema::parse_postgres_for_queries(&source.text, &mappings.external(), EXTENSIONS);
            (schema, source)
        }
        SchemaInput::Catalog(source) => {
            let schema = Schema::from_postgres_catalog(&source.text);
            (schema, source)
        }
    };
    let schema = schema.map_err(|error| source.error(error))?;
    mappings.read_extensions(&schema);
    let schema_tracking = source.tracking();

    let mut projection = None;
    let mut methods = Vec::with_capacity(options.queries.len());
    for query in &options.queries {
        let name = query.name.unraw().to_string();
        let sql = query.sql.load(&manifest_dir, &options.fragments)?;
        #[cfg(feature = "sqlite")]
        let sqlite = sqlite_queries
            .get(&name)
            .map(|sql| sql.load(&manifest_dir, &options.fragments))
            .transpose()?;
        let (description, execution) = prepare_query(
            query,
            &schema,
            &sql,
            #[cfg(feature = "sqlite")]
            sqlite.as_ref(),
            &mappings,
            runtime,
        )?;
        let (result, formats) = if options.scalar {
            let scalar = Scalar::describe(query, &sql, description, options.owned, &mappings)?;
            let formats = result_formats(std::iter::once(scalar.text_format), runtime);
            (MethodResult::Scalar(scalar), formats)
        } else if description.returns_rows {
            let columns = describe_columns(
                query,
                &sql,
                description.columns,
                options.owned,
                &mappings,
                &options.columns,
            )?;
            let borrows = columns.iter().any(|column| column.ty.borrows());
            let formats = result_formats(columns.iter().map(|column| column.text_format), runtime);
            if let Some(projection) = &mut projection {
                merge(projection, &columns, &sql)?;
            } else {
                projection = Some(Projection {
                    method: name,
                    columns,
                });
            }
            (
                MethodResult::Rows {
                    bound: description.row_bound,
                    borrows,
                },
                formats,
            )
        } else {
            (MethodResult::Command, None)
        };
        #[cfg(feature = "sqlite")]
        if execution.sqlite_override
            && (formats.is_some() || execution.bindings.iter().any(|binding| binding.spatial))
        {
            return Err(sql.error(
                "a query using PostGIS wire formats or parameters cannot have a SQLite override",
            ));
        }
        methods.push(method(query, &execution, runtime, result, formats.as_ref()));
    }

    let name = &item.ident;
    let attrs = &item.attrs;
    let cfg_attrs = conditional_attrs(attrs)?;
    if options.scalar {
        return Ok(quote! {
            #item

            #(#cfg_attrs)*
            #schema_tracking

            #(#cfg_attrs)*
            impl #name {
                #(#methods)*
            }
        });
    }

    let columns = projection.map_or_else(Vec::new, |projection| projection.columns);
    options
        .columns
        .validate(columns.iter().map(|column| &column.field))?;
    let borrows = columns.iter().any(|column| column.ty.borrows());
    let vis = &item.vis;
    let row = Lifetime::new("'__rowframe_row", Span::mixed_site());
    let generics = borrows.then(|| quote!(<#row>));
    let implementor = borrows.then(|| quote!(<'static>));
    let fields = columns.iter().map(|column| {
        let field = &column.field;
        let ty = column.ty.tokens(&row, runtime);
        let ty = if column.nullable {
            quote!(::core::option::Option<#ty>)
        } else {
            ty
        };
        quote!(#vis #field: #ty)
    });
    let decoder = Decoder::new(columns.len(), runtime);
    let decoded_fields = columns.iter().enumerate().map(|(index, column)| {
        let name = &column.field;
        let value =
            decoder.field_with_null_check(index, column.postgres_type.as_deref(), column.required);
        quote!(#name: #value)
    });
    let from_row = decoder.implementation(name, borrows, quote!(#name { #(#decoded_fields),* }));
    let serde_name = name.unraw().to_string();
    let serde_fields = options.serde.resolve(
        columns
            .iter()
            .map(|column| (&column.field, column.name.as_str(), column.nullable)),
    )?;
    let always_emitted = serde_fields
        .iter()
        .flatten()
        .filter(|field| !field.omit_null)
        .count();
    let serialize_fields = columns
        .iter()
        .zip(&serde_fields)
        .filter_map(|(column, serde_field)| {
            let serde_field = serde_field.as_ref()?;
            let output_name = &serde_field.name;
            let field = &column.field;
            let guard = serde_field
                .omit_null
                .then(|| quote!(if self.#field.is_some()));
            let bytes = quote!(#runtime::__private::SerializeBytes);
            let value = match (&column.ty, column.nullable) {
                (RustType::Legacy(LegacyType::Bytes | LegacyType::OwnedBytes), true) => {
                    quote!(&self.#field.as_deref().map(#bytes))
                }
                (RustType::Legacy(LegacyType::Bytes), false) => quote!(&#bytes(self.#field)),
                (RustType::Legacy(LegacyType::OwnedBytes), false) => {
                    quote!(&#bytes(self.#field.as_slice()))
                }
                _ => quote!(&self.#field),
            };
            Some(quote!(#output_name #guard => #value))
        });

    Ok(quote! {
        #(#attrs)*
        #vis struct #name #generics {
            #(#fields,)*
        }

        #(#cfg_attrs)*
        #from_row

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

fn result_formats(
    formats: impl Iterator<Item = bool> + Clone,
    runtime: &TokenStream,
) -> Option<TokenStream> {
    formats.clone().any(|text| text).then(|| {
        let formats = formats.map(|text| {
            let variant = if text { quote!(Text) } else { quote!(Binary) };
            quote!(#runtime::rowframe::postgres::PostgresFormat::#variant)
        });
        quote!(&[#(#formats),*])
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

struct Projection<'a> {
    method: String,
    columns: Vec<Column<'a>>,
}

struct Column<'a> {
    name: String,
    field: Ident,
    ty: RustType<'a>,
    postgres_type: Option<String>,
    nullable: bool,
    required: bool,
    text_format: bool,
}

struct Execution {
    postgres: TokenStream,
    #[cfg(feature = "sqlite")]
    sqlite: Option<TokenStream>,
    #[cfg(feature = "sqlite")]
    sqlite_override: bool,
    bindings: Vec<Binding>,
}

struct Binding {
    value: TokenStream,
    postgres_type: Option<TokenStream>,
    #[cfg(feature = "sqlite")]
    portable_value: Option<TokenStream>,
    #[cfg(feature = "sqlite")]
    spatial: bool,
}

impl Binding {
    fn legacy(value: TokenStream) -> Self {
        Self {
            value,
            postgres_type: None,
            #[cfg(feature = "sqlite")]
            portable_value: None,
            #[cfg(feature = "sqlite")]
            spatial: false,
        }
    }

    fn codec(
        value: TokenStream,
        rust: &RustType<'_>,
        postgres_type: TokenStream,
        runtime: &TokenStream,
    ) -> std::result::Result<Self, types::TypeError> {
        if let Some(family) = rust.spatial_parameter(runtime)? {
            return Ok(Self {
                value: quote!(#runtime::__private::spatial::bind::<#family, _>(&#value)),
                postgres_type: Some(postgres_type),
                #[cfg(feature = "sqlite")]
                portable_value: None,
                #[cfg(feature = "sqlite")]
                spatial: true,
            });
        }
        let ty = rust.tokens(&Lifetime::new("'_", Span::mixed_site()), runtime);
        Ok(Self {
            value: quote!(#runtime::__private::bind_codec::<#ty, _>(&#value)),
            postgres_type: Some(postgres_type),
            #[cfg(feature = "sqlite")]
            portable_value: Some(
                quote!(#runtime::__private::bind_portable_codec::<#ty, _>(&#value)),
            ),
            #[cfg(feature = "sqlite")]
            spatial: false,
        })
    }
}

fn prepare_query(
    query: &Query,
    schema: &Schema,
    sql: &LoadedSql<'_>,
    #[cfg(feature = "sqlite")] sqlite: Option<&LoadedSql<'_>>,
    mappings: &Mappings<'_>,
    runtime: &TokenStream,
) -> Result<(QueryDescription, Execution)> {
    #[cfg(feature = "sqlite")]
    let sqlite_override = sqlite.is_some();
    let Some(named) = named::rewrite(&sql.text).map_err(|error| sql.error(error))? else {
        let (description, bindings) = describe_positional(query, schema, sql, mappings, runtime)?;
        #[cfg(feature = "sqlite")]
        let sqlite = if bindings.is_empty() {
            sqlite.map(LoadedSql::query_tokens)
        } else {
            let (statement, dialect) = sqlite.map_or((sql, named::Backend::Postgres), |sqlite| {
                (sqlite, named::Backend::Sqlite)
            });
            let rewritten = named::sqlite_positional(&statement.text, dialect)
                .map_err(|error| statement.error(error))?;
            Some(statement.rewritten_query_tokens(&rewritten))
        };
        return Ok((
            description,
            Execution {
                postgres: sql.query_tokens(),
                #[cfg(feature = "sqlite")]
                sqlite,
                #[cfg(feature = "sqlite")]
                sqlite_override,
                bindings,
            },
        ));
    };

    let (description, bindings) = describe_named(query, schema, sql, &named, mappings, runtime)?;
    #[cfg(feature = "sqlite")]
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
            #[cfg(feature = "sqlite")]
            sqlite: Some(sqlite),
            #[cfg(feature = "sqlite")]
            sqlite_override,
            bindings,
        },
    ))
}

fn describe_positional(
    query: &Query,
    schema: &Schema,
    sql: &LoadedSql<'_>,
    mappings: &Mappings<'_>,
    runtime: &TokenStream,
) -> Result<(QueryDescription, Vec<Binding>)> {
    let mut options = QueryTypeOptions::default();
    let mut params = BTreeSet::new();
    let mut slots = Vec::with_capacity(query.params.len());
    for (index, param) in query.params.iter().enumerate() {
        insert_name(&mut params, &param.name, "query parameter")?;
        let slot = format!("${}", index + 1);
        let core = postgres_param_type(&param.ty);
        let legacy = core.is_some();
        if let Some(core) = core {
            options.parameter_types.insert(slot.clone(), core);
        }
        slots.push((slot, param, legacy));
    }
    let mut description = loop {
        match describe_query(schema, &sql.text, &options) {
            Ok(description) => break description,
            Err(QueryTypeError::UnresolvedParameter { name })
                if !options.parameter_types.contains_key(&name) =>
            {
                let Some((_, param, _)) = slots.iter().find(|(slot, _, _)| slot == &name) else {
                    return Err(undeclared_parameter(sql, &name, slots.len()));
                };
                let ty = positional_codec_hint(&param.ty, mappings)
                    .ok_or_else(|| unresolved_positional_type(param))?;
                options.parameter_types.insert(name, ty);
            }
            Err(error) => return Err(analysis_error(sql, error, slots.len())),
        }
    };
    let used = description
        .parameters
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if let Some(name) = used
        .iter()
        .find(|&&name| !slots.iter().any(|(slot, _, _)| slot == name))
    {
        return Err(undeclared_parameter(sql, name, query.params.len()));
    }
    let mut bindings = Vec::with_capacity(slots.len());
    for (slot, param, legacy) in slots {
        if !used.contains(slot.as_str()) {
            return Err(sql.error(format!(
                "query parameter `{}` is declared but SQL does not use `{slot}`",
                param.name
            )));
        }
        let argument = &param.name;
        if legacy {
            bindings.push(Binding::legacy(quote!(&#argument)));
            continue;
        }
        let inferred = description.parameter_types.get(&slot);
        let fallback = positional_codec_hint(&param.ty, mappings);
        let (source, rust) = inferred
            .into_iter()
            .chain(fallback.as_ref())
            .find_map(|source| {
                RustType::codec(source, mappings)
                    .ok()
                    .map(|rust| (source, rust))
            })
            .ok_or_else(|| {
                let Some(source) = fallback.as_ref().or(inferred) else {
                    return unresolved_positional_type(param);
                };
                let reason = RustType::codec(source, mappings)
                    .err()
                    .expect("codec resolution failed");
                Error::new_spanned(
                    &param.ty,
                    format!("unsupported query parameter type for PostgreSQL {source:?}; {reason}"),
                )
            })?;
        let postgres_type = parameter_tokens(source, runtime).ok_or_else(|| {
            Error::new_spanned(
                &param.ty,
                format!("cannot bind PostgreSQL parameter type {source:?}"),
            )
        })?;
        options.parameter_types.insert(slot, source.clone());
        bindings.push(
            Binding::codec(quote!(#argument), &rust, postgres_type, runtime)
                .map_err(|error| Error::new_spanned(&param.ty, error))?,
        );
    }
    if bindings
        .iter()
        .any(|binding| binding.postgres_type.is_some())
    {
        description = describe_query(schema, &sql.text, &options)
            .map_err(|error| analysis_error(sql, error, query.params.len()))?;
    }
    Ok((description, bindings))
}

fn unresolved_positional_type(param: &crate::input::Param) -> Error {
    Error::new_spanned(
        &param.ty,
        "cannot determine the PostgreSQL type for this query argument; cast the placeholder in SQL or register its codec with `types(...)`",
    )
}

fn describe_named(
    query: &Query,
    schema: &Schema,
    sql: &LoadedSql<'_>,
    named: &NamedSql,
    mappings: &Mappings<'_>,
    runtime: &TokenStream,
) -> Result<(QueryDescription, Vec<Binding>)> {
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
    let mut bindings = Vec::with_capacity(named.names.len());
    for (index, name) in named.names.iter().enumerate() {
        let slot = format!("${}", index + 1);
        let ty = inferred
            .get(&slot)
            .ok_or_else(|| unresolved_named_parameter(sql, named, name))?;
        let field = rust_field(name, argument.span()).ok_or_else(|| {
            named_error_at_parameter(
                sql,
                named,
                name,
                format_args!("named SQL parameter `:{name}` is not a valid Rust field name"),
            )
        })?;
        let result = match RustType::codec(ty, mappings) {
            Ok(rust) => parameter_tokens(ty, runtime)
                .ok_or(types::TypeError::Unsupported)
                .and_then(|postgres_type| Binding::codec(quote!(#argument.#field), &rust, postgres_type, runtime))
                .map(|binding| (ty.clone(), binding)),
            Err(types::TypeError::Unsupported) => named_param_type(ty).map(|(ty, marker)| {
                (ty, Binding::legacy(quote!(#runtime::__private::bind_named::<#runtime::__private::#marker, _>(&#argument.#field))))
            }).ok_or(types::TypeError::Unsupported),
            Err(reason) => Err(reason),
        };
        let (ty, binding) = result.map_err(|reason| {
            named_error_at_parameter(
                sql,
                named,
                name,
                format_args!(
                    "named SQL parameter `:{name}` has unsupported PostgreSQL type {ty:?}; {reason}"
                ),
            )
        })?;
        options.parameter_types.insert(slot, ty);
        bindings.push(binding);
    }
    // PostgreSQL receives rowframe's wire types in the Parse message. Use those
    // exact types for result inference and the proof of the row bound.
    let description = describe_query(schema, &named.postgres, &options)
        .map_err(|error| named_analysis_error(sql, named, error))?;
    Ok((description, bindings))
}

fn describe_columns<'a>(
    query: &Query,
    sql: &LoadedSql<'_>,
    description: Vec<DescribedColumn>,
    owned: bool,
    mappings: &Mappings<'a>,
    overrides: &'a ColumnOptions,
) -> Result<Vec<Column<'a>>> {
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
        let override_type = overrides.codec(&normalized);
        let required = overrides.is_required(&normalized);
        if !field_names.insert(normalized) {
            return Err(sql.error(format!(
                "duplicate result column name {:?} at column {position}; give each result a unique SQL alias",
                column.name
            )));
        }
        let ty = match override_type {
            Some(ty) => RustType::Mapped(ty),
            None => RustType::output(&column.column_type, owned, mappings).map_err(|reason| {
                sql.error(format!(
                    "result column {position} ({:?}) has unsupported PostgreSQL type {:?}; {reason}", column.name, column.column_type
                ))
            })?,
        };
        let postgres_type = ty.metadata(&column.column_type);
        let text_format = mappings.needs_text(&column.column_type).map_err(|reason| {
            sql.error(format!("result column {position} ({:?}): {reason}", column.name))
        })?;
        Ok(Column {
            name: column.name,
            field,
            ty,
            postgres_type,
            nullable: column.nullable && !required,
            required,
            text_format,
        })
    }).collect()
}

fn analysis_error(sql: &LoadedSql<'_>, error: QueryTypeError, count: usize) -> Error {
    match &error {
        QueryTypeError::MissingColumnAlias {
            span: Some(span), ..
        } => sql.error(format!(
            "{error} at SQL line {}, column {}",
            span.start_line, span.start_column
        )),
        QueryTypeError::UnresolvedParameter { name } => undeclared_parameter(sql, name, count),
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

fn merge(
    projection: &mut Projection<'_>,
    columns: &[Column<'_>],
    sql: &LoadedSql<'_>,
) -> Result<()> {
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
        if expected.postgres_type != column.postgres_type {
            return Err(sql.error(format!(
                "result column {:?} uses a different PostgreSQL codec type from query {first_method:?}; cast both projections to the same PostgreSQL type",
                column.name,
            )));
        }
        expected.nullable |= column.nullable;
    }
    Ok(())
}

enum MethodResult<'a> {
    Rows { bound: RowBound, borrows: bool },
    Scalar(Scalar<'a>),
    Command,
}

fn method(
    query: &Query,
    execution: &Execution,
    runtime: &TokenStream,
    result: MethodResult<'_>,
    formats: Option<&TokenStream>,
) -> TokenStream {
    let name = &query.name;
    let sql = &execution.postgres;
    #[cfg(feature = "sqlite")]
    let sqlite_arg = execution.sqlite.as_ref().map_or_else(
        || quote!(::core::option::Option::None,),
        |sqlite| quote!(::core::option::Option::Some(#sqlite),),
    );
    #[cfg(not(feature = "sqlite"))]
    let sqlite_arg = TokenStream::new();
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
    let typed = formats.is_some()
        || execution
            .bindings
            .iter()
            .any(|binding| binding.postgres_type.is_some());
    #[cfg(feature = "sqlite")]
    let portable = typed && execution.sqlite_override;
    #[cfg(not(feature = "sqlite"))]
    let portable = false;
    let execute = if formats.is_some() {
        quote!(execute_with_formats)
    } else {
        match (matches!(result, MethodResult::Command), typed, portable) {
            (false, false, _) => quote!(execute),
            (false, true, false) => quote!(execute_with_types),
            (false, true, true) => quote!(execute_with_portable_types),
            (true, false, _) => quote!(execute_command),
            (true, true, false) => quote!(execute_command_with_types),
            (true, true, true) => quote!(execute_command_with_portable_types),
        }
    };
    let invocation = if typed {
        let bindings = execution.bindings.iter().map(|binding| {
            let value = &binding.value;
            #[cfg(feature = "sqlite")]
            if portable {
                return binding.portable_value.as_ref().unwrap_or(value).clone();
            }
            if binding.postgres_type.is_some() {
                quote!(#value)
            } else {
                quote!(#value as &(dyn #runtime::rowframe::postgres::ToSql + ::core::marker::Sync))
            }
        });
        let inferred = quote!(#runtime::__private::SqlParameterType::Inferred);
        let types = execution
            .bindings
            .iter()
            .map(|binding| binding.postgres_type.as_ref().unwrap_or(&inferred));
        let formats = formats.map(|formats| quote!(, #formats));
        quote!(#runtime::QueryExecutor::#execute(
            #connection, #sql, #sqlite_arg [#(#bindings),*], [#(#types),*] #formats,
        ))
    } else {
        let bindings = execution.bindings.iter().map(|binding| &binding.value);
        quote!(#runtime::QueryExecutor::#execute(#connection, #sql, #sqlite_arg [#(#bindings),*]))
    };
    let lifetime = Lifetime::new("'__rowframe_conn", Span::mixed_site());
    let executor = Ident::new("__RowframeQueryExecutor", Span::mixed_site());
    let response_type = quote!(#executor::Response<#lifetime>);
    let (output, body) = match result {
        MethodResult::Command => (
            quote!(#runtime::rowframe::postgres::ExecuteResult),
            quote!(#invocation.await),
        ),
        MethodResult::Scalar(scalar) => scalar.method(&invocation, &response_type, runtime),
        MethodResult::Rows { bound, borrows } => {
            let (output, convert) = match (bound, borrows) {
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
            (
                output,
                quote! {
                    let response = #invocation.await?;
                    let response = #runtime::rowframe::TypedResponse::<_, Self>::new(response);
                    #convert
                },
            )
        }
    };

    quote! {
        pub async fn #name<#lifetime, #executor: #runtime::QueryExecutor>(
            #connection: &#lifetime mut #executor,
            #(#args),*
        ) -> ::core::result::Result<#output, #runtime::rowframe::Error> {
            #body
        }
    }
}
