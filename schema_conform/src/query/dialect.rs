use sqlparser::ast::{Expr, Ident, SetOperator, SetQuantifier, TableFactor};

use crate::{QueryTypeError, QueryTypeOptions, schema::ColumnType};

use super::{
    Analyzer, ExprType, Projection, error_unsupported,
    resolve::{Ctes, Relation, Scope},
};

pub(super) trait QueryDialect: Sized {
    fn relation(
        &self,
        names: &[String],
        options: &QueryTypeOptions,
    ) -> Option<(Vec<String>, Vec<Projection>)>;
    fn table_function_is_lateral(&self, _factor: &TableFactor) -> bool {
        false
    }
    fn bind_table_function(
        &self,
        _analyzer: &Analyzer<'_, Self>,
        _factor: &TableFactor,
        _scope: &Scope<'_>,
        _ctes: &Ctes<'_>,
    ) -> Result<Relation, QueryTypeError> {
        Err(error_unsupported(
            "table-valued function or table expression",
        ))
    }
    fn expression(
        &self,
        analyzer: &Analyzer<'_, Self>,
        expr: &Expr,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<ExprType, QueryTypeError>;
    fn expression_nullable(
        &self,
        _analyzer: &Analyzer<'_, Self>,
        _expr: &Expr,
        _ty: &ExprType,
        _scope: &Scope<'_>,
        _ctes: &Ctes<'_>,
    ) -> bool {
        true
    }
    fn common_type(&self, types: &[ExprType]) -> Result<ExprType, QueryTypeError>;
    fn check_predicate(
        &self,
        analyzer: &Analyzer<'_, Self>,
        ty: &ExprType,
    ) -> Result<(), QueryTypeError>;
    fn check_assignment(
        &self,
        _actual: &ExprType,
        _expected: &ColumnType,
    ) -> Result<(), QueryTypeError> {
        Ok(())
    }
    fn boolean_type(&self) -> ColumnType;
    fn identifier(&self, ident: &Ident) -> String;
    fn same_identifier(&self, left: &str, right: &str) -> bool;
    fn output_type(&self, ty: ExprType) -> ExprType {
        ty
    }
    fn value_identifier(&self, _ident: &Ident) -> Option<ColumnType> {
        None
    }
    fn literal_column(&self, _expr: &Expr) -> Option<Ident> {
        None
    }
    fn parameter_hint(&self, _name: &str, hint: &ColumnType) -> Result<ColumnType, QueryTypeError> {
        Ok(hint.clone())
    }
    fn infers_parameters(&self) -> bool {
        false
    }
    fn rules(&self) -> &'static BindingRules;
    fn validate_compound(
        &self,
        _op: &SetOperator,
        _quantifier: &SetQuantifier,
    ) -> Result<(), QueryTypeError> {
        Ok(())
    }
    fn using_column_type(
        &self,
        analyzer: &Analyzer<'_, Self>,
        kind: JoinKind,
        left: &ExprType,
        right: &ExprType,
    ) -> Result<ExprType, QueryTypeError>;
    fn validate_recursive_cte(
        &self,
        _name: &Ident,
        _anchor: &[Projection],
        _columns: &[Projection],
    ) -> Result<(), QueryTypeError> {
        Ok(())
    }
}

// Semantic settings used by the shared binder. Type and lookup algorithms stay
// in the dialect implementations.
pub(super) struct BindingRules {
    pub table_queries: bool,
    pub predicate_aliases: bool,
    pub distinct_on: bool,
    pub qualified_wildcard_depth: usize,
    pub table_column_aliases: bool,
    pub joins: JoinRules,
    pub ctes: CteRules,
    pub dml: DmlRules,
}

pub(super) struct JoinRules {
    pub left_to_right: bool,
    pub using_aliases: bool,
    pub lateral: bool,
    pub unique_relation_names: bool,
    pub unique_using_keys: bool,
    pub using_keys_first: bool,
}

#[derive(Clone, Copy)]
pub(super) enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

pub(super) struct CteRules {
    pub forward_references: bool,
    pub exact_alias_count: bool,
    pub modifying_queries: bool,
}

pub(super) struct DmlRules {
    pub returning_unaliased_target: bool,
    pub conflict_prefers_target: bool,
    pub insert_prefix: bool,
    pub delete_using: bool,
    pub assignment_default: bool,
}
