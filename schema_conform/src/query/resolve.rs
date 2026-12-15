use sqlparser::ast::{
    Distinct, Expr, GroupByExpr, LimitClause, NamedWindowExpr, OrderBy, OrderByKind, Query, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetQuantifier, Value, Values,
    WildcardAdditionalOptions,
};

use super::dialect::QueryDialect;
use super::{
    Analyzer, ExprType, Projection, QueryTypeError, error_unsupported, query_span, returning,
    type_mismatch,
};

mod ctes;
mod from;
mod scope;

use ctes::validate_aliases;
use scope::unique_column;

pub(super) use ctes::{Ctes, with_ctes};
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub(super) use from::factor;
pub(super) use from::{from, target};
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub(super) use scope::ExpressionSite;
pub(super) use scope::{Relation, Scope, identifier_path};

pub(super) fn query(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    statement: &Query,
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    if statement.for_clause.is_some()
        || statement.settings.is_some()
        || statement.format_clause.is_some()
        || !statement.pipe_operators.is_empty()
    {
        return Err(error_unsupported("query output modifiers"));
    }
    with_ctes(analyzer, statement.with.as_ref(), parent, ctes, |ctes| {
        let columns = match statement.body.as_ref() {
            SetExpr::Select(select) => {
                select_query(analyzer, select, statement.order_by.as_ref(), parent, ctes)?
            }
            body => {
                let columns = set_expr(analyzer, body, parent, ctes)?;
                if let Some(order) = &statement.order_by {
                    order_by(analyzer, order, &columns, None, ctes)?;
                }
                columns
            }
        };
        limits(analyzer, statement, parent, ctes)?;
        Ok(columns)
    })
}

fn set_expr(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    body: &SetExpr,
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    match body {
        SetExpr::Select(select) => select_query(analyzer, select, None, parent, ctes),
        SetExpr::Query(nested) => query(analyzer, nested, parent, ctes),
        SetExpr::Values(rows) => values(analyzer, rows, parent, ctes),
        SetExpr::SetOperation {
            left,
            set_quantifier,
            right,
            op,
        } => {
            if !matches!(
                set_quantifier,
                SetQuantifier::None | SetQuantifier::All | SetQuantifier::Distinct
            ) {
                return Err(error_unsupported("set operation BY NAME"));
            }
            analyzer.dialect.validate_compound(op, set_quantifier)?;
            let mut left = set_expr(analyzer, left, parent, ctes)?;
            let right = set_expr(analyzer, right, parent, ctes)?;
            if left.len() != right.len() {
                return Err(type_mismatch(
                    "set operation inputs must have the same number of columns",
                ));
            }
            for (left, right) in left.iter_mut().zip(right) {
                left.ty = analyzer.common_type(&[left.ty.clone(), right.ty])?;
                left.nullable |= right.nullable;
            }
            Ok(left)
        }
        SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
            returning::analyze_in_ctes(analyzer, statement, ctes)
        }
        SetExpr::Table(table) if analyzer.dialect.rules().table_queries => {
            let name = table
                .table_name
                .as_ref()
                .ok_or_else(|| error_unsupported("TABLE without a name"))?;
            let columns = if let Some(schema) = &table.schema_name {
                analyzer
                    .relation_path(&vec![schema.clone(), name.clone()].into())?
                    .1
            } else if let Some(cte) = ctes.lookup(analyzer, &analyzer.identifier(name))? {
                cte.to_vec()
            } else {
                analyzer.relation_path(&vec![name.clone()].into())?.1
            };
            Ok(columns)
        }
        _ => Err(error_unsupported("query body")),
    }
}

fn select_query(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    select: &Select,
    order: Option<&OrderBy>,
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    if select.into.is_some()
        || select.top.is_some()
        || select.exclude.is_some()
        || select.value_table_mode.is_some()
        || !select.lateral_views.is_empty()
    {
        return Err(error_unsupported("SELECT modifier"));
    }
    let relation = from(analyzer, &select.from, parent, ctes)?;
    let sources = [&relation];
    let scope = Scope::new(parent, &sources);
    let mut columns = project(analyzer, &select.projection, &scope, ctes)?;
    let condition_scope = if analyzer.dialect.rules().predicate_aliases {
        Scope::new(parent, &sources).with_output_aliases(&columns)
    } else {
        Scope::new(parent, &sources)
    };
    if let Some(predicate) = &select.selection {
        analyzer.row_filter(predicate, &condition_scope, ctes)?;
    }
    if let Some(predicate) = &select.having {
        analyzer.predicate(predicate, &condition_scope, ctes)?;
    }
    group_by(analyzer, &select.group_by, &columns, &condition_scope, ctes)?;
    if let Some(Distinct::On(exprs)) = &select.distinct {
        if !analyzer.dialect.rules().distinct_on {
            return Err(error_unsupported("DISTINCT ON"));
        }
        for expr in exprs {
            output_reference(analyzer, expr, &columns, Some(&scope), ctes)?;
        }
    }
    for window in &select.named_window {
        if let NamedWindowExpr::WindowSpec(spec) = &window.1 {
            for expr in spec
                .partition_by
                .iter()
                .chain(spec.order_by.iter().map(|order| &order.expr))
            {
                analyzer.expr(expr, &scope, ctes)?;
            }
        }
    }
    if let Some(order) = order {
        order_by(analyzer, order, &columns, Some(&condition_scope), ctes)?;
    }
    // Grouping sets can replace a non-null grouping key with NULL.
    if let GroupByExpr::Expressions(groups, _) = &select.group_by
        && groups.iter().any(|expr| {
            matches!(
                expr,
                Expr::GroupingSets(_) | Expr::Cube(_) | Expr::Rollup(_)
            )
        })
    {
        for column in &mut columns {
            column.nullable = true;
        }
    }
    Ok(columns)
}

