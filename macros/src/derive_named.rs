use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, Error, Field, Fields, Lifetime, LitStr, Result, parse_quote};

pub(crate) fn expand(item: &DeriveInput, runtime: &TokenStream) -> Result<TokenStream> {
    let Data::Struct(data) = &item.data else {
        return Err(Error::new(
            item.ident.span(),
            "FromNamedRow requires a named struct",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(Error::new_spanned(
            &data.fields,
            "FromNamedRow requires named fields",
        ));
    };
    if let Some(attr) = item
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("rowframe"))
    {
        return Err(Error::new_spanned(
            attr,
            "rowframe options are only supported on fields",
        ));
    }

    let target = &item.ident;
    let (_, target_generics, _) = item.generics.split_for_impl();
    let mut lifetime_name = "__rowframe_row".to_owned();
    while item
        .generics
        .lifetimes()
        .any(|param| param.lifetime.ident == lifetime_name)
    {
        lifetime_name.push('_');
    }
    let lifetime = Lifetime::new(&format!("'{lifetime_name}"), Span::mixed_site());
    let row = Ident::new("__rowframe_row", Span::mixed_site());
    let mut generics = item.generics.clone();
    generics.params.insert(0, parse_quote!(#lifetime));

    let fields = fields
        .named
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let ty = &field.ty;
            let (bound, value) = match Source::parse(field)? {
                Source::Column { name, json } => {
                    let (decoder, unwrap_json) = if json {
                        (quote!(#runtime::rowframe::sqlite::Json<#ty>), quote!(.0))
                    } else {
                        (quote!(#ty), TokenStream::new())
                    };
                    (
                        parse_quote!(#decoder: #runtime::rowframe::sqlite::FromSqlite<#lifetime>),
                        quote!(#row.try_get::<#decoder, _>(#name)? #unwrap_json),
                    )
                }
                Source::Flatten => (
                    parse_quote!(#ty: #runtime::FromNamedRow<#lifetime>),
                    quote!(<#ty as #runtime::FromNamedRow<#lifetime>>::from_row(#row)?),
                ),
                Source::Skip => (
                    parse_quote!(#ty: ::core::default::Default),
                    quote!(<#ty as ::core::default::Default>::default()),
                ),
            };
            generics.make_where_clause().predicates.push(bound);
            Ok(quote!(#ident: #value))
        })
        .collect::<Result<Vec<_>>>()?;

    let (impl_generics, _, where_clause) = generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #runtime::FromNamedRow<#lifetime> for #target #target_generics
            #where_clause
        {
            fn from_row(
                #row: &#lifetime #runtime::rowframe::sqlite::SqliteRow,
            ) -> ::core::result::Result<Self, #runtime::Error> {
                ::core::result::Result::Ok(Self { #(#fields),* })
            }
        }
    })
}

enum Source {
    Column { name: LitStr, json: bool },
    Flatten,
    Skip,
}

enum FieldMode {
    Json,
    Flatten,
    Skip,
}

impl Source {
    fn parse(field: &Field) -> Result<Self> {
        let mut rename = None;
        let mut mode = None;
        for attr in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("rowframe"))
        {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    if rename.is_some() {
                        return Err(meta.error("duplicate rename"));
                    }
                    rename = Some(meta.value()?.parse::<LitStr>()?);
                    return Ok(());
                }

                if mode.is_some() {
                    return Err(meta.error("choose one of json, flatten, or skip"));
                }
                mode = Some(if meta.path.is_ident("json") {
                    FieldMode::Json
                } else if meta.path.is_ident("flatten") {
                    FieldMode::Flatten
                } else if meta.path.is_ident("skip") {
                    FieldMode::Skip
                } else {
                    return Err(meta.error("expected rename, json, flatten, or skip"));
                });
                Ok(())
            })?;
        }

        let column_name = |rename: Option<LitStr>| {
            rename.unwrap_or_else(|| {
                let field = field.ident.as_ref().expect("named field");
                LitStr::new(&field.unraw().to_string(), field.span())
            })
        };
        match (mode, rename) {
            (mode @ (None | Some(FieldMode::Json)), rename) => Ok(Self::Column {
                name: column_name(rename),
                json: matches!(mode, Some(FieldMode::Json)),
            }),
            (Some(FieldMode::Flatten | FieldMode::Skip), Some(name)) => Err(Error::new_spanned(
                name,
                "rename cannot be used with flatten or skip",
            )),
            (Some(FieldMode::Flatten), None) => Ok(Self::Flatten),
            (Some(FieldMode::Skip), None) => Ok(Self::Skip),
        }
    }
}
