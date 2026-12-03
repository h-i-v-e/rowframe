use std::{any::TypeId, collections::btree_map::Entry};

use sqlparser::{
    ast::{
        ColumnOption, Expr, ForeignKeyConstraint, Ident, IndexColumn as AstIndexColumn,
        IndexOption, IndexType, NullsDistinctOption, ObjectName, ObjectNamePart, OrderBySort,
        PrimaryKeyConstraint, ReferentialAction, TableConstraint, UniqueConstraint, Value,
    },
    dialect::{Dialect, MySqlDialect},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Token, Tokenizer, Whitespace},
};

use crate::{
    Error,
    model::{
        Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn,
        QualifiedName, Schema, Table,
    },
};

use super::sql::valid_identifier;

pub(crate) mod programs;
use programs::Program;

pub(super) fn parse(
    sql: &str,
    database: &str,
    case_insensitive: bool,
) -> Result<(Schema, Vec<Program>), Error> {
    let mut scope = DatabaseScope::Selected {
        name: database,
        case_insensitive,
    };
    parse_with_scope(sql, &mut scope)
}

pub(crate) fn parse_unbound(sql: &str) -> Result<(Schema, Vec<Program>), Error> {
    let mut scope = DatabaseScope::Inferred(None);
    let (mut schema, programs) = parse_with_scope(sql, &mut scope)?;
    if let DatabaseScope::Inferred(Some(name)) = scope {
        retarget_database(&mut schema, &name);
    }
    Ok((schema, programs))
}

pub(crate) fn retarget_database(schema: &mut Schema, database: &str) {
    if !schema.schemas.is_empty() {
        schema.schemas = [database.to_owned()].into();
    }
    schema.tables = std::mem::take(&mut schema.tables)
        .into_iter()
        .map(|(mut name, mut table)| {
            set_namespace(&mut name, database);
            for constraint in &mut table.constraints {
                if let ConstraintKind::ForeignKey {
                    referenced_table, ..
                } = &mut constraint.kind
                {
                    set_namespace(referenced_table, database);
                }
            }
            (name, table)
        })
        .collect();
}

fn set_namespace(name: &mut QualifiedName, database: &str) {
    name.schema.clear();
    name.schema.push_str(database);
}

pub(crate) fn validate_unbound(schema: &mut Schema, database: &str) -> Result<(), Error> {
    super::sql::validate_schema(schema, database)
}