pub(super) fn project(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    items: &[SelectItem],
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    let mut output = Vec::new();
    for item in items {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                let mut column = match projected_source(analyzer, expr, scope)? {
                    Some(column) => column.clone(),
                    None => {
                        let ty = analyzer.expr(expr, scope, ctes)?;
                        Projection {
                            name: None,
                            nullable: projection_nullable(analyzer, expr, &ty, scope, ctes),
                            ty,
                            span: None,
                        }
                    }
                };
                column.span = query_span(expr);
                output.push(column);
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                let ty = analyzer.expr(expr, scope, ctes)?;
                output.push(Projection {
                    name: Some(analyzer.identifier(alias)),
                    nullable: projection_nullable(analyzer, expr, &ty, scope, ctes),
                    ty,
                    span: query_span(expr),
                });
            }
            SelectItem::Wildcard(options) => {
                validate_wildcard(options)?;
                if !scope.has_source() {
                    return Err(QueryTypeError::UnknownColumn { name: "*".into() });
                }
                output.extend(scope.local_columns().map(|column| from_star(column, item)));
            }
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                options,
            ) => {
                validate_wildcard(options)?;
                let qualifier = identifier_path(analyzer, name)?;
                if qualifier.len() > analyzer.dialect.rules().qualified_wildcard_depth {
                    return Err(error_unsupported(
                        "wildcard qualifier exceeds the supported depth",
                    ));
                }
                output.extend(
                    scope
                        .qualify(analyzer, &qualifier)?
                        .map(|column| from_star(column, item)),
                );
            }
            _ => {
                return Err(error_unsupported(
                    "projection with multiple aliases or expression wildcard",
                ));
            }
        }
    }
    Ok(output)
}

fn from_star(column: &Projection, item: &SelectItem) -> Projection {
    let mut projection = column.clone();
    if projection.name.is_none() {
        projection.span = query_span(item);
    }
    projection
}

fn validate_wildcard(options: &WildcardAdditionalOptions) -> Result<(), QueryTypeError> {
    if options.opt_ilike.is_some()
        || options.opt_exclude.is_some()
        || options.opt_except.is_some()
        || options.opt_replace.is_some()
        || options.opt_rename.is_some()
        || options.opt_alias.is_some()
    {
        return Err(error_unsupported("wildcard modifier"));
    }
    Ok(())
}

fn projected_source<'a>(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    expr: &Expr,
    scope: &'a Scope<'_>,
) -> Result<Option<&'a Projection>, QueryTypeError> {
    match expr {
        Expr::Identifier(name) if analyzer.dialect.value_identifier(name).is_some() => Ok(None),
        Expr::Identifier(name) => scope
            .resolve_column(analyzer, std::slice::from_ref(name))
            .map(Some),
        Expr::CompoundIdentifier(path) => scope.resolve_column(analyzer, path).map(Some),
        Expr::Nested(inner) => projected_source(analyzer, inner, scope),
        _ => {
            let Some(name) = analyzer.dialect.literal_column(expr) else {
                return Ok(None);
            };
            match scope.resolve_column(analyzer, &[name]) {
                Err(QueryTypeError::UnknownColumn { .. }) => Ok(None),
                result => result.map(Some),
            }
        }
    }
}

