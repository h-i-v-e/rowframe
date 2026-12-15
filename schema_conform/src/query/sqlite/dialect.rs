use std::collections::BTreeMap;

use sqlparser::{
    ast::{Expr, Ident, SetOperator, SetQuantifier, Statement, Value},
    dialect::SQLiteDialect,
    parser::{Parser, ParserError},
    tokenizer::{Token, Tokenizer},
};

use crate::{
    QueryTypeError, QueryTypeOptions, Schema, SqliteOptions,
    schema::{ColumnType, IntegerWidth},
};

use super::super::{
    Analyzer, ExprType, Projection,
    dialect::{BindingRules, CteRules, DmlRules, JoinKind, JoinRules, QueryDialect},
    error_unsupported,
    resolve::{Ctes, Scope},
    type_mismatch,
};

pub(in crate::query) struct Sqlite(BTreeMap<String, Vec<Projection>>);

impl Sqlite {
    pub(in crate::query) fn new(
        schema: &Schema,
        storage: &SqliteOptions,
    ) -> Result<Self, QueryTypeError> {
        super::catalog::read(schema, storage).map(Self)
    }

    pub(in crate::query) fn parse(sql: &str) -> Result<Vec<Statement>, ParserError> {
        parse_sqlite(sql)
    }
}

impl QueryDialect for Sqlite {
    fn relation(
        &self,
        names: &[String],
        _options: &QueryTypeOptions,
    ) -> Option<(Vec<String>, Vec<Projection>)> {
        let name = match names {
            [name] => name,
            [schema, name] if schema.eq_ignore_ascii_case("main") => name,
            _ => return None,
        };
        let columns = self.0.get(&name.to_ascii_lowercase())?.clone();
        Some((vec!["main".into(), name.clone()], columns))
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

    fn common_type(&self, types: &[ExprType]) -> Result<ExprType, QueryTypeError> {
        super::common_type(types)
    }

    fn check_predicate(
        &self,
        _analyzer: &Analyzer<'_, Self>,
        _ty: &ExprType,
    ) -> Result<(), QueryTypeError> {
        Ok(())
    }

    fn boolean_type(&self) -> ColumnType {
        ColumnType::Integer(IntegerWidth::Big)
    }

    fn identifier(&self, ident: &Ident) -> String {
        ident.value.clone()
    }

    fn same_identifier(&self, left: &str, right: &str) -> bool {
        left.eq_ignore_ascii_case(right)
    }

    fn literal_column(&self, expr: &Expr) -> Option<Ident> {
        let Expr::Value(value) = expr else {
            return None;
        };
        let Value::Boolean(value) = value.value else {
            return None;
        };
        Some(Ident::new(if value { "TRUE" } else { "FALSE" }))
    }

    fn parameter_hint(&self, name: &str, hint: &ColumnType) -> Result<ColumnType, QueryTypeError> {
        let ty = match hint {
            ColumnType::Integer(_) | ColumnType::Boolean => ColumnType::Integer(IntegerWidth::Big),
            ColumnType::Real | ColumnType::Double => ColumnType::Double,
            ColumnType::Text | ColumnType::Bytes => hint.clone(),
            _ => {
                return Err(type_mismatch(format!(
                    "expected SQLite storage class for parameter {name}"
                )));
            }
        };
        Ok(ty)
    }

    fn rules(&self) -> &'static BindingRules {
        &RULES
    }

    fn validate_compound(
        &self,
        op: &SetOperator,
        quantifier: &SetQuantifier,
    ) -> Result<(), QueryTypeError> {
        if matches!(
            (op, quantifier),
            (_, SetQuantifier::None) | (SetOperator::Union, SetQuantifier::All)
        ) {
            Ok(())
        } else {
            Err(error_unsupported("set operation modifier in SQLite"))
        }
    }

    fn using_column_type(
        &self,
        analyzer: &Analyzer<'_, Self>,
        kind: JoinKind,
        left: &ExprType,
        right: &ExprType,
    ) -> Result<ExprType, QueryTypeError> {
        match kind {
            JoinKind::Inner | JoinKind::Left => Ok(left.clone()),
            JoinKind::Right => Ok(right.clone()),
            JoinKind::Full => analyzer.common_type(&[left.clone(), right.clone()]),
        }
    }
}

static RULES: BindingRules = BindingRules {
    table_queries: false,
    predicate_aliases: true,
    distinct_on: false,
    qualified_wildcard_depth: 1,
    table_column_aliases: false,
    joins: JoinRules {
        left_to_right: true,
        using_aliases: false,
        lateral: false,
        unique_relation_names: false,
        unique_using_keys: false,
        using_keys_first: false,
    },
    ctes: CteRules {
        forward_references: true,
        exact_alias_count: true,
        modifying_queries: false,
    },
    dml: DmlRules {
        returning_unaliased_target: true,
        conflict_prefers_target: true,
        insert_prefix: false,
        delete_using: false,
        assignment_default: false,
    },
};

fn parse_sqlite(sql: &str) -> Result<Vec<Statement>, ParserError> {
    let dialect = SQLiteDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location()?;
    let mut corrected = Vec::with_capacity(tokens.len());
    let mut tokens = tokens.into_iter().peekable();
    while let Some(mut token) = tokens.next() {
        // sqlparser recognizes 0x but splits 0X into a number and a word. Without
        // joining them it can mistake a bare hexadecimal projection for an alias.
        if matches!(&token.token, Token::Number(number, false) if number == "0")
            && let Some(next) = tokens.peek()
            && next.span.start == token.span.end
            && let Token::Word(word) = &next.token
            && word.quote_style.is_none()
            && let Some(digits) = word.value.strip_prefix('X')
        {
            if digits.is_empty()
                || !digits.split('_').all(|part| {
                    !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_hexdigit())
                })
            {
                return Err(ParserError::ParserError(format!(
                    "invalid hexadecimal integer at {}",
                    token.span.start
                )));
            }
            token.token = Token::HexStringLiteral(digits.to_owned());
            token.span.end = next.span.end;
            tokens.next();
        }
        corrected.push(token);
    }
    Parser::new(&dialect)
        .with_tokens_with_locations(corrected)
        .parse_statements()
}
