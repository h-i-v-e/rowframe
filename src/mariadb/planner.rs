use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    Column, Constraint, ConstraintKind, Generation, Index, QualifiedName, Schema, Table,
};
use crate::{Error, SkippedDrop};

use super::catalog::LiveSchema;
use super::sql::{
    column_definition, compatible_foreign_types, constraint_definition, create_table,
    index_definition, is_large_object, qualified, quote_identifier,
};

#[derive(Debug, Default)]
pub(super) struct Plan {
    pub statements: Vec<String>,
    pub skipped_drops: Vec<SkippedDrop>,
}

pub(super) fn plan(desired: &Schema, live: &LiveSchema, allow_drops: bool) -> Result<Plan, Error> {
    let mut plan = Plan::default();
    let omitted = omitted_tables(desired, live, allow_drops, &mut plan.skipped_drops)?;
    let diffs = desired
        .tables
        .iter()
        .map(|(name, wanted)| {
            TableDiff::new(name, wanted, live, allow_drops, &mut plan.skipped_drops)
                .map(|diff| (name, diff))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let early_removals = check_inbound(live, &diffs, &omitted)?;
    check_foreign_key_names(live, &diffs)?;
    check_foreign_key_targets(live, &diffs, &omitted)?;

    plan.statements.extend(
        early_removals
            .iter()
            .map(|(name, clauses)| alter_table(name, clauses)),
    );

    let mut foreign_keys = Vec::new();
    for (name, diff) in &diffs {
        let early = early_removals.get(*name).map_or(&[][..], Vec::as_slice);
        if let Some(statement) = diff.render_structure(name, early)? {
            plan.statements.push(statement);
        }
        if let Some(statement) = diff.render_foreign_keys(name)? {
            foreign_keys.push(statement);
        }
    }
    // Install foreign keys after their tables and supporting indexes exist.
    plan.statements.extend(foreign_keys);
    plan.statements.extend(drop_tables(live, omitted)?);
    Ok(plan)
}

fn omitted_tables<'a>(
    desired: &Schema,
    live: &'a LiveSchema,
    allow_drops: bool,
    skipped: &mut Vec<SkippedDrop>,
) -> Result<BTreeSet<&'a QualifiedName>, Error> {
    let mut omitted = BTreeSet::new();
    for (name, table) in &live.schema.tables {
        if !desired.schemas.contains(&name.schema) || desired.tables.contains_key(name) {
            continue;
        }
        if allow_drops {
            require_supported(name, table)?;
            check_views(name, live)?;
            omitted.insert(name);
        } else {
            skipped.push(SkippedDrop::Table {
                schema: name.schema.clone(),
                table: name.name.clone(),
            });
        }
    }
    Ok(omitted)
}

struct TableDiff<'a> {
    wanted: &'a Table,
    current: Option<&'a Table>,
    added_columns: Vec<&'a Column>,
    changed_columns: Vec<ColumnChange<'a>>,
    removed_columns: Vec<&'a Column>,
    primary_key_changed: bool,
    removed_indexes: Vec<&'a Index>,
    added_indexes: Vec<&'a Index>,
    foreign_keys: ForeignKeyDiff<'a>,
}

impl<'a> TableDiff<'a> {
    fn new(
        name: &QualifiedName,
        wanted: &'a Table,
        live: &'a LiveSchema,
        allow_drops: bool,
        skipped: &mut Vec<SkippedDrop>,
    ) -> Result<Self, Error> {
        let current = live.schema.tables.get(name);
        let mut diff = Self {
            wanted,
            current,
            added_columns: Vec::new(),
            changed_columns: Vec::new(),
            removed_columns: Vec::new(),
            primary_key_changed: false,
            removed_indexes: Vec::new(),
            added_indexes: Vec::new(),
            foreign_keys: ForeignKeyDiff::new(wanted, current),
        };
        require_supported(name, wanted)?;
        diff.foreign_keys.check_replacements(name)?;
        let Some(current) = current else {
            return Ok(diff);
        };
        require_supported(name, current)?;
        diff.diff_columns(name, current, allow_drops, skipped)?;
        if !diff.removed_columns.is_empty() {
            check_views(name, live)?;
        }
        diff.primary_key_changed = !same_primary_key(current, wanted);
        diff.removed_indexes = current
            .indexes
            .iter()
            .filter(|existing| {
                !wanted
                    .indexes
                    .iter()
                    .any(|index| same_index(existing, index))
            })
            .collect();
        diff.added_indexes = wanted
            .indexes
            .iter()
            .filter(|index| {
                !current
                    .indexes
                    .iter()
                    .any(|existing| same_index(existing, index))
            })
            .collect();
        diff.keep_implicit_indexes(name, live);
        diff.check_local_foreign_keys(name, live)?;
        diff.check_auto_increment(name, current)?;
        Ok(diff)
    }

