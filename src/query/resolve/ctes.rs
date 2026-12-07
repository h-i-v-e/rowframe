use sqlparser::ast::{Cte, SetExpr, SetOperator, TableAlias, With};

use crate::query::dialect::QueryDialect;

use super::{
    Analyzer, Projection, QueryTypeError, Scope, close_columns, error_unsupported, query,
    returning, set_expr, type_mismatch,
};

#[derive(Default)]
pub(in crate::query) struct Ctes<'a> {
    parent: Option<&'a Ctes<'a>>,
    entries: Vec<CteEntry>,
}

struct CteEntry {
    name: String,
    columns: Option<Vec<Projection>>,
    returns_rows: bool,
}

impl Ctes<'_> {
    pub(in crate::query) fn lookup(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        name: &str,
    ) -> Result<Option<&[Projection]>, QueryTypeError> {
        if let Some(entry) = self
            .entries
            .iter()
            .find(|entry| analyzer.same_identifier(&entry.name, name))
        {
            if !entry.returns_rows {
                return Err(error_unsupported(format!(
                    "common table expression {} without RETURNING as a relation",
                    entry.name,
                )));
            }
            return entry.columns.as_deref().map(Some).ok_or_else(|| {
                QueryTypeError::UnknownTable {
                    name: entry.name.clone(),
                }
            });
        }
        match self.parent {
            Some(parent) => parent.lookup(analyzer, name),
            None => Ok(None),
        }
    }
}

