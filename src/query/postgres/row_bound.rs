use std::{collections::BTreeMap, ptr};

use sqlparser::ast::{
    BinaryOperator, CastKind, Distinct, Expr, FromTable, Function, FunctionArg, FunctionArgExpr,
    FunctionArguments, GroupByExpr, Insert, JoinConstraint, JoinOperator, LimitClause, ObjectName,
    ObjectNamePart, OnInsert, OrderBy, OrderByKind, Query, Select, SelectItem, SetExpr, Statement,
    TableFactor, TableInheritance, TableObject, TableWithJoins, UnaryOperator, Value,
};
use sqlparser::tokenizer::Location;

use crate::Schema;
use crate::query::dialect::QueryDialect;
use crate::query::{
    Analyzer, Ctes, ExprType, RowBound, Scope,
    resolve::{self, Relation},
};
use crate::schema::{ColumnType, ConstraintKind, Dialect, Table};

use super::{ExpressionContext, Postgres, types};

pub(in crate::query) fn row_bound(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    schema: &Schema,
    statements: &[Statement],
    placeholders: &BTreeMap<Location, String>,
) -> RowBound {
    let [statement] = statements else {
        return RowBound::Unknown;
    };
    let native_schema = schema.source_dialect() == Dialect::Postgres;
    let key_comparisons_are_known = native_schema
        && builtin_catalog_precedes_search_path(analyzer)
        && has_analyzed_parameters(analyzer, placeholders);
    let bounded = match statement {
        Statement::Query(query) => {
            has_single_row_limit(query)
                || has_guaranteed_count_row(analyzer, query)
                || match query.body.as_ref() {
                    SetExpr::Insert(statement)
                    | SetExpr::Update(statement)
                    | SetExpr::Delete(statement) => proves_mutation_bound(
                        analyzer,
                        schema,
                        statement,
                        key_comparisons_are_known,
                        query.with.is_some(),
                    ),
                    _ => {
                        key_comparisons_are_known
                            && proves_key_bound(analyzer, query, true).is_some()
                    }
                }
        }
        _ => proves_mutation_bound(
            analyzer,
            schema,
            statement,
            key_comparisons_are_known,
            false,
        ),
    };
    if bounded {
        RowBound::AtMostOne
    } else {
        RowBound::Unknown
    }
}

fn proves_mutation_bound(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    schema: &Schema,
    statement: &Statement,
    key_comparisons_are_known: bool,
    has_outer_ctes: bool,
) -> bool {
    match statement {
        Statement::Insert(insert) if insert.returning.is_some() => proves_insert_bound(
            analyzer,
            schema,
            insert,
            !has_outer_ctes && key_comparisons_are_known,
        ),
        Statement::Update(update) if update.returning.is_some() && update.from.is_none() => {
            key_comparisons_are_known
                && proves_target_bound(analyzer, schema, &update.table, update.selection.as_ref())
                    .is_some()
        }
        Statement::Delete(delete) if delete.returning.is_some() && delete.using.is_none() => {
            let FromTable::WithFromKeyword(tables) = &delete.from else {
                return false;
            };
            let [target] = tables.as_slice() else {
                return false;
            };
            key_comparisons_are_known
                && proves_target_bound(analyzer, schema, target, delete.selection.as_ref())
                    .is_some()
        }
        _ => false,
    }
}

fn proves_insert_bound(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    schema: &Schema,
    insert: &Insert,
    key_comparisons_are_known: bool,
) -> bool {
    let TableObject::TableName(name) = &insert.table else {
        return false;
    };
    if !matches!(insert.on, None | Some(OnInsert::OnConflict(_)))
        || !is_direct_mutation_target(analyzer, schema, name)
    {
        return false;
    }
    let Some(source) = &insert.source else {
        return insert.assignments.is_empty()
            && insert.settings.is_none()
            && insert.format_clause.is_none();
    };
    proves_insert_source_bound(analyzer, source, key_comparisons_are_known)
}

