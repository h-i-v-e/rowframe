use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

use sqlparser::{
    ast::{Expr, Ident, Statement, TableFactor},
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Whitespace},
};

use crate::{
    QueryTypeError, QueryTypeOptions, Schema,
    postgres::types::CustomTypes,
    schema::{ColumnType, QualifiedName, Table},
};

use super::super::{
    Analyzer, ExprType, Projection, QueryDescription, ResultColumn,
    dialect::{BindingRules, CteRules, DmlRules, JoinKind, JoinRules, QueryDialect},
    resolve::{Ctes, ExpressionSite, Relation, Scope},
    returning, single_statement, type_mismatch,
};

use super::{
    row_bound::row_bound,
    table_syntax::{self, TableSyntax},
    variadic_syntax,
};

/// One PostgreSQL statement parsed independently of the schema and type hints.
///
/// Reuse the statement for multiple analyses with different schemas or options.
#[derive(Debug)]
pub struct ParsedQuery {
    statement: Statement,
    placeholders: BTreeMap<Location, String>,
    table_syntax: TableSyntax,
}

impl ParsedQuery {
    /// Parse exactly one PostgreSQL statement and retain its source locations.
    ///
    /// # Errors
    ///
    /// Returns [`QueryTypeError`] for malformed input, multiple statements,
    /// or unsupported syntax encountered during parsing. Parsing alone does
    /// not resolve column or function names.
    pub fn parse(sql: &str) -> Result<Self, QueryTypeError> {
        let tokens = tokenize(sql)?;
        let placeholders = tokens
            .iter()
            .filter_map(|token| match &token.token {
                Token::Placeholder(name) => Some((token.span.start, name.clone())),
                _ => None,
            })
            .collect();
        let (statement, table_syntax) = parse_statement(tokens)?;
        Ok(Self {
            statement,
            placeholders,
            table_syntax,
        })
    }

    /// Infer output columns, parameter types, and a row bound from the supplied schema.
    ///
    /// The syntax tree and placeholder locations are reused. Name resolution
    /// and type inference run again with the supplied schema and hints.
    ///
    /// # Errors
    ///
    /// Returns [`QueryTypeError`] for unsupported constructs and unresolved or
    /// incompatible names and types, including an expression missing its alias.
    pub fn describe(
        &self,
        schema: &Schema,
        options: &QueryTypeOptions,
    ) -> Result<QueryDescription, QueryTypeError> {
        self.describe_with_tables(schema, schema.tables()?, options)
    }

    fn describe_with_tables(
        &self,
        schema: &Schema,
        tables: &BTreeMap<QualifiedName, Table>,
        options: &QueryTypeOptions,
    ) -> Result<QueryDescription, QueryTypeError> {
        let dialect = Postgres::new(schema, tables, &self.table_syntax);
        let mut analyzer = Analyzer::new(dialect, options);
        analyzer.parameter_locations = Some(RefCell::default());
        analyzer.allow_commands = true;

        let columns = analyzer.analyze(&self.statement)?;
        let row_bound = row_bound(&analyzer, schema, &self.statement, &self.placeholders);
        let analyzed_parameters = analyzer.parameters.into_inner();
        let parameters = self
            .placeholders
            .values()
            .chain(analyzed_parameters.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect();
        Ok(QueryDescription {
            columns,
            returns_rows: !returning::is_command(&self.statement),
            parameters,
            parameter_types: analyzed_parameters
                .into_iter()
                .filter_map(|(name, ty)| ty.map(|ty| (name, ty)))
                .collect(),
            row_bound,
        })
    }
}

pub(crate) fn infer_postgres(
    schema: &Schema,
    sql: &str,
    options: &QueryTypeOptions,
) -> Result<Vec<ResultColumn>, QueryTypeError> {
    let tables = schema.tables()?;
    let (statement, table_syntax) = parse_statement(tokenize(sql)?)?;
    Analyzer::new(Postgres::new(schema, tables, &table_syntax), options).infer(&statement)
}

pub(crate) fn describe_postgres(
    schema: &Schema,
    sql: &str,
    options: &QueryTypeOptions,
) -> Result<QueryDescription, QueryTypeError> {
    let tables = schema.tables()?;
    ParsedQuery::parse(sql)?.describe_with_tables(schema, tables, options)
}

pub(in crate::query) struct Postgres<'a> {
    pub(super) schema: &'a Schema,
    pub(super) table_syntax: &'a TableSyntax,
    tables: &'a BTreeMap<QualifiedName, Table>,
    pub(super) custom_types: &'a CustomTypes,
}

impl<'a> Postgres<'a> {
    fn new(
        schema: &'a Schema,
        tables: &'a BTreeMap<QualifiedName, Table>,
        table_syntax: &'a TableSyntax,
    ) -> Self {
        Self {
            schema,
            table_syntax,
            tables,
            custom_types: schema.postgres_types(),
        }
    }
}

