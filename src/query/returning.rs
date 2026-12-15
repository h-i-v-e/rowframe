use sqlparser::ast::{
    Assignment, AssignmentTarget, ConflictTarget, Delete, Expr, FromTable, Ident, Insert,
    ObjectName, OnConflict, OnConflictAction, OnInsert, Query, SelectItem, SetExpr, Statement,
    TableFactor, TableObject, TableWithJoins, Update, UpdateTableFromKind,
};

use super::dialect::QueryDialect;
use super::resolve::{Ctes, Relation, Scope, from, project, query, target, with_ctes};
use super::{Analyzer, ExprType, Projection, QueryTypeError, error_unsupported, type_mismatch};

pub(super) fn is_command(statement: &Statement) -> bool {
    match statement {
        Statement::Query(query) => query_is_command(query),
        Statement::Insert(insert) => insert.returning.is_none(),
        Statement::Update(update) => update.returning.is_none(),
        Statement::Delete(delete) => delete.returning.is_none(),
        _ => false,
    }
}

pub(super) fn query_is_command(query: &Query) -> bool {
    match query.body.as_ref() {
        SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
            is_command(statement)
        }
        _ => false,
    }
}

pub(super) fn analyze(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    statement: &Statement,
) -> Result<Vec<Projection>, QueryTypeError> {
    analyze_in_ctes(analyzer, statement, &Ctes::default())
}

pub(super) fn analyze_in_ctes(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    statement: &Statement,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    match statement {
        Statement::Insert(insert) => analyze_insert(analyzer, insert, ctes),
        Statement::Update(update) => analyze_update(analyzer, update, ctes),
        Statement::Delete(delete) => analyze_delete(analyzer, delete, ctes),
        _ => Err(error_unsupported("statement without RETURNING")),
    }
}

struct Target<'a> {
    name: &'a ObjectName,
    alias: Option<&'a Ident>,
}

impl<'a> Target<'a> {
    fn from_table(table: &'a TableWithJoins) -> Result<Self, QueryTypeError> {
        match &table.relation {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } if table.joins.is_empty()
                && alias.as_ref().is_none_or(|alias| alias.columns.is_empty()) =>
            {
                Ok(Self {
                    name,
                    alias: alias.as_ref().map(|alias| &alias.name),
                })
            }
            _ => Err(error_unsupported(
                "DML target other than a single named table",
            )),
        }
    }

    fn bind(&self, analyzer: &Analyzer<'_, impl QueryDialect>) -> Result<Relation, QueryTypeError> {
        target(analyzer, self.name, self.alias)
    }

    fn project(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        items: Option<&[SelectItem]>,
        target_relation: &Relation,
        statement_scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<Vec<Projection>, QueryTypeError> {
        let Some(items) = items else {
            return Ok(Vec::new());
        };
        if !analyzer.dialect.rules().dml.returning_unaliased_target {
            return project(analyzer, items, statement_scope, ctes);
        }

        if items
            .iter()
            .any(|item| matches!(item, SelectItem::QualifiedWildcard(..)))
        {
            return Err(error_unsupported("qualified wildcard in RETURNING"));
        }
        // A target-only RETURNING scope uses the original table name.
        let unaliased = self
            .alias
            .map(|_| target(analyzer, self.name, None))
            .transpose()?;
        let sources = [unaliased.as_ref().unwrap_or(target_relation)];
        project(analyzer, items, &Scope::new(None, &sources), ctes)
    }
}

fn analyze_insert(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    insert: &Insert,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    let items = returning_items(analyzer, insert.returning.as_deref())?;
    let TableObject::TableName(name) = &insert.table else {
        return Err(error_unsupported("INSERT target other than a named table"));
    };
    let target = Target {
        name,
        alias: insert.table_alias.as_ref().map(|alias| &alias.alias),
    };
    let relation = target.bind(analyzer)?;
    let sources = [&relation];
    let scope = Scope::new(None, &sources);

    if let Some(source) = &insert.source {
        insert_source(analyzer, source, &insert.columns, &relation, &scope, ctes)?;
    }
    if let Some(OnInsert::OnConflict(conflict)) = &insert.on {
        analyze_conflict(analyzer, conflict, &target, &relation, &scope, ctes)?;
    }

    target.project(analyzer, items, &relation, &scope, ctes)
}

