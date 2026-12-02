use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, QualifiedName, Schema,
    Table,
};
use crate::{Error, SkippedDrop};

use super::sql::quote_identifier;

#[derive(Debug, Default)]
pub(super) struct Plan {
    pub statements: Vec<String>,
    pub skipped_drops: Vec<SkippedDrop>,
}

pub(super) fn plan(desired: &Schema, live: &Schema, allow_drops: bool) -> Result<Plan, Error> {
    let mut plan = Plan::default();
    let mut removed_tables = Vec::new();
    for (name, table) in &live.tables {
        if desired.schemas.contains(&name.schema) && !desired.tables.contains_key(name) {
            if allow_drops {
                require_supported(name, table)?;
                removed_tables.push(name.quoted());
            } else {
                plan.skipped_drops.push(SkippedDrop::Table {
                    schema: name.schema.clone(),
                    table: name.name.clone(),
                });
            }
        }
    }

    let changes = desired
        .tables
        .iter()
        .map(|(name, table)| {
            TableChanges::new(name, table, live.tables.get(name)).map(|change| (name, change))
        })
        .collect::<Result<BTreeMap<_, _>, Error>>()?;
    let mut rebuild_foreign_keys = Vec::new();
    for (name, table) in &changes {
        for &(existing, wanted) in &table.matched_foreign_keys {
            if table.foreign_key_needs_rebuild(&existing.kind, &changes) {
                rebuild_foreign_keys.push((*name, existing, wanted));
            }
        }
    }

    let statements = &mut plan.statements;
    statements.extend(
        desired
            .schemas
            .difference(&live.schemas)
            .map(|schema| format!("CREATE SCHEMA {}", quote_identifier(schema))),
    );
    // Remove foreign keys before any table, referenced key, or column changes.
    for (name, table) in &changes {
        for constraint in table
            .removed_constraints
            .iter()
            .filter(|c| is_foreign_key(c))
        {
            statements.push(drop_constraint(name, constraint)?);
        }
    }
    for &(name, existing, _) in &rebuild_foreign_keys {
        statements.push(drop_constraint(name, existing)?);
    }
    if !removed_tables.is_empty() {
        // A single DROP lets PostgreSQL remove dependencies between these tables.
        statements.push(format!("DROP TABLE {} RESTRICT", removed_tables.join(", ")));
    }
    for (name, table) in &changes {
        for constraint in table
            .removed_constraints
            .iter()
            .filter(|c| !is_foreign_key(c))
        {
            statements.push(drop_constraint(name, constraint)?);
        }
        for index in &table.removed_indexes {
            statements.push(format!(
                "DROP INDEX {}.{} RESTRICT",
                quote_identifier(&name.schema),
                quote_identifier(&index.name)
            ));
        }
    }

    for (name, table) in &changes {
        table.plan_columns(name, allow_drops, &mut plan)?;
    }

    let statements = &mut plan.statements;
    for (name, table) in &changes {
        statements.extend(
            table
                .added_constraints
                .iter()
                .filter(|c| !is_foreign_key(c))
                .map(|c| add_constraint(name, c, None)),
        );
        statements.extend(
            table
                .added_indexes
                .iter()
                .map(|index| create_index(name, index)),
        );
    }
    for (name, table) in &changes {
        statements.extend(
            table
                .added_constraints
                .iter()
                .filter(|c| is_foreign_key(c))
                .map(|c| add_constraint(name, c, None)),
        );
    }
    for (name, existing, wanted) in rebuild_foreign_keys {
        statements.push(add_constraint(name, wanted, existing.name.as_deref()));
    }

    Ok(plan)
}

struct TableChanges<'a> {
    desired: &'a Table,
    live: Option<&'a Table>,
    changed_types: BTreeSet<&'a str>,
    removed_constraints: Vec<&'a Constraint>,
    added_constraints: Vec<&'a Constraint>,
    matched_foreign_keys: Vec<(&'a Constraint, &'a Constraint)>,
    removed_indexes: Vec<&'a Index>,
    added_indexes: Vec<&'a Index>,
}

