use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::{Error, SkippedDrop};

use super::database_error;
use super::sql::{qualified, quote_identifier};

mod catalog;

use catalog::{Catalog, Column, Dependent, Table};

const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

#[derive(Default)]
pub(super) struct Plan {
    pub statements: Vec<String>,
    pub applied_statements: usize,
    pub skipped_drops: Vec<SkippedDrop>,
    pub changed_tables: BTreeSet<String>,
    pub dropped_tables: BTreeSet<String>,
}

impl Plan {
    fn ddl(&mut self, sql: String) {
        self.statements.push(sql);
        self.applied_statements += 1;
    }
}

pub(super) fn plan(
    desired: &Connection,
    live: &Connection,
    allow_drops: bool,
    manage_tables: bool,
) -> Result<Plan, Error> {
    let wanted = Catalog::inspect(desired)?;
    let mut current = Catalog::inspect(live)?;
    let mut plan = Plan::default();
    let triggers_to_create = plan_triggers(&wanted, &mut current, &mut plan);

    if manage_tables {
        plan_omitted_tables(&wanted, &current, allow_drops, &mut plan)?;
    }

    let mut temporary_names = (0..)
        .map(|n| format!("__schema_conform_{n}"))
        .filter(|name| !wanted.contains_name(name) && !current.contains_name(name));
    let mut rebuilt = BTreeSet::new();
    for (key, target) in &wanted.tables {
        let desired = target.definition(desired)?;
        let Some(existing) = current.tables.get(key) else {
            plan.ddl(desired.create(desired.name, &[]));
            plan.changed_tables.insert(key.clone());
            continue;
        };
        let existing = existing.definition(live)?;
        let omitted = existing.omitted_columns(&desired);
        if !allow_drops {
            plan.skipped_drops
                .extend(omitted.iter().map(|column| SkippedDrop::Column {
                    schema: "main".into(),
                    table: existing.name.to_owned(),
                    column: column.name.clone(),
                }));
        }
        if existing.matches(&desired, allow_drops) {
            continue;
        }

        check_storage_changes(live, &existing, &desired)?;
        let (preserved, removed) = if allow_drops {
            (&[][..], omitted.as_slice())
        } else {
            (omitted.as_slice(), &[][..])
        };
        check_rebuild_dependencies(&current, &existing, &desired, removed, &plan.dropped_tables)?;
        let temporary = temporary_names
            .next()
            .expect("an unused rebuild table name");
        let rebuild = Rebuild {
            existing: &existing,
            desired: &desired,
            preserved,
            temporary: &temporary,
        };
        rebuild.append(live, &mut plan)?;
        rebuilt.insert(key.as_str());
        plan.changed_tables.insert(key.clone());
    }

    plan_indexes(&wanted, &current, &rebuilt, &mut plan)?;
    for trigger in &current.dependents {
        if trigger.trigger && !trigger.temporary && contains_name(&rebuilt, &trigger.table) {
            plan.ddl(trigger.create_trigger()?);
        }
    }
    for trigger in triggers_to_create {
        plan.ddl(trigger.create_trigger()?);
    }
    Ok(plan)
}

fn plan_triggers<'a>(
    desired: &'a Catalog,
    current: &mut Catalog,
    plan: &mut Plan,
) -> Vec<&'a Dependent> {
    let mut unchanged = BTreeSet::new();
    current.dependents.retain(|existing| {
        if !existing.trigger || existing.temporary {
            return true;
        }
        let wanted = desired
            .dependents
            .iter()
            .find(|wanted| wanted.trigger && wanted.name.eq_ignore_ascii_case(&existing.name));
        if let Some(wanted) = wanted
            && existing.matches_trigger(wanted)
        {
            unchanged.insert(wanted.name.as_str());
            return true;
        }
        if wanted.is_some() {
            plan.ddl(format!("DROP TRIGGER {}", qualified(&existing.name)));
            return false;
        }
        true
    });
    desired
        .dependents
        .iter()
        .filter(|wanted| wanted.trigger && !unchanged.contains(wanted.name.as_str()))
        .collect()
}

fn plan_omitted_tables(
    wanted: &Catalog,
    current: &Catalog,
    allow_drops: bool,
    plan: &mut Plan,
) -> Result<(), Error> {
    let omitted = current
        .tables
        .iter()
        .filter(|(key, table)| table.ordinary && !wanted.tables.contains_key(*key));
    if !allow_drops {
        plan.skipped_drops
            .extend(omitted.map(|(_, table)| SkippedDrop::Table {
                schema: "main".into(),
                table: table.name.clone(),
            }));
        return Ok(());
    }

    plan.dropped_tables
        .extend(omitted.clone().map(|(key, _)| key.clone()));
    for (key, table) in omitted {
        for object in &current.dependents {
            if !owned_by_dropped_table(object, &plan.dropped_tables)
                && object.references_table(&table.name)
            {
                return Err(dependency_error("drop", &table.name, object));
            }
        }
        plan.ddl(format!("DROP TABLE {}", qualified(&table.name)));
        plan.changed_tables.insert(key.clone());
    }
    Ok(())
}

