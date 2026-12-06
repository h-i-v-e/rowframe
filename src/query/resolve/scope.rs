use sqlparser::ast::{Ident, ObjectName, TableAlias};

use crate::query::dialect::QueryDialect;

use super::{Analyzer, ExprType, Projection, QueryTypeError, error_unsupported};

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
    pub(super) fn new(columns: Vec<Projection>, path: Option<Vec<String>>) -> Self {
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

    pub(super) fn apply_alias(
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

    pub(super) fn add_binding(&mut self, name: String, columns: Vec<usize>) {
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

#[derive(Default)]
pub(in crate::query) struct Scope<'a> {
    parent: Option<&'a Scope<'a>>,
    sources: &'a [&'a Relation],
    output_aliases: &'a [Projection],
}

impl<'a> Scope<'a> {
    pub(in crate::query) fn new(
        parent: Option<&'a Scope<'a>>,
        sources: &'a [&'a Relation],
    ) -> Self {
        Self {
            parent,
            sources,
            output_aliases: &[],
        }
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

    fn lookup(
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
        self.sources.iter().any(|source| source.present)
    }

    pub(super) fn local_columns(&self) -> impl Iterator<Item = &Projection> {
        self.sources
            .iter()
            .flat_map(|source| source.visible_columns())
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
        let mut matches = self.sources.iter().flat_map(|&source| {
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