    fn diff_columns(
        &mut self,
        name: &QualifiedName,
        current: &'a Table,
        allow_drops: bool,
        skipped: &mut Vec<SkippedDrop>,
    ) -> Result<(), Error> {
        for wanted in &self.wanted.columns {
            let Some(existing) = find_column(current, &wanted.name) else {
                self.added_columns.push(wanted);
                continue;
            };
            let structural = existing.data_type != wanted.data_type
                || existing.generation != wanted.generation
                || existing.nullable != wanted.nullable;
            if existing.generation != wanted.generation
                || (existing.generation != Generation::None
                    && existing.data_type != wanted.data_type)
            {
                return Err(Error::Unsupported(format!(
                    "altering AUTO_INCREMENT for {}.{}",
                    qualified(name),
                    quote_identifier(&existing.name),
                )));
            }
            if structural || existing.default != wanted.default {
                self.changed_columns
                    .push(ColumnChange { wanted, structural });
            }
        }
        for existing in &current.columns {
            if find_column(self.wanted, &existing.name).is_some() {
                continue;
            }
            if allow_drops {
                self.removed_columns.push(existing);
            } else {
                skipped.push(SkippedDrop::Column {
                    schema: name.schema.clone(),
                    table: name.name.clone(),
                    column: existing.name.clone(),
                });
            }
        }
        Ok(())
    }

    fn keep_implicit_indexes(&mut self, name: &QualifiedName, live: &LiveSchema) {
        // MariaDB exposes implied and explicit secondary indexes alike. The
        // implied key is non-unique and covers just the referencing columns;
        // its name may come from an earlier version of the foreign key.
        for key in self.foreign_keys.continuous() {
            let wanted_support = has_primary_prefix(self.wanted, key.columns)
                || self
                    .wanted
                    .indexes
                    .iter()
                    .any(|index| has_btree_prefix(index, key.columns));
            let Some((position, _)) = self
                .removed_indexes
                .iter()
                .enumerate()
                .filter(|(_, index)| {
                    !index.unique
                        && index.columns.len() == key.columns.len()
                        && has_btree_prefix(index, key.columns)
                        && (!wanted_support || is_implicit_fk_index(index, key))
                        && !is_hash_index(live, name, index)
                        && !self
                            .wanted
                            .indexes
                            .iter()
                            .any(|wanted| same_identifier(&wanted.name, &index.name))
                        && !index
                            .columns
                            .iter()
                            .any(|column| self.changes_column(&column.name))
                })
                .min_by_key(|(_, index)| !is_implicit_fk_index(index, key))
            else {
                continue;
            };
            self.removed_indexes.remove(position);
        }
    }

    fn check_local_foreign_keys(
        &self,
        name: &QualifiedName,
        live: &LiveSchema,
    ) -> Result<(), Error> {
        for key in self.foreign_keys.continuous() {
            if self.affects_foreign_key(name, live, key.columns) {
                return Err(protected_foreign_key(
                    name,
                    key.name().unwrap_or("<unnamed>"),
                    name,
                ));
            }
        }
        Ok(())
    }

    fn changes_column(&self, name: &str) -> bool {
        self.removed_columns
            .iter()
            .any(|column| same_identifier(&column.name, name))
            || self
                .changed_columns
                .iter()
                .any(|change| change.structural && same_identifier(&change.wanted.name, name))
    }