fn parse_with_scope(
    sql: &str,
    scope: &mut DatabaseScope<'_>,
) -> Result<(Schema, Vec<Program>), Error> {
    let mut parser = parser(sql, &MySqlDialect {})?;
    let mut desired = Schema::default();
    let mut standalone_indexes = Vec::new();
    let mut programs: Vec<Program> = Vec::new();

    loop {
        while parser.consume_token(&Token::SemiColon) {}
        if parser.peek_token_ref().token == Token::EOF {
            break;
        }
        if !parser.parse_keyword(Keyword::CREATE) {
            return Err(unsupported_statement());
        }
        if let Some(program) = Program::parse(sql, &mut parser, scope)? {
            if programs
                .iter()
                .any(|existing| program.same_object(existing))
            {
                return Err(Error::InvalidSchema(format!(
                    "duplicate MariaDB {} {}",
                    program.kind.keyword(),
                    program.name
                )));
            }
            programs.push(program);
            continue;
        }
        let keyword = parser
            .parse_one_of_keywords(&[
                Keyword::TABLE,
                Keyword::INDEX,
                Keyword::UNIQUE,
                Keyword::SCHEMA,
                Keyword::DATABASE,
            ])
            .ok_or_else(unsupported_statement)?;
        if keyword == Keyword::UNIQUE {
            parser
                .expect_keyword_is(Keyword::INDEX)
                .map_err(invalid_sql)?;
        }
        let _ = parser.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);

        match keyword {
            Keyword::TABLE => {
                let name =
                    scope.table_name(parser.parse_object_name(false).map_err(invalid_sql)?)?;
                match desired.tables.entry(name) {
                    Entry::Vacant(entry) => {
                        let table = parse_table(&mut parser, entry.key(), scope)?;
                        entry.insert(table);
                    }
                    Entry::Occupied(entry) => {
                        let name = entry.key();
                        return Err(Error::InvalidSchema(format!(
                            "duplicate MariaDB table {}.{}",
                            name.schema, name.name
                        )));
                    }
                }
            }
            Keyword::INDEX | Keyword::UNIQUE => {
                standalone_indexes.push(parse_index(
                    &mut parser,
                    scope,
                    keyword == Keyword::UNIQUE,
                )?);
            }
            Keyword::SCHEMA | Keyword::DATABASE => {
                let name = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
                scope.require_database(name)?;
                let namespace = scope.namespace();
                if !desired.schemas.insert(namespace.to_owned()) {
                    return Err(Error::InvalidSchema(format!(
                        "duplicate MariaDB database declaration for {namespace}"
                    )));
                }
            }
            _ => unreachable!(),
        }

        if !matches!(parser.peek_token_ref().token, Token::EOF | Token::SemiColon) {
            return Err(Error::Unsupported(format!(
                "unexpected MariaDB clause at {}",
                parser.peek_token_ref().span.start
            )));
        }
    }

    for (name, index) in standalone_indexes {
        let table = desired.tables.get_mut(&name).ok_or_else(|| {
            Error::InvalidSchema(format!(
                "CREATE INDEX targets undeclared MariaDB table {}.{}",
                name.schema, name.name
            ))
        })?;
        table.indexes.push(index);
    }
    Ok((desired, programs))
}

fn parse_table(
    parser: &mut Parser<'_>,
    name: &QualifiedName,
    scope: &mut DatabaseScope<'_>,
) -> Result<Table, Error> {
    if !parser.consume_token(&Token::LParen) {
        return Err(Error::Unsupported(format!(
            "MariaDB table {}.{} requires a parenthesized column list",
            name.schema, name.name
        )));
    }

    let mut table = Table::default();
    let mut explicitly_nullable = Vec::new();
    while !parser.consume_token(&Token::RParen) {
        let before = parser.peek_token_ref().span;
        if let Some(constraint) = parser
            .parse_optional_table_constraint()
            .map_err(invalid_sql)?
        {
            add_table_constraint(&mut table, constraint, scope)?;
        } else {
            if parser.peek_token_ref().span != before {
                return Err(Error::Unsupported(
                    "unrecognized MariaDB table constraint".into(),
                ));
            }
            let (column, explicit_null) = parse_column(parser, &mut table.constraints, scope)?;
            if explicit_null {
                explicitly_nullable.push(table.columns.len());
            }
            table.columns.push(column);
        }
        if !parser.consume_token(&Token::Comma) {
            parser.expect_token(&Token::RParen).map_err(invalid_sql)?;
            break;
        }
        if parser.peek_token_ref().token == Token::RParen {
            return Err(Error::InvalidSchema(
                "trailing comma in MariaDB table".into(),
            ));
        }
    }

    if table.columns.is_empty() {
        return Err(Error::InvalidSchema(format!(
            "MariaDB table {}.{} requires a column",
            name.schema, name.name
        )));
    }

    for index in explicitly_nullable {
        let column = &table.columns[index];
        let column_name = column.name.to_lowercase();
        if table.constraints.iter().any(|constraint| {
            matches!(&constraint.kind, ConstraintKind::PrimaryKey(columns)
                if columns.iter().any(|key| key.to_lowercase() == column_name))
        }) {
            return Err(Error::InvalidSchema(format!(
                "MariaDB primary key column {} explicitly declares NULL",
                column.name
            )));
        }
    }

    if parser.parse_keyword(Keyword::ENGINE) {
        let _ = parser.consume_token(&Token::Eq);
        let engine = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
        if !engine.eq_ignore_ascii_case("InnoDB") {
            return Err(Error::Unsupported(format!("MariaDB table engine {engine}")));
        }
    }
    Ok(table)
}