fn check_storage_changes(
    live: &Connection,
    existing: &Table<'_>,
    desired: &Table<'_>,
) -> Result<(), Error> {
    for target in desired.columns.iter().filter(|column| column.writable) {
        let Some(source) = existing.column(&target.name) else {
            continue;
        };
        // An equal SQLite declared type can still represent different units.
        let from = source.storage_encoding();
        let to = target.storage_encoding();
        if from == to {
            continue;
        }

        let table = qualified(existing.name);
        let column = quote_identifier(&source.name);
        let has_values: bool = live
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} IS NOT NULL)"),
                [],
                |row| row.get(0),
            )
            .map_err(|source| database_error("check SQLite column for stored values", source))?;
        if has_values {
            let from = from.unwrap_or(source.unmarked_storage());
            let to = to.unwrap_or(target.unmarked_storage());
            return Err(Error::Unsupported(format!(
                "cannot change SQLite storage representation of {table}.{column} from {from} to {to} \
                 while it contains non-NULL values. Use a separate data migration to install the \
                 target column definition with converted values, or backfill a replacement column"
            )));
        }
    }
    Ok(())
}

fn check_rebuild_dependencies(
    current: &Catalog,
    existing: &Table<'_>,
    desired: &Table<'_>,
    removed: &[&Column<'_>],
    dropped_tables: &BTreeSet<String>,
) -> Result<(), Error> {
    let rowid_removed = !existing.without_rowid && desired.without_rowid;
    for object in &current.dependents {
        if object.temporary && object.targets_table(existing.name) {
            return Err(dependency_error("rebuild", existing.name, object));
        }
        if (!removed.is_empty() || rowid_removed)
            && !owned_by_dropped_table(object, dropped_tables)
            && object.references_table(existing.name)
            && ((!removed.is_empty() && object.mentions("*"))
                || removed.iter().any(|column| object.mentions(&column.name))
                || (rowid_removed
                    && ROWID_NAMES
                        .iter()
                        .any(|name| existing.column(name).is_none() && object.mentions(name))))
        {
            return Err(dependency_error("drop columns from", existing.name, object));
        }
    }
    Ok(())
}

fn owned_by_dropped_table(object: &Dependent, dropped_tables: &BTreeSet<String>) -> bool {
    object.trigger
        && !object.temporary
        && dropped_tables.contains(&object.table.to_ascii_lowercase())
}

fn dependency_error(action: &str, table: &str, object: &Dependent) -> Error {
    let kind = if object.trigger { "trigger" } else { "view" };
    Error::Unsupported(format!(
        "cannot {action} SQLite table {table} with dependent {kind} {}",
        object.name
    ))
}

fn plan_indexes(
    wanted: &Catalog,
    current: &Catalog,
    rebuilt: &BTreeSet<&str>,
    plan: &mut Plan,
) -> Result<(), Error> {
    let mut retained = BTreeSet::new();
    for (key, index) in &current.indexes {
        let owner = index.table.to_ascii_lowercase();
        if !wanted.tables.contains_key(&owner) || rebuilt.contains(owner.as_str()) {
            continue;
        }
        if let Some(desired) = wanted.indexes.get(key)
            && index.matches(desired)?
        {
            retained.insert(key);
        } else {
            plan.ddl(format!("DROP INDEX {}", qualified(&index.name)));
            plan.changed_tables.insert(owner);
        }
    }
    for (key, index) in &wanted.indexes {
        if !retained.contains(key) {
            plan.ddl(index.create()?);
            plan.changed_tables.insert(index.table.to_ascii_lowercase());
        }
    }
    Ok(())
}

fn contains_name(names: &BTreeSet<&str>, name: &str) -> bool {
    names.contains(name.to_ascii_lowercase().as_str())
}

struct Rebuild<'a> {
    existing: &'a Table<'a>,
    desired: &'a Table<'a>,
    preserved: &'a [&'a Column<'a>],
    temporary: &'a str,
}