    fn affects_foreign_key(
        &self,
        name: &QualifiedName,
        live: &LiveSchema,
        columns: &[String],
    ) -> bool {
        if columns.iter().any(|column| self.changes_column(column)) {
            return true;
        }
        let Some(current) = self.current else {
            return false;
        };
        let primary_support = has_primary_prefix(current, columns);
        let backing_indexes = || {
            current.indexes.iter().filter(|index| {
                !is_hash_index(live, name, index) && has_btree_prefix(index, columns)
            })
        };
        let changes_index = |index: &Index| {
            self.removed_indexes.contains(&index)
                || index
                    .columns
                    .iter()
                    .any(|column| self.changes_column(&column.name))
        };
        let changed_support =
            (primary_support && self.primary_key_changed) || backing_indexes().any(changes_index);
        if !changed_support || (primary_support && !self.primary_key_changed) {
            return false;
        }
        !backing_indexes().any(|index| !changes_index(index))
    }

    fn check_auto_increment(&self, name: &QualifiedName, current: &Table) -> Result<(), Error> {
        let mut generated = self
            .wanted
            .columns
            .iter()
            .chain(current.columns.iter().filter(|column| {
                find_column(self.wanted, &column.name).is_none()
                    && !self.removed_columns.contains(column)
            }))
            .filter(|column| column.generation != Generation::None);
        let Some(column) = generated.next() else {
            return Ok(());
        };
        let columns = std::slice::from_ref(&column.name);
        let indexed = has_primary_prefix(self.wanted, columns)
            || self
                .wanted
                .indexes
                .iter()
                .any(|index| has_index_prefix(index, columns))
            || current.indexes.iter().any(|index| {
                !self.removed_indexes.contains(&index) && has_index_prefix(index, columns)
            });
        if indexed && generated.next().is_none() {
            return Ok(());
        }
        Err(Error::Unsupported(format!(
            "{} would no longer have a single indexed AUTO_INCREMENT column",
            qualified(name),
        )))
    }

    fn render_structure(
        &self,
        name: &QualifiedName,
        early: &[String],
    ) -> Result<Option<String>, Error> {
        let Some(current) = self.current else {
            return Ok(Some(create_table(name, self.wanted)));
        };
        let mut clauses = Vec::new();
        for removed in &self.foreign_keys.removed {
            if !removed.replaced {
                let clause = drop_foreign_key(name, removed.key.name())?;
                if !early.contains(&clause) {
                    clauses.push(clause);
                }
            }
        }
        clauses.extend(
            self.removed_indexes
                .iter()
                .map(|index| format!("DROP INDEX {}", quote_identifier(&index.name))),
        );
        if self.primary_key_changed && primary_key(current).is_some() {
            clauses.push("DROP PRIMARY KEY".into());
        }
        clauses.extend(
            self.added_columns
                .iter()
                .map(|column| format!("ADD COLUMN {}", column_definition(column))),
        );
        clauses.extend(self.changed_columns.iter().map(ColumnChange::render));
        clauses.extend(
            self.removed_columns
                .iter()
                .map(|column| format!("DROP COLUMN {}", quote_identifier(&column.name))),
        );
        if self.primary_key_changed
            && let Some(key) = primary_key(self.wanted)
        {
            clauses.push(format!("ADD {}", constraint_definition(key)));
        }
        clauses.extend(
            self.added_indexes
                .iter()
                .map(|index| format!("ADD {}", index_definition(index))),
        );
        Ok((!clauses.is_empty()).then(|| alter_table(name, &clauses)))
    }

    fn render_foreign_keys(&self, name: &QualifiedName) -> Result<Option<String>, Error> {
        let mut clauses = self
            .foreign_keys
            .removed
            .iter()
            .filter(|removed| removed.replaced)
            .map(|removed| drop_foreign_key(name, removed.key.name()))
            .collect::<Result<Vec<_>, _>>()?;
        clauses.extend(
            self.foreign_keys
                .added
                .iter()
                .map(|key| format!("ADD {}", constraint_definition(key.constraint))),
        );
        Ok((!clauses.is_empty()).then(|| alter_table(name, &clauses)))
    }
}

struct ColumnChange<'a> {
    wanted: &'a Column,
    structural: bool,
}

impl ColumnChange<'_> {
    fn render(&self) -> String {
        if self.structural {
            return format!("MODIFY COLUMN {}", column_definition(self.wanted));
        }
        let name = quote_identifier(&self.wanted.name);
        match &self.wanted.default {
            Some(value) => format!("ALTER COLUMN {name} SET DEFAULT {value}"),
            None => format!("ALTER COLUMN {name} DROP DEFAULT"),
        }
    }
}