fn parse_column(
    parser: &mut Parser<'_>,
    constraints: &mut Vec<Constraint>,
    scope: &mut DatabaseScope<'_>,
) -> Result<(Column, bool), Error> {
    let name = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
    let data_type = parser.parse_data_type().map_err(invalid_sql)?.to_string();
    let mut nullable = None;
    let mut default = None;
    let mut generation = Generation::None;
    loop {
        let before = parser.peek_token_ref().span;
        let label = if parser.parse_keyword(Keyword::CONSTRAINT) {
            Some(parser.parse_identifier().map_err(invalid_sql)?)
        } else {
            None
        };
        let Some(option) = parser.parse_optional_column_option().map_err(invalid_sql)? else {
            if parser.peek_token_ref().span != before {
                return Err(Error::Unsupported(format!(
                    "unrecognized MariaDB option on column {name}"
                )));
            }
            break;
        };

        match option {
            ColumnOption::Null | ColumnOption::NotNull if label.is_none() => {
                if nullable
                    .replace(matches!(option, ColumnOption::Null))
                    .is_some()
                {
                    return Err(Error::InvalidSchema(format!(
                        "multiple nullability declarations on MariaDB column {name}"
                    )));
                }
            }
            ColumnOption::Default(expr) if label.is_none() => {
                if default.replace(default_sql(expr)).is_some() {
                    return Err(Error::InvalidSchema(format!(
                        "multiple defaults on MariaDB column {name}"
                    )));
                }
            }
            ColumnOption::DialectSpecific(tokens)
                if label.is_none() && tokens == [Token::make_keyword("AUTO_INCREMENT")] =>
            {
                if generation != Generation::None {
                    return Err(Error::InvalidSchema(format!(
                        "multiple AUTO_INCREMENT declarations on MariaDB column {name}"
                    )));
                }
                generation = Generation::IdentityByDefault;
            }
            ColumnOption::PrimaryKey(key) => {
                constraints.push(primary_key(key, Some((&name, label)))?);
            }
            ColumnOption::Unique(key) => {
                constraints.push(unique_key(key, Some((&name, label)))?);
            }
            ColumnOption::ForeignKey(key) => {
                constraints.push(foreign_key(key, Some((&name, label)), scope)?);
            }
            _ => {
                return Err(Error::Unsupported(format!(
                    "unsupported MariaDB option on column {name}"
                )));
            }
        }
    }

    let explicitly_nullable = nullable == Some(true);
    if generation != Generation::None && (explicitly_nullable || default.is_some()) {
        return Err(Error::InvalidSchema(format!(
            "MariaDB AUTO_INCREMENT column {name} cannot declare DEFAULT or NULL"
        )));
    }
    Ok((
        Column {
            name,
            data_type,
            nullable: nullable.unwrap_or(generation == Generation::None),
            default,
            generation,
        },
        explicitly_nullable,
    ))
}

fn default_sql(expr: Expr) -> String {
    match expr {
        Expr::Nested(expr) => default_sql(*expr),
        Expr::Value(value) => match value.value {
            Value::SingleQuotedString(value) | Value::DoubleQuotedString(value) => {
                // The parser decodes MySQL input escapes. Rendering uses NO_BACKSLASH_ESCAPES.
                format!("'{}'", value.replace('\'', "''"))
            }
            value => value.to_string(),
        },
        expr => expr.to_string(),
    }
}

