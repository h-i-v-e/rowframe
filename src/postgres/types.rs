use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use sqlparser::ast::{
    ArrayElemTypeDef, CastKind, DataType, Expr, Ident, ObjectName, ObjectNamePart, TypeModifier,
    Value,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
use crate::schema::PostgresExternalType;
use crate::{Error, model::QualifiedName, schema::PostgresExtension};

use super::parser::invalid_sql;
use super::sql::{valid_identifier, valid_schema};

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CustomTypes(BTreeMap<String, RegisteredType>);

#[derive(Clone, Debug, PartialEq)]
struct RegisteredType {
    name: QualifiedName,
    kind: CustomType,
    extension: Option<String>,
    explicit: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CustomType {
    Enum(Vec<String>),
    External,
}

struct ResolvedType<'a> {
    name: &'a str,
    registered: &'a RegisteredType,
    modifiers: &'a [TypeModifier],
    array: bool,
}

impl CustomTypes {
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) const EMPTY: Self = Self(BTreeMap::new());

    #[cfg(feature = "postgres-offline")]
    pub(super) fn register_catalog_type(
        &mut self,
        schema: &str,
        name: &str,
        labels: Option<Vec<String>>,
        extension: Option<String>,
    ) -> Result<(), Error> {
        let name = QualifiedName {
            schema: schema.into(),
            name: name.into(),
        };
        let ty = match labels {
            None => CustomType::External,
            Some(labels) => {
                validate_labels(&name, &labels)?;
                CustomType::Enum(labels)
            }
        };
        self.insert(name, ty, extension, true)
    }

    pub(super) fn from_external(names: &[&str]) -> Result<Self, Error> {
        let mut types = Self::default();
        for name in names {
            types.insert(parse_declared_name(name)?, CustomType::External, None, true)?;
        }
        Ok(types)
    }

    pub(super) fn register_extension(
        &mut self,
        extension: &PostgresExtension<'_>,
        schema: &str,
        declared: bool,
    ) -> Result<(), Error> {
        if !valid_schema(schema) {
            return Err(Error::InvalidSchema(format!(
                "invalid extension schema {schema}"
            )));
        }
        if extension.fixed_schema && schema != extension.default_schema {
            return Err(Error::InvalidSchema(format!(
                "extension {} requires schema {}",
                extension.name, extension.default_schema,
            )));
        }
        self.0.retain(|_, entry| {
            if entry.extension.as_deref() != Some(extension.name) {
                return true;
            }
            entry.extension = None;
            entry.explicit
        });
        for &name in extension.types {
            if !valid_identifier(name) {
                return Err(Error::InvalidSchema(format!(
                    "invalid extension type name {name}"
                )));
            }
            if !declared && self.0.contains_key(&canonical_name(schema, name)) {
                continue;
            }
            self.insert(
                QualifiedName {
                    schema: schema.into(),
                    name: name.into(),
                },
                CustomType::External,
                Some(extension.name.into()),
                false,
            )?;
        }
        Ok(())
    }

    pub(super) fn declare_enum(
        &mut self,
        name: &ObjectName,
        labels: Vec<Ident>,
    ) -> Result<(), Error> {
        let labels = labels
            .into_iter()
            .map(|label| {
                (label.quote_style == Some('\''))
                    .then_some(label.value)
                    .ok_or_else(|| Error::InvalidSchema(format!("invalid enum label in {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let name = declaration_name(name)?;
        validate_labels(&name, &labels)?;
        self.insert(name, CustomType::Enum(labels), None, true)
    }

    fn insert(
        &mut self,
        name: QualifiedName,
        kind: CustomType,
        extension: Option<String>,
        explicit: bool,
    ) -> Result<(), Error> {
        match self.0.entry(canonical_name(&name.schema, &name.name)) {
            Entry::Vacant(entry) => {
                entry.insert(RegisteredType {
                    name,
                    kind,
                    extension,
                    explicit,
                });
                Ok(())
            }
            Entry::Occupied(mut entry)
                if matches!(entry.get().kind, CustomType::External)
                    && matches!(kind, CustomType::Enum(_)) =>
            {
                *entry.get_mut() = RegisteredType {
                    name,
                    kind,
                    extension,
                    explicit,
                };
                Ok(())
            }
            Entry::Occupied(mut entry) if !explicit && entry.get().extension.is_none() => {
                if matches!(entry.get().kind, CustomType::External) {
                    entry.get_mut().extension = extension;
                }
                Ok(())
            }
            Entry::Occupied(entry) => Err(Error::InvalidSchema(format!(
                "duplicate PostgreSQL type {}",
                entry.key()
            ))),
        }
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn externals(&self) -> impl Iterator<Item = PostgresExternalType<'_>> {
        self.0.iter().filter_map(|(sql_name, entry)| {
            matches!(entry.kind, CustomType::External).then_some(PostgresExternalType {
                sql_name,
                name: &entry.name.name,
                extension: entry.extension.as_deref(),
            })
        })
    }

    #[cfg(feature = "postgres")]
    pub(super) fn declarations(&self) -> impl Iterator<Item = (&str, &QualifiedName, &CustomType)> {
        self.0
            .iter()
            .map(|(identity, entry)| (identity.as_str(), &entry.name, &entry.kind))
    }

    fn resolve_type<'a>(
        &'a self,
        data_type: &'a DataType,
        search_path: &[String],
    ) -> Option<ResolvedType<'a>> {
        let mut scalar = data_type;
        while let DataType::Array(
            ArrayElemTypeDef::SquareBracket(element, _) | ArrayElemTypeDef::Qualified(element, _),
        ) = scalar
        {
            scalar = element;
        }
        let DataType::Custom(name, modifiers) = scalar else {
            return None;
        };
        let (schema, name) = name_parts(name)?;
        let lookup = |schema| self.0.get_key_value(&canonical_name(schema, &name));
        let (name, registered) = match schema.as_deref() {
            Some(schema) => lookup(schema),
            None if search_path.is_empty() => lookup("public"),
            None => search_path.iter().find_map(|schema| lookup(schema)),
        }?;
        if !modifiers.is_empty() && matches!(registered.kind, CustomType::Enum(_)) {
            return None;
        }
        Some(ResolvedType {
            name,
            registered,
            modifiers,
            array: !std::ptr::eq(scalar, data_type),
        })
    }

    pub(crate) fn resolve(&self, data_type: &DataType, search_path: &[String]) -> Option<String> {
        self.resolve_type(data_type, search_path)?.spelling(None)
    }

    pub(super) fn column_type(&self, data_type: &DataType) -> Option<(String, String)> {
        let resolved = self.resolve_type(data_type, &[])?;
        Some((
            resolved.identity(),
            resolved.spelling(Some(&resolved.registered.name))?,
        ))
    }

    pub(crate) fn logical_column_type(&self, sql: &str) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        self.resolve(&parse_type(sql)?, &[])
    }

    #[cfg(feature = "postgres")]
    pub(super) fn catalog_column_type(&self, sql: &str) -> Option<(String, String)> {
        if self.0.is_empty() {
            return None;
        }
        self.column_type(&parse_type(sql)?)
    }

    #[cfg(feature = "postgres")]
    pub(super) fn has_external_modifiers(&self, sql: &str) -> bool {
        sql.starts_with('"')
            && sql.contains('(')
            && parse_type(sql).is_some_and(|data_type| {
                self.resolve_type(&data_type, &[]).is_some_and(|resolved| {
                    matches!(resolved.registered.kind, CustomType::External)
                        && !resolved.modifiers.is_empty()
                })
            })
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn is_enum(&self, type_name: &str) -> bool {
        self.0
            .get(type_name)
            .is_some_and(|entry| matches!(entry.kind, CustomType::Enum(_)))
    }

    #[cfg(feature = "postgres")]
    pub(super) fn catalog_default(&self, sql: &str, target: &str) -> Option<Option<String>> {
        let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).ok()?;
        let expr = parser.parse_expr().ok()?;
        (parser.peek_token_ref().token == Token::EOF).then(|| self.default_value(&expr, target))?
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn contains(&self, type_name: &str) -> bool {
        self.0.contains_key(type_name)
    }

    pub(super) fn default_value(&self, expression: &Expr, target: &str) -> Option<Option<String>> {
        let (scalar, array) = target
            .strip_suffix("[]")
            .map_or((target, false), |scalar| (scalar, true));
        let ty = self.0.get(scalar)?;
        match expression {
            Expr::Nested(inner) => self.default_value(inner, target),
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
                ..
            } if self
                .resolve_type(data_type, &[])
                .is_some_and(|ty| ty.identity() == target) =>
            {
                self.default_value(expr, target)
            }
            Expr::Array(value) if array => {
                if !value.named {
                    return None;
                }
                let element_type = physical_base_name(&ty.name);
                let mut values = value.elem.iter().map(|element| {
                    let value = self.default_value(element, scalar)?;
                    Some(format!(
                        "{}::{element_type}",
                        value.as_deref().unwrap_or("NULL")
                    ))
                });
                let Some(first) = values.next() else {
                    return Some(Some(format!("ARRAY[]::{element_type}[]")));
                };
                let mut normalized = format!("ARRAY[{}", first?);
                for value in values {
                    normalized.push_str(", ");
                    normalized.push_str(&value?);
                }
                normalized.push(']');
                Some(Some(normalized))
            }
            Expr::Value(value) => {
                let label = match &value.value {
                    Value::Null => return Some(None),
                    Value::SingleQuotedString(label) | Value::EscapedStringLiteral(label) => label,
                    Value::DollarQuotedString(label) => &label.value,
                    _ => return None,
                };
                match &ty.kind {
                    CustomType::Enum(labels) if !array && !labels.contains(label) => None,
                    _ if label.contains('\0') => None,
                    _ => Some(Some(quote_literal(label))),
                }
            }
            _ => None,
        }
    }

    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
    pub(crate) fn require_portable(&self) -> Result<(), Error> {
        if let Some(name) = self.0.keys().next() {
            return Err(Error::Unsupported(format!(
                "PostgreSQL type {name} requires a PostgreSQL target"
            )));
        }
        Ok(())
    }
}

impl ResolvedType<'_> {
    fn identity(&self) -> String {
        if self.array {
            format!("{}[]", self.name)
        } else {
            self.name.to_owned()
        }
    }

    fn spelling(&self, physical: Option<&QualifiedName>) -> Option<String> {
        let mut sql = physical.map_or_else(|| self.name.to_owned(), physical_base_name);
        if !self.modifiers.is_empty() {
            sql.push('(');
            for (index, modifier) in self.modifiers.iter().enumerate() {
                use std::fmt::Write;

                if index != 0 {
                    sql.push(',');
                }
                match modifier {
                    TypeModifier::Identifier(ident) if ident.quote_style.is_none() => {
                        sql.push_str(&ident.value.to_ascii_lowercase());
                    }
                    TypeModifier::Identifier(ident) if ident.quote_style == Some('"') => {
                        sql.push_str(&quote_ident(&ident.value));
                    }
                    TypeModifier::String(value) => sql.push_str(&quote_literal(value)),
                    TypeModifier::Number(value, false) => match value.parse::<i32>() {
                        Ok(integer) => write!(sql, "{integer}").ok()?,
                        Err(_) => sql.push_str(value),
                    },
                    _ => return None,
                }
            }
            sql.push(')');
        }
        if self.array {
            sql.push_str("[]");
        }
        Some(sql)
    }
}

fn parse_type(sql: &str) -> Option<DataType> {
    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).ok()?;
    let data_type = parser.parse_data_type().ok()?;
    (parser.peek_token_ref().token == Token::EOF).then_some(data_type)
}