fn analyze_conflict(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    conflict: &OnConflict,
    table: &Target<'_>,
    relation: &Relation,
    target_scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    if let Some(ConflictTarget::Columns { columns, predicate }) = &conflict.conflict_target {
        for column in columns {
            target_scope.resolve_ref(analyzer, std::slice::from_ref(column))?;
        }
        if let Some(predicate) = predicate {
            analyzer.row_filter(predicate, target_scope, ctes)?;
        }
    }

    let OnConflictAction::DoUpdate(update) = &conflict.action else {
        return Ok(());
    };
    let excluded = target(analyzer, table.name, Some(&Ident::new("excluded")))?;
    let sources = [relation, &excluded];
    let excluded_scope = Scope::new(None, &sources[1..]);
    let scope = if analyzer.dialect.rules().dml.conflict_prefers_target {
        Scope::new(Some(&excluded_scope), &sources[..1])
    } else {
        Scope::new(None, &sources)
    };
    for assignment in &update.assignments {
        assign(analyzer, assignment, target_scope, &scope, ctes)?;
    }
    if let Some(predicate) = &update.selection {
        analyzer.row_filter(predicate, &scope, ctes)?;
    }
    Ok(())
}

fn insert_source(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    source: &Query,
    columns: &[ObjectName],
    relation: &Relation,
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    let expected: Vec<_> = if columns.is_empty() {
        relation
            .visible_columns()
            .map(|column| &column.ty)
            .collect()
    } else {
        columns
            .iter()
            .map(|column| assignment_type(analyzer, scope, column))
            .collect::<Result<_, _>>()?
    };

    let check_width = |len| {
        let allow_prefix = analyzer.dialect.rules().dml.insert_prefix && columns.is_empty();
        if len > expected.len() || (len != expected.len() && !allow_prefix) {
            return Err(type_mismatch(format!(
                "INSERT source has {len} values for {} target columns",
                expected.len(),
            )));
        }
        Ok(())
    };

    // VALUES can include DEFAULT and each row contributes its own contextual parameter types.
    if let SetExpr::Values(values) = source.body.as_ref() {
        return with_ctes(analyzer, source.with.as_ref(), None, ctes, |ctes| {
            let empty_scope = Scope::default();
            let width = values.rows.first().map_or(0, |row| row.len());
            check_width(width)?;
            for row in &values.rows {
                if row.len() != width {
                    return Err(type_mismatch(
                        "INSERT VALUES rows have different column counts",
                    ));
                }
                for (value, expected) in row.iter().zip(expected.iter().copied()) {
                    constrain_assignment(analyzer, value, expected, &empty_scope, ctes)?;
                }
            }
            Ok(())
        });
    }

    let columns = query(analyzer, source, None, ctes)?;
    check_width(columns.len())?;
    for (column, expected) in columns.iter().zip(expected) {
        constrain_type(analyzer, &column.ty, expected)?;
    }
    Ok(())
}

fn analyze_update(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    update: &Update,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    let items = returning_items(analyzer, update.returning.as_deref())?;
    let target = Target::from_table(&update.table)?;
    let relation = target.bind(analyzer)?;
    let auxiliary = match &update.from {
        Some(UpdateTableFromKind::AfterSet(tables)) => from(analyzer, tables, None, ctes)?,
        None => Relation::default(),
        Some(UpdateTableFromKind::BeforeSet(_)) => {
            return Err(error_unsupported("UPDATE FROM before SET"));
        }
    };
    relation.check_name_conflicts(analyzer, &auxiliary)?;
    let targets = [&relation];
    let target_scope = Scope::new(None, &targets);
    let sources = [&relation, &auxiliary];
    let scope = Scope::new(None, &sources);
    for assignment in &update.assignments {
        assign(analyzer, assignment, &target_scope, &scope, ctes)?;
    }
    if let Some(predicate) = &update.selection {
        analyzer.row_filter(predicate, &scope, ctes)?;
    }
    target.project(analyzer, items, &relation, &scope, ctes)
}