fn add_table_constraint(
    table: &mut Table,
    definition: TableConstraint,
    scope: &mut DatabaseScope<'_>,
) -> Result<(), Error> {
    let constraint = match definition {
        TableConstraint::PrimaryKey(key) => primary_key(key, None)?,
        TableConstraint::Unique(key) => unique_key(key, None)?,
        TableConstraint::ForeignKey(key) => foreign_key(key, None, scope)?,
        TableConstraint::Index(key) => {
            index_options(key.index_type, &key.index_options)?;
            let columns = index_columns(key.columns)?;
            let name = match key.name {
                Some(name) => identifier(name)?,
                None => columns
                    .first()
                    .ok_or_else(|| Error::InvalidSchema("empty MariaDB index".into()))?
                    .name
                    .clone(),
            };
            table.indexes.push(Index {
                name,
                columns,
                unique: false,
            });
            return Ok(());
        }
        _ => {
            return Err(Error::Unsupported(
                "only MariaDB PRIMARY KEY, UNIQUE, FOREIGN KEY, and ordinary indexes are supported"
                    .into(),
            ));
        }
    };
    table.constraints.push(constraint);
    Ok(())
}

fn primary_key(
    key: PrimaryKeyConstraint,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<Constraint, Error> {
    if !key.include.is_empty() || key.characteristics.is_some() {
        return Err(Error::Unsupported("MariaDB PRIMARY KEY options".into()));
    }
    index_options(key.index_type, &key.index_options)?;
    let (name, columns) = constraint_parts(key.name, key.index_name, key.columns, inline)?;
    Ok(Constraint {
        name,
        kind: ConstraintKind::PrimaryKey(columns),
    })
}

fn unique_key(
    key: UniqueConstraint,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<Constraint, Error> {
    if !key.include.is_empty()
        || key.characteristics.is_some()
        || key.nulls_distinct != NullsDistinctOption::None
    {
        return Err(Error::Unsupported("MariaDB UNIQUE KEY options".into()));
    }
    index_options(key.index_type, &key.index_options)?;
    let (name, columns) = constraint_parts(key.name, key.index_name, key.columns, inline)?;
    Ok(Constraint {
        name,
        kind: ConstraintKind::Unique(columns),
    })
}

fn constraint_parts(
    constraint_name: Option<Ident>,
    index_name: Option<Ident>,
    columns: Vec<AstIndexColumn>,
    inline: Option<(&str, Option<Ident>)>,
) -> Result<(Option<String>, Vec<String>), Error> {
    if let Some((column, label)) = inline {
        return Ok((label.map(identifier).transpose()?, vec![column.to_owned()]));
    }

    let constraint_name = constraint_name.map(identifier).transpose()?;
    let index_name = index_name.map(identifier).transpose()?;
    if let (Some(label), Some(index)) = (&constraint_name, &index_name)
        && label != index
    {
        return Err(Error::Unsupported(
            "different MariaDB key and index names".into(),
        ));
    }
    let columns = index_columns(columns)?
        .into_iter()
        .map(|column| {
            if column.descending {
                return Err(Error::Unsupported(
                    "descending MariaDB constraint key columns".into(),
                ));
            }
            Ok(column.name)
        })
        .collect::<Result<_, _>>()?;
    Ok((index_name.or(constraint_name), columns))
}

fn foreign_key(
    key: ForeignKeyConstraint,
    inline: Option<(&str, Option<Ident>)>,
    scope: &mut DatabaseScope<'_>,
) -> Result<Constraint, Error> {
    if key.index_name.is_some() || key.match_kind.is_some() || key.characteristics.is_some() {
        return Err(Error::Unsupported("MariaDB FOREIGN KEY options".into()));
    }
    let (name, columns) = match inline {
        Some((column, label)) => (label, vec![column.to_owned()]),
        None => (
            key.name,
            key.columns
                .into_iter()
                .map(identifier)
                .collect::<Result<_, _>>()?,
        ),
    };
    Ok(Constraint {
        name: name.map(identifier).transpose()?,
        kind: ConstraintKind::ForeignKey {
            columns,
            referenced_table: scope.table_name(key.foreign_table)?,
            referenced_columns: key
                .referred_columns
                .into_iter()
                .map(identifier)
                .collect::<Result<_, _>>()?,
            on_update: foreign_action(key.on_update)?,
            on_delete: foreign_action(key.on_delete)?,
        },
    })
}

fn foreign_action(action: Option<ReferentialAction>) -> Result<ForeignKeyAction, Error> {
    match action {
        None | Some(ReferentialAction::NoAction | ReferentialAction::Restrict) => {
            Ok(ForeignKeyAction::NoAction)
        }
        Some(ReferentialAction::Cascade) => Ok(ForeignKeyAction::Cascade),
        Some(ReferentialAction::SetNull) => Ok(ForeignKeyAction::SetNull),
        Some(ReferentialAction::SetDefault) => {
            Err(Error::Unsupported("MariaDB FOREIGN KEY SET DEFAULT".into()))
        }
    }
}

fn parse_index(
    parser: &mut Parser<'_>,
    scope: &mut DatabaseScope<'_>,
    unique: bool,
) -> Result<(QualifiedName, Index), Error> {
    let name = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
    let using = parser
        .parse_optional_using_then_index_type()
        .map_err(invalid_sql)?;
    parser.expect_keyword_is(Keyword::ON).map_err(invalid_sql)?;
    let table = scope.table_name(parser.parse_object_name(false).map_err(invalid_sql)?)?;
    parser.expect_token(&Token::LParen).map_err(invalid_sql)?;
    let columns = parser
        .parse_comma_separated(Parser::parse_create_index_expr)
        .map_err(invalid_sql)?;
    parser.expect_token(&Token::RParen).map_err(invalid_sql)?;
    index_options(using, &parser.parse_index_options().map_err(invalid_sql)?)?;

    Ok((
        table,
        Index {
            name,
            columns: index_columns(columns)?,
            unique,
        },
    ))
}

fn index_options(method: Option<IndexType>, options: &[IndexOption]) -> Result<(), Error> {
    if !matches!(
        (method, options),
        (None | Some(IndexType::BTree), []) | (None, [IndexOption::Using(IndexType::BTree)])
    ) {
        return Err(Error::Unsupported(
            "MariaDB indexes require the default B-tree options".into(),
        ));
    }
    Ok(())
}

fn index_columns(columns: Vec<AstIndexColumn>) -> Result<Vec<IndexColumn>, Error> {
    columns.into_iter().map(index_column).collect()
}

fn index_column(column: AstIndexColumn) -> Result<IndexColumn, Error> {
    let Expr::Identifier(name) = column.column.expr else {
        return Err(Error::Unsupported(
            "MariaDB indexes require whole column names".into(),
        ));
    };
    if column.operator_class.is_some()
        || column.column.with_fill.is_some()
        || column.column.options.nulls_first.is_some()
        || matches!(column.column.options.sort, Some(OrderBySort::Using(_)))
    {
        return Err(Error::Unsupported("MariaDB index column options".into()));
    }
    let descending = matches!(column.column.options.sort, Some(OrderBySort::Desc));
    Ok(IndexColumn {
        name: identifier(name)?,
        descending,
        nulls_first: !descending,
    })
}

enum DatabaseScope<'a> {
    Selected {
        name: &'a str,
        case_insensitive: bool,
    },
    Inferred(Option<String>),
}

impl DatabaseScope<'_> {
    fn namespace(&self) -> &str {
        match self {
            Self::Selected { name, .. } => name,
            // Unqualified names may precede the first explicit database name.
            Self::Inferred(_) => "public",
        }
    }

    fn table_name(&mut self, name: ObjectName) -> Result<QualifiedName, Error> {
        let mut parts = name.0.into_iter();
        let name = match (parts.next(), parts.next(), parts.next()) {
            (Some(ObjectNamePart::Identifier(name)), None, None) => name,
            (
                Some(ObjectNamePart::Identifier(schema)),
                Some(ObjectNamePart::Identifier(name)),
                None,
            ) => {
                self.require_database(identifier(schema)?)?;
                name
            }
            _ => {
                return Err(Error::Unsupported(
                    "MariaDB table name may contain a database and table identifier".into(),
                ));
            }
        };
        let name = identifier(name)?;
        Ok(QualifiedName {
            schema: self.namespace().into(),
            name: if matches!(
                self,
                Self::Selected {
                    case_insensitive: true,
                    ..
                }
            ) {
                name.to_lowercase()
            } else {
                name
            },
        })
    }

    fn require_database(&mut self, name: String) -> Result<(), Error> {
        match self {
            Self::Selected {
                name: selected,
                case_insensitive,
            } if name == *selected
                || (*case_insensitive && name.to_lowercase() == selected.to_lowercase()) =>
            {
                Ok(())
            }
            Self::Selected { name: selected, .. } => Err(Error::Unsupported(format!(
                "MariaDB database {name} is outside the selected database {selected}"
            ))),
            Self::Inferred(inferred) => {
                if name.contains(['.', '/', '\\']) {
                    return Err(Error::InvalidSchema(format!(
                        "invalid MariaDB database name {name:?}"
                    )));
                }
                match inferred {
                    Some(existing) if *existing != name => Err(Error::Unsupported(format!(
                        "MariaDB source uses multiple databases ({existing} and {name})"
                    ))),
                    Some(_) => Ok(()),
                    None => {
                        *inferred = Some(name);
                        Ok(())
                    }
                }
            }
        }
    }
}