pub(super) fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn physical_base_name(name: &QualifiedName) -> String {
    format!("{}.{}", quote_ident(&name.schema), quote_ident(&name.name))
}

fn validate_labels(name: &QualifiedName, labels: &[String]) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for label in labels {
        if label.len() > 63 || label.contains('\0') || !seen.insert(label) {
            let name = canonical_name(&name.schema, &name.name);
            return Err(Error::InvalidSchema(format!(
                "invalid or duplicate enum label in {name}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn canonical_external_name(name: &str) -> Result<String, Error> {
    let name = parse_declared_name(name)?;
    Ok(canonical_name(&name.schema, &name.name))
}

fn parse_declared_name(name: &str) -> Result<QualifiedName, Error> {
    let mut parser = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(name)
        .map_err(invalid_sql)?;
    let object = parser.parse_object_name(false).map_err(invalid_sql)?;
    if parser.peek_token_ref().token != Token::EOF {
        return Err(Error::InvalidSchema(format!(
            "invalid PostgreSQL type name {name}"
        )));
    }
    declaration_name(&object)
}

fn declaration_name(name: &ObjectName) -> Result<QualifiedName, Error> {
    let (schema, type_name) = name_parts(name)
        .ok_or_else(|| Error::InvalidSchema(format!("invalid PostgreSQL type name {name}")))?;
    let schema = schema.unwrap_or_else(|| "public".into());
    if !valid_schema(&schema) {
        return Err(Error::Unsupported(format!(
            "type {name} is outside the supported scope"
        )));
    }
    Ok(QualifiedName {
        schema,
        name: type_name,
    })
}

fn name_parts(name: &ObjectName) -> Option<(Option<String>, String)> {
    fn identifier(ident: &Ident) -> Option<String> {
        let name = match ident.quote_style {
            None => ident.value.to_ascii_lowercase(),
            Some('"') => ident.value.clone(),
            _ => return None,
        };
        valid_identifier(&name).then_some(name)
    }
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(name)] => Some((None, identifier(name)?)),
        [
            ObjectNamePart::Identifier(schema),
            ObjectNamePart::Identifier(name),
        ] => Some((Some(identifier(schema)?), identifier(name)?)),
        _ => None,
    }
}

pub(super) fn canonical_name(schema: &str, name: &str) -> String {
    use std::borrow::Cow;

    fn component(name: &str) -> Cow<'_, str> {
        let mut bytes = name.bytes();
        if bytes
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first == b'_')
            && bytes.all(|part| {
                part.is_ascii_lowercase() || part.is_ascii_digit() || matches!(part, b'_' | b'$')
            })
        {
            Cow::Borrowed(name)
        } else {
            Cow::Owned(quote_ident(name))
        }
    }

    format!("{}.{}", component(schema), component(name))
}
