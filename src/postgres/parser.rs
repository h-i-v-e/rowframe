use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use sqlparser::{
    ast::{
        ColumnOption, Expr, ForeignKeyConstraint, GeneratedAs, Ident,
        IndexColumn as AstIndexColumn, KeyOrIndexDisplay, NullsDistinctOption, ObjectName,
        ObjectNamePart, OrderBySort, PrimaryKeyConstraint, ReferentialAction, TableConstraint,
        UniqueConstraint,
    },
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::Token,
};

use crate::{
    Error,
    model::{
        Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn,
        QualifiedName, Schema, Table,
    },
};

use super::objects::Objects;
use super::sql::{canonical_default, canonical_type, valid_identifier, valid_schema};

#[cfg(any(feature = "sqlite", feature = "mariadb", test))]
pub(crate) fn parse(sql: &str) -> Result<Schema, Error> {
    let (schema, objects) = parse_native(sql)?;
    if !objects.is_empty() {
        return Err(Error::Unsupported(
            "PostgreSQL routines and triggers require a PostgreSQL target".into(),
        ));
    }
    Ok(schema)
}

pub(crate) fn parse_native(sql: &str) -> Result<(Schema, Objects), Error> {
    if sql.contains('\0') {
        return Err(Error::InvalidSchema("SQL contains a NUL byte".into()));
    }

    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect)
        .try_with_sql(sql)
        .map_err(invalid_sql)?;
    let mut desired = Schema::default();
    let mut objects = Objects::default();
    let mut indexes = BTreeMap::<QualifiedName, Vec<Index>>::new();

    loop {
        while parser.consume_token(&Token::SemiColon) {}
        if parser.peek_token_ref().token == Token::EOF {
            break;
        }
        if !parser.parse_keyword(Keyword::CREATE) {
            return Err(unsupported_statement());
        }
        if objects.parse(sql, &mut parser)? {
            if !matches!(parser.peek_token_ref().token, Token::EOF | Token::SemiColon) {
                return Err(unsupported_statement());
            }
            continue;
        }

        match parser.parse_one_of_keywords(&[
            Keyword::SCHEMA,
            Keyword::TABLE,
            Keyword::INDEX,
            Keyword::UNIQUE,
        ]) {
            Some(Keyword::SCHEMA) => {
                optional_if_not_exists(&mut parser);
                let name = schema_identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
                if !desired.schemas.insert(name.clone()) {
                    return Err(Error::InvalidSchema(format!("duplicate schema {name}")));
                }
            }
            Some(Keyword::TABLE) => {
                optional_if_not_exists(&mut parser);
                let name = parse_table_name(&mut parser)?;
                let table = parse_table(&mut parser, &name)?;
                match desired.tables.entry(name) {
                    Entry::Vacant(entry) => {
                        entry.insert(table);
                    }
                    Entry::Occupied(entry) => {
                        let name = entry.key();
                        return Err(Error::InvalidSchema(format!(
                            "duplicate table {}.{}",
                            name.schema, name.name
                        )));
                    }
                }
            }
            Some(keyword @ (Keyword::INDEX | Keyword::UNIQUE)) => {
                let unique = keyword == Keyword::UNIQUE;
                if unique {
                    parser
                        .expect_keyword_is(Keyword::INDEX)
                        .map_err(invalid_sql)?;
                }
                optional_if_not_exists(&mut parser);
                let (table, index) = parse_index(&mut parser, unique)?;
                indexes.entry(table).or_default().push(index);
            }
            _ => return Err(unsupported_statement()),
        }

        if !matches!(parser.peek_token_ref().token, Token::EOF | Token::SemiColon) {
            return Err(Error::Unsupported(format!(
                "unexpected clause at {}",
                parser.peek_token_ref().span.start
            )));
        }
    }

    for (name, indexes) in indexes {
        let table = desired.tables.get_mut(&name).ok_or_else(|| {
            Error::InvalidSchema(format!(
                "CREATE INDEX targets undeclared table {}.{}",
                name.schema, name.name
            ))
        })?;
        for index in &indexes {
            validate_columns(
                &name,
                table,
                index.columns.iter().map(|column| column.name.as_str()),
            )?;
        }
        table.indexes = indexes;
    }
    validate_relations(&desired)?;
    Ok((desired, objects))
}

fn optional_if_not_exists(parser: &mut Parser<'_>) {
    let _ = parser.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
}