pub(in crate::query) fn with_ctes<T>(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    with: Option<&With>,
    parent: Option<&Scope<'_>>,
    inherited: &Ctes<'_>,
    run: impl FnOnce(&Ctes<'_>) -> Result<T, QueryTypeError>,
) -> Result<T, QueryTypeError> {
    let Some(with) = with else {
        return run(inherited);
    };

    let mut ctes = Ctes {
        parent: Some(inherited),
        entries: Vec::new(),
    };
    let allow_forward = with.recursive || analyzer.dialect.rules().ctes.forward_references;
    if allow_forward {
        declare_all(analyzer, &mut ctes, &with.cte_tables)?;
        bind_forward_ctes(analyzer, &with.cte_tables, parent, &mut ctes)?;
    } else {
        for cte in &with.cte_tables {
            let name = analyzer.identifier(&cte.alias.name);
            check_duplicate(analyzer, &ctes, &name)?;
            let columns = bind_cte(analyzer, cte, parent, &ctes)?;
            ctes.entries.push(CteEntry {
                name,
                columns: Some(columns),
                returns_rows: !returning::query_is_command(&cte.query),
            });
        }
    }
    run(&ctes)
}

fn declare_all(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    ctes: &mut Ctes<'_>,
    definitions: &[Cte],
) -> Result<(), QueryTypeError> {
    for cte in definitions {
        let name = analyzer.identifier(&cte.alias.name);
        check_duplicate(analyzer, ctes, &name)?;
        ctes.entries.push(CteEntry {
            name,
            columns: None,
            returns_rows: !returning::query_is_command(&cte.query),
        });
    }
    Ok(())
}

fn check_duplicate(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    ctes: &Ctes<'_>,
    name: &str,
) -> Result<(), QueryTypeError> {
    if ctes
        .entries
        .iter()
        .any(|entry| analyzer.same_identifier(&entry.name, name))
    {
        return Err(type_mismatch(format!(
            "common table expression {name} is declared more than once"
        )));
    }
    Ok(())
}

fn bind_forward_ctes(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    definitions: &[Cte],
    parent: Option<&Scope<'_>>,
    ctes: &mut Ctes<'_>,
) -> Result<(), QueryTypeError> {
    let mut unbound = definitions.len();
    while unbound > 0 {
        let before = unbound;
        for (index, definition) in definitions.iter().enumerate() {
            if ctes.entries[index].columns.is_some() {
                continue;
            }
            match bind_forward_cte(analyzer, definition, parent, ctes, index) {
                Ok(columns) => {
                    ctes.entries[index].columns = Some(columns);
                    unbound -= 1;
                }
                Err(QueryTypeError::UnknownTable { name })
                    if ctes.entries.iter().any(|entry| {
                        entry.columns.is_none() && analyzer.same_identifier(&entry.name, &name)
                    }) => {}
                Err(error) => return Err(error),
            }
        }
        if unbound == before {
            return Err(error_unsupported(
                "mutually recursive common table expressions",
            ));
        }
    }
    Ok(())
}

fn bind_forward_cte(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    cte: &Cte,
    parent: Option<&Scope<'_>>,
    ctes: &mut Ctes<'_>,
    index: usize,
) -> Result<Vec<Projection>, QueryTypeError> {
    match bind_cte(analyzer, cte, parent, ctes) {
        Err(QueryTypeError::UnknownTable { name })
            if analyzer.same_identifier(&ctes.entries[index].name, &name) =>
        {
            bind_recursive_cte(analyzer, cte, parent, ctes, index)
        }
        result => result,
    }
}

fn bind_recursive_cte(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    cte: &Cte,
    parent: Option<&Scope<'_>>,
    ctes: &mut Ctes<'_>,
    index: usize,
) -> Result<Vec<Projection>, QueryTypeError> {
    let SetExpr::SetOperation {
        left,
        op: SetOperator::Union,
        ..
    } = cte.query.body.as_ref()
    else {
        return Err(error_unsupported(
            "recursive common table expression without a UNION anchor",
        ));
    };
    let mut anchor = with_ctes(analyzer, cte.query.with.as_ref(), parent, ctes, |ctes| {
        set_expr(analyzer, left, parent, ctes)
    })?;
    rename_columns(
        analyzer,
        &cte.alias,
        &mut anchor,
        analyzer.dialect.rules().ctes.exact_alias_count,
    )?;
    close_columns(analyzer, &mut anchor);
    // Later iterations can feed nullable values back through the recursive reference.
    for column in &mut anchor {
        column.nullable = true;
    }
    ctes.entries[index].columns = Some(anchor);
    let result = bind_cte(analyzer, cte, parent, ctes);
    let anchor = ctes.entries[index]
        .columns
        .take()
        .expect("recursive anchor was retained");
    let columns = result?;
    analyzer
        .dialect
        .validate_recursive_cte(&cte.alias.name, &anchor, &columns)?;
    Ok(columns)
}

fn bind_cte(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    cte: &Cte,
    parent: Option<&Scope<'_>>,
    ctes: &Ctes<'_>,
) -> Result<Vec<Projection>, QueryTypeError> {
    if cte.from.is_some() {
        return Err(error_unsupported("FROM in a common table expression"));
    }
    if !analyzer.dialect.rules().ctes.modifying_queries
        && matches!(
            cte.query.body.as_ref(),
            SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_)
        )
    {
        return Err(error_unsupported("data-modifying common table expression"));
    }
    let mut columns = query(analyzer, &cte.query, parent, ctes)?;
    close_columns(analyzer, &mut columns);
    rename_columns(
        analyzer,
        &cte.alias,
        &mut columns,
        analyzer.dialect.rules().ctes.exact_alias_count,
    )?;
    Ok(columns)
}

fn rename_columns(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    alias: &TableAlias,
    columns: &mut [Projection],
    require_exact: bool,
) -> Result<(), QueryTypeError> {
    validate_aliases(alias, columns.len(), require_exact)?;
    for (column, alias) in columns.iter_mut().zip(&alias.columns) {
        column.name = Some(analyzer.identifier(&alias.name));
    }
    Ok(())
}

pub(super) fn validate_aliases(
    alias: &TableAlias,
    column_count: usize,
    require_exact: bool,
) -> Result<(), QueryTypeError> {
    let alias_count = alias.columns.len();
    if alias_count > column_count
        || (require_exact && alias_count != 0 && alias_count != column_count)
    {
        return Err(type_mismatch(format!(
            "relation {} has {column_count} columns and {alias_count} column aliases",
            alias.name,
        )));
    }
    if alias.columns.iter().any(|alias| alias.data_type.is_some()) || alias.at.is_some() {
        return Err(error_unsupported("typed or indexed relation aliases"));
    }
    Ok(())
}