fn proves_insert_source_bound(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    source: &Query,
    key_comparisons_are_known: bool,
) -> bool {
    has_single_row_limit(source)
        || has_guaranteed_count_row(analyzer, source)
        || match source.body.as_ref() {
            SetExpr::Values(values) => {
                // A single INSERT VALUES tuple can evaluate a set-returning function.
                matches!(values.rows.as_slice(), [row] if row.iter().all(|expr| scalar_expression(expr, false)))
            }
            SetExpr::Select(select) if select.from.is_empty() => {
                has_scalar_outputs(select, source.order_by.as_ref(), false)
            }
            SetExpr::Select(_) => {
                key_comparisons_are_known && proves_key_bound(analyzer, source, false).is_some()
            }
            SetExpr::Query(nested) => proves_insert_source_bound(
                analyzer,
                nested,
                source.with.is_none() && key_comparisons_are_known,
            ),
            _ => false,
        }
}

fn is_direct_mutation_target(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    schema: &Schema,
    name: &ObjectName,
) -> bool {
    resolve::identifier_path(analyzer, name)
        .ok()
        .and_then(|path| analyzer.dialect.table(&path, analyzer.options))
        .is_some_and(|(name, _)| schema.postgres_mutation_target(name))
}

fn proves_target_bound(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    schema: &Schema,
    target: &TableWithJoins,
    selection: Option<&Expr>,
) -> Option<()> {
    let TableFactor::Table { name, .. } = &target.relation else {
        return None;
    };
    if !target.joins.is_empty() || !is_direct_mutation_target(analyzer, schema, name) {
        return None;
    }
    let ctes = Ctes::default();
    let tables = [TableBinding::bind(analyzer, &target.relation, &ctes)?];
    let sources = [&tables[0].relation];
    let scope = Scope::new(None, &sources);
    let context = ExpressionContext {
        analyzer,
        scope: &scope,
        ctes: &ctes,
    };
    let mut facts = Vec::new();
    collect_fixed_columns(&context, &tables, selection?, &mut facts);
    has_fixed_key(tables[0].table, |name| {
        facts.iter().any(|fact| fact.name == name)
    })
    .then_some(())
}

fn builtin_catalog_precedes_search_path(analyzer: &Analyzer<'_, Postgres<'_>>) -> bool {
    analyzer
        .options
        .search_path
        .iter()
        .position(|schema| schema == "pg_catalog")
        .is_none_or(|position| position == 0)
}

pub(super) fn is_count_star(analyzer: &Analyzer<'_, Postgres<'_>>, function: &Function) -> bool {
    let is_name = |part: &ObjectNamePart, name: &str| {
        part.as_ident().is_some_and(|identifier| {
            if identifier.quote_style.is_none() {
                identifier.value.eq_ignore_ascii_case(name)
            } else {
                identifier.value == name
            }
        })
    };
    let builtin_count = match function.name.0.as_slice() {
        [name] => is_name(name, "count") && builtin_catalog_precedes_search_path(analyzer),
        [schema, name] => is_name(schema, "pg_catalog") && is_name(name, "count"),
        _ => false,
    };
    builtin_count
        && function.filter.is_none()
        && function.over.is_none()
        && function.within_group.is_empty()
        && matches!(&function.args, FunctionArguments::List(args)
            if matches!(args.args.as_slice(), [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)])
                && args.clauses.is_empty() && args.duplicate_treatment.is_none())
}