#[derive(Clone, Copy)]
struct ForeignKey<'a> {
    constraint: &'a Constraint,
    columns: &'a [String],
    referenced_table: &'a QualifiedName,
    referenced_columns: &'a [String],
}

impl<'a> ForeignKey<'a> {
    fn from_constraint(constraint: &'a Constraint) -> Option<Self> {
        let ConstraintKind::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            ..
        } = &constraint.kind
        else {
            return None;
        };
        Some(Self {
            constraint,
            columns,
            referenced_table,
            referenced_columns,
        })
    }

    fn name(self) -> Option<&'a str> {
        self.constraint.name.as_deref()
    }

    fn same_name(self, name: &str) -> bool {
        self.name()
            .is_some_and(|current| same_identifier(current, name))
    }
}

struct RemovedForeignKey<'a> {
    key: ForeignKey<'a>,
    replaced: bool,
}

struct ForeignKeyDiff<'a> {
    retained: Vec<ForeignKey<'a>>,
    removed: Vec<RemovedForeignKey<'a>>,
    added: Vec<ForeignKey<'a>>,
}

impl<'a> ForeignKeyDiff<'a> {
    fn new(wanted: &'a Table, current: Option<&'a Table>) -> Self {
        let mut unmatched: Vec<_> = current
            .iter()
            .flat_map(|table| {
                table
                    .constraints
                    .iter()
                    .filter_map(ForeignKey::from_constraint)
            })
            .collect();
        let mut retained = Vec::new();
        let mut added = Vec::new();
        // Give explicit names first claim on matching live constraints.
        for named in [true, false] {
            let wanted = wanted
                .constraints
                .iter()
                .filter_map(ForeignKey::from_constraint)
                .filter(|key| key.name().is_some() == named);
            for key in wanted {
                let found = unmatched.iter().position(|existing| {
                    key.name().is_none_or(|name| existing.same_name(name))
                        && same_foreign_key(key.constraint, existing.constraint)
                });
                match found {
                    Some(index) => retained.push(unmatched.remove(index)),
                    None => added.push(key),
                }
            }
        }
        let removed = unmatched
            .into_iter()
            .map(|key| RemovedForeignKey {
                key,
                replaced: added.iter().any(|wanted| {
                    key.name().is_some_and(|name| wanted.same_name(name))
                        || same_columns(key.columns, wanted.columns)
                }),
            })
            .collect();
        Self {
            retained,
            removed,
            added,
        }
    }

    fn continuous(&self) -> impl Iterator<Item = ForeignKey<'a>> + '_ {
        self.retained.iter().copied().chain(
            self.removed
                .iter()
                .filter(|removed| removed.replaced)
                .map(|removed| removed.key),
        )
    }

    fn removal(&self, name: &str) -> Option<&RemovedForeignKey<'a>> {
        self.removed
            .iter()
            .find(|removed| removed.key.same_name(name))
    }

    fn check_replacements(&self, table: &QualifiedName) -> Result<(), Error> {
        for key in &self.added {
            if let Some(symbol) = key.name()
                && self.removal(symbol).is_some()
            {
                return Err(Error::Unsupported(format!(
                    "replacing foreign key {} on {} requires a new constraint name",
                    quote_identifier(symbol),
                    qualified(table),
                )));
            }
        }
        Ok(())
    }
}

fn check_inbound<'a>(
    live: &'a LiveSchema,
    diffs: &BTreeMap<&QualifiedName, TableDiff<'_>>,
    omitted: &BTreeSet<&QualifiedName>,
) -> Result<BTreeMap<&'a QualifiedName, Vec<String>>, Error> {
    let mut early = BTreeMap::<_, Vec<_>>::new();
    for key in &live.inbound {
        let source = &key.source_table;
        let target = &key.referenced_table;
        let target_removed = omitted.contains(target);
        let target_changed = diffs
            .get(target)
            .is_some_and(|diff| diff.affects_foreign_key(target, live, &key.referenced_columns));
        if !target_removed && !target_changed {
            continue;
        }
        if target_removed && omitted.contains(source) {
            continue;
        }
        let removal = diffs
            .get(source)
            .and_then(|diff| diff.foreign_keys.removal(&key.name));
        match removal {
            Some(removed) if !target_changed || !removed.replaced => {
                if target_changed && source != target {
                    early
                        .entry(source)
                        .or_default()
                        .push(drop_foreign_key(source, Some(&key.name))?);
                }
            }
            _ => return Err(protected_foreign_key(source, &key.name, target)),
        }
    }
    Ok(early)
}