impl Postgres<'_> {
    pub(super) fn is_enum_type(&self, ty: &ColumnType) -> bool {
        let element = match ty {
            ColumnType::Array(element) => element,
            other => other,
        };
        matches!(element, ColumnType::PostgresSpecific(name) if self.custom_types.is_enum(name))
    }

    pub(super) fn table(
        &self,
        names: &[String],
        options: &QueryTypeOptions,
    ) -> Option<(&QualifiedName, &Table)> {
        let lookup = |schema: &str, name: &str| {
            self.tables.get_key_value(&QualifiedName {
                schema: schema.into(),
                name: name.into(),
            })
        };
        match names {
            [name] if options.search_path.is_empty() => lookup("public", name),
            [name] => options
                .search_path
                .iter()
                .find_map(|schema| lookup(schema, name)),
            [schema, name] => lookup(schema, name),
            _ => None,
        }
    }
}

fn tokenize(sql: &str) -> Result<Vec<TokenWithSpan>, ParserError> {
    Ok(Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location()?)
}

fn parse_statement(
    mut tokens: Vec<TokenWithSpan>,
) -> Result<(Statement, TableSyntax), QueryTypeError> {
    let dialect = PostgreSqlDialect {};
    let mut has_variadic = false;
    for token in &mut tokens {
        if let Token::Word(word) = &mut token.token {
            match word.keyword {
                // The dedicated UNNEST parser loses named argument structure.
                Keyword::UNNEST => word.keyword = Keyword::NoKeyword,
                Keyword::VARIADIC => has_variadic = true,
                _ => {}
            }
        }
    }
    if has_variadic {
        tokens = variadic_syntax::adapt(tokens);
    }
    let syntax = table_syntax::adapt(&dialect, &mut tokens)?;
    let statement = single_statement(parse_tokens(&dialect, tokens, |parser| {
        parser.parse_statements()
    })?)?;
    Ok((statement, syntax))
}

pub(super) fn parse_tokens<T>(
    dialect: &PostgreSqlDialect,
    mut tokens: Vec<TokenWithSpan>,
    parse: impl Fn(&mut Parser<'_>) -> Result<T, ParserError>,
) -> Result<T, ParserError> {
    let might_use_extra_strength = tokens.iter().enumerate().any(|(index, token)| {
        is_keyword(token, Keyword::FOR) && extra_lock_keywords(&tokens[index + 1..]).is_some()
    });
    if !might_use_extra_strength {
        return parse(&mut Parser::new(dialect).with_tokens_with_locations(tokens));
    }

    // sqlparser only models FOR UPDATE and FOR SHARE. Retry at its lock
    // parser's error so FOR in expressions (such as SUBSTRING) is left alone.
    loop {
        let mut parser = Parser::new(dialect).with_tokens_with_locations(tokens.clone());
        let result = parse(&mut parser);
        if !matches!(&result, Err(ParserError::ParserError(message))
            if message.starts_with("Expected: one of UPDATE or SHARE, found:"))
        {
            return result;
        }
        let Some(remaining) = tokens.get_mut(parser.index()..) else {
            return result;
        };
        let Some((first, second)) = extra_lock_keywords(remaining) else {
            return result;
        };
        // Keep original source locations. The lock strength does not affect
        // result columns, parameter types or the row bound.
        remaining[first].token = Token::Whitespace(Whitespace::Space);
        if let Some(second) = second {
            remaining[second].token = Token::Whitespace(Whitespace::Space);
        }
    }
}

pub(super) fn extra_lock_keywords(tokens: &[TokenWithSpan]) -> Option<(usize, Option<usize>)> {
    let mut words = tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| !matches!(token.token, Token::Whitespace(_)));
    let (first_index, first) = words.next()?;
    let (second_index, second) = words.next()?;
    if is_keyword(first, Keyword::KEY) && is_keyword(second, Keyword::SHARE) {
        return Some((first_index, None));
    }
    if is_keyword(first, Keyword::NO) && is_keyword(second, Keyword::KEY) {
        let (_, third) = words.next()?;
        if is_keyword(third, Keyword::UPDATE) {
            return Some((first_index, Some(second_index)));
        }
    }
    None
}

fn is_keyword(token: &TokenWithSpan, keyword: Keyword) -> bool {
    matches!(&token.token, Token::Word(word) if word.keyword == keyword)
}

