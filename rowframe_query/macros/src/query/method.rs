use std::collections::BTreeMap;

use proc_macro2::{Ident, Span, TokenStream};
use quote::{format_ident, quote};
use syn::{Lifetime, ext::IdentExt};

use super::{Binding, Execution, ParameterType};
use crate::input::{Query, ResultMode};

pub(super) struct MethodResult {
    pub definition: TokenStream,
    pub decoder: TokenStream,
    pub projection: TokenStream,
    pub value: TokenStream,
    pub borrows: bool,
}

impl MethodResult {
    pub(super) fn row(borrows: bool) -> Self {
        Self {
            definition: TokenStream::new(),
            decoder: quote!(Self),
            projection: quote!(Self),
            value: quote!(Self),
            borrows,
        }
    }

    fn buffered(
        &self,
        mode: ResultMode,
        runtime: &TokenStream,
        executor: &Ident,
        lifetime: &Lifetime,
    ) -> (TokenStream, TokenStream) {
        let Self {
            decoder,
            projection,
            value,
            ..
        } = self;
        let response = quote!(#executor::Response<#lifetime>);
        let retain = quote!(<#executor as #runtime::QueryExecutor>::retain(__rowframe_buffer)?);
        let typed = quote!(#runtime::TypedResponse::<_, #decoder>);
        if mode == ResultMode::Many {
            return (
                quote!(#runtime::TypedResponse<#response, #projection>),
                quote!(::core::result::Result::Ok(#typed::new(#retain))),
            );
        }
        let (ty, optional) = if self.borrows {
            (
                quote!(#runtime::SingleRow<#response, #projection>),
                quote!(#typed::new(#retain).into_single_row()),
            )
        } else {
            // Decode while the receive buffer still belongs to the connection.
            (
                quote!(#value),
                quote!(#typed::new(__rowframe_buffer).into_optional()),
            )
        };
        if mode == ResultMode::One {
            (ty, quote!(#optional?.ok_or(#runtime::Error::NoRows)))
        } else {
            (quote!(::core::option::Option<#ty>), optional)
        }
    }
}

pub(super) fn method(
    query: &Query,
    execution: &Execution,
    runtime: &TokenStream,
    mode: ResultMode,
    result: Option<MethodResult>,
    formats: Option<&TokenStream>,
) -> TokenStream {
    let name = &query.name;
    let sql = &execution.sql;
    let args = query.params.iter().map(|param| {
        let name = &param.name;
        let ty = &param.ty;
        quote!(#name: #ty)
    });
    let connection = argument(query, "__rowframe_connection");
    let batch_size = argument(query, "__rowframe_batch_size");
    let extra =
        (mode == ResultMode::Batches).then(|| quote!(#batch_size: ::core::num::NonZeroU32,));
    let lifetime = Lifetime::new("'__rowframe_conn", Span::mixed_site());
    let executor = Ident::new("__RowframeQueryExecutor", Span::mixed_site());
    let (resolve, bindings) = bind(&execution.bindings, runtime, &connection);
    let execute = quote!(#runtime::QueryExecutor);
    let docs = method_docs(mode, result.as_ref());
    let (output, body) = if let Some(shape) = result {
        let definition = &shape.definition;
        let pg = quote!(#runtime::rowframe::postgres);
        let formats = match formats {
            Some(columns) => quote!(#pg::PostgresFormats::PerColumn(#columns)),
            None => quote!(#pg::PostgresFormats::Uniform(#pg::PostgresFormat::Binary)),
        };
        let input = quote!(#connection, #sql, &[#(#bindings),*], #formats);
        if mode == ResultMode::Batches {
            let projection = &shape.projection;
            let decoder = &shape.decoder;
            (
                quote!(#runtime::TypedPostgresRowBatches<#lifetime, #executor::Stream, #projection>),
                quote! {
                    #definition
                    #execute::start_batches(#input, #batch_size).await
                        .map(#runtime::TypedPostgresRowBatches::<_, #decoder>::new)
                },
            )
        } else {
            let (output, convert) = shape.buffered(mode, runtime, &executor, &lifetime);
            (
                output,
                quote! {
                    #definition
                    let __rowframe_buffer = #execute::query_buffer(#input).await?;
                    #convert
                },
            )
        }
    } else {
        (
            quote!(#runtime::ExecuteResult),
            quote!(#execute::execute_command(#connection, #sql, [#(#bindings),*]).await),
        )
    };

    quote! {
        #[doc = #docs]
        pub async fn #name<#lifetime, #executor: #execute>(
            #connection: &#lifetime mut #executor,
            #(#args,)*
            #extra
        ) -> ::core::result::Result<#output, #runtime::Error> {
            #resolve
            #body
        }
    }
}

// Avoid embedding SQL literals or local source paths in downstream public docs.
fn method_docs(mode: ResultMode, result: Option<&MethodResult>) -> &'static str {
    let Some(shape) = result else {
        return "Execute the command and return its metadata. Use `rows_affected()` for the count.";
    };
    match mode {
        ResultMode::Many => "Buffer the result. Call `rows()` to decode each item on demand.",
        ResultMode::Batches => {
            "Fetch rows in batches. Pass the row limit last. Read `next_batch()` through `None` \
             or call `close().await` before stopping early."
        }
        ResultMode::Optional if shape.borrows => {
            "Return `None` for no rows or a handle for one row. Use `project()` to borrow the \
             result. Additional rows produce `Error::TooManyRows`."
        }
        ResultMode::Optional => {
            "Decode at most one result. No rows yield `None`. Additional rows produce \
             `Error::TooManyRows`."
        }
        ResultMode::One if shape.borrows => {
            "Retain exactly one row. Use `project()` to borrow the result. An empty or multi-row \
             response produces `Error::NoRows` or `Error::TooManyRows`."
        }
        ResultMode::One => {
            "Decode exactly one result. An empty or multi-row response produces `Error::NoRows` \
             or `Error::TooManyRows`."
        }
    }
}

fn argument(query: &Query, base: &str) -> Ident {
    let mut name = base.to_owned();
    while query.params.iter().any(|param| param.name.unraw() == name) {
        name.push('_');
    }
    Ident::new(&name, Span::mixed_site())
}

// Resolve each custom scalar/array pair once. Built-ins need no lookup future,
// and native values can go straight to the PostgreSQL encoder.
fn bind(
    bindings: &[Binding],
    runtime: &TokenStream,
    connection: &Ident,
) -> (TokenStream, Vec<TokenStream>) {
    let mut resolved = BTreeMap::new();
    let mut resolve = TokenStream::new();
    let mut params = Vec::with_capacity(bindings.len());
    for (index, binding) in bindings.iter().enumerate() {
        let value = &binding.value;
        let ty = match &binding.postgres_type {
            None => {
                params.push(value.clone());
                continue;
            }
            Some(ParameterType::Builtin(ty)) => quote!(#runtime::rowframe::postgres::types::#ty),
            Some(ParameterType::Named {
                schema,
                name,
                array,
            }) => {
                let oids = resolved.entry((schema, name)).or_insert_with(|| {
                    let local = format_ident!("__rowframe_oids_{index}", span = Span::mixed_site());
                    resolve.extend(quote! {
                        let #local = #runtime::QueryExecutor::type_oids(
                            #connection, #schema, #name,
                        ).await?;
                    });
                    local
                });
                if *array {
                    params.push(quote!(&#runtime::__private::ArrayParameter(#value, #oids)));
                    continue;
                }
                quote!(#oids.scalar)
            }
        };
        params.push(quote!(&#runtime::__private::TypedParameter(#value, #ty)));
    }
    (resolve, params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_distinct_custom_types_emit_catalog_lookups() {
        let custom = |schema: &str, array| Binding {
            value: quote!(value),
            postgres_type: Some(ParameterType::Named {
                schema: schema.into(),
                name: "state".into(),
                array,
            }),
        };
        let bindings = [
            Binding::native(quote!(&id)),
            Binding {
                value: quote!(uuid),
                postgres_type: Some(ParameterType::Builtin(format_ident!("Uuid"))),
            },
            custom("app", false),
            custom("app", true),
            custom("other", true),
            custom("other", false),
        ];
        let runtime = quote!(rf);
        let connection = format_ident!("conn");
        assert!(bind(&bindings[..2], &runtime, &connection).0.is_empty());
        let (lookups, params) = bind(&bindings, &runtime, &connection);
        let block: syn::Block = syn::parse_quote!({ #lookups });
        assert_eq!(block.stmts.len(), 2);
        assert_eq!(params.len(), bindings.len());
    }
}