impl<'a> TableChanges<'a> {
    fn new(
        name: &QualifiedName,
        desired: &'a Table,
        live: Option<&'a Table>,
    ) -> Result<Self, Error> {
        require_supported(name, desired)?;
        if let Some(live) = live {
            require_supported(name, live)?;
        }

        let existing_constraints = live.map_or(&[][..], |table| table.constraints.as_slice());
        let existing_indexes = live.map_or(&[][..], |table| table.indexes.as_slice());
        let mut change = Self {
            desired,
            live,
            changed_types: BTreeSet::new(),
            removed_constraints: Vec::new(),
            added_constraints: Vec::new(),
            matched_foreign_keys: Vec::new(),
            removed_indexes: existing_indexes
                .iter()
                .filter(|index| !desired.indexes.contains(index))
                .collect(),
            added_indexes: desired
                .indexes
                .iter()
                .filter(|index| !existing_indexes.contains(index))
                .collect(),
        };
        change.diff_constraints(existing_constraints);

        if let Some(live) = live {
            for wanted in &desired.columns {
                let Some(existing) = live
                    .columns
                    .iter()
                    .find(|column| column.name == wanted.name)
                else {
                    continue;
                };
                let type_changed = existing.data_type != wanted.data_type;
                if existing.generation != wanted.generation
                    || (type_changed && existing.generation != Generation::None)
                {
                    return Err(Error::Unsupported(format!(
                        "altering automatic value generation for {}.{}",
                        name.quoted(),
                        quote_identifier(&wanted.name)
                    )));
                }
                if type_changed {
                    change.changed_types.insert(&wanted.name);
                }
            }
        }
        Ok(change)
    }

    fn diff_constraints(&mut self, existing: &'a [Constraint]) {
        let mut matched_existing = vec![false; existing.len()];
        let mut matches = vec![None; self.desired.constraints.len()];

        // Give explicit names first claim on matching live constraints.
        for named in [true, false] {
            for (wanted, found) in self.desired.constraints.iter().zip(&mut matches) {
                if wanted.name.is_some() != named {
                    continue;
                }
                if let Some((index, current)) =
                    existing.iter().enumerate().find(|(index, current)| {
                        !matched_existing[*index]
                            && wanted.kind == current.kind
                            && (!named || wanted.name == current.name)
                    })
                {
                    matched_existing[index] = true;
                    *found = Some(current);
                }
            }
        }

        for (wanted, current) in self.desired.constraints.iter().zip(matches) {
            match current {
                None => self.added_constraints.push(wanted),
                Some(current) if is_foreign_key(wanted) => {
                    self.matched_foreign_keys.push((current, wanted));
                }
                Some(_) => {}
            }
        }
        self.removed_constraints.extend(
            existing
                .iter()
                .zip(matched_existing)
                .filter_map(|(current, matched)| (!matched).then_some(current)),
        );
    }

    fn foreign_key_needs_rebuild(
        &self,
        kind: &ConstraintKind,
        changes: &BTreeMap<&QualifiedName, Self>,
    ) -> bool {
        let ConstraintKind::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            ..
        } = kind
        else {
            return false;
        };
        columns
            .iter()
            .any(|column| self.changed_types.contains(column.as_str()))
            || changes.get(referenced_table).is_some_and(|target| {
                referenced_columns
                    .iter()
                    .any(|column| target.changed_types.contains(column.as_str()))
                    || target
                        .removed_constraints
                        .iter()
                        .any(|constraint| match &constraint.kind {
                            ConstraintKind::PrimaryKey(columns)
                            | ConstraintKind::Unique(columns) => same_key_columns(
                                referenced_columns,
                                columns.iter().map(String::as_str),
                            ),
                            ConstraintKind::ForeignKey { .. } => false,
                        })
                    || target.removed_indexes.iter().any(|index| {
                        index.unique
                            && same_key_columns(
                                referenced_columns,
                                index.columns.iter().map(|column| column.name.as_str()),
                            )
                    })
            })
    }

    fn plan_columns(
        &self,
        name: &QualifiedName,
        allow_drops: bool,
        plan: &mut Plan,
    ) -> Result<(), Error> {
        let table = name.quoted();
        let Some(live) = self.live else {
            let definitions = self
                .desired
                .columns
                .iter()
                .map(column_definition)
                .collect::<Result<Vec<_>, _>>()?
                .join(", ");
            plan.statements
                .push(format!("CREATE TABLE {table} ({definitions})"));
            return Ok(());
        };
        for wanted in &self.desired.columns {
            match live
                .columns
                .iter()
                .find(|column| column.name == wanted.name)
            {
                Some(existing) => alter_column(&table, existing, wanted, &mut plan.statements),
                None => plan.statements.push(format!(
                    "ALTER TABLE {table} ADD COLUMN {}",
                    column_definition(wanted)?
                )),
            }
        }
        for existing in &live.columns {
            if self
                .desired
                .columns
                .iter()
                .any(|column| column.name == existing.name)
            {
                continue;
            }
            if allow_drops {
                plan.statements.push(format!(
                    "ALTER TABLE {table} DROP COLUMN {} RESTRICT",
                    quote_identifier(&existing.name)
                ));
            } else {
                plan.skipped_drops.push(SkippedDrop::Column {
                    schema: name.schema.clone(),
                    table: name.name.clone(),
                    column: existing.name.clone(),
                });
            }
        }
        Ok(())
    }
}