pub(super) fn has_guaranteed_count_row(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    query: &Query,
) -> bool {
    if query.limit_clause.is_some() || query.fetch.is_some() || query.order_by.is_some() {
        return false;
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    if select.having.is_some()
        || select.qualify.is_some()
        || matches!(select.distinct, Some(Distinct::On(_)))
        || !matches!(&select.group_by, GroupByExpr::Expressions(groups, modifiers)
            if groups.is_empty() && modifiers.is_empty())
    {
        return false;
    }
    // An ungrouped aggregate emits one row even when WHERE rejects every input row.
    match select.projection.as_slice() {
        [SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }] => {
            let mut expr = expr;
            while let Expr::Nested(inner) = expr {
                expr = inner;
            }
            matches!(expr, Expr::Function(function) if is_count_star(analyzer, function))
        }
        _ => false,
    }
}

fn has_analyzed_parameters(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    placeholders: &BTreeMap<Location, String>,
) -> bool {
    let Some(locations) = &analyzer.parameter_locations else {
        return false;
    };
    let locations = locations.borrow();
    // A skipped clause could set a different type for a parameter used in a key comparison.
    placeholders
        .iter()
        .all(|(location, name)| locations.contains(location) && canonical_parameter(name))
}

fn canonical_parameter(name: &str) -> bool {
    // PostgreSQL can refer to the same slot as $1 and $01, while the analyzer
    // keeps types by spelling. Require unambiguous spellings for a key proof.
    matches!(name.as_bytes(), [b'$', b'1'..=b'9', rest @ ..] if rest.iter().all(u8::is_ascii_digit))
}

fn has_single_row_limit(query: &Query) -> bool {
    match (&query.limit_clause, &query.fetch) {
        (Some(LimitClause::LimitOffset { limit, .. }), None) => {
            limit.as_ref().is_some_and(at_most_one_literal)
        }
        (None | Some(LimitClause::LimitOffset { limit: None, .. }), Some(fetch)) => {
            !fetch.with_ties
                && !fetch.percent
                && fetch.quantity.as_ref().is_none_or(at_most_one_literal)
        }
        _ => false,
    }
}

fn at_most_one_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(value) => {
            matches!(&value.value, Value::Number(number, false) if matches!(number.as_str(), "0" | "1"))
        }
        Expr::Nested(expr) => at_most_one_literal(expr),
        _ => false,
    }
}

struct TableBinding<'schema> {
    table: &'schema Table,
    relation: Relation,
}

impl<'schema> TableBinding<'schema> {
    fn bind(
        analyzer: &'schema Analyzer<'_, Postgres<'_>>,
        factor: &TableFactor,
        ctes: &Ctes<'_>,
    ) -> Option<Self> {
        let TableFactor::Table {
            name,
            alias: _,
            args: None,
            with_hints,
            version: None,
            with_ordinality: false,
            partitions,
            json_path: None,
            sample: None,
            index_directives,
            inheritance: None | Some(TableInheritance::Only { .. }),
        } = factor
        else {
            return None;
        };
        if !with_hints.is_empty() || !partitions.is_empty() || !index_directives.is_empty() {
            return None;
        }
        // The PostgreSQL schema parser rejects inheritance declarations and custom index options.
        let path = resolve::identifier_path(analyzer, name).ok()?;
        let (_, table) = analyzer.dialect.table(&path, analyzer.options)?;
        let relation = resolve::factor(analyzer, factor, None, &[], ctes).ok()?;
        Some(Self { table, relation })
    }
}

#[derive(Clone, Copy)]
struct BoundColumn<'schema> {
    source: usize,
    name: &'schema str,
    nullable: bool,
}

struct FixedColumn<'schema> {
    source: usize,
    name: &'schema str,
    value_source: Option<usize>,
}

