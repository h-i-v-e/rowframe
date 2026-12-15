use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use sqlparser::{
    ast::{
        CheckConstraint, ColumnOption, Expr, ForeignKeyConstraint, GeneratedAs, Ident,
        IndexColumn as AstIndexColumn, KeyOrIndexDisplay, NullsDistinctOption, ObjectName,
        ObjectNamePart, OrderBySort, PrimaryKeyConstraint, ReferentialAction, Statement,
        TableConstraint, UniqueConstraint, UserDefinedTypeRepresentation,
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
    schema::PostgresExtension,
};

use super::advanced_indexes::{ParsedIndexKey, PostgresIndex, canonical_predicate};
use super::sql::{canonical_default, canonical_type, valid_identifier, valid_schema};
use super::types::CustomTypes;
use super::{checks, objects::Objects};

#[cfg(any(feature = "sqlite", feature = "mariadb", test))]
pub(crate) fn parse(sql: &str) -> Result<Schema, Error> {
    let (schema, objects) = parse_native(sql)?;
    schema.postgres_types.require_portable()?;
    if !objects.is_empty() {
        return Err(Error::Unsupported(
            "PostgreSQL routines and triggers require a PostgreSQL target".into(),
        ));
    }
    schema.check_postgres_table_portability()?;
    Ok(schema)
}

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
pub(crate) fn parse_native(sql: &str) -> Result<(Schema, Objects), Error> {
    parse_analysis(sql, &[], &[], false)
}

pub(crate) fn parse_analysis(
    sql: &str,
    external_types: &[&str],
    extensions: &[PostgresExtension<'_>],
    #[cfg_attr(
        not(all(
            feature = "query-analysis",
            any(feature = "postgres", feature = "postgres-offline")
        )),
        allow(unused_variables)
    )]
    allow_query_types: bool,
) -> Result<(Schema, Objects), Error> {
    if sql.contains('\0') {
        return Err(Error::InvalidSchema("SQL contains a NUL byte".into()));
    }

    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect)
        .try_with_sql(sql)
        .map_err(invalid_sql)?;
    let mut desired = Schema::default();
    let mut objects = Objects::default();
    let mut types = CustomTypes::from_external(external_types)?;
    let mut declared_extensions = BTreeSet::new();
    for extension in extensions {
        types.register_extension(extension, extension.default_schema, false)?;
    }
    let mut indexes = BTreeMap::<QualifiedName, Vec<ParsedIndex>>::new();
    let mut unvalidated_checks = Vec::new();

    loop {
        while parser.consume_token(&Token::SemiColon) {}
        if parser.peek_token_ref().token == Token::EOF {
            break;
        }
        if parser.parse_keyword(Keyword::ALTER) {
            unvalidated_checks.push(parse_unvalidated_check(&mut parser)?);
            expect_statement_end(&parser)?;
            continue;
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
            Keyword::EXTENSION,
            Keyword::TYPE,
            Keyword::TABLE,
            Keyword::INDEX,
            Keyword::UNIQUE,
        ]) {
            Some(Keyword::EXTENSION) if !extensions.is_empty() => {
                let declaration = parser.parse_create_extension().map_err(invalid_sql)?;
                let name = identifier(declaration.name)?;
                let extension = extensions
                    .iter()
                    .find(|extension| extension.name == name)
                    .ok_or_else(|| {
                        Error::Unsupported(format!("unknown PostgreSQL extension {name}"))
                    })?;
                if !declared_extensions.insert(extension.name) {
                    return Err(Error::InvalidSchema(format!("duplicate extension {name}")));
                }
                let schema = declaration.schema.map(schema_identifier).transpose()?;
                types.register_extension(
                    extension,
                    schema.as_deref().unwrap_or(extension.default_schema),
                    true,
                )?;
            }
            Some(Keyword::SCHEMA) => {
                optional_if_not_exists(&mut parser);
                let name = schema_identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
                if !desired.schemas.insert(name.clone()) {
                    return Err(Error::InvalidSchema(format!("duplicate schema {name}")));
                }
            }
            Some(Keyword::TYPE) => {
                let Statement::CreateType {
                    name,
                    representation,
                } = parser.parse_create_type().map_err(invalid_sql)?
                else {
                    unreachable!("CREATE TYPE parser returns a type declaration");
                };
                match representation {
                    Some(UserDefinedTypeRepresentation::Enum { labels }) => {
                        types.declare_enum(&name, labels)?;
                    }
                    #[cfg(all(
                        feature = "query-analysis",
                        any(feature = "postgres", feature = "postgres-offline")
                    ))]
                    Some(UserDefinedTypeRepresentation::Composite { attributes })
                        if allow_query_types =>
                    {
                        let name = table_name(name)?;
                        types.declare_query_composite(name.clone())?;
                        objects
                            .composites
                            .push(super::query_routines::DeclaredComposite { name, attributes });
                    }
                    _ => {
                        return Err(Error::Unsupported(
                            "only CREATE TYPE AS ENUM is supported as a PostgreSQL type declaration"
                                .into(),
                        ));
                    }
                }
            }
            Some(Keyword::TABLE) => {
                optional_if_not_exists(&mut parser);
                let name = parse_table_name(&mut parser)?;
                let table = parse_table(&mut parser, &name, &types)?;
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

        expect_statement_end(&parser)?;
    }

    for (name, check) in unvalidated_checks {
        let table = desired.tables.get_mut(&name).ok_or_else(|| {
            Error::InvalidSchema(format!(
                "unvalidated CHECK targets undeclared table {}.{}",
                name.schema, name.name
            ))
        })?;
        let check = checks::declared(check, table, false)?;
        table.postgres_checks.push(check);
    }

    for (name, indexes) in indexes {
        let table = desired.tables.get_mut(&name).ok_or_else(|| {
            Error::InvalidSchema(format!(
                "CREATE INDEX targets undeclared table {}.{}",
                name.schema, name.name
            ))
        })?;
        for index in indexes {
            index.add_to(&name, table)?;
        }
    }
    validate_relations(&desired)?;
    desired.postgres_types = types;
    Ok((desired, objects))
}