impl Rebuild<'_> {
    fn append(&self, live: &Connection, plan: &mut Plan) -> Result<(), Error> {
        let before = qualified(self.existing.name);
        let after = qualified(self.temporary);
        plan.ddl(self.desired.create(self.temporary, self.preserved));
        if let Some(copy) = self.copy_rows(live, &before, &after)? {
            plan.statements.push(copy);
        }
        self.preserve_sequence(plan);
        plan.ddl(format!("DROP TABLE {before}"));
        plan.ddl(format!(
            "ALTER TABLE {after} RENAME TO {}",
            quote_identifier(self.desired.name)
        ));
        Ok(())
    }

    fn copy_rows(
        &self,
        live: &Connection,
        before: &str,
        after: &str,
    ) -> Result<Option<String>, Error> {
        let mut columns = self
            .target_columns()
            .filter(|column| column.writable)
            .filter_map(|target| {
                self.existing
                    .column(&target.name)
                    .map(|source| (target.name.as_str(), source.name.as_str()))
            })
            .collect::<Vec<_>>();

        if !self.existing.without_rowid
            && !self.desired.without_rowid
            && self.target_rowid_alias().is_none()
        {
            let source = self
                .existing
                .rowid_alias
                .map(|alias| self.existing.columns[alias].name.as_str())
                .or_else(|| hidden_rowid(self.existing.columns.iter()));
            let target = hidden_rowid(self.target_columns());
            match (target, source) {
                (Some(target), Some(source)) => columns.push((target, source)),
                _ => return require_empty(live, before, "its rowid is inaccessible"),
            }
        }
        if columns.is_empty() {
            if let Some(alias) = self.target_rowid_alias() {
                return Ok(Some(format!(
                    "INSERT OR ABORT INTO {after} ({}) SELECT NULL FROM {before}",
                    quote_identifier(alias),
                )));
            }
            return require_empty(live, before, "there are no matching writable columns");
        }

        let (target, source): (Vec<_>, Vec<_>) = columns
            .into_iter()
            .map(|(target, source)| (quote_identifier(target), quote_identifier(source)))
            .unzip();
        // A table's conflict policy may otherwise discard rows during the copy.
        Ok(Some(format!(
            "INSERT OR ABORT INTO {after} ({}) SELECT {} FROM {before}",
            target.join(", "),
            source.join(", "),
        )))
    }

    fn target_columns(&self) -> impl Iterator<Item = &Column<'_>> + Clone {
        self.desired
            .columns
            .iter()
            .chain(self.preserved.iter().copied())
    }

    fn target_rowid_alias(&self) -> Option<&str> {
        self.desired
            .rowid_alias
            .map(|alias| self.desired.columns[alias].name.as_str())
            .or_else(|| {
                let existing = &self.existing.columns[self.existing.rowid_alias?];
                self.preserved
                    .iter()
                    .any(|column| std::ptr::eq(*column, existing))
                    .then_some(existing.name.as_str())
            })
    }

    fn preserve_sequence(&self, plan: &mut Plan) {
        let Some(source_alias) = self
            .existing
            .rowid_alias
            .map(|index| &self.existing.columns[index].name)
        else {
            return;
        };
        let old_alias_retained = self
            .preserved
            .iter()
            .any(|column| &column.name == source_alias);
        if !self.existing.autoincrement
            || !(self.desired.autoincrement || old_alias_retained)
            || !self
                .target_rowid_alias()
                .is_some_and(|alias| alias.eq_ignore_ascii_case(source_alias))
        {
            return;
        }
        let source = quote_string(self.existing.name);
        let target = quote_string(self.temporary);
        let sequence = "main.sqlite_sequence";
        plan.statements.push(format!(
            "UPDATE {sequence} SET seq = max(seq, coalesce((SELECT seq FROM {sequence} \
             WHERE name = {source}), seq)) WHERE name = {target}"
        ));
        plan.statements.push(format!(
            "INSERT INTO {sequence} (name, seq) SELECT {target}, seq FROM {sequence} \
             WHERE name = {source} AND NOT EXISTS (SELECT 1 FROM {sequence} WHERE name = {target})"
        ));
    }
}

fn hidden_rowid<'a>(columns: impl Iterator<Item = &'a Column<'a>> + Clone) -> Option<&'static str> {
    ROWID_NAMES.into_iter().find(|name| {
        !columns
            .clone()
            .any(|column| column.name.eq_ignore_ascii_case(name))
    })
}

fn require_empty(live: &Connection, table: &str, reason: &str) -> Result<Option<String>, Error> {
    let has_rows: bool = live
        .query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
            [],
            |row| row.get(0),
        )
        .map_err(|source| database_error("check SQLite table for rows", source))?;
    if has_rows {
        Err(Error::Unsupported(format!(
            "cannot preserve rows in {table}: {reason}"
        )))
    } else {
        Ok(None)
    }
}

fn quote_string(string: &str) -> String {
    format!("'{}'", string.replace('\'', "''"))
}