impl QueryDialect for Postgres<'_> {
    fn relation(
        &self,
        names: &[String],
        options: &QueryTypeOptions,
    ) -> Option<(Vec<String>, Vec<Projection>)> {
        let (name, table) = self.table(names, options)?;
        let columns = table
            .columns
            .iter()
            .map(|column| Projection {
                name: Some(column.name.clone()),
                ty: ExprType::Known(column.data_type.clone()),
                span: None,
                nullable: column.nullable,
            })
            .collect();
        Some((vec![name.schema.clone(), name.name.clone()], columns))
    }

    fn table_function_is_lateral(&self, factor: &TableFactor) -> bool {
        super::from_functions::is_table_function(factor)
    }

    fn bind_table_function(
        &self,
        analyzer: &Analyzer<'_, Self>,
        factor: &TableFactor,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<Relation, QueryTypeError> {
        let context = super::ExpressionContext {
            analyzer,
            scope: &scope.at(ExpressionSite::TableArgument),
            ctes,
        };
        super::from_functions::bind(&context, factor)
    }

    fn expression(
        &self,
        analyzer: &Analyzer<'_, Self>,
        expr: &Expr,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<ExprType, QueryTypeError> {
        super::expression(analyzer, expr, scope, ctes)
    }

    fn expression_nullable(
        &self,
        analyzer: &Analyzer<'_, Self>,
        expr: &Expr,
        ty: &ExprType,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> bool {
        super::ExpressionContext {
            analyzer,
            scope,
            ctes,
        }
        .nullable(expr, ty)
    }

    fn common_type(&self, types: &[ExprType]) -> Result<ExprType, QueryTypeError> {
        super::common_type(types)
    }

    fn check_predicate(
        &self,
        analyzer: &Analyzer<'_, Self>,
        ty: &ExprType,
    ) -> Result<(), QueryTypeError> {
        match ty {
            ExprType::Known(ColumnType::Boolean) | ExprType::Null | ExprType::UnknownString => {
                Ok(())
            }
            ExprType::Parameter(_) => analyzer.constrain(ty, &ColumnType::Boolean),
            _ => Err(type_mismatch(format!(
                "expected a boolean predicate, got {ty:?}"
            ))),
        }
    }

    fn check_assignment(
        &self,
        actual: &ExprType,
        expected: &ColumnType,
    ) -> Result<(), QueryTypeError> {
        if let ExprType::Known(actual) = actual
            && self.is_enum_type(expected)
            && actual != expected
        {
            return Err(type_mismatch(format!(
                "cannot assign {actual:?} to {expected:?}"
            )));
        }
        Ok(())
    }

    fn boolean_type(&self) -> ColumnType {
        ColumnType::Boolean
    }

    fn identifier(&self, ident: &Ident) -> String {
        if ident.quote_style.is_some() {
            ident.value.clone()
        } else {
            ident.value.to_ascii_lowercase()
        }
    }

    fn same_identifier(&self, left: &str, right: &str) -> bool {
        left == right
    }

    fn output_type(&self, ty: ExprType) -> ExprType {
        match ty {
            ExprType::UnknownString | ExprType::Null => ExprType::Known(ColumnType::Text),
            ty => ty,
        }
    }

    fn value_identifier(&self, ident: &Ident) -> Option<ColumnType> {
        (ident.quote_style.is_none()
            && [
                "CURRENT_ROLE",
                "CURRENT_USER",
                "SESSION_USER",
                "USER",
                "CURRENT_SCHEMA",
                "CURRENT_CATALOG",
            ]
            .iter()
            .any(|name| ident.value.eq_ignore_ascii_case(name)))
        .then(|| ColumnType::PostgresSpecific("name".into()))
    }

    fn infers_parameters(&self) -> bool {
        true
    }

    fn parameter_hint(&self, _name: &str, hint: &ColumnType) -> Result<ColumnType, QueryTypeError> {
        Ok(super::types::without_custom_modifiers(hint))
    }

    fn rules(&self) -> &'static BindingRules {
        &RULES
    }

    fn using_column_type(
        &self,
        analyzer: &Analyzer<'_, Self>,
        _kind: JoinKind,
        left: &ExprType,
        right: &ExprType,
    ) -> Result<ExprType, QueryTypeError> {
        analyzer.common_type(&[left.clone(), right.clone()])
    }

    fn validate_recursive_cte(
        &self,
        name: &Ident,
        anchor: &[Projection],
        columns: &[Projection],
    ) -> Result<(), QueryTypeError> {
        if anchor
            .iter()
            .map(|column| &column.ty)
            .eq(columns.iter().map(|column| &column.ty))
        {
            Ok(())
        } else {
            Err(type_mismatch(format!(
                "recursive common table expression {name} changes the anchor's column types"
            )))
        }
    }
}

static RULES: BindingRules = BindingRules {
    table_queries: true,
    predicate_aliases: false,
    distinct_on: true,
    qualified_wildcard_depth: 2,
    table_column_aliases: true,
    joins: JoinRules {
        left_to_right: false,
        using_aliases: true,
        lateral: true,
        unique_relation_names: true,
        unique_using_keys: true,
        using_keys_first: true,
    },
    ctes: CteRules {
        forward_references: false,
        exact_alias_count: false,
        modifying_queries: true,
    },
    dml: DmlRules {
        returning_unaliased_target: false,
        conflict_prefers_target: false,
        insert_prefix: true,
        delete_using: true,
        assignment_default: true,
    },
};