fn check_foreign_key_names(
    live: &LiveSchema,
    diffs: &BTreeMap<&QualifiedName, TableDiff<'_>>,
) -> Result<(), Error> {
    for (name, diff) in diffs {
        for key in &diff.foreign_keys.added {
            let Some(symbol) = key.name() else {
                continue;
            };
            if let Some(existing) = live.inbound.iter().find(|existing| {
                existing.source_table != **name
                    && existing.source_table.schema == name.schema
                    && same_identifier(&existing.name, symbol)
            }) {
                return Err(Error::Unsupported(format!(
                    "foreign key {} is already used on {}",
                    quote_identifier(symbol),
                    qualified(&existing.source_table),
                )));
            }
        }
    }
    Ok(())
}

fn check_foreign_key_targets(
    live: &LiveSchema,
    diffs: &BTreeMap<&QualifiedName, TableDiff<'_>>,
    omitted: &BTreeSet<&QualifiedName>,
) -> Result<(), Error> {
    for (source, diff) in diffs {
        for key in &diff.foreign_keys.added {
            let target = key.referenced_table;
            let table = diffs
                .get(target)
                .map(|diff| diff.wanted)
                .or_else(|| live.schema.tables.get(target));
            let Some(table) = table.filter(|_| !omitted.contains(target)) else {
                return Err(Error::InvalidSchema(format!(
                    "foreign key on {} references unavailable table {}",
                    qualified(source),
                    qualified(target),
                )));
            };
            require_supported(target, table)?;
            check_reference_columns(key, source, diff.wanted, table, live)?;
            if !reference_index_exists(table, key, live) {
                return Err(Error::InvalidSchema(format!(
                    "foreign key on {} needs a referenced B-tree index on {}",
                    qualified(source),
                    qualified(target),
                )));
            }
        }
    }
    Ok(())
}

fn check_reference_columns(
    key: &ForeignKey<'_>,
    source: &QualifiedName,
    source_table: &Table,
    target_table: &Table,
    live: &LiveSchema,
) -> Result<(), Error> {
    let target = key.referenced_table;
    for (source_column, target_column) in key.columns.iter().zip(key.referenced_columns) {
        let left = find_column(source_table, source_column).ok_or_else(|| {
            Error::InvalidSchema(format!(
                "unknown foreign key column {}.{}",
                qualified(source),
                quote_identifier(source_column)
            ))
        })?;
        let right = find_column(target_table, target_column).ok_or_else(|| {
            Error::InvalidSchema(format!(
                "unknown referenced column {}.{}",
                qualified(target),
                quote_identifier(target_column)
            ))
        })?;
        let character_column =
            left.data_type.starts_with("char(") || left.data_type.starts_with("varchar(");
        if !compatible_foreign_types(&left.data_type, &right.data_type)
            || (character_column && collation(live, source) != collation(live, target))
        {
            return Err(Error::Unsupported(format!(
                "incompatible foreign key columns {}.{} and {}.{}",
                qualified(source),
                quote_identifier(source_column),
                qualified(target),
                quote_identifier(target_column),
            )));
        }
    }
    Ok(())
}

fn collation<'a>(live: &'a LiveSchema, table: &QualifiedName) -> &'a str {
    live.collations
        .get(table)
        .map_or(&live.default_collation, String::as_str)
}

fn reference_index_exists(table: &Table, key: &ForeignKey<'_>, live: &LiveSchema) -> bool {
    let name = key.referenced_table;
    let columns = key.referenced_columns;
    has_primary_prefix(table, columns)
        || table.indexes.iter().any(|index| {
            has_btree_prefix(index, columns)
                && !live.schema.tables.get(name).is_some_and(|current| {
                    is_hash_index(live, name, index)
                        && current
                            .indexes
                            .iter()
                            .any(|current| same_index(index, current))
                })
                && index.columns.iter().all(|column| {
                    find_column(table, &column.name)
                        .is_some_and(|column| !is_large_object(&column.data_type))
                })
        })
}

