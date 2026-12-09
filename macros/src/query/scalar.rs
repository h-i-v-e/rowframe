use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use schema_conform::{QueryDescription, RowBound};
use syn::{Lifetime, Result};

use crate::{
    derive::Decoder,
    input::{LoadedSql, Query, ScalarResult},
};

use super::types::{Mappings, RustType};

pub(super) struct Scalar<'a> {
    ty: RustType<'a>,
    postgres_type: Option<String>,
    nullable: bool,
    pub(super) text_format: bool,
    result: ScalarResult,
}

impl<'a> Scalar<'a> {
    pub(super) fn describe(
        query: &Query,
        sql: &LoadedSql<'_>,
        description: QueryDescription,
        owned: bool,
        mappings: &Mappings<'a>,
    ) -> Result<Self> {
        let [column] = description.columns.as_slice() else {
            return Err(sql.error(format_args!(
                "expected exactly one result column for a scalar query, got {}",
                description.columns.len()
            )));
        };
        let ty = RustType::output(&column.column_type, owned, mappings).map_err(|reason| {
            sql.error(format_args!(
                "result column ({:?}) has unsupported PostgreSQL type {:?}; {reason}",
                column.name, column.column_type
            ))
        })?;
        let postgres_type = ty.metadata(&column.column_type);
        let text_format = mappings.needs_text(&column.column_type).map_err(|reason| {
            sql.error(format_args!("result column ({:?}): {reason}", column.name))
        })?;
        let result = query.scalar_result.unwrap_or(match description.row_bound {
            RowBound::AtMostOne => ScalarResult::Optional,
            RowBound::Unknown => ScalarResult::Many,
        });
        Ok(Self {
            ty,
            postgres_type,
            nullable: column.nullable,
            text_format,
            result,
        })
    }

    pub(super) fn method(
        &self,
        invocation: &TokenStream,
        response_type: &TokenStream,
        runtime: &TokenStream,
    ) -> (TokenStream, TokenStream) {
        let row = Lifetime::new("'__rowframe_row", Span::mixed_site());
        let marker = Ident::new("__RowframeScalar", Span::mixed_site());
        let ty = self.ty.tokens(&row, runtime);
        let ty = if self.nullable {
            quote!(::core::option::Option<#ty>)
        } else {
            ty
        };
        let decoder = Decoder::new(1, runtime);
        let implementation = decoder.implementation_with_output(
            quote!(#marker),
            &row,
            ty.clone(),
            decoder.field(0, self.postgres_type.as_deref()),
        );
        let projection = quote!(impl for<#row> #runtime::rowframe::FromRow<Output<#row> = #ty>);
        let (output, convert) = match (self.result, self.ty.borrows()) {
            (ScalarResult::Many, _) => (
                quote!(#runtime::rowframe::TypedResponse<#response_type, #projection>),
                quote!(::core::result::Result::Ok(#runtime::rowframe::TypedResponse::<_, #marker>::new(response))),
            ),
            (ScalarResult::Optional, true) => (
                quote!(::core::option::Option<#runtime::rowframe::SingleRow<#response_type, #projection>>),
                quote!(#runtime::rowframe::TypedResponse::<_, #marker>::new(response).into_single_row()),
            ),
            (ScalarResult::One, true) => (
                quote!(#runtime::rowframe::SingleRow<#response_type, #projection>),
                quote!(#runtime::rowframe::TypedResponse::<_, #marker>::new(response)
                    .into_single_row()?.ok_or(#runtime::rowframe::Error::NoRows)),
            ),
            (ScalarResult::Optional, false) => (
                quote!(::core::option::Option<#ty>),
                quote!(#runtime::__private::optional_scalar::<#marker, _>(response)),
            ),
            (ScalarResult::One, false) => (
                ty,
                quote!(#runtime::__private::optional_scalar::<#marker, _>(response)?
                    .ok_or(#runtime::rowframe::Error::NoRows)),
            ),
        };
        (
            output,
            quote! {
                struct #marker {}
                #implementation
                let response = #invocation.await?;
                #convert
            },
        )
    }
}