fn expect_statement_end(parser: &Parser<'_>) -> Result<(), Error> {
    let next = parser.peek_token_ref();
    if !matches!(next.token, Token::EOF | Token::SemiColon) {
        return Err(Error::Unsupported(format!(
            "unexpected clause at {}",
            next.span.start
        )));
    }
    Ok(())
}

fn parse_unvalidated_check(
    parser: &mut Parser<'_>,
) -> Result<(QualifiedName, CheckConstraint), Error> {
    let unsupported =
        || Error::Unsupported("only ALTER TABLE ... ADD CHECK ... NOT VALID is declarative".into());
    if !parser.parse_keyword(Keyword::TABLE) {
        return Err(unsupported());
    }
    let _ = parser.parse_keyword(Keyword::ONLY);
    let table = parse_table_name(parser)?;
    if !parser.parse_keyword(Keyword::ADD) {
        return Err(unsupported());
    }
    let Some(TableConstraint::Check(check)) = parser
        .parse_optional_table_constraint()
        .map_err(invalid_sql)?
    else {
        return Err(unsupported());
    };
    if !parser.parse_keywords(&[Keyword::NOT, Keyword::VALID]) {
        return Err(unsupported());
    }
    Ok((table, check))
}

fn optional_if_not_exists(parser: &mut Parser<'_>) {
    let _ = parser.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
}