fn proves_key_bound(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    query: &Query,
    trust_operator_catalog: bool,
) -> Option<()> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let [source] = select.from.as_slice() else {
        return None;
    };
    if query.with.is_some()
        || !has_scalar_outputs(select, query.order_by.as_ref(), trust_operator_catalog)
    {
        return None;
    }

    let ctes = Ctes::default();
    let mut tables = Vec::with_capacity(source.joins.len() + 1);
    tables.push(TableBinding::bind(analyzer, &source.relation, &ctes)?);
    let mut predicates = Vec::with_capacity(source.joins.len());
    let mut first_left = None;
    for (index, join) in source.joins.iter().enumerate() {
        let on = match &join.join_operator {
            JoinOperator::Join(JoinConstraint::On(on))
            | JoinOperator::Inner(JoinConstraint::On(on)) => on,
            JoinOperator::Left(JoinConstraint::On(on))
            | JoinOperator::LeftOuter(JoinConstraint::On(on)) => {
                first_left.get_or_insert(index);
                on
            }
            _ => return None,
        };
        tables.push(TableBinding::bind(analyzer, &join.relation, &ctes)?);
        predicates.push(on);
    }

    // ON sees only the tables through the current right side. WHERE sees the whole chain.
    let sources: Vec<_> = tables.iter().map(|binding| &binding.relation).collect();
    let collect = |predicate, count, facts: &mut Vec<_>| {
        let scope = Scope::new(None, &sources[..count]);
        let context = ExpressionContext {
            analyzer,
            scope: &scope,
            ctes: &ctes,
        };
        collect_fixed_columns(&context, &tables[..count], predicate, facts);
    };

    // All ON and WHERE conjuncts on the inner prefix must hold for every
    // surviving tuple. A unique lookup can anchor that proof in any table.
    let mut facts = Vec::new();
    if let Some(selection) = &select.selection {
        collect(selection, tables.len(), &mut facts);
    }
    let inner_count = first_left.unwrap_or(predicates.len());
    for (index, on) in predicates.iter().take(inner_count).enumerate() {
        collect(on, index + 2, &mut facts);
    }
    if !inner_bounds(&tables[..=inner_count], &facts) {
        return None;
    }

    // A left join can preserve a row for which ON is false. From the first
    // left join onward, bound the number of matches for each right input.
    for (index, on) in predicates.into_iter().enumerate().skip(inner_count) {
        let right = index + 1;
        facts.clear();
        collect(on, right + 1, &mut facts);
        if !has_fixed_key(tables[right].table, |name| {
            facts
                .iter()
                .any(|fact| fact.source == right && fact.name == name)
        }) {
            return None;
        }
    }
    Some(())
}

fn inner_bounds(tables: &[TableBinding<'_>], facts: &[FixedColumn<'_>]) -> bool {
    let mut fixed = vec![false; tables.len()];
    let mut remaining = tables.len();
    while remaining != 0 {
        let previous = remaining;
        for (source, binding) in tables.iter().enumerate() {
            if !fixed[source]
                && has_fixed_key(binding.table, |name| {
                    facts.iter().any(|fact| {
                        fact.source == source
                            && fact.name == name
                            && fact
                                .value_source
                                .is_none_or(|other| fixed.get(other) == Some(&true))
                    })
                })
            {
                fixed[source] = true;
                remaining -= 1;
            }
        }
        if remaining == previous {
            return false;
        }
    }
    true
}

fn has_scalar_outputs(
    select: &Select,
    order: Option<&OrderBy>,
    trust_operator_catalog: bool,
) -> bool {
    let scalar_expression = |expr: &Expr| scalar_expression(expr, trust_operator_catalog);
    let scalar_distinct = match &select.distinct {
        Some(Distinct::On(exprs)) => exprs.iter().all(scalar_expression),
        _ => true,
    };
    let scalar_order = order.is_none_or(|order| {
        matches!(&order.kind, OrderByKind::Expressions(items) if items.iter().all(|item| scalar_expression(&item.expr)))
    });
    let scalar_projection = select.projection.iter().all(|item| match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
            scalar_expression(expr)
        }
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => true,
        _ => false,
    });
    select.connect_by.is_empty()
        && matches!(&select.group_by, GroupByExpr::Expressions(groups, modifiers) if groups.is_empty() && modifiers.is_empty())
        && select.named_window.is_empty()
        && scalar_distinct
        && scalar_order
        && scalar_projection
}

