use sqlparser::ast::{Ident, ObjectName, TableAlias};

use crate::query::dialect::QueryDialect;

use super::{Analyzer, ExprType, Projection, QueryTypeError, error_unsupported, type_mismatch};

#[derive(Default)]
pub(in crate::query) struct Relation {
    columns: Vec<Projection>,
    pub(super) visible: Vec<usize>,
    bindings: Vec<Binding>,
    present: bool,
}

struct Binding {
    path: Vec<String>,
    columns: Vec<usize>,
}

impl Relation {
    pub(in crate::query) fn new(columns: Vec<Projection>, path: Option<Vec<String>>) -> Self {
        let visible: Vec<_> = (0..columns.len()).collect();
        let bindings = path
            .map(|path| {
                vec![Binding {
                    path,
                    columns: visible.clone(),
                }]
            })
            .unwrap_or_default();
        Self {
            columns,
            visible,
            bindings,
            present: true,
        }
    }

    pub(in crate::query) fn apply_alias(
        &mut self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        alias: &TableAlias,
    ) -> Result<(), QueryTypeError> {
        if !analyzer.dialect.rules().table_column_aliases && !alias.columns.is_empty() {
            return Err(error_unsupported("table alias column list"));
        }
        super::validate_aliases(alias, self.visible.len(), false)?;
        for (&index, column_alias) in self.visible.iter().zip(&alias.columns) {
            self.columns[index].name = Some(analyzer.identifier(&column_alias.name));
        }
        self.bindings.clear();
        self.add_binding(analyzer.identifier(&alias.name), self.visible.clone());
        Ok(())
    }

    pub(super) fn append(&mut self, mut other: Self) {
        let offset = self.columns.len();
        self.present |= other.present;
        self.visible
            .extend(other.visible.into_iter().map(|index| index + offset));
        for binding in &mut other.bindings {
            for index in &mut binding.columns {
                *index += offset;
            }
        }
        self.bindings.append(&mut other.bindings);
        self.columns.append(&mut other.columns);
    }

    pub(in crate::query) fn check_name_conflicts(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        other: &Self,
    ) -> Result<(), QueryTypeError> {
        if analyzer.dialect.rules().joins.unique_relation_names {
            for left in &self.bindings {
                for right in &other.bindings {
                    if let Some(name) = left.conflict_with(right) {
                        return Err(duplicate_relation_name(name));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn null_extend(&mut self) {
        for column in &mut self.columns {
            column.nullable = true;
        }
    }

    pub(super) fn push(&mut self, column: Projection) -> usize {
        let index = self.columns.len();
        self.columns.push(column);
        index
    }

    pub(super) fn add_using_binding(
        &mut self,
        name: String,
        columns: Vec<usize>,
    ) -> Result<(), QueryTypeError> {
        if self
            .bindings
            .iter()
            .any(|binding| binding.path.last() == Some(&name))
        {
            return Err(duplicate_relation_name(&name));
        }
        self.add_binding(name, columns);
        Ok(())
    }

    fn add_binding(&mut self, name: String, columns: Vec<usize>) {
        self.bindings.push(Binding {
            path: vec![name],
            columns,
        });
    }

    pub(super) fn column(&self, index: usize) -> &Projection {
        &self.columns[index]
    }

    pub(in crate::query) fn visible_columns(&self) -> impl Iterator<Item = &Projection> {
        self.visible.iter().map(|&index| self.column(index))
    }

    pub(super) fn namesake_indices<'a>(
        &'a self,
        analyzer: &'a Analyzer<'_, impl QueryDialect>,
        name: &'a str,
    ) -> impl Iterator<Item = usize> + 'a {
        self.visible.iter().copied().filter(move |&index| {
            self.column(index)
                .name
                .as_deref()
                .is_some_and(|candidate| analyzer.same_identifier(name, candidate))
        })
    }
}

impl Binding {
    fn conflict_with(&self, other: &Self) -> Option<&str> {
        let name = self.path.last()?;
        if other.path.last() != Some(name) {
            return None;
        }
        // Only unaliased PostgreSQL tables have a canonical schema-qualified path.
        // Tables in different schemas can share an unqualified name.
        let distinct_tables = matches!(
            (&self.path[..], &other.path[..]),
            ([left_schema, _], [right_schema, _]) if left_schema != right_schema
        );
        (!distinct_tables).then_some(name)
    }

    fn matches(&self, analyzer: &Analyzer<'_, impl QueryDialect>, path: &[String]) -> bool {
        self.path.len() >= path.len()
            && self
                .path
                .iter()
                .rev()
                .zip(path.iter().rev())
                .all(|(key, name)| analyzer.same_identifier(key, name))
    }
}

fn duplicate_relation_name(name: &str) -> QueryTypeError {
    type_mismatch(format!("table name \"{name}\" specified more than once"))
}

#[derive(Clone, Copy)]
pub(in crate::query) struct LateralSource<'a> {
    relation: &'a Relation,
    accessible: bool,
}

impl<'a> LateralSource<'a> {
    pub(super) fn new(relation: &'a Relation, accessible: bool) -> Self {
        Self {
            relation,
            accessible,
        }
    }
}

#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::query) enum ExpressionSite {
    #[default]
    Ordinary,
    TableArgument,
    RowFilter,
}

#[derive(Default)]
pub(in crate::query) struct Scope<'a> {
    // Applies only at this query level. A subquery opens its own scope.
    #[cfg(any(feature = "postgres", feature = "postgres-offline"))]
    pub(in crate::query) site: ExpressionSite,
    parent: Option<&'a Scope<'a>>,
    sources: &'a [&'a Relation],
    lateral_sources: &'a [LateralSource<'a>],
    output_aliases: &'a [Projection],
}

