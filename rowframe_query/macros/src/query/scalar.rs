use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use schema_conform::QueryDescription;
use syn::{Lifetime, Result};

use crate::{derive::Decoder, input::LoadedSql};

use super::{
    method::MethodResult,
    types::{Mappings, RustType},
};

pub(super) struct Scalar<'a> {
    ty: RustType<'a>,
    postgres_type: Option<String>,
    nullable: bool,
    pub(super) text_format: bool,
}

impl<'a> Scalar<'a> {
    pub(super) fn describe(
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
        Ok(Self {
            ty,
            postgres_type,
            nullable: column.nullable,
            text_format,
        })
    }

    pub(super) fn projection(&self, runtime: &TokenStream) -> MethodResult {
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
        MethodResult {
            definition: quote! {
                struct #marker {}
                #implementation
            },
            decoder: quote!(#marker),
            projection,
            value: ty,
            borrows: self.ty.borrows(),
        }
    }
}