pub(super) fn projection_nullable(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    expr: &Expr,
    ty: &ExprType,
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> bool {
    match expr {
        Expr::Identifier(name) if analyzer.dialect.value_identifier(name).is_none() => scope
            .resolve_column(analyzer, std::slice::from_ref(name))
            .map_or(true, |column| column.nullable),
        Expr::CompoundIdentifier(path) => scope
            .resolve_column(analyzer, path)
            .map_or(true, |column| column.nullable),
        Expr::Nested(inner) => projection_nullable(analyzer, inner, ty, scope, ctes),
        Expr::Value(value) => matches!(value.value, Value::Null | Value::Placeholder(_)),
        Expr::TypedString(_)
        | Expr::Array(_)
        | Expr::Tuple(_)
        | Expr::Exists { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_) => false,
        _ => analyzer
            .dialect
            .expression_nullable(analyzer, expr, ty, scope, ctes),
    }
}

fn values(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    values: &Values,
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    let Some((first, rest)) = values.rows.split_first() else {
        return Err(type_mismatch("VALUES must contain at least one row"));
    };
    let scope = Scope::new(parent, &[]);
    let mut by_column: Vec<_> = first
        .iter()
        .map(|_| (Vec::with_capacity(values.rows.len()), false))
        .collect();
    for row in std::iter::once(first).chain(rest) {
        if row.len() != by_column.len() {
            return Err(type_mismatch(
                "VALUES rows must have the same number of columns",
            ));
        }
        for ((types, nullable), expr) in by_column.iter_mut().zip(row.iter()) {
            let ty = analyzer.expr(expr, &scope, ctes)?;
            *nullable |= projection_nullable(analyzer, expr, &ty, &scope, ctes);
            types.push(ty);
        }
    }
    by_column
        .into_iter()
        .zip(first.iter())
        .map(|((types, nullable), expr)| {
            Ok(Projection {
                name: None,
                ty: analyzer.common_type(&types)?,
                span: query_span(expr),
                nullable,
            })
        })
        .collect()
}

fn order_by(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    order: &OrderBy,
    columns: &[Projection],
    scope: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    let OrderByKind::Expressions(orders) = &order.kind else {
        return Err(error_unsupported("ORDER BY ALL"));
    };
    for order in orders {
        output_reference(analyzer, &order.expr, columns, scope, ctes)?;
    }
    Ok(())
}

fn output_reference(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    expr: &Expr,
    columns: &[Projection],
    scope: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    if check_ordinal(expr, columns.len())? {
        return Ok(());
    }
    if let Expr::Identifier(ident) = expr {
        let name = analyzer.identifier(ident);
        let column = unique_column(analyzer, &name, columns.iter())
            .map_err(|()| QueryTypeError::AmbiguousColumn { name })?;
        if column.is_some() {
            return Ok(());
        }
    }
    let scope = scope.ok_or_else(|| QueryTypeError::UnknownColumn {
        name: expr.to_string(),
    })?;
    analyzer.expr(expr, scope, ctes)?;
    Ok(())
}

fn check_ordinal(expr: &Expr, width: usize) -> Result<bool, QueryTypeError> {
    if let Expr::Value(value) = expr
        && let Value::Number(value, _) = &value.value
        && let Ok(index) = value.parse::<usize>()
    {
        if index == 0 || index > width {
            return Err(type_mismatch(format!(
                "projection position {index} is out of range"
            )));
        }
        return Ok(true);
    }
    Ok(false)
}

fn group_by(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    group: &GroupByExpr,
    columns: &[Projection],
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    let GroupByExpr::Expressions(groups, modifiers) = group else {
        return Err(error_unsupported("GROUP BY ALL"));
    };
    if !modifiers.is_empty() {
        return Err(error_unsupported("GROUP BY modifiers"));
    }
    for expr in groups {
        match expr {
            Expr::GroupingSets(sets) | Expr::Cube(sets) | Expr::Rollup(sets) => {
                for expr in sets.iter().flatten() {
                    group_item(analyzer, expr, columns, scope, ctes)?;
                }
            }
            _ => group_item(analyzer, expr, columns, scope, ctes)?,
        }
    }
    Ok(())
}

fn group_item(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    expr: &Expr,
    columns: &[Projection],
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    match expr {
        Expr::Identifier(_) => match analyzer.expr(expr, scope, ctes) {
            Err(QueryTypeError::UnknownColumn { .. }) => {
                output_reference(analyzer, expr, columns, Some(scope), ctes)
            }
            result => result.map(|_| ()),
        },
        _ if check_ordinal(expr, columns.len())? => Ok(()),
        _ => analyzer.expr(expr, scope, ctes).map(|_| ()),
    }
}

fn limits(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    statement: &Query,
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    let scope = Scope::new(parent, &[]);
    let (limit, offset) = match &statement.limit_clause {
        Some(LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        }) => {
            if !limit_by.is_empty() {
                return Err(error_unsupported("LIMIT BY"));
            }
            (limit.as_ref(), offset.as_ref().map(|offset| &offset.value))
        }
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => (Some(limit), Some(offset)),
        None => (None, None),
    };
    let fetch = statement
        .fetch
        .as_ref()
        .and_then(|fetch| fetch.quantity.as_ref());
    for expr in [limit, offset, fetch].into_iter().flatten() {
        let ty = analyzer.expr(expr, &scope, ctes)?;
        analyzer.constrain(
            &ty,
            &crate::schema::ColumnType::Integer(crate::schema::IntegerWidth::Big),
        )?;
    }
    Ok(())
}

fn close_columns(analyzer: &Analyzer<'_, impl QueryDialect>, columns: &mut [Projection]) {
    for column in columns {
        column.ty = analyzer.output_type(std::mem::replace(&mut column.ty, ExprType::Null));
    }
}
