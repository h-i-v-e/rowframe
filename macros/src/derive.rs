use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields, GenericParam, Lifetime, Result};

pub(crate) fn expand(item: &DeriveInput, runtime: &TokenStream) -> Result<TokenStream> {
    let Data::Struct(data) = &item.data else {
        return Err(Error::new(item.ident.span(), "FromRow requires a struct"));
    };
    let target = &item.ident;
    let borrows = match item.generics.params.first() {
        None => false,
        Some(GenericParam::Lifetime(lifetime))
            if item.generics.params.len() == 1
                && lifetime.bounds.is_empty()
                && item.generics.where_clause.is_none() =>
        {
            true
        }
        _ => {
            return Err(Error::new_spanned(
                &item.generics,
                "FromRow supports structs with at most one unbounded row lifetime",
            ));
        }
    };
    if let Some(where_clause) = &item.generics.where_clause {
        return Err(Error::new_spanned(
            where_clause,
            "FromRow does not support a where clause",
        ));
    }

    let decoder = Decoder::new(data.fields.len(), runtime);
    let next_field = |index| decoder.field(index, None);
    Ok(decoder.implementation(
        target,
        borrows,
        match &data.fields {
            Fields::Named(named) => {
                let fields = named.named.iter().enumerate().map(|(index, field)| {
                    let ident = &field.ident;
                    let value = next_field(index);
                    quote!(#ident: #value)
                });
                quote!(#target { #(#fields),* })
            }
            Fields::Unnamed(unnamed) => {
                let fields = (0..unnamed.unnamed.len()).map(next_field);
                quote!(#target(#(#fields),*))
            }
            Fields::Unit => quote!(#target),
        },
    ))
}

pub(crate) struct Decoder<'a> {
    fields: Ident,
    count: usize,
    runtime: &'a TokenStream,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(count: usize, runtime: &'a TokenStream) -> Self {
        Self {
            fields: Ident::new("__rowframe_fields", Span::mixed_site()),
            count,
            runtime,
        }
    }

    pub(crate) fn field(&self, index: usize, postgres_type: Option<&str>) -> TokenStream {
        self.field_with_null_check(index, postgres_type, false)
    }

    pub(crate) fn field_with_null_check(
        &self,
        index: usize,
        postgres_type: Option<&str>,
        required: bool,
    ) -> TokenStream {
        let Self {
            fields,
            count,
            runtime,
        } = self;
        let field = quote! {
            #fields.next().ok_or(#runtime::rowframe::Error::ColumnCount {
                expected: #count,
                actual: #index,
            })??
        };
        let field = if required {
            quote!({
                let field = #field;
                if field.is_null() {
                    return ::core::result::Result::Err(#runtime::rowframe::Error::NullField);
                }
                field
            })
        } else {
            field
        };
        match postgres_type {
            Some(ty) => quote!(#runtime::rowframe::FromSql::from_sql_typed(#field, #ty)?),
            None => quote!(#runtime::rowframe::FromSql::from_sql(#field)?),
        }
    }

    pub(crate) fn implementation(
        &self,
        target: &Ident,
        borrows: bool,
        value: TokenStream,
    ) -> TokenStream {
        let row = Lifetime::new("'__rowframe_row", Span::mixed_site());
        let (implementor, output) = if borrows {
            (quote!(#target<'_>), quote!(#target<#row>))
        } else {
            (quote!(#target), quote!(Self))
        };

        self.implementation_with_output(implementor, &row, output, value)
    }

    pub(crate) fn implementation_with_output(
        &self,
        implementor: TokenStream,
        row: &Lifetime,
        output: TokenStream,
        value: TokenStream,
    ) -> TokenStream {
        let Self {
            fields,
            count,
            runtime,
        } = self;

        quote! {
        #[automatically_derived]
        impl #runtime::rowframe::FromRow for #implementor {
            type Output<#row> = #output;

            fn from_row<#row>(
                row: #runtime::rowframe::Row<#row>,
            ) -> ::core::result::Result<Self::Output<#row>, #runtime::rowframe::Error> {
                let mut #fields = row.fields();
                let value = #value;
                if #fields.next().transpose()?.is_some() {
                    let actual = #fields.try_fold(#count + 1usize, |count, field| {
                        field.map(|_| count + 1)
                    })?;
                    return ::core::result::Result::Err(#runtime::rowframe::Error::ColumnCount {
                        expected: #count,
                        actual,
                    });
                }
                ::core::result::Result::Ok(value)
            }
        }
        }
    }
}