fn has_fixed_key(table: &Table, is_fixed: impl Fn(&str) -> bool) -> bool {
    table
        .constraints
        .iter()
        .any(|constraint| match &constraint.kind {
            ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique(columns) => {
                !columns.is_empty() && columns.iter().all(|name| is_fixed(name))
            }
            ConstraintKind::ForeignKey { .. } => false,
        })
        || table.indexes.iter().any(|index| {
            index.unique
                && !index.columns.is_empty()
                && index.columns.iter().all(|column| is_fixed(&column.name))
        })
}

fn scalar_expression(expr: &Expr, trust_operator_catalog: bool) -> bool {
    let scalar = |expr: &Expr| scalar_expression(expr, trust_operator_catalog);
    match expr {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::TypedString(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. } => true,
        Expr::Nested(expr)
        | Expr::Cast { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr)
        | Expr::IsUnknown(expr)
        | Expr::IsNotUnknown(expr)
        | Expr::Collate { expr, .. } => scalar(expr),
        Expr::UnaryOp { op, expr } => {
            // A user-defined prefix operator can return a set.
            (trust_operator_catalog || *op == UnaryOperator::Not) && scalar(expr)
        }
        Expr::BinaryOp { left, op, right } => {
            (trust_operator_catalog || matches!(op, BinaryOperator::And | BinaryOperator::Or))
                && scalar(left)
                && scalar(right)
        }
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            scalar(left) && scalar(right)
        }
        Expr::Array(array) => array.elem.iter().all(scalar),
        Expr::Tuple(fields) => fields.iter().all(scalar),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            operand.as_deref().is_none_or(scalar)
                && conditions
                    .iter()
                    .all(|branch| scalar(&branch.condition) && scalar(&branch.result))
                && else_result.as_deref().is_none_or(scalar)
        }
        // These SQL expressions use function-call syntax but cannot name a set-returning function.
        Expr::Function(function) => {
            let [name] = function.name.0.as_slice() else {
                return false;
            };
            let Some(name) = name.as_ident().filter(|name| name.quote_style.is_none()) else {
                return false;
            };
            if [
                "current_date",
                "current_time",
                "current_timestamp",
                "localtime",
                "localtimestamp",
                "current_catalog",
                "current_role",
                "user",
            ]
            .iter()
            .any(|keyword| name.value.eq_ignore_ascii_case(keyword))
                && matches!(function.args, FunctionArguments::None)
            {
                return true;
            }
            ["coalesce", "greatest", "least", "nullif"]
                .iter()
                .any(|keyword| name.value.eq_ignore_ascii_case(keyword))
                && matches!(&function.args, FunctionArguments::List(args) if args.args.iter().all(|arg| {
                    matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) if scalar(expr))
                }))
        }
        _ => false,
    }
}

fn collect_fixed_columns<'schema>(
    context: &ExpressionContext<'_, '_>,
    tables: &[TableBinding<'schema>],
    expr: &Expr,
    facts: &mut Vec<FixedColumn<'schema>>,
) {
    let (left, right, null_safe) = match expr {
        Expr::Nested(expr) => return collect_fixed_columns(context, tables, expr, facts),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            collect_fixed_columns(context, tables, left, facts);
            return collect_fixed_columns(context, tables, right, facts);
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => (left, right, false),
        Expr::IsNotDistinctFrom(left, right) => (left, right, true),
        _ => return,
    };
    let left_column = referenced_column(context, tables, left);
    let right_column = referenced_column(context, tables, right);
    let left_source = left_column.map(|column| column.source);
    let right_source = right_column.map(|column| column.source);
    if left_source == right_source
        || (left_source.is_none() && !is_fixed_value(context, left))
        || (right_source.is_none() && !is_fixed_value(context, right))
    {
        return;
    }

    let (Ok(left_type), Ok(right_type)) = (context.infer(left), context.infer(right)) else {
        return;
    };
    let inputs = [left_type, right_type];
    let Ok(equality) = context.operator("=", &inputs) else {
        return;
    };
    for (position, column) in [left_column, right_column].into_iter().enumerate() {
        let Some(column) = column else { continue };
        let (ExprType::Known(column_type), Ok(Some(column_argument)), Ok(Some(value_argument))) = (
            &inputs[position],
            equality.argument(position),
            equality.argument(1 - position),
        ) else {
            continue;
        };
        if (!null_safe || !column.nullable)
            && uses_key_equality(column_type, &column_argument, &value_argument)
        {
            facts.push(FixedColumn {
                source: column.source,
                name: column.name,
                value_source: [right_source, left_source][position],
            });
        }
    }
}