fn parse_table(parser: &mut Parser<'_>, name: &QualifiedName) -> Result<Table, Error> {
    if !parser.consume_token(&Token::LParen) {
        return Err(Error::Unsupported(format!(
            "table {}.{} must have an ordinary parenthesized column list",
            name.schema, name.name
        )));
    }

    let mut table = Table::default();
    let mut explicitly_nullable = BTreeSet::new();
    loop {
        let before = parser.peek_token_ref().span;
        if let Some(constraint) = parser
            .parse_optional_table_constraint()
            .map_err(invalid_sql)?
        {
            table.constraints.push(table_constraint(constraint)?);
        } else {
            if parser.peek_token_ref().span != before {
                return Err(Error::Unsupported("unrecognized table constraint".into()));
            }
            let (column, explicit_null) = parse_column(parser, &mut table.constraints)?;
            if table
                .columns
                .iter()
                .any(|existing| existing.name == column.name)
            {
                return Err(Error::InvalidSchema(format!(
                    "duplicate column {}.{}.{}",
                    name.schema, name.name, column.name
                )));
            }
            if explicit_null {
                explicitly_nullable.insert(column.name.clone());
            }
            table.columns.push(column);
        }
        if !parser.consume_token(&Token::Comma) {
            parser.expect_token(&Token::RParen).map_err(invalid_sql)?;
            break;
        }
    }

    validate_constraints(name, &mut table, &explicitly_nullable)?;
    if table.columns.is_empty() {
        return Err(Error::InvalidSchema(format!(
            "table {}.{} must contain a column",
            name.schema, name.name
        )));
    }
    Ok(table)
}

fn parse_column(
    parser: &mut Parser<'_>,
    constraints: &mut Vec<Constraint>,
) -> Result<(Column, bool), Error> {
    let name = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
    let sql_type = parser.parse_data_type().map_err(invalid_sql)?.to_string();
    let (data_type, mut generation) = match sql_type.to_ascii_lowercase().as_str() {
        "smallserial" | "serial2" => ("smallint".to_owned(), Generation::Serial),
        "serial" | "serial4" => ("integer".to_owned(), Generation::Serial),
        "bigserial" | "serial8" => ("bigint".to_owned(), Generation::Serial),
        _ => (
            canonical_type(&sql_type)
                .ok_or_else(|| Error::Unsupported(format!("type {sql_type} on column {name}")))?,
            Generation::None,
        ),
    };

    let mut nullable = None;
    let mut default = None;
    loop {
        let before = parser.peek_token_ref().span;
        let constraint_name = if parser.parse_keyword(Keyword::CONSTRAINT) {
            Some(parser.parse_identifier().map_err(invalid_sql)?)
        } else {
            None
        };
        let option = parser.parse_optional_column_option().map_err(invalid_sql)?;
        let Some(option) = option else {
            if parser.peek_token_ref().span != before {
                return Err(Error::Unsupported(format!(
                    "unrecognized option on column {name}"
                )));
            }
            break;
        };

        match option {
            ColumnOption::Null | ColumnOption::NotNull if constraint_name.is_none() => {
                if nullable
                    .replace(matches!(option, ColumnOption::Null))
                    .is_some()
                {
                    return Err(Error::InvalidSchema(format!(
                        "multiple nullability declarations on column {name}"
                    )));
                }
            }
            ColumnOption::Default(expr) if constraint_name.is_none() => {
                let normalized = canonical_default(&expr.to_string(), &data_type).ok_or_else(|| {
                    Error::Unsupported(format!("default on column {name} must be a supported constant or temporal expression"))
                })?;
                if default.replace(normalized).is_some() {
                    return Err(Error::InvalidSchema(format!(
                        "multiple defaults on column {name}"
                    )));
                }
            }
            ColumnOption::Generated {
                generated_as: generated_as @ (GeneratedAs::Always | GeneratedAs::ByDefault),
                sequence_options: Some(options),
                generation_expr: None,
                generation_expr_mode: None,
                generated_keyword: true,
            } if constraint_name.is_none() && options.is_empty() => {
                if generation != Generation::None {
                    return Err(Error::InvalidSchema(format!(
                        "multiple sequence declarations on column {name}"
                    )));
                }
                if !matches!(data_type.as_str(), "smallint" | "integer" | "bigint") {
                    return Err(Error::InvalidSchema(format!(
                        "identity column {name} must use an integer type"
                    )));
                }
                generation = if generated_as == GeneratedAs::Always {
                    Generation::IdentityAlways
                } else {
                    Generation::IdentityByDefault
                };
            }
            ColumnOption::PrimaryKey(key) => {
                constraints.push(primary_key(key, Some((&name, constraint_name)))?);
            }
            ColumnOption::Unique(key) => {
                constraints.push(unique_key(key, Some((&name, constraint_name)))?);
            }
            ColumnOption::ForeignKey(key) => {
                constraints.push(foreign_key(key, Some((&name, constraint_name)))?);
            }
            _ => {
                return Err(Error::Unsupported(format!(
                    "unsupported option on column {name}"
                )));
            }
        }
    }

    let explicit_null = nullable == Some(true);
    if generation != Generation::None && (default.is_some() || explicit_null) {
        return Err(Error::InvalidSchema(format!(
            "sequence-backed column {name} cannot declare a default or NULL"
        )));
    }
    Ok((
        Column {
            name,
            data_type,
            nullable: nullable.unwrap_or(true) && generation == Generation::None,
            default: default.flatten(),
            generation,
        },
        explicit_null,
    ))
}