fn require_supported(name: &QualifiedName, table: &Table) -> Result<(), Error> {
    if table.unsupported.is_empty() {
        return Ok(());
    }
    Err(Error::Unsupported(format!(
        "table {} has {}",
        name.quoted(),
        table.unsupported.join(", ")
    )))
}

fn same_key_columns<'a>(
    expected: &[String],
    mut candidate: impl ExactSizeIterator<Item = &'a str>,
) -> bool {
    candidate.len() == expected.len()
        && candidate.all(|column| expected.iter().any(|name| name == column))
}

fn column_definition(column: &Column) -> Result<String, Error> {
    let (data_type, generation) = match column.generation {
        Generation::None => (column.data_type.as_str(), ""),
        Generation::Serial => (
            match column.data_type.as_str() {
                "smallint" => "smallserial",
                "integer" => "serial",
                "bigint" => "bigserial",
                other => {
                    return Err(Error::InvalidSchema(format!(
                        "serial column uses type {other}"
                    )));
                }
            },
            "",
        ),
        Generation::IdentityAlways => (&*column.data_type, " GENERATED ALWAYS AS IDENTITY"),
        Generation::IdentityByDefault => (&*column.data_type, " GENERATED BY DEFAULT AS IDENTITY"),
    };
    let mut definition = format!("{} {data_type}{generation}", quote_identifier(&column.name));
    if let Some(default) = &column.default {
        definition.push_str(" DEFAULT ");
        definition.push_str(default);
    }
    if !column.nullable && column.generation == Generation::None {
        definition.push_str(" NOT NULL");
    }
    Ok(definition)
}

fn alter_column(table: &str, existing: &Column, wanted: &Column, statements: &mut Vec<String>) {
    if existing == wanted {
        return;
    }
    let head = format!(
        "ALTER TABLE {table} ALTER COLUMN {}",
        quote_identifier(&wanted.name)
    );
    let type_changed = existing.data_type != wanted.data_type;
    if type_changed && existing.default.is_some() {
        statements.push(format!("{head} DROP DEFAULT"));
    }
    if type_changed {
        statements.push(format!("{head} TYPE {}", wanted.data_type));
    }
    match &wanted.default {
        Some(default) if type_changed || existing.default != wanted.default => {
            statements.push(format!("{head} SET DEFAULT {default}"));
        }
        None if !type_changed && existing.default.is_some() => {
            statements.push(format!("{head} DROP DEFAULT"));
        }
        _ => {}
    }
    if existing.nullable != wanted.nullable {
        let action = if wanted.nullable { "DROP" } else { "SET" };
        statements.push(format!("{head} {action} NOT NULL"));
    }
}

fn is_foreign_key(constraint: &Constraint) -> bool {
    matches!(constraint.kind, ConstraintKind::ForeignKey { .. })
}

fn drop_constraint(table: &QualifiedName, constraint: &Constraint) -> Result<String, Error> {
    let name = constraint.name.as_deref().ok_or_else(|| {
        Error::Unsupported(format!(
            "table {} has an unnamed live constraint",
            table.quoted()
        ))
    })?;
    Ok(format!(
        "ALTER TABLE {} DROP CONSTRAINT {} RESTRICT",
        table.quoted(),
        quote_identifier(name)
    ))
}

fn add_constraint(
    table: &QualifiedName,
    constraint: &Constraint,
    restored_name: Option<&str>,
) -> String {
    let mut statement = format!("ALTER TABLE {} ADD ", table.quoted());
    if let Some(name) = constraint.name.as_deref().or(restored_name) {
        statement.push_str("CONSTRAINT ");
        statement.push_str(&quote_identifier(name));
        statement.push(' ');
    }
    match &constraint.kind {
        ConstraintKind::PrimaryKey(columns) => {
            statement.push_str(&format!("PRIMARY KEY ({})", column_list(columns)));
        }
        ConstraintKind::Unique(columns) => {
            statement.push_str(&format!("UNIQUE ({})", column_list(columns)));
        }
        ConstraintKind::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            on_update,
            on_delete,
        } => {
            statement.push_str(&format!(
                "FOREIGN KEY ({}) REFERENCES {} ({})",
                column_list(columns),
                referenced_table.quoted(),
                column_list(referenced_columns)
            ));
            append_foreign_key_action(&mut statement, " ON UPDATE ", *on_update);
            append_foreign_key_action(&mut statement, " ON DELETE ", *on_delete);
        }
    }
    statement
}