fn referenced_column<'schema>(
    context: &ExpressionContext<'_, '_>,
    tables: &[TableBinding<'schema>],
    expr: &Expr,
) -> Option<BoundColumn<'schema>> {
    let mut expr = expr;
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    let path = match expr {
        Expr::Identifier(name) if context.analyzer.dialect.value_identifier(name).is_none() => {
            std::slice::from_ref(name)
        }
        Expr::CompoundIdentifier(path) => path.as_slice(),
        _ => return None,
    };
    let column = context.scope.resolve_column(context.analyzer, path).ok()?;
    // The resolved column's position retains its base identity through aliases.
    for (source, binding) in tables.iter().enumerate() {
        if let Some((base, _)) = binding
            .table
            .columns
            .iter()
            .zip(binding.relation.visible_columns())
            .find(|(_, bound)| ptr::eq(*bound, column))
        {
            return Some(BoundColumn {
                source,
                name: &base.name,
                nullable: column.nullable,
            });
        }
    }
    None
}

fn is_fixed_value(context: &ExpressionContext<'_, '_>, expr: &Expr) -> bool {
    match expr {
        Expr::Value(_) | Expr::TypedString(_) => true,
        Expr::Nested(expr) => is_fixed_value(context, expr),
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            data_type,
            format: None,
            ..
        } => {
            if !is_fixed_value(context, expr) {
                return false;
            }
            let (Ok(target), Ok(source)) = (types::data_type(data_type), context.infer(expr))
            else {
                return false;
            };
            match source {
                // PostgreSQL turns an untyped literal into a constant of the target type.
                ExprType::Null | ExprType::UnknownString => true,
                ExprType::Known(source) => {
                    // Avoid casts whose results can depend on session state, such as
                    // converting a timestamp between local time and UTC.
                    types::id(&source).is_some_and(|source| Some(source) == types::id(&target))
                        || matches!(
                            (source, target),
                            (
                                ColumnType::Integer(_),
                                ColumnType::Integer(_) | ColumnType::Decimal { .. }
                            )
                        )
                }
                _ => false,
            }
        }
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr,
        } => {
            matches!(expr.as_ref(), Expr::Value(value) if matches!(value.value, Value::Number(_, false)))
        }
        _ => false,
    }
}

fn uses_key_equality(
    column: &ColumnType,
    column_argument: &ColumnType,
    value_argument: &ColumnType,
) -> bool {
    let key_type = match column {
        ColumnType::Varchar(_) => Some("text"), // varchar's default btree operator class uses text equality.
        ColumnType::Array(_) | ColumnType::PostgresSpecific(_) => return false,
        _ => types::id(column),
    };
    let Some(key_type) = key_type else {
        return false;
    };
    // Built-in cross-width integer equality compares exact values. Other types must
    // use the key's equality operator without coercing the column to a different type.
    types::id(column_argument) == Some(key_type)
        && (types::id(value_argument) == Some(key_type)
            || matches!(
                (column, value_argument),
                (ColumnType::Integer(_), ColumnType::Integer(_))
            ))
}