fn table_constraint(definition: TableConstraint) -> Result<Constraint, Error> {
    match definition {
        TableConstraint::PrimaryKey(key) => primary_key(key, None),
        TableConstraint::Unique(key) => unique_key(key, None),
        TableConstraint::ForeignKey(key) => foreign_key(key, None),
        _ => Err(Error::Unsupported(
            "only PRIMARY KEY, UNIQUE, and FOREIGN KEY constraints are supported".into(),
        )),
    }
}

fn primary_key(
    key: PrimaryKeyConstraint,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<Constraint, Error> {
    let PrimaryKeyConstraint {
        name,
        index_name: None,
        index_type: None,
        columns,
        include,
        index_options,
        characteristics: None,
    } = key
    else {
        return Err(Error::Unsupported("PRIMARY KEY options".into()));
    };
    if !include.is_empty() || !index_options.is_empty() {
        return Err(Error::Unsupported("PRIMARY KEY options".into()));
    }
    let (name, columns) = key_parts(name, columns, inline)?;
    Ok(Constraint {
        name,
        kind: ConstraintKind::PrimaryKey(columns),
    })
}

fn unique_key(
    key: UniqueConstraint,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<Constraint, Error> {
    let UniqueConstraint {
        name,
        index_name: None,
        index_type_display: KeyOrIndexDisplay::None,
        index_type: None,
        columns,
        include,
        index_options,
        characteristics: None,
        nulls_distinct: NullsDistinctOption::None | NullsDistinctOption::Distinct,
    } = key
    else {
        return Err(Error::Unsupported("UNIQUE options".into()));
    };
    if !include.is_empty() || !index_options.is_empty() {
        return Err(Error::Unsupported("UNIQUE options".into()));
    }
    let (name, columns) = key_parts(name, columns, inline)?;
    Ok(Constraint {
        name,
        kind: ConstraintKind::Unique(columns),
    })
}

fn key_parts(
    name: Option<Ident>,
    columns: Vec<AstIndexColumn>,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<(Option<String>, Vec<String>), Error> {
    if let Some((column, inline_name)) = inline {
        if name.is_some() || !columns.is_empty() {
            return Err(Error::Unsupported("inline key options".into()));
        }
        return Ok((
            inline_name.map(identifier).transpose()?,
            vec![column.to_owned()],
        ));
    }

    let columns = columns
        .into_iter()
        .map(|key| {
            if key.column.options.sort.is_some() || key.column.options.nulls_first.is_some() {
                return Err(Error::Unsupported("constraint key ordering".into()));
            }
            Ok(index_column(key)?.name)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((name.map(identifier).transpose()?, columns))
}

fn foreign_key(
    key: ForeignKeyConstraint,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<Constraint, Error> {
    let ForeignKeyConstraint {
        name,
        index_name: None,
        columns,
        foreign_table,
        referred_columns,
        on_delete,
        on_update,
        match_kind: None,
        characteristics: None,
    } = key
    else {
        return Err(Error::Unsupported("FOREIGN KEY options".into()));
    };
    let (name, columns) = if let Some((column, inline_name)) = inline {
        if name.is_some() || !columns.is_empty() {
            return Err(Error::Unsupported("inline foreign key options".into()));
        }
        (inline_name, vec![column.to_owned()])
    } else {
        (
            name,
            columns
                .into_iter()
                .map(identifier)
                .collect::<Result<Vec<_>, _>>()?,
        )
    };
    let referenced_columns = referred_columns
        .into_iter()
        .map(identifier)
        .collect::<Result<Vec<_>, _>>()?;
    if referenced_columns.is_empty() {
        return Err(Error::Unsupported(
            "FOREIGN KEY must list the referenced columns explicitly".into(),
        ));
    }
    if columns.len() != referenced_columns.len() {
        return Err(Error::InvalidSchema(
            "FOREIGN KEY column counts must match".into(),
        ));
    }
    Ok(Constraint {
        name: name.map(identifier).transpose()?,
        kind: ConstraintKind::ForeignKey {
            columns,
            referenced_table: table_name(foreign_table)?,
            referenced_columns,
            on_update: foreign_key_action(on_update),
            on_delete: foreign_key_action(on_delete),
        },
    })
}

fn foreign_key_action(action: Option<ReferentialAction>) -> ForeignKeyAction {
    match action {
        None | Some(ReferentialAction::NoAction) => ForeignKeyAction::NoAction,
        Some(ReferentialAction::Restrict) => ForeignKeyAction::Restrict,
        Some(ReferentialAction::Cascade) => ForeignKeyAction::Cascade,
        Some(ReferentialAction::SetNull) => ForeignKeyAction::SetNull,
        Some(ReferentialAction::SetDefault) => ForeignKeyAction::SetDefault,
    }
}

fn parse_index(parser: &mut Parser<'_>, unique: bool) -> Result<(QualifiedName, Index), Error> {
    if parser.parse_keyword(Keyword::CONCURRENTLY) || parser.parse_keyword(Keyword::ASYNC) {
        return Err(Error::Unsupported(
            "concurrent or asynchronous indexes".into(),
        ));
    }
    let name = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
    parser.expect_keyword_is(Keyword::ON).map_err(invalid_sql)?;
    let table = parse_table_name(parser)?;

    if parser.parse_keyword(Keyword::USING)
        && identifier(parser.parse_identifier().map_err(invalid_sql)?)? != "btree"
    {
        return Err(Error::Unsupported(
            "only btree indexes are supported".into(),
        ));
    }
    parser.expect_token(&Token::LParen).map_err(invalid_sql)?;
    let mut columns = Vec::new();
    loop {
        columns.push(index_column(
            parser.parse_create_index_expr().map_err(invalid_sql)?,
        )?);
        if !parser.consume_token(&Token::Comma) {
            parser.expect_token(&Token::RParen).map_err(invalid_sql)?;
            break;
        }
    }

    Ok((
        table,
        Index {
            name,
            columns,
            unique,
        },
    ))
}

fn index_column(column: AstIndexColumn) -> Result<IndexColumn, Error> {
    if column.operator_class.is_some() || column.column.with_fill.is_some() {
        return Err(Error::Unsupported("index column options".into()));
    }
    let Expr::Identifier(name) = column.column.expr else {
        return Err(Error::Unsupported(
            "indexes require plain column names".into(),
        ));
    };
    let descending = match column.column.options.sort {
        Some(OrderBySort::Desc) => true,
        None | Some(OrderBySort::Asc) => false,
        Some(OrderBySort::Using(_)) => {
            return Err(Error::Unsupported("index ordering operator".into()));
        }
    };
    Ok(IndexColumn {
        name: identifier(name)?,
        descending,
        nulls_first: column.column.options.nulls_first.unwrap_or(descending),
    })
}

fn validate_constraints(
    name: &QualifiedName,
    table: &mut Table,
    explicitly_nullable: &BTreeSet<String>,
) -> Result<(), Error> {
    let mut names = BTreeSet::new();
    let mut primary_key = None;
    for (index, constraint) in table.constraints.iter().enumerate() {
        if let Some(constraint_name) = &constraint.name
            && !names.insert(constraint_name)
        {
            return Err(Error::InvalidSchema(format!(
                "duplicate constraint {constraint_name} on {}.{}",
                name.schema, name.name
            )));
        }
        if table.constraints[..index].iter().any(|previous| {
            previous.kind == constraint.kind
                && (previous.name.is_none() || constraint.name.is_none())
        }) {
            return Err(Error::InvalidSchema(format!(
                "repeated unnamed constraint on {}.{}",
                name.schema, name.name
            )));
        }
        let columns = match &constraint.kind {
            ConstraintKind::PrimaryKey(columns) => {
                if primary_key.replace(columns).is_some() {
                    return Err(Error::InvalidSchema(format!(
                        "multiple primary keys on {}.{}",
                        name.schema, name.name
                    )));
                }
                columns
            }
            ConstraintKind::Unique(columns) | ConstraintKind::ForeignKey { columns, .. } => columns,
        };
        validate_columns(name, table, columns.iter().map(String::as_str))?;
    }

    if let Some(primary_key) = primary_key {
        for column in &mut table.columns {
            if primary_key.contains(&column.name) {
                if explicitly_nullable.contains(&column.name) {
                    return Err(Error::InvalidSchema(format!(
                        "primary key column {}.{}.{} explicitly declares NULL",
                        name.schema, name.name, column.name
                    )));
                }
                column.nullable = false;
            }
        }
    }
    Ok(())
}

pub(super) fn validate_relations(desired: &Schema) -> Result<(), Error> {
    let mut relation_names: BTreeSet<_> = desired
        .tables
        .keys()
        .map(|name| (name.schema.as_str(), name.name.as_str()))
        .collect();

    for (name, table) in &desired.tables {
        let backing_indexes =
            table
                .constraints
                .iter()
                .filter_map(|constraint| match constraint.kind {
                    ConstraintKind::PrimaryKey(_) | ConstraintKind::Unique(_) => {
                        constraint.name.as_deref()
                    }
                    ConstraintKind::ForeignKey { .. } => None,
                });
        for index in table
            .indexes
            .iter()
            .map(|index| index.name.as_str())
            .chain(backing_indexes)
        {
            if !relation_names.insert((name.schema.as_str(), index)) {
                return Err(Error::InvalidSchema(format!(
                    "duplicate relation {}.{index}",
                    name.schema
                )));
            }
        }

        for constraint in &table.constraints {
            if let ConstraintKind::ForeignKey {
                referenced_table,
                referenced_columns,
                ..
            } = &constraint.kind
            {
                if let Some(target) = desired.tables.get(referenced_table) {
                    validate_columns(
                        referenced_table,
                        target,
                        referenced_columns.iter().map(String::as_str),
                    )?;
                } else {
                    unique_columns(
                        referenced_table,
                        referenced_columns.iter().map(String::as_str),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn validate_columns<'a>(
    name: &QualifiedName,
    table: &Table,
    columns: impl IntoIterator<Item = &'a str>,
) -> Result<(), Error> {
    let columns = unique_columns(name, columns)?;
    for column in columns {
        if !table.columns.iter().any(|entry| entry.name == column) {
            return Err(Error::InvalidSchema(format!(
                "unknown column {}.{}.{column}",
                name.schema, name.name
            )));
        }
    }
    Ok(())
}

fn unique_columns<'a>(
    name: &QualifiedName,
    columns: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeSet<&'a str>, Error> {
    let mut seen = BTreeSet::new();
    for column in columns {
        if !seen.insert(column) {
            return Err(Error::InvalidSchema(format!(
                "repeated key column {}.{}.{column}",
                name.schema, name.name
            )));
        }
    }
    if seen.is_empty() {
        return Err(Error::InvalidSchema(format!(
            "empty key column list on {}.{}",
            name.schema, name.name
        )));
    }
    Ok(seen)
}

fn parse_table_name(parser: &mut Parser<'_>) -> Result<QualifiedName, Error> {
    table_name(parser.parse_object_name(false).map_err(invalid_sql)?)
}

pub(super) fn table_name(name: ObjectName) -> Result<QualifiedName, Error> {
    let mut parts = name.0.into_iter();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(ObjectNamePart::Identifier(name)), None, None) => Ok(QualifiedName {
            schema: "public".into(),
            name: identifier(name)?,
        }),
        (
            Some(ObjectNamePart::Identifier(schema)),
            Some(ObjectNamePart::Identifier(name)),
            None,
        ) => Ok(QualifiedName {
            schema: schema_identifier(schema)?,
            name: identifier(name)?,
        }),
        _ => Err(Error::Unsupported(
            "table name may contain only a schema and table identifier".into(),
        )),
    }
}

fn schema_identifier(ident: Ident) -> Result<String, Error> {
    let name = identifier(ident)?;
    if !valid_schema(&name) {
        return Err(Error::Unsupported(format!(
            "schema {name} is outside the supported scope"
        )));
    }
    Ok(name)
}

pub(super) fn identifier(ident: Ident) -> Result<String, Error> {
    let name = match ident.quote_style {
        None => ident.value.to_ascii_lowercase(),
        Some('"') => ident.value,
        _ => {
            return Err(Error::Unsupported(
                "non-PostgreSQL identifier quoting".into(),
            ));
        }
    };
    if !valid_identifier(&name) {
        return Err(Error::InvalidSchema(format!("invalid identifier {name:?}")));
    }
    Ok(name)
}

pub(super) fn invalid_sql(error: ParserError) -> Error {
    Error::InvalidSchema(error.to_string())
}

fn unsupported_statement() -> Error {
    Error::Unsupported("expected CREATE SCHEMA, CREATE TABLE, or CREATE [UNIQUE] INDEX".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_supported_postgres_ddl() {
        let schema = parse(
            r#"
                -- Declarations can appear before their target table.
                CREATE UNIQUE INDEX user_keys ON app."Users" USING btree
                    ("Email" DESC NULLS LAST, id);
                CREATE SCHEMA IF NOT EXISTS app;
                CREATE TABLE app.organizations (id INT PRIMARY KEY);
                CREATE TABLE App."Users" (
                    ID BIGSERIAL,
                    "Email" TEXT CONSTRAINT user_email UNIQUE,
                    organization_id INT REFERENCES app.organizations (id) ON DELETE CASCADE,
                    nickname TEXT DEFAULT 'it''s;quoted',
                    created TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP,
                    row_number INTEGER GENERATED BY DEFAULT AS IDENTITY,
                    CONSTRAINT user_pk PRIMARY KEY (id)
                );
                CREATE TABLE misc (id SMALLSERIAL);
            "#,
        )
        .unwrap();

        assert_eq!(schema.schemas, BTreeSet::from(["app".to_owned()]));
        let table = &schema.tables[&QualifiedName {
            schema: "app".into(),
            name: "Users".into(),
        }];
        assert_eq!(table.columns[0].name, "id");
        assert_eq!(table.columns[0].data_type, "bigint");
        assert_eq!(table.columns[0].generation, Generation::Serial);
        assert!(!table.columns[0].nullable);
        assert_eq!(table.columns[1].name, "Email");
        assert!(table.columns[1].nullable);
        assert_eq!(table.columns[3].default.as_deref(), Some("'it''s;quoted'"));
        assert_eq!(
            table.columns[4].default.as_deref(),
            Some("CURRENT_TIMESTAMP")
        );
        assert_eq!(table.columns[5].generation, Generation::IdentityByDefault);
        assert!(!table.columns[5].nullable);
        assert!(matches!(
            &table.constraints[1].kind,
            ConstraintKind::ForeignKey {
                on_delete: ForeignKeyAction::Cascade,
                on_update: ForeignKeyAction::NoAction,
                ..
            }
        ));
        assert_eq!(
            table.indexes,
            vec![Index {
                name: "user_keys".into(),
                unique: true,
                columns: vec![
                    IndexColumn {
                        name: "Email".into(),
                        descending: true,
                        nulls_first: false
                    },
                    IndexColumn {
                        name: "id".into(),
                        descending: false,
                        nulls_first: false
                    },
                ],
            }]
        );
        let misc = &schema.tables[&QualifiedName {
            schema: "public".into(),
            name: "misc".into(),
        }];
        assert_eq!(misc.columns[0].data_type, "smallint");
        assert!(misc.constraints.is_empty());
    }

    #[test]
    fn rejects_unsupported_or_ignored_syntax() {
        let statements = [
            "CREATE OR ALTER TABLE t (id integer)",
            "CREATE SCHEMA public AUTHORIZATION admin",
            "CREATE SCHEMA pg_temp",
            "CREATE TABLE information_schema.t (id integer)",
            "CREATE TEMP TABLE t (id integer)",
            "CREATE TABLE t AS SELECT 1",
            "CREATE TABLE t PARTITION OF other DEFAULT",
            "CREATE TABLE t (id integer) INHERITS (other)",
            "CREATE TABLE t (id integer) WITH ()",
            "CREATE TABLE t (id integer); SELECT 1",
            "CREATE TABLE t (id integer) END; DROP TABLE x",
            "CREATE TABLE t (id integer GENERATED)",
            "CREATE TABLE t (id integer AUTO_INCREMENT)",
            "CREATE TABLE t (id integer AS)",
            "CREATE TABLE t (id integer IDENTITY)",
            "CREATE TABLE t (id integer CHECK (id > 0))",
            "CREATE TABLE t (id integer GENERATED ALWAYS AS (1) STORED)",
            "CREATE TABLE t (id integer GENERATED ALWAYS AS IDENTITY (START WITH 5))",
            "CREATE TABLE t (id integer DEFAULT random())",
            "CREATE TABLE t (id integer REFERENCES other)",
            "CREATE TABLE t (id integer REFERENCES other (id) DEFERRABLE)",
            "CREATE TABLE t (id integer REFERENCES other (id) NOT VALID)",
            "CREATE TABLE t (id integer, UNIQUE NULLS NOT DISTINCT (id))",
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t USING hash (id)",
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t (id) WHERE id > 0",
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t ((id + 1))",
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t (id int4_ops)",
            "CREATE TABLE t (id integer); CREATE INDEX CONCURRENTLY t_idx ON t (id)",
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t (id) INCLUDE (id)",
        ];
        for statement in statements {
            assert!(parse(statement).is_err(), "accepted {statement}");
        }
    }

    #[test]
    fn rejects_inconsistent_schema_definitions() {
        let statements = [
            "CREATE SCHEMA foo; CREATE SCHEMA Foo",
            "CREATE TABLE t ()",
            "CREATE TABLE t (id integer); CREATE TABLE PUBLIC.T (id integer)",
            "CREATE TABLE t (id integer, ID text)",
            "CREATE TABLE t (id integer NULL NOT NULL)",
            "CREATE TABLE t (id integer DEFAULT NULL DEFAULT 1)",
            "CREATE TABLE t (id integer NULL PRIMARY KEY)",
            "CREATE TABLE t (id integer PRIMARY KEY, name text PRIMARY KEY)",
            "CREATE TABLE t (id serial DEFAULT 1)",
            "CREATE TABLE t (id text GENERATED ALWAYS AS IDENTITY)",
            "CREATE TABLE t (id integer, PRIMARY KEY (missing))",
            "CREATE TABLE t (id integer, PRIMARY KEY (id, id))",
            "CREATE TABLE t (id integer, UNIQUE (id), UNIQUE (id))",
            "CREATE TABLE t (id integer CONSTRAINT c UNIQUE, CONSTRAINT c PRIMARY KEY (id))",
            "CREATE TABLE t (id integer REFERENCES other (id, name))",
            "CREATE TABLE t (id integer); CREATE TABLE u (id integer REFERENCES t (missing))",
            "CREATE INDEX i ON t (id)",
            "CREATE TABLE t (id integer); CREATE INDEX i ON t (missing)",
            "CREATE TABLE t (id integer); CREATE INDEX t ON t (id)",
            "CREATE TABLE t (id integer); CREATE TABLE u (id integer); CREATE INDEX i ON t (id); CREATE INDEX i ON u (id)",
        ];
        for statement in statements {
            assert!(parse(statement).is_err(), "accepted {statement}");
        }

        let statement = format!("CREATE TABLE \"{}\" (id integer)", "é".repeat(32));
        assert!(matches!(parse(&statement), Err(Error::InvalidSchema(_))));
    }

    #[test]
    fn accepts_external_references_and_default_index_ordering() {
        let schema = parse(
            "CREATE TABLE t (id integer, ref integer REFERENCES app.other (id)); \
             CREATE INDEX i ON t (id DESC, ref ASC NULLS FIRST)",
        )
        .unwrap();
        let table = schema.tables.values().next().unwrap();
        let ConstraintKind::ForeignKey {
            referenced_table, ..
        } = &table.constraints[0].kind
        else {
            panic!("expected foreign key");
        };
        assert_eq!(referenced_table.schema, "app");
        assert_eq!(referenced_table.name, "other");
        assert!(table.indexes[0].columns[0].descending);
        assert!(table.indexes[0].columns[0].nulls_first);
        assert!(!table.indexes[0].columns[1].descending);
        assert!(table.indexes[0].columns[1].nulls_first);
    }
}