fn drop_tables(
    live: &LiveSchema,
    mut omitted: BTreeSet<&QualifiedName>,
) -> Result<Vec<String>, Error> {
    let mut statements = Vec::new();
    while !omitted.is_empty() {
        let referenced: BTreeSet<_> = live
            .inbound
            .iter()
            .filter(|key| {
                key.source_table != key.referenced_table && omitted.contains(&key.source_table)
            })
            .map(|key| &key.referenced_table)
            .collect();
        let Some(table) = omitted.difference(&referenced).next().copied() else {
            return Err(Error::Unsupported(
                "dropping tables with cyclic foreign keys".into(),
            ));
        };
        omitted.remove(table);
        statements.push(format!("DROP TABLE {}", qualified(table)));
    }
    Ok(statements)
}

fn check_views(name: &QualifiedName, live: &LiveSchema) -> Result<(), Error> {
    if let Some(view) = live.views.get(name).and_then(|views| views.first()) {
        return Err(Error::Unsupported(format!(
            "dropping {} or its columns would affect view {}",
            qualified(name),
            qualified(view),
        )));
    }
    Ok(())
}

fn require_supported(name: &QualifiedName, table: &Table) -> Result<(), Error> {
    if table.unsupported.is_empty() {
        return Ok(());
    }
    Err(Error::Unsupported(format!(
        "table {} has {}",
        qualified(name),
        table.unsupported.join(", "),
    )))
}

fn protected_foreign_key(source: &QualifiedName, name: &str, target: &QualifiedName) -> Error {
    Error::Unsupported(format!(
        "changing {} would disrupt foreign key {} on {}",
        qualified(target),
        quote_identifier(name),
        qualified(source),
    ))
}

fn alter_table(name: &QualifiedName, clauses: &[String]) -> String {
    format!("ALTER TABLE {} {}", qualified(name), clauses.join(", "))
}

fn drop_foreign_key(table: &QualifiedName, name: Option<&str>) -> Result<String, Error> {
    let name = name.ok_or_else(|| {
        Error::Unsupported(format!(
            "table {} has an unnamed live foreign key",
            qualified(table)
        ))
    })?;
    Ok(format!("DROP FOREIGN KEY {}", quote_identifier(name)))
}

fn find_column<'a>(table: &'a Table, name: &str) -> Option<&'a Column> {
    table
        .columns
        .iter()
        .find(|column| same_identifier(&column.name, name))
}

fn same_identifier(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || ((!left.is_ascii() || !right.is_ascii()) && left.to_lowercase() == right.to_lowercase())
}

fn same_columns(left: &[String], right: &[String]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same_identifier(left, right))
}

fn primary_key(table: &Table) -> Option<&Constraint> {
    table
        .constraints
        .iter()
        .find(|key| matches!(key.kind, ConstraintKind::PrimaryKey(_)))
}

fn primary_columns(table: &Table) -> Option<&[String]> {
    primary_key(table).and_then(|key| match &key.kind {
        ConstraintKind::PrimaryKey(columns) => Some(columns.as_slice()),
        _ => None,
    })
}