fn identifier(ident: Ident) -> Result<String, Error> {
    if !matches!(ident.quote_style, None | Some('`')) {
        return Err(Error::Unsupported(
            "MariaDB identifiers use backticks".into(),
        ));
    }
    if !valid_identifier(&ident.value) {
        return Err(Error::InvalidSchema(format!(
            "invalid MariaDB identifier {:?}",
            ident.value
        )));
    }
    Ok(ident.value)
}

fn invalid_sql(error: ParserError) -> Error {
    Error::InvalidSchema(format!("MariaDB declaration: {error}"))
}

fn unsupported_statement() -> Error {
    Error::Unsupported(
        "expected MariaDB CREATE TABLE, CREATE [UNIQUE] INDEX, CREATE DATABASE, or CREATE SCHEMA"
            .into(),
    )
}

fn parser<'a>(sql: &str, dialect: &'a MySqlDialect) -> Result<Parser<'a>, Error> {
    parser_with_escapes(sql, dialect, true)
}

fn parser_with_escapes<'a>(
    sql: &str,
    dialect: &'a MySqlDialect,
    backslash_escapes: bool,
) -> Result<Parser<'a>, Error> {
    if sql.contains('\0') {
        return Err(Error::InvalidSchema("SQL contains a NUL byte".into()));
    }
    let tokens = Tokenizer::new(&DeclarativeTokens { backslash_escapes }, sql)
        .tokenize_with_location()
        .map_err(|error| invalid_sql(error.into()))?;
    if tokens.iter().any(|token| {
        matches!(&token.token, Token::Whitespace(Whitespace::MultiLineComment(comment))
            if comment.starts_with('!') || comment.starts_with("M!"))
    }) {
        return Err(Error::Unsupported("MariaDB executable comments".into()));
    }
    Ok(Parser::new(dialect).with_tokens_with_locations(tokens))
}