fn analyze_delete(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    delete: &Delete,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    let items = returning_items(analyzer, delete.returning.as_deref())?;
    let FromTable::WithFromKeyword(tables) = &delete.from else {
        return Err(error_unsupported("DELETE without FROM"));
    };
    let [table] = tables.as_slice() else {
        return Err(error_unsupported("DELETE with multiple targets"));
    };
    let target = Target::from_table(table)?;
    let relation = target.bind(analyzer)?;
    let auxiliary = match &delete.using {
        Some(tables) if analyzer.dialect.rules().dml.delete_using => {
            from(analyzer, tables, None, ctes)?
        }
        None => Relation::default(),
        Some(_) => return Err(error_unsupported("DELETE USING")),
    };
    relation.check_name_conflicts(analyzer, &auxiliary)?;
    let sources = [&relation, &auxiliary];
    let scope = Scope::new(None, &sources);
    if let Some(predicate) = &delete.selection {
        analyzer.row_filter(predicate, &scope, ctes)?;
    }
    target.project(analyzer, items, &relation, &scope, ctes)
}

fn returning_items<'a>(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    items: Option<&'a [SelectItem]>,
) -> Result<Option<&'a [SelectItem]>, QueryTypeError> {
    if items.is_none() && !analyzer.allow_commands {
        return Err(error_unsupported("statement without RETURNING"));
    }
    Ok(items)
}

fn assign(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    assignment: &Assignment,
    target_scope: &Scope<'_>,
    source_scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    match &assignment.target {
        AssignmentTarget::ColumnName(column) => {
            let expected = assignment_type(analyzer, target_scope, column)?;
            constrain_assignment(analyzer, &assignment.value, expected, source_scope, ctes)
        }
        AssignmentTarget::Tuple(columns) => match &assignment.value {
            Expr::Tuple(values) if columns.len() == values.len() => {
                for (column, value) in columns.iter().zip(values) {
                    let expected = assignment_type(analyzer, target_scope, column)?;
                    constrain_assignment(analyzer, value, expected, source_scope, ctes)?;
                }
                Ok(())
            }
            Expr::Subquery(source) => {
                let values = query(analyzer, source, Some(source_scope), ctes)?;
                if columns.len() != values.len() {
                    return Err(type_mismatch(
                        "UPDATE tuple assignment column count differs",
                    ));
                }
                for (column, value) in columns.iter().zip(&values) {
                    let expected = assignment_type(analyzer, target_scope, column)?;
                    constrain_type(analyzer, &value.ty, expected)?;
                }
                Ok(())
            }
            Expr::Tuple(_) => Err(type_mismatch(
                "UPDATE tuple assignment column count differs",
            )),
            _ => Err(error_unsupported("UPDATE tuple assignment expression")),
        },
    }
}

fn assignment_type<'a>(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    scope: &'a Scope<'_>,
    name: &ObjectName,
) -> Result<&'a ExprType, QueryTypeError> {
    if let [part] = name.0.as_slice()
        && let Some(name) = part.as_ident()
    {
        return scope.resolve_ref(analyzer, std::slice::from_ref(name));
    }
    Err(error_unsupported("compound DML assignment target"))
}

fn constrain_assignment(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    value: &Expr,
    expected: &ExprType,
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result<(), QueryTypeError> {
    if analyzer.dialect.rules().dml.assignment_default
        && matches!(value, Expr::Identifier(name) if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("default"))
    {
        return Ok(());
    }
    let actual = analyzer.expr(value, scope, ctes)?;
    constrain_type(analyzer, &actual, expected)
}

fn constrain_type(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    actual: &ExprType,
    expected: &ExprType,
) -> Result<(), QueryTypeError> {
    if let ExprType::Known(expected) = expected {
        analyzer.dialect.check_assignment(actual, expected)?;
        analyzer.constrain(actual, expected)?;
    }
    Ok(())
}
