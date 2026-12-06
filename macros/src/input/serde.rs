use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use proc_macro2::Span;
use syn::{
    Error, Ident, LitStr, Result, Token,
    ext::IdentExt,
    parenthesized,
    parse::{Parse, ParseStream},
};

mod kw {
    syn::custom_keyword!(all);
    syn::custom_keyword!(only);
}

type FieldOptions<T> = BTreeMap<String, (Span, T)>;

pub(crate) struct SerdeOptions {
    pub(super) omit_null: Option<OmitNull>,
    pub(super) rename: Option<Rename>,
}

pub(crate) struct SerdeField {
    pub(crate) name: String,
    pub(crate) omit_null: bool,
}

impl SerdeOptions {
    pub(crate) fn resolve<'a>(
        &self,
        columns: impl IntoIterator<Item = (&'a Ident, &'a str, bool)>,
    ) -> Result<Vec<SerdeField>> {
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
        if let Some(OmitNull::Only(fields)) = &self.omit_null {
            validate_fields(fields, &projected, "omit_null")?;
        }
        if let Some(rename) = &self.rename {
            validate_fields(&rename.fields, &projected, "rename")?;
        }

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
                let name = match override_name(field) {
                    Some(name) => name.value(),
                    None => match case {
                        Some((case, _)) => case.apply(field),
                        None => (*sql_name).to_owned(),
                    },
                };
                let omit_null = *nullable
                    && match &self.omit_null {
                        Some(OmitNull::All) => true,
                        Some(OmitNull::Only(fields)) => fields.contains_key(field),
                        None => false,
                    };
                SerdeField { name, omit_null }
            })
            .collect::<Vec<_>>();

        let mut used_names = BTreeMap::new();
        for ((field, field_span, ..), output) in columns.iter().zip(&fields) {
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
        let case = all.then(|| RenameCase::parse(&content)).transpose()?;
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

fn parse_fields<T>(
    input: ParseStream<'_>,
    option: &str,
    parse_value: impl Fn(ParseStream<'_>) -> Result<T>,
) -> Result<FieldOptions<T>> {
    let mut fields = BTreeMap::new();
    while !input.is_empty() {
        let field = input.call(Ident::parse_any)?;
        let span = field.span();
        match fields.entry(field.unraw().to_string()) {
            Entry::Vacant(entry) => entry.insert((span, parse_value(input)?)),
            Entry::Occupied(entry) => {
                return Err(Error::new(
                    span,
                    format!("duplicate field `{}` in `{option}`", entry.key()),
                ));
            }
        };
        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
    }
    Ok(fields)
}

fn validate_fields<T>(
    fields: &FieldOptions<T>,
    projected: &BTreeSet<&str>,
    option: &str,
) -> Result<()> {
    for (field, (span, _)) in fields {
        if !projected.contains(field.as_str()) {
            return Err(Error::new(
                *span,
                format!("unknown field `{field}` in `{option}`"),
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum RenameCase {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameCase {
    fn parse(input: ParseStream<'_>) -> Result<(Self, Span)> {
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
        let case = match style.as_str() {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            _ => {
                return Err(Error::new(
                    span,
                    format!("unknown Serde rename style {style:?}"),
                ));
            }
        };
        Ok((case, span))
    }

    fn apply(self, field: &str) -> String {
        // Match Serde's field rules, which assume conventional snake_case Rust identifiers.
        match self {
            Self::Lower | Self::Snake => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => field.to_ascii_uppercase().replace('_', "-"),
            Self::Pascal | Self::Camel => {
                let mut name = String::with_capacity(field.len());
                for word in field.split('_') {
                    let mut chars = word.chars();
                    if let Some(first) = chars.next() {
                        name.push(first.to_ascii_uppercase());
                        name.push_str(chars.as_str());
                    }
                }
                // A one-byte slice succeeds only when the first character is ASCII.
                if let (Self::Camel, Some(first)) = (self, name.get_mut(..1)) {
                    first.make_ascii_lowercase();
                }
                name
            }
        }
    }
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
            };
            let fields = options
                .resolve([(&field, "user_id", false), (&unicode, "éclair_name", false)])
                .unwrap();
            assert_eq!(fields[0].name, expected, "{style}");
            assert_eq!(fields[1].name, expected_unicode, "{style}");
        }
    }
}