fn parse_table(
    parser: &mut Parser<'_>,
    name: &QualifiedName,
    types: &CustomTypes,
) -> Result<Table, Error> {
    if !parser.consume_token(&Token::LParen) {
        return Err(Error::Unsupported(format!(
            "table {}.{} must have an ordinary parenthesized column list",
            name.schema, name.name
        )));
    }

    let mut table = Table::default();
    let mut check_definitions = Vec::new();
    let mut explicitly_nullable = BTreeSet::new();
    loop {
        let before = parser.peek_token_ref().span;
        if let Some(constraint) = parser
            .parse_optional_table_constraint()
            .map_err(invalid_sql)?
        {
            match constraint {
                TableConstraint::Check(check) => check_definitions.push(check),
                other => table.constraints.push(table_constraint(other)?),
            }
        } else {
            if parser.peek_token_ref().span != before {
                return Err(Error::Unsupported("unrecognized table constraint".into()));
            }
            let (column, explicit_null) = parse_column(
                parser,
                &mut table.constraints,
                &mut check_definitions,
                types,
            )?;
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

    table.postgres_checks = check_definitions
        .into_iter()
        .map(|check| checks::declared(check, &table, true))
        .collect::<Result<_, _>>()?;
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
    checks: &mut Vec<CheckConstraint>,
    types: &CustomTypes,
) -> Result<(Column, bool), Error> {
    let name = identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
    let declared = parser.parse_data_type().map_err(invalid_sql)?;
    let sql_type = declared.to_string();
    let (logical_type, physical_type) = types
        .column_type(&declared)
        .map_or((None, None), |(logical, physical)| {
            (Some(logical), Some(physical))
        });
    let (data_type, mut generation) = match sql_type.to_ascii_lowercase().as_str() {
        "smallserial" | "serial2" => ("smallint".to_owned(), Generation::Serial),
        "serial" | "serial4" => ("integer".to_owned(), Generation::Serial),
        "bigserial" | "serial8" => ("bigint".to_owned(), Generation::Serial),
        _ => (
            physical_type
                .or_else(|| canonical_type(&sql_type))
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
                let normalized = canonical_default(&expr.to_string(), &data_type)
                    .or_else(|| types.default_value(&expr, logical_type.as_deref()?))
                    .ok_or_else(|| {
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
            ColumnOption::Check(mut check) => {
                check.name = constraint_name;
                checks.push(check);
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
            "only PRIMARY KEY, UNIQUE, FOREIGN KEY, and CHECK constraints are supported".into(),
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

struct ParsedIndex {
    name: String,
    keys: Vec<ParsedIndexKey>,
    unique: bool,
    predicate: Option<Expr>,
}

impl ParsedIndex {
    fn add_to(mut self, table_name: &QualifiedName, table: &mut Table) -> Result<(), Error> {
        let predicate = canonical_predicate(self.predicate);
        for key in &mut self.keys {
            key.collapse_identity_cast(table);
        }
        if predicate.is_some()
            || self
                .keys
                .iter()
                .any(|key| !matches!(key.expression, Expr::Identifier(_)))
        {
            let index = PostgresIndex::new(self.name, self.unique, self.keys, predicate, table)?;
            table.postgres_indexes.push(index);
        } else {
            let columns = self
                .keys
                .into_iter()
                .map(plain_index_column)
                .collect::<Result<Vec<_>, _>>()?;
            validate_columns(
                table_name,
                table,
                columns.iter().map(|column| column.name.as_str()),
            )?;
            table.indexes.push(Index {
                name: self.name,
                unique: self.unique,
                columns,
            });
        }
        Ok(())
    }
}

fn parse_index(
    parser: &mut Parser<'_>,
    unique: bool,
) -> Result<(QualifiedName, ParsedIndex), Error> {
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
    let mut keys = Vec::new();
    loop {
        let key = parser.parse_create_index_expr().map_err(invalid_sql)?;
        if !matches!(
            key.column.expr,
            Expr::Identifier(_)
                | Expr::Function(_)
                | Expr::Nested(_)
                | Expr::Trim { .. }
                | Expr::Cast {
                    kind: sqlparser::ast::CastKind::Cast,
                    ..
                }
        ) {
            return Err(Error::Unsupported(
                "index expressions require parentheses".into(),
            ));
        }
        keys.push(parse_index_key(key)?);
        if !parser.consume_token(&Token::Comma) {
            parser.expect_token(&Token::RParen).map_err(invalid_sql)?;
            break;
        }
    }
    let predicate = parser
        .parse_keyword(Keyword::WHERE)
        .then(|| parser.parse_expr().map_err(invalid_sql))
        .transpose()?;

    Ok((
        table,
        ParsedIndex {
            name,
            keys,
            unique,
            predicate,
        },
    ))
}

fn index_column(column: AstIndexColumn) -> Result<IndexColumn, Error> {
    if !matches!(column.column.expr, Expr::Identifier(_)) {
        return Err(Error::Unsupported(
            "indexes require plain column names".into(),
        ));
    }
    plain_index_column(parse_index_key(column)?)
}

fn parse_index_key(column: AstIndexColumn) -> Result<ParsedIndexKey, Error> {
    if column.operator_class.is_some() || column.column.with_fill.is_some() {
        return Err(Error::Unsupported("index column options".into()));
    }
    let descending = match column.column.options.sort {
        Some(OrderBySort::Desc) => true,
        None | Some(OrderBySort::Asc) => false,
        Some(OrderBySort::Using(_)) => {
            return Err(Error::Unsupported("index ordering operator".into()));
        }
    };
    Ok(ParsedIndexKey::new(
        column.column.expr,
        descending,
        column.column.options.nulls_first.unwrap_or(descending),
    ))
}

fn plain_index_column(column: ParsedIndexKey) -> Result<IndexColumn, Error> {
    let Expr::Identifier(name) = column.expression else {
        return Err(Error::Unsupported(
            "indexes require plain column names".into(),
        ));
    };
    Ok(IndexColumn {
        name: identifier(name)?,
        descending: column.descending,
        nulls_first: column.nulls_first,
    })
}

fn validate_constraints(
    name: &QualifiedName,
    table: &mut Table,
    explicitly_nullable: &BTreeSet<String>,
) -> Result<(), Error> {
    let mut primary_key = None;
    for (index, constraint) in table.constraints.iter().enumerate() {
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
        let mut constraint_names = BTreeSet::new();
        for constraint_name in table
            .constraints
            .iter()
            .filter_map(|constraint| constraint.name.as_deref())
            .chain(
                table
                    .postgres_checks
                    .iter()
                    .filter_map(|check| check.name.as_deref()),
            )
        {
            if !constraint_names.insert(constraint_name) {
                return Err(Error::InvalidSchema(format!(
                    "duplicate constraint {constraint_name} on {}.{}",
                    name.schema, name.name
                )));
            }
        }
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
            .chain(
                table
                    .postgres_indexes
                    .iter()
                    .map(|index| index.name.as_str()),
            )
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
    Error::Unsupported(
        "expected CREATE SCHEMA, CREATE TYPE AS ENUM, CREATE TABLE, CREATE [UNIQUE] INDEX, or ALTER TABLE ... ADD CHECK ... NOT VALID".into(),
    )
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
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t (id int4_ops)",
            "CREATE TABLE t (id integer); CREATE INDEX CONCURRENTLY t_idx ON t (id)",
            "CREATE TABLE t (id integer); CREATE INDEX t_idx ON t (id) INCLUDE (id)",
        ];
        for statement in statements {
            assert!(parse(statement).is_err(), "accepted {statement}");
        }
    }

    #[test]
    fn declares_only_unvalidated_checks_with_alter_table() {
        let (desired, _) = parse_native(
            "CREATE TABLE t (id integer CHECK (id > 0));
             ALTER TABLE ONLY t ADD CONSTRAINT max_id CHECK (id < 100) NOT VALID;",
        )
        .unwrap();
        let checks = &desired.tables.values().next().unwrap().postgres_checks;
        assert!(checks[0].validated);
        assert!(!checks[1].validated);
        assert_eq!(checks[1].name.as_deref(), Some("max_id"));

        for declaration in [
            "ALTER TABLE missing ADD CHECK (id > 0) NOT VALID",
            "ALTER TABLE t ADD CHECK (id > 0)",
            "ALTER TABLE t ADD CHECK (id > 0) NO INHERIT NOT VALID",
            "ALTER TABLE t ADD CONSTRAINT reserved CHECK (id > 0) NOT VALID",
            "ALTER TABLE t ADD CHECK (id > 0) NOT VALID, ADD COLUMN extra text",
            "ALTER TABLE t ADD FOREIGN KEY (id) REFERENCES t (id) NOT VALID",
            "ALTER TABLE t VALIDATE CONSTRAINT reserved",
        ] {
            let sql = format!(
                "CREATE TABLE t (id integer CONSTRAINT reserved PRIMARY KEY); {declaration}"
            );
            assert!(parse_native(&sql).is_err(), "accepted {declaration}");
        }
    }

    #[test]
    fn retains_partial_and_expression_indexes_in_the_postgres_model() {
        let sql = "CREATE TABLE t (tenant bigint, value varchar(100), active boolean);
            CREATE UNIQUE INDEX partial ON t (tenant) WHERE active IS TRUE;
            CREATE UNIQUE INDEX expression ON t (tenant, UPPER(value) DESC NULLS LAST);
            CREATE INDEX simple ON t ((tenant));";
        let (schema, _) = parse_native(sql).unwrap();
        let table = schema.tables.values().next().unwrap();
        assert_eq!(table.postgres_indexes.len(), 2);
        assert_eq!(table.indexes.len(), 1);
        assert_eq!(table.indexes[0].name, "simple");
        assert!(parse(sql).is_err());
    }

    #[test]
    fn classifies_indexes_by_the_shape_postgres_stores() {
        let sql = "CREATE TABLE t (id integer, value varchar(20));
            CREATE INDEX same_integer ON t (CAST((id::int4) AS integer));
            CREATE INDEX same_varchar ON t ((value::varchar(20)));
            CREATE INDEX narrower_varchar ON t ((value::varchar(1)));
            CREATE INDEX universal ON t (id) WHERE 'yes'::boolean;
            CREATE INDEX empty ON t (id) WHERE 'false';
            CREATE INDEX unknown ON t (id) WHERE NULL;";
        let (schema, _) = parse_native(sql).unwrap();
        let table = schema.tables.values().next().unwrap();
        assert_eq!(
            table
                .indexes
                .iter()
                .map(|index| index.name.as_str())
                .collect::<Vec<_>>(),
            ["same_integer", "same_varchar", "universal"]
        );
        assert_eq!(
            table
                .postgres_indexes
                .iter()
                .map(|index| index.name.as_str())
                .collect::<Vec<_>>(),
            ["narrower_varchar", "empty", "unknown"]
        );
    }

    #[test]
    fn rejects_unsupported_postgres_index_definitions() {
        for definition in [
            "CREATE INDEX i ON t (value) INCLUDE (id)",
            "CREATE INDEX i ON t (value COLLATE \"C\")",
            "CREATE INDEX i ON t ((lower(value)) text_pattern_ops)",
            "CREATE INDEX i ON t (id + 1)",
            "CREATE INDEX i ON t (id) WHERE missing IS NULL",
            "CREATE INDEX i ON t (id) WHERE id > 0; CREATE INDEX i ON t (id)",
            "CREATE INDEX i ON t (id) WHERE id IN (SELECT 1)",
        ] {
            let sql = format!("CREATE TABLE t (id integer, value text); {definition}");
            assert!(parse_native(&sql).is_err(), "accepted {definition}");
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
