use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields, GenericParam, Lifetime, Result};

pub(crate) fn expand(item: &DeriveInput, runtime: &TokenStream) -> Result<TokenStream> {
    let Data::Struct(data) = &item.data else {
        return Err(Error::new(item.ident.span(), "FromRow requires a struct"));
    };
    let target = &item.ident;
    let row = Lifetime::new("'__rowframe_row", Span::mixed_site());
    let (implementor, output) = match item.generics.params.first() {
        None => (quote!(#target), quote!(Self)),
        Some(GenericParam::Lifetime(lifetime))
            if item.generics.params.len() == 1
                && lifetime.bounds.is_empty()
                && item.generics.where_clause.is_none() =>
        {
            (quote!(#target<'_>), quote!(#target<#row>))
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

    let fields = syn::Ident::new("__rowframe_fields", Span::mixed_site());
    let count = data.fields.len();
    let next_field = |index| {
        quote! {
            ::core::convert::TryInto::try_into(
                #fields.next().ok_or(#runtime::rowframe::Error::ColumnCount {
                    expected: #count,
                    actual: #index,
                })??
            )?
        }
    };
    let value = match &data.fields {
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
    };

    Ok(quote! {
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
    })
}
