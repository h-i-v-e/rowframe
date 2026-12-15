use sqlparser::ast::{
    Ident, Join, JoinConstraint, JoinOperator, ObjectName, TableFactor, TableWithJoins,
};

use crate::query::dialect::{JoinKind, QueryDialect};

use super::{
    Analyzer, Ctes, Projection, QueryTypeError, Relation, Scope, close_columns, error_unsupported,
    query,
    scope::{LateralSource, identifier_path},
};

pub(in crate::query) fn target(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    name: &ObjectName,
    alias: Option<&Ident>,
) -> Result<Relation, QueryTypeError> {
    let (path, columns) = analyzer.relation_path(name)?;
    let path = alias.map_or(path, |alias| vec![analyzer.identifier(alias)]);
    Ok(Relation::new(columns, Some(path)))
}

pub(in crate::query) fn from(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    tables: &[TableWithJoins],
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<Relation, QueryTypeError> {
    let mut joined = Relation::default();
    for table in tables {
        if analyzer.dialect.rules().joins.left_to_right {
            let relation = factor(analyzer, &table.relation, parent, &[], ctes)?;
            joined.append(relation);
            joined = joins(analyzer, joined, &table.joins, parent, &[], ctes)?;
        } else {
            let relation = table_with_joins(
                analyzer,
                table,
                parent,
                &[LateralSource::new(&joined, true)],
                ctes,
            )?;
            joined.check_name_conflicts(analyzer, &relation)?;
            joined.append(relation);
        }
    }
    Ok(joined)
}

fn table_with_joins(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    table: &TableWithJoins,
    parent: Option<&Scope<'_>>,
    prior: &[LateralSource<'_>],
    ctes: &Ctes<'_>,
) -> Result<Relation, QueryTypeError> {
    let relation = factor(analyzer, &table.relation, parent, prior, ctes)?;
    joins(analyzer, relation, &table.joins, parent, prior, ctes)
}

fn joins(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    mut left: Relation,
    joins: &[Join],
    parent: Option<&Scope<'_>>,
    prior: &[LateralSource<'_>],
    ctes: &Ctes<'_>,
) -> Result<Relation, QueryTypeError> {
    for join in joins {
        let (kind, constraint) = join_kind(&join.join_operator)?;
        if !analyzer.dialect.rules().joins.using_aliases
            && matches!(constraint, JoinConstraint::UsingAlias(..))
        {
            return Err(error_unsupported("JOIN USING alias"));
        }
        let can_correlate = matches!(
            join.relation,
            TableFactor::Derived { lateral: true, .. } | TableFactor::NestedJoin { .. }
        ) || analyzer.dialect.table_function_is_lateral(&join.relation);
        let mut right = if can_correlate {
            let mut sources = Vec::with_capacity(prior.len() + 1);
            sources.extend_from_slice(prior);
            let accessible = !matches!(kind, JoinKind::Right | JoinKind::Full);
            sources.push(LateralSource::new(&left, accessible));
            factor(analyzer, &join.relation, parent, &sources, ctes)?
        } else {
            factor(analyzer, &join.relation, parent, prior, ctes)?
        };
        left.check_name_conflicts(analyzer, &right)?;

        let sources = [&left, &right];
        let join_scope = Scope::new(parent, &sources);
        let using = match constraint {
            JoinConstraint::On(expr) => {
                analyzer.row_filter(expr, &join_scope, ctes)?;
                None
            }
            JoinConstraint::Using(columns) | JoinConstraint::UsingAlias(columns, _) => {
                Some(using_names(analyzer, columns, &left, &right, kind)?)
            }
            JoinConstraint::Natural => Some(natural_names(analyzer, &left, &right, kind)?),
            JoinConstraint::None => None,
        };

        if matches!(kind, JoinKind::Right | JoinKind::Full) {
            left.null_extend();
        }
        if matches!(kind, JoinKind::Left | JoinKind::Full) {
            right.null_extend();
        }

        if let Some(using) = using.filter(|columns| !columns.is_empty()) {
            let right_start = left.visible.len();
            left.append(right);
            let merged = merge_columns(
                &mut left,
                right_start,
                using,
                analyzer.dialect.rules().joins.using_keys_first,
            );
            if let JoinConstraint::UsingAlias(_, alias) = constraint {
                left.add_using_binding(analyzer.identifier(alias), merged)?;
            }
        } else {
            left.append(right);
        }
    }
    Ok(left)
}

pub(in crate::query) fn factor(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    factor: &TableFactor,
    parent: Option<&Scope<'_>>,
    prior: &[LateralSource<'_>],
    ctes: &Ctes<'_>,
) -> Result<Relation, QueryTypeError> {
    match factor {
        TableFactor::Table {
            name,
            alias,
            args: None,
            with_ordinality,
            ..
        } => {
            if *with_ordinality {
                return Err(error_unsupported("WITH ORDINALITY on a named table"));
            }
            if let [reference] = &name.0[..]
                && let Some(reference) = reference.as_ident()
            {
                let reference = analyzer.identifier(reference);
                if let Some(columns) = ctes.lookup(analyzer, &reference)? {
                    return alias_relation(
                        analyzer,
                        columns.to_vec(),
                        Some(vec![reference]),
                        alias.as_ref(),
                    );
                }
            }
            let (path, columns) = analyzer.relation_path(name)?;
            alias_relation(analyzer, columns, Some(path), alias.as_ref())
        }
        TableFactor::Derived {
            lateral,
            subquery,
            alias,
            ..
        } => {
            let lateral_scope = Scope::lateral(parent, prior);
            let subquery_parent = if *lateral {
                if !analyzer.dialect.rules().joins.lateral {
                    return Err(error_unsupported("LATERAL"));
                }
                Some(&lateral_scope)
            } else {
                parent
            };
            let mut columns = query(analyzer, subquery, subquery_parent, ctes)?;
            close_columns(analyzer, &mut columns);
            alias_relation(analyzer, columns, None, alias.as_ref())
        }
        TableFactor::NestedJoin {
            table_with_joins: nested,
            alias,
        } => {
            let mut relation = table_with_joins(analyzer, nested, parent, prior, ctes)?;
            if let Some(alias) = alias {
                relation.apply_alias(analyzer, alias)?;
            }
            Ok(relation)
        }
        _ => analyzer.dialect.bind_table_function(
            analyzer,
            factor,
            &Scope::lateral(parent, prior),
            ctes,
        ),
    }
}

fn alias_relation(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    columns: Vec<Projection>,
    path: Option<Vec<String>>,
    alias: Option<&sqlparser::ast::TableAlias>,
) -> Result<Relation, QueryTypeError> {
    if let Some(alias) = alias {
        let mut relation = Relation::new(columns, None);
        relation.apply_alias(analyzer, alias)?;
        Ok(relation)
    } else {
        Ok(Relation::new(columns, path))
    }
}

fn join_kind(operator: &JoinOperator) -> Result<(JoinKind, &JoinConstraint), QueryTypeError> {
    let join = match operator {
        JoinOperator::Join(on) | JoinOperator::Inner(on) | JoinOperator::CrossJoin(on) => {
            (JoinKind::Inner, on)
        }
        JoinOperator::Left(on) | JoinOperator::LeftOuter(on) => (JoinKind::Left, on),
        JoinOperator::Right(on) | JoinOperator::RightOuter(on) => (JoinKind::Right, on),
        JoinOperator::FullOuter(on) => (JoinKind::Full, on),
        _ => return Err(error_unsupported("join operator")),
    };
    Ok(join)
}

struct UsingColumn {
    left_position: usize,
    right_position: usize,
    projection: Projection,
}

fn using_names(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    columns: &[ObjectName],
    left: &Relation,
    right: &Relation,
    kind: JoinKind,
) -> Result<Vec<UsingColumn>, QueryTypeError> {
    let mut using: Vec<UsingColumn> = Vec::new();
    for name in columns {
        let path = identifier_path(analyzer, name)?;
        let [column] = &path[..] else {
            return Err(error_unsupported("qualified name in JOIN USING"));
        };
        let merged = using_column(analyzer, column, left, right, kind)?;
        if using
            .iter()
            .any(|other| other.left_position == merged.left_position)
        {
            return Err(QueryTypeError::AmbiguousColumn {
                name: column.clone(),
            });
        }
        using.push(merged);
    }
    Ok(using)
}

fn natural_names(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    left: &Relation,
    right: &Relation,
    kind: JoinKind,
) -> Result<Vec<UsingColumn>, QueryTypeError> {
    let mut using: Vec<UsingColumn> = Vec::new();
    for column in left
        .visible_columns()
        .filter_map(|column| column.name.as_deref())
    {
        if right.namesake_indices(analyzer, column).next().is_some() {
            let merged = using_column(analyzer, column, left, right, kind)?;
            if using
                .iter()
                .all(|other| other.left_position != merged.left_position)
            {
                using.push(merged);
            }
        }
    }
    Ok(using)
}

fn using_column(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    name: &str,
    left: &Relation,
    right: &Relation,
    kind: JoinKind,
) -> Result<UsingColumn, QueryTypeError> {
    let (left_position, left) = join_column(analyzer, left, name)?;
    let (right_position, right) = join_column(analyzer, right, name)?;
    let mut projection = left.clone();
    projection.ty = analyzer
        .dialect
        .using_column_type(analyzer, kind, &left.ty, &right.ty)?;
    // The merged key keeps the preserved side's value on unmatched rows.
    projection.nullable = match kind {
        JoinKind::Left => left.nullable,
        JoinKind::Right => right.nullable,
        JoinKind::Inner | JoinKind::Full => left.nullable || right.nullable,
    };
    Ok(UsingColumn {
        left_position,
        right_position,
        projection,
    })
}

fn join_column<'a>(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    relation: &'a Relation,
    name: &str,
) -> Result<(usize, &'a Projection), QueryTypeError> {
    let mut matches = relation
        .visible_columns()
        .enumerate()
        .filter(|(_, column)| {
            column
                .name
                .as_deref()
                .is_some_and(|candidate| analyzer.same_identifier(candidate, name))
        });
    let first = matches
        .next()
        .ok_or_else(|| QueryTypeError::UnknownColumn { name: name.into() })?;
    if analyzer.dialect.rules().joins.unique_using_keys && matches.next().is_some() {
        return Err(QueryTypeError::AmbiguousColumn { name: name.into() });
    }
    Ok(first)
}

fn merge_columns(
    relation: &mut Relation,
    right_start: usize,
    using: Vec<UsingColumn>,
    keys_first: bool,
) -> Vec<usize> {
    let mut visible = std::mem::take(&mut relation.visible);
    let mut merged = Vec::with_capacity(using.len());
    let mut right_keys = Vec::with_capacity(using.len());
    for column in using {
        let index = relation.push(column.projection);
        merged.push(index);
        right_keys.push(right_start + column.right_position);
        visible[column.left_position] = index;
    }
    let rest = visible.into_iter().enumerate().filter_map(|(pos, column)| {
        if right_keys.contains(&pos) || (keys_first && merged.contains(&column)) {
            None
        } else {
            Some(column)
        }
    });
    relation.visible = if keys_first {
        merged.iter().copied().chain(rest).collect()
    } else {
        rest.collect()
    };
    merged
}