fn column_list(columns: &[String]) -> String {
    columns
        .iter()
        .map(|name| quote_identifier(name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn append_foreign_key_action(sql: &mut String, clause: &str, action: ForeignKeyAction) {
    let action = match action {
        ForeignKeyAction::NoAction => return,
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    };
    sql.push_str(clause);
    sql.push_str(action);
}

fn create_index(table: &QualifiedName, index: &Index) -> String {
    let unique = if index.unique { "UNIQUE " } else { "" };
    let columns = index
        .columns
        .iter()
        .map(|column| {
            let name = quote_identifier(&column.name);
            let direction = if column.descending { "DESC" } else { "ASC" };
            let nulls = if column.nulls_first { "FIRST" } else { "LAST" };
            format!("{name} {direction} NULLS {nulls}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {unique}INDEX {} ON {} ({columns})",
        quote_identifier(&index.name),
        table.quoted()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linked_schema(
        primary_key: &str,
        foreign_key: Option<&str>,
        data_type: &str,
        default: Option<&str>,
    ) -> Schema {
        let qualified = |name: &str| QualifiedName {
            schema: "app".into(),
            name: name.into(),
        };
        let column = |name: &str, nullable, default: Option<&str>| Column {
            name: name.into(),
            data_type: data_type.into(),
            nullable,
            default: default.map(String::from),
            generation: Generation::None,
        };
        let parent = qualified("parent");
        let child_table = Table {
            columns: vec![column("parent_id", true, None)],
            constraints: vec![Constraint {
                name: foreign_key.map(String::from),
                kind: ConstraintKind::ForeignKey {
                    columns: vec!["parent_id".into()],
                    referenced_table: parent.clone(),
                    referenced_columns: vec!["id".into()],
                    on_update: ForeignKeyAction::NoAction,
                    on_delete: ForeignKeyAction::Cascade,
                },
            }],
            ..Table::default()
        };
        let parent_table = Table {
            columns: vec![column("id", false, default)],
            constraints: vec![Constraint {
                name: Some(primary_key.into()),
                kind: ConstraintKind::PrimaryKey(vec!["id".into()]),
            }],
            ..Table::default()
        };
        Schema {
            schemas: ["app".into()].into(),
            tables: [(parent, parent_table), (qualified("child"), child_table)].into(),
        }
    }

    #[test]
    fn rebuilds_a_matching_foreign_key_when_its_backing_key_changes() {
        let live = linked_schema("old_key", Some("child_parent"), "integer", None);
        let desired = linked_schema("new_key", None, "integer", None);

        assert_eq!(
            plan(&desired, &live, false).unwrap().statements,
            [
                r#"ALTER TABLE "app"."child" DROP CONSTRAINT "child_parent" RESTRICT"#,
                r#"ALTER TABLE "app"."parent" DROP CONSTRAINT "old_key" RESTRICT"#,
                r#"ALTER TABLE "app"."parent" ADD CONSTRAINT "new_key" PRIMARY KEY ("id")"#,
                r#"ALTER TABLE "app"."child" ADD CONSTRAINT "child_parent" FOREIGN KEY ("parent_id") REFERENCES "app"."parent" ("id") ON DELETE CASCADE"#,
            ],
        );
    }

    #[test]
    fn changes_both_foreign_key_column_types_between_drop_and_add() {
        let live = linked_schema("pkey", Some("child_parent"), "integer", Some("1"));
        let desired = linked_schema("pkey", None, "bigint", Some("2"));

        assert_eq!(
            plan(&desired, &live, false).unwrap().statements,
            [
                r#"ALTER TABLE "app"."child" DROP CONSTRAINT "child_parent" RESTRICT"#,
                r#"ALTER TABLE "app"."child" ALTER COLUMN "parent_id" TYPE bigint"#,
                r#"ALTER TABLE "app"."parent" ALTER COLUMN "id" DROP DEFAULT"#,
                r#"ALTER TABLE "app"."parent" ALTER COLUMN "id" TYPE bigint"#,
                r#"ALTER TABLE "app"."parent" ALTER COLUMN "id" SET DEFAULT 2"#,
                r#"ALTER TABLE "app"."child" ADD CONSTRAINT "child_parent" FOREIGN KEY ("parent_id") REFERENCES "app"."parent" ("id") ON DELETE CASCADE"#,
            ],
        );
    }
}