impl<'a> Scope<'a> {
    #[cfg(any(feature = "postgres", feature = "postgres-offline"))]
    pub(in crate::query) fn at(&self, site: ExpressionSite) -> Self {
        Self { site, ..*self }
    }

    pub(in crate::query) fn new(
        parent: Option<&'a Scope<'a>>,
        sources: &'a [&'a Relation],
    ) -> Self {
        Self {
            parent,
            sources,
            ..Self::default()
        }
    }

    pub(super) fn lateral(parent: Option<&'a Scope<'a>>, sources: &'a [LateralSource<'a>]) -> Self {
        Self {
            parent,
            lateral_sources: sources,
            ..Self::default()
        }
    }

    fn visible_sources(&self) -> impl Iterator<Item = &Relation> {
        self.sources.iter().copied().chain(
            self.lateral_sources
                .iter()
                .filter_map(|source| source.accessible.then_some(source.relation)),
        )
    }

    fn blocked_sources(&self) -> impl Iterator<Item = &Relation> {
        self.lateral_sources
            .iter()
            .filter_map(|source| (!source.accessible).then_some(source.relation))
    }

    pub(super) fn with_output_aliases(mut self, columns: &'a [Projection]) -> Self {
        self.output_aliases = columns;
        self
    }

    pub(in crate::query) fn resolve(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        path: &[Ident],
    ) -> Result<ExprType, QueryTypeError> {
        self.resolve_ref(analyzer, path).cloned()
    }

    pub(in crate::query) fn resolve_ref(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        path: &[Ident],
    ) -> Result<&ExprType, QueryTypeError> {
        self.resolve_column(analyzer, path).map(|column| &column.ty)
    }

    pub(in crate::query) fn resolve_column(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        path: &[Ident],
    ) -> Result<&Projection, QueryTypeError> {
        if let [name] = path {
            return self.lookup(analyzer, &[analyzer.identifier(name)]);
        }
        let path: Vec<_> = path.iter().map(|part| analyzer.identifier(part)).collect();
        self.lookup(analyzer, &path)
    }

    pub(in crate::query) fn lookup(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        path: &[String],
    ) -> Result<&Projection, QueryTypeError> {
        let Some((name, qualifier)) = path.split_last() else {
            return Err(QueryTypeError::UnknownColumn {
                name: String::new(),
            });
        };

        if !qualifier.is_empty() {
            let columns = self.qualify(analyzer, qualifier)?;
            return unique_column(analyzer, name, columns)
                .map_err(|()| ambiguous_column(path))?
                .ok_or_else(|| unknown_column(path));
        }

        // An inaccessible lateral input still shadows an outer name.
        if self
            .blocked_sources()
            .any(|source| source.namesake_indices(analyzer, name).next().is_some())
        {
            return Err(unknown_column(path));
        }
        if let Some(column) = unique_column(analyzer, name, self.local_columns())
            .map_err(|()| ambiguous_column(path))?
        {
            return Ok(column);
        }
        // SQLite selects the first matching output alias after checking the inputs.
        if let Some(column) = self.output_aliases.iter().find(|column| {
            column
                .name
                .as_deref()
                .is_some_and(|alias| analyzer.same_identifier(name, alias))
        }) {
            return Ok(column);
        }
        self.parent
            .ok_or_else(|| unknown_column(path))?
            .lookup(analyzer, path)
    }

    pub(super) fn has_source(&self) -> bool {
        self.visible_sources().any(|source| source.present)
    }

    pub(super) fn local_columns(&self) -> impl Iterator<Item = &Projection> {
        self.visible_sources().flat_map(Relation::visible_columns)
    }

    pub(super) fn qualify(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        qualifier: &[String],
    ) -> Result<impl Iterator<Item = &Projection>, QueryTypeError> {
        let (relation, binding) = self.find_binding(analyzer, qualifier)?;
        Ok(binding.columns.iter().map(|&index| relation.column(index)))
    }

    fn find_binding(
        &self,
        analyzer: &Analyzer<'_, impl QueryDialect>,
        qualifier: &[String],
    ) -> Result<(&Relation, &Binding), QueryTypeError> {
        if self.blocked_sources().any(|source| {
            source
                .bindings
                .iter()
                .any(|binding| binding.matches(analyzer, qualifier))
        }) {
            return Err(unknown_column(qualifier));
        }
        let mut matches = self.visible_sources().flat_map(|source| {
            source
                .bindings
                .iter()
                .filter(|binding| binding.matches(analyzer, qualifier))
                .map(move |binding| (source, binding))
        });

        if let Some(found) = matches.next() {
            if matches.next().is_some() {
                return Err(ambiguous_column(qualifier));
            }
            return Ok(found);
        }
        self.parent
            .ok_or_else(|| QueryTypeError::UnknownTable {
                name: qualifier.join("."),
            })?
            .find_binding(analyzer, qualifier)
    }
}

pub(in crate::query) fn identifier_path(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    name: &ObjectName,
) -> Result<Vec<String>, QueryTypeError> {
    name.0
        .iter()
        .map(|part| {
            part.as_ident()
                .map(|ident| analyzer.identifier(ident))
                .ok_or_else(|| error_unsupported("functional identifier"))
        })
        .collect()
}

pub(super) fn unique_column<'a>(
    analyzer: &Analyzer<'_, impl QueryDialect>,
    name: &str,
    columns: impl Iterator<Item = &'a Projection>,
) -> Result<Option<&'a Projection>, ()> {
    let mut matches = columns.filter(|column| {
        column
            .name
            .as_deref()
            .is_some_and(|candidate| analyzer.same_identifier(name, candidate))
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err(());
    }
    Ok(first)
}

fn ambiguous_column(path: &[String]) -> QueryTypeError {
    QueryTypeError::AmbiguousColumn {
        name: path.join("."),
    }
}

fn unknown_column(path: &[String]) -> QueryTypeError {
    QueryTypeError::UnknownColumn {
        name: path.join("."),
    }
}
