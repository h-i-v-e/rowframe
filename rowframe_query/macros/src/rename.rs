#[derive(Clone, Copy)]
pub(crate) enum RenameCase {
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
    pub(crate) fn parse(style: &str) -> Option<Self> {
        Some(match style {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            _ => return None,
        })
    }

    pub(crate) fn field(self, field: &str) -> String {
        // Match Serde's rules for conventional snake_case field names.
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
                if matches!(self, Self::Camel) {
                    lowercase_first(&mut name);
                }
                name
            }
        }
    }

    pub(crate) fn variant(self, variant: &str) -> String {
        match self {
            Self::Pascal => variant.to_owned(),
            Self::Lower => variant.to_ascii_lowercase(),
            Self::Upper => variant.to_ascii_uppercase(),
            Self::Camel => {
                let mut name = variant.to_owned();
                lowercase_first(&mut name);
                name
            }
            style => {
                let separator = match style {
                    Self::Kebab | Self::ScreamingKebab => '-',
                    _ => '_',
                };
                let mut name = String::with_capacity(variant.len());
                for (index, ch) in variant.char_indices() {
                    if index > 0 && ch.is_uppercase() {
                        name.push(separator);
                    }
                    name.push(match style {
                        Self::ScreamingSnake | Self::ScreamingKebab => ch.to_ascii_uppercase(),
                        _ => ch.to_ascii_lowercase(),
                    });
                }
                name
            }
        }
    }
}

fn lowercase_first(name: &mut str) {
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_lowercase();
    }
}
