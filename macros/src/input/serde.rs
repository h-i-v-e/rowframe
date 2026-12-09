use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::Span;
use syn::{
    Error, Ident, LitStr, Result, Token,
    ext::IdentExt,
    parenthesized,
    parse::{Parse, ParseStream},
};

use super::{FieldOptions, parse_fields, validate_fields};
use crate::rename::RenameCase;

mod kw {
    syn::custom_keyword!(all);
    syn::custom_keyword!(only);
}

pub(crate) struct SerdeOptions {
    pub(super) omit_null: Option<OmitNull>,
    pub(super) rename: Option<Rename>,
    pub(super) skip: FieldOptions<()>,
}

pub(crate) struct SerdeField {
    pub(crate) name: String,
    pub(crate) omit_null: bool,
}

impl SerdeOptions {
    pub(crate) fn resolve<'a>(
        &self,
        columns: impl IntoIterator<Item = (&'a Ident, &'a str, bool)>,
    ) -> Result<Vec<Option<SerdeField>>> {
        let columns = columns
            .into_iter()
            .map(|(field, sql_name, nullable)| {
                (field.unraw().to_string(), field.span(), sql_name, nullable)
            })
            .collect::<Vec<_>>();
        let projected = columns
            .iter()
            .map(|(field, ..)| field.as_str())
            .collect::<BTreeSet<_>>();
        let has_field = |field: &str| projected.contains(field);
        if let Some(OmitNull::Only(fields)) = &self.omit_null {
            validate_fields(fields, "omit_null", has_field)?;
        }
        if let Some(rename) = &self.rename {
            validate_fields(&rename.fields, "rename", has_field)?;
        }
        validate_fields(&self.skip, "skip", has_field)?;

        let rename = self.rename.as_ref();
        let case = rename.and_then(|rename| rename.case);
        let override_name = |field: &str| {
            rename
                .and_then(|rename| rename.fields.get(field))
                .map(|(_, name)| name)
        };
        let fields = columns
            .iter()
            .map(|(field, _, sql_name, nullable)| {
                if self.skip.contains_key(field) {
                    return None;
                }
                let name = match override_name(field) {
                    Some(name) => name.value(),
                    None => match case {
                        Some((case, _)) => case.field(field),
                        None => (*sql_name).to_owned(),
                    },
                };
                let omit_null = *nullable
                    && match &self.omit_null {
                        Some(OmitNull::All) => true,
                        Some(OmitNull::Only(fields)) => fields.contains_key(field),
                        None => false,
                    };
                Some(SerdeField { name, omit_null })
            })
            .collect::<Vec<_>>();

        let mut used_names = BTreeMap::new();
        for ((field, field_span, ..), output) in columns.iter().zip(&fields) {
            let Some(output) = output else { continue };
            if let Some(previous) = used_names.insert(output.name.as_str(), field.as_str()) {
                let span = override_name(field)
                    .or_else(|| override_name(previous))
                    .map(LitStr::span)
                    .or_else(|| case.map(|(_, span)| span))
                    .unwrap_or(*field_span);
                return Err(Error::new(
                    span,
                    format!(
                        "duplicate serialized field name {:?} for fields `{previous}` and `{field}`",
                        output.name,
                    ),
                ));
            }
        }
        Ok(fields)
    }
}

pub(super) enum OmitNull {
    All,
    Only(FieldOptions<()>),
}

impl Parse for OmitNull {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mode = input.lookahead1();
        if mode.peek(kw::all) {
            input.parse::<kw::all>()?;
            Ok(Self::All)
        } else if mode.peek(kw::only) {
            input.parse::<kw::only>()?;
            let content;
            parenthesized!(content in input);
            Ok(Self::Only(parse_fields(&content, "omit_null", |_| Ok(()))?))
        } else {
            Err(mode.error())
        }
    }
}

pub(super) struct Rename {
    case: Option<(RenameCase, Span)>,
    fields: FieldOptions<LitStr>,
}

impl Parse for Rename {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mode = input.lookahead1();
        let all = if mode.peek(kw::all) {
            input.parse::<kw::all>()?;
            true
        } else if mode.peek(kw::only) {
            input.parse::<kw::only>()?;
            false
        } else {
            return Err(mode.error());
        };
        let content;
        parenthesized!(content in input);
        let case = all.then(|| parse_case(&content)).transpose()?;
        if all && !content.is_empty() {
            content.parse::<Token![,]>()?;
        }
        let fields = parse_fields(&content, "rename", |input| {
            input.parse::<Token![=>]>()?;
            input.parse()
        })?;
        Ok(Self { case, fields })
    }
}

fn parse_case(input: ParseStream<'_>) -> Result<(RenameCase, Span)> {
    let lookahead = input.lookahead1();
    let (style, span) = if lookahead.peek(LitStr) {
        let literal = input.parse::<LitStr>()?;
        (literal.value(), literal.span())
    } else if lookahead.peek(Ident) {
        let ident = input.parse::<Ident>()?;
        (ident.to_string(), ident.span())
    } else {
        return Err(lookahead.error());
    };
    let case = RenameCase::parse(&style)
        .ok_or_else(|| Error::new(span, format!("unknown Serde rename style {style:?}")))?;
    Ok((case, span))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_styles_follow_serde_field_rules() {
        let field = syn::parse_str("r#user_id").unwrap();
        let unicode = syn::parse_str("r#éclair_name").unwrap();
        let examples = [
            ("lowercase", "user_id", "éclair_name"),
            ("UPPERCASE", "USER_ID", "éCLAIR_NAME"),
            ("PascalCase", "UserId", "éclairName"),
            ("camelCase", "userId", "éclairName"),
            ("snake_case", "user_id", "éclair_name"),
            ("SCREAMING_SNAKE_CASE", "USER_ID", "éCLAIR_NAME"),
            (r#""kebab-case""#, "user-id", "éclair-name"),
            (r#""SCREAMING-KEBAB-CASE""#, "USER-ID", "éCLAIR-NAME"),
        ];
        for (style, expected, expected_unicode) in examples {
            let options = SerdeOptions {
                omit_null: None,
                rename: Some(syn::parse_str(&format!("all({style})")).unwrap()),
                skip: FieldOptions::new(),
            };
            let fields = options
                .resolve([(&field, "user_id", false), (&unicode, "éclair_name", false)])
                .unwrap();
            assert_eq!(fields[0].as_ref().unwrap().name, expected, "{style}");
            assert_eq!(
                fields[1].as_ref().unwrap().name,
                expected_unicode,
                "{style}"
            );
        }
    }
}