fn same_primary_key(left: &Table, right: &Table) -> bool {
    match (primary_columns(left), primary_columns(right)) {
        (Some(left), Some(right)) => same_columns(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn has_primary_prefix(table: &Table, columns: &[String]) -> bool {
    primary_columns(table)
        .and_then(|key| key.get(..columns.len()))
        .is_some_and(|key| same_columns(key, columns))
}

fn same_index(left: &Index, right: &Index) -> bool {
    left.unique == right.unique
        && same_identifier(&left.name, &right.name)
        && left.columns.len() == right.columns.len()
        && left
            .columns
            .iter()
            .zip(&right.columns)
            .all(|(left, right)| {
                same_identifier(&left.name, &right.name) && left.descending == right.descending
            })
}

fn has_index_prefix(index: &Index, columns: &[String]) -> bool {
    index.columns.len() >= columns.len()
        && index
            .columns
            .iter()
            .zip(columns)
            .all(|(index, name)| same_identifier(&index.name, name))
}

fn has_btree_prefix(index: &Index, columns: &[String]) -> bool {
    has_index_prefix(index, columns)
        && index
            .columns
            .iter()
            .take(columns.len())
            .all(|column| !column.descending)
}

fn is_hash_index(live: &LiveSchema, table: &QualifiedName, index: &Index) -> bool {
    live.hash_indexes
        .get(table)
        .is_some_and(|indexes| indexes.contains(&index.name))
}

fn is_implicit_fk_index(index: &Index, key: ForeignKey<'_>) -> bool {
    if index.unique
        || index.columns.len() != key.columns.len()
        || !has_index_prefix(index, key.columns)
    {
        return false;
    }
    if key.same_name(&index.name) {
        return true;
    }
    let Some(first) = key.columns.first() else {
        return false;
    };
    let suffixed_index = index.name.rsplit_once('_').is_some_and(|(name, suffix)| {
        same_identifier(name, first) && suffix.parse::<u32>().is_ok()
    });
    same_identifier(first, &index.name) || suffixed_index
}

fn same_foreign_key(left: &Constraint, right: &Constraint) -> bool {
    let ConstraintKind::ForeignKey {
        columns,
        referenced_table,
        referenced_columns,
        on_update,
        on_delete,
    } = &left.kind
    else {
        return false;
    };
    let ConstraintKind::ForeignKey {
        columns: other_columns,
        referenced_table: other_table,
        referenced_columns: other_referenced,
        on_update: other_update,
        on_delete: other_delete,
    } = &right.kind
    else {
        return false;
    };
    referenced_table == other_table
        && on_update == other_update
        && on_delete == other_delete
        && same_columns(columns, other_columns)
        && same_columns(referenced_columns, other_referenced)
}

#[cfg(test)]
mod tests {
    use super::super::{catalog::InboundForeignKey, native, sql};
    use super::*;

    fn schema(ddl: &str) -> Schema {
        let (mut schema, _) = native::parse(ddl, "app", false).unwrap();
        sql::validate_schema(&mut schema, "app").unwrap();
        schema
    }

    fn live_schema(ddl: &str) -> LiveSchema {
        let schema = schema(ddl);
        let inbound = schema
            .tables
            .iter()
            .flat_map(|(name, table)| {
                table.constraints.iter().filter_map(move |constraint| {
                    let key = ForeignKey::from_constraint(constraint)?;
                    Some(InboundForeignKey {
                        source_table: name.clone(),
                        name: key.name().unwrap().into(),
                        source_columns: key.columns.to_vec(),
                        referenced_table: key.referenced_table.clone(),
                        referenced_columns: key.referenced_columns.to_vec(),
                    })
                })
            })
            .collect();
        LiveSchema {
            schema,
            inbound,
            ..LiveSchema::default()
        }
    }

    #[test]
    fn removes_a_declared_child_foreign_key_before_altering_an_earlier_parent() {
        let live = live_schema(
            "CREATE TABLE a_parent (id INT PRIMARY KEY);
             CREATE TABLE z_child (id INT, CONSTRAINT child_fk FOREIGN KEY (id) REFERENCES a_parent(id));",
        );
        let desired = schema(
            "CREATE TABLE a_parent (id BIGINT PRIMARY KEY, new_col INT);
             CREATE TABLE z_child (id INT);",
        );

        assert_eq!(
            plan(&desired, &live, false).unwrap().statements,
            [
                "ALTER TABLE `app`.`z_child` DROP FOREIGN KEY `child_fk`",
                "ALTER TABLE `app`.`a_parent` ADD COLUMN `new_col` int NULL, MODIFY COLUMN `id` bigint NOT NULL",
            ],
        );
    }

    #[test]
    fn orders_scoped_table_removal_child_before_parent() {
        let live = live_schema(
            "CREATE TABLE a_parent (id INT PRIMARY KEY);
             CREATE TABLE z_child (id INT, CONSTRAINT child_fk FOREIGN KEY (id) REFERENCES a_parent(id));",
        );
        let desired = schema("CREATE DATABASE app;");

        assert_eq!(
            plan(&desired, &live, true).unwrap().statements,
            ["DROP TABLE `app`.`z_child`", "DROP TABLE `app`.`a_parent`"],
        );
    }
}