// Keep executable comments visible as comments instead of expanding their SQL.
#[derive(Debug)]
struct DeclarativeTokens {
    backslash_escapes: bool,
}

impl Dialect for DeclarativeTokens {
    fn dialect(&self) -> TypeId {
        TypeId::of::<MySqlDialect>()
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        MySqlDialect {}.is_identifier_start(ch)
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        MySqlDialect {}.is_identifier_part(ch)
    }

    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        MySqlDialect {}.is_delimited_identifier_start(ch)
    }

    fn supports_string_literal_backslash_escape(&self) -> bool {
        self.backslash_escapes
    }

    fn ignores_wildcard_escapes(&self) -> bool {
        true
    }

    fn supports_numeric_prefix(&self) -> bool {
        true
    }

    fn supports_literal_prefix_in_qualified_name(&self) -> bool {
        true
    }

    fn requires_single_line_comment_whitespace(&self) -> bool {
        true
    }

    fn supports_hash_comment(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_a_model_from_native_declarations() {
        let (schema, _) = parse(
            r#"
            # An index can precede its table.
            CREATE UNIQUE INDEX account_email ON `Account` (email);
            CREATE SCHEMA IF NOT EXISTS app;
            CREATE TABLE app.`Account` (
                id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
                email VARCHAR(80) NOT NULL,
                label VARCHAR(80) DEFAULT 'quote\'d /*M! */;',
                team_id INT REFERENCES team (id) ON DELETE CASCADE,
                KEY account_team USING BTREE (team_id)
            ) ENGINE=InnoDB;
            "#,
            "app",
            false,
        )
        .unwrap();
        assert!(schema.schemas.contains("app"));
        let table = &schema.tables[&QualifiedName {
            schema: "app".into(),
            name: "Account".into(),
        }];
        assert_eq!(table.columns[0].generation, Generation::IdentityByDefault);
        assert_eq!(
            table.columns[2].default.as_deref(),
            Some("'quote''d /*M! */;'")
        );
        assert!(matches!(
            &table.constraints[1].kind,
            ConstraintKind::ForeignKey {
                referenced_table,
                on_delete: ForeignKeyAction::Cascade,
                ..
            } if referenced_table.name == "team"
        ));
        assert_eq!(table.indexes[0].name, "account_team");
        assert!(table.indexes[1].unique);
    }

    #[test]
    fn rejects_non_declarations_and_out_of_scope_objects() {
        for sql in [
            "CREATE TABLE t (id INT); UPDATE t SET id = 1",
            "CREATE TABLE t AS SELECT 1",
            "CREATE TABLE t (id INT) ENGINE=MyISAM",
            "CREATE TABLE t (id INT, FOREIGN KEY (id) REFERENCES other.t (id))",
            "CREATE DATABASE other",
            "/*M!100600 CREATE DATABASE app */",
            "/*!50110 CREATE DATABASE app */",
            "CREATE TABLE t (id INT, CHECK (id > 0))",
            "CREATE TABLE t (id VARCHAR(20), KEY ix (id(5)))",
            "CREATE TABLE t (id INT NULL PRIMARY KEY)",
        ] {
            assert!(parse(sql, "app", false).is_err(), "accepted {sql}");
        }
    }

    #[test]
    fn folds_case_only_for_case_insensitive_database_and_table_names() {
        let ddl = "CREATE DATABASE APP;
                   CREATE TABLE App.Account (Id INT PRIMARY KEY, TeamId INT REFERENCES App.Team (Id));
                   CREATE INDEX account_team ON account (teamId)";
        assert!(parse(ddl, "app", false).is_err());
        let (schema, _) = parse(ddl, "app", true).unwrap();
        let table = &schema.tables[&QualifiedName {
            schema: "app".into(),
            name: "account".into(),
        }];
        assert!(schema.schemas.contains("app"));
        assert_eq!(table.columns[0].name, "Id");
        assert_eq!(table.indexes[0].name, "account_team");
        assert!(matches!(
            &table.constraints[1].kind,
            ConstraintKind::ForeignKey { referenced_table, .. }
                if referenced_table.name == "team" && referenced_table.schema == "app"
        ));
        assert!(
            parse(
                "CREATE TABLE T (id INT); CREATE TABLE t (id INT)",
                "app",
                true
            )
            .is_err()
        );
    }
}
