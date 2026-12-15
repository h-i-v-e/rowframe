use std::collections::{BTreeMap, BTreeSet};

use ::postgres::{Transaction, error::SqlState};

use crate::postgres::{database_error, sql::quote_identifier};
use crate::{Error, model::Schema};

use super::{
    Objects, Routine, Trigger,
    normalize::{same_routine, same_trigger},
    privileges::RoutineMetadata,
    qualified,
};

struct LiveRoutine {
    oid: u32,
    kind: String,
    definition: String,
}

struct LiveTrigger {
    routine: u32,
    definition: String,
    enabled: String,
    comment: Option<String>,
}

pub(in crate::postgres) struct Reconciliation<'a> {
    desired: &'a Objects,
    detached: BTreeMap<usize, LiveTrigger>,
}

impl<'a> Reconciliation<'a> {
    pub fn new(desired: &'a Objects) -> Self {
        Self {
            desired,
            detached: BTreeMap::new(),
        }
    }

    pub fn detach_for_table_changes(
        &mut self,
        tx: &mut Transaction<'_>,
        desired: &Schema,
        live: &Schema,
        allow_drops: bool,
    ) -> Result<usize, Error> {
        self.detach(tx, |trigger, _| {
            let Some((desired, live)) = desired
                .tables
                .get(&trigger.table)
                .zip(live.tables.get(&trigger.table))
            else {
                return false;
            };
            live.columns.iter().any(|column| {
                desired
                    .columns
                    .iter()
                    .find(|wanted| column.name == wanted.name)
                    .map_or(allow_drops, |wanted| column.data_type != wanted.data_type)
            })
        })
    }

    fn detach(
        &mut self,
        tx: &mut Transaction<'_>,
        predicate: impl Fn(&Trigger, &LiveTrigger) -> bool,
    ) -> Result<usize, Error> {
        let mut count = 0;
        for (index, trigger) in self.desired.triggers.iter().enumerate() {
            if self.detached.contains_key(&index) {
                continue;
            }
            if let Some(live) = inspect_trigger(tx, trigger)?
                && predicate(trigger, &live)
            {
                execute(tx, &trigger.drop_sql())?;
                self.detached.insert(index, live);
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn apply(&mut self, tx: &mut Transaction<'_>) -> Result<usize, Error> {
        let mut count = 0;
        let mut resolved = BTreeSet::new();
        for routine in &self.desired.routines {
            execute(
                tx,
                &format!(
                    "SET LOCAL search_path = pg_catalog, {}, pg_temp",
                    quote_identifier(&routine.name.schema)
                ),
            )?;
            let live = inspect_routine(tx, routine)?;
            if live
                .as_ref()
                .is_some_and(|live| resolved.contains(&live.oid))
            {
                return Err(Error::InvalidSchema(format!(
                    "duplicate PostgreSQL routine {}",
                    routine.identity()
                )));
            }
            let (changes, oid) = self.apply_routine(tx, routine, live)?;
            count += changes;
            resolved.insert(oid);
        }
        if !self.desired.routines.is_empty() {
            execute(tx, "SET LOCAL search_path = pg_catalog, pg_temp")?;
        }
        for (index, trigger) in self.desired.triggers.iter().enumerate() {
            count += apply_trigger(tx, trigger, self.detached.remove(&index))?;
        }
        Ok(count)
    }

    fn apply_routine(
        &mut self,
        tx: &mut Transaction<'_>,
        routine: &Routine,
        live: Option<LiveRoutine>,
    ) -> Result<(usize, u32), Error> {
        let Some(live) = live else {
            execute(tx, &routine.create(false))?;
            return Ok((1, require_routine(tx, routine)?.oid));
        };
        if live.kind != routine.keyword {
            return Err(Error::Unsupported(format!(
                "{} already exists as a PostgreSQL {}",
                routine.identity(),
                live.kind
            )));
        }
        let replacement = routine.create(true);
        if same_routine(&live.definition, &replacement) {
            return Ok((0, live.oid));
        }
        let operation = "reconcile PostgreSQL routine";
        let mut change = tx
            .savepoint("schema_conform_routine")
            .map_err(|error| database_error(operation, error))?;
        match execute_one(&mut change, &replacement) {
            Ok(()) => {
                let updated = require_routine(&mut change, routine)?;
                if updated.definition == live.definition {
                    change
                        .rollback()
                        .map_err(|error| database_error(operation, error))?;
                    return Ok((0, live.oid));
                }
                change
                    .commit()
                    .map_err(|error| database_error(operation, error))?;
                Ok((1, updated.oid))
            }
            Err(error) if error.code() == Some(&SqlState::INVALID_FUNCTION_DEFINITION) => {
                change
                    .rollback()
                    .map_err(|error| database_error(operation, error))?;
                let detached = self.detach(tx, |_, trigger| trigger.routine == live.oid)?;
                let metadata = RoutineMetadata::read(tx, live.oid)?;
                execute(
                    tx,
                    &format!("DROP {} {} RESTRICT", routine.keyword, routine.identity()),
                )?;
                execute(tx, &routine.create(false))?;
                let oid = require_routine(tx, routine)?.oid;
                Ok((detached + 2 + metadata.restore(tx, routine, oid)?, oid))
            }
            Err(error) => Err(database_error(&replacement, error)),
        }
    }
}

fn require_routine(tx: &mut Transaction<'_>, routine: &Routine) -> Result<LiveRoutine, Error> {
    inspect_routine(tx, routine)?.ok_or_else(|| {
        Error::InvalidSchema(format!(
            "could not resolve PostgreSQL routine {}",
            routine.identity()
        ))
    })
}

fn inspect_routine(
    tx: &mut Transaction<'_>,
    routine: &Routine,
) -> Result<Option<LiveRoutine>, Error> {
    let operation = "inspect PostgreSQL routine";
    tx.query_opt(
        "SELECT oid, CASE prokind WHEN 'f' THEN 'FUNCTION' WHEN 'p' THEN 'PROCEDURE'
                   ELSE 'unsupported routine' END,
                CASE WHEN prokind IN ('f', 'p') THEN pg_catalog.pg_get_functiondef(oid) ELSE '' END
           FROM pg_catalog.pg_proc
          WHERE oid = pg_catalog.to_regprocedure($1)",
        &[&routine.identity()],
    )
    .and_then(|row| {
        row.map(|row| {
            Ok(LiveRoutine {
                oid: row.try_get(0)?,
                kind: row.try_get(1)?,
                definition: row.try_get(2)?,
            })
        })
        .transpose()
    })
    .map_err(|error| database_error(operation, error))
}

fn inspect_trigger(
    tx: &mut Transaction<'_>,
    trigger: &Trigger,
) -> Result<Option<LiveTrigger>, Error> {
    let operation = "inspect PostgreSQL trigger";
    tx.query_opt(
        "SELECT tgfoid, pg_catalog.pg_get_triggerdef(oid), tgenabled::text,
                pg_catalog.obj_description(oid, 'pg_trigger')
           FROM pg_catalog.pg_trigger
          WHERE tgrelid = pg_catalog.to_regclass($1) AND tgname = $2::text
            AND NOT tgisinternal",
        &[&qualified(&trigger.table), &trigger.name],
    )
    .and_then(|row| {
        row.map(|row| {
            Ok(LiveTrigger {
                routine: row.try_get(0)?,
                definition: row.try_get(1)?,
                enabled: row.try_get(2)?,
                comment: row.try_get(3)?,
            })
        })
        .transpose()
    })
    .map_err(|error| database_error(operation, error))
}

fn apply_trigger(
    tx: &mut Transaction<'_>,
    trigger: &Trigger,
    detached: Option<LiveTrigger>,
) -> Result<usize, Error> {
    if let Some(live) = detached {
        execute(tx, &trigger.create)?;
        return Ok(1 + restore_trigger(tx, trigger, &live)?);
    }
    let Some(live) = inspect_trigger(tx, trigger)? else {
        execute(tx, &trigger.create)?;
        return Ok(1);
    };
    if same_trigger(&live.definition, &trigger.create) {
        return Ok(0);
    }
    let operation = "reconcile PostgreSQL trigger";
    let mut change = tx
        .savepoint("schema_conform_trigger")
        .map_err(|error| database_error(operation, error))?;
    execute(&mut change, &trigger.drop_sql())?;
    execute(&mut change, &trigger.create)?;
    let updated = inspect_trigger(&mut change, trigger)?.ok_or_else(|| {
        Error::InvalidSchema(format!("could not resolve trigger {:?}", trigger.name))
    })?;
    if updated.definition == live.definition {
        change
            .rollback()
            .map_err(|error| database_error(operation, error))?;
        return Ok(0);
    }
    let restored = restore_trigger(&mut change, trigger, &live)?;
    change
        .commit()
        .map_err(|error| database_error(operation, error))?;
    Ok(2 + restored)
}

fn restore_trigger(
    tx: &mut Transaction<'_>,
    trigger: &Trigger,
    live: &LiveTrigger,
) -> Result<usize, Error> {
    let mut count = 0;
    let name = quote_identifier(&trigger.name);
    let table = qualified(&trigger.table);
    if let Some(action) = match live.enabled.as_str() {
        "D" => Some("DISABLE"),
        "R" => Some("ENABLE REPLICA"),
        "A" => Some("ENABLE ALWAYS"),
        _ => None,
    } {
        execute(tx, &format!("ALTER TABLE {table} {action} TRIGGER {name}"))?;
        count += 1;
    }
    if let Some(comment) = &live.comment {
        let literal = comment.replace('\'', "''");
        execute(
            tx,
            &format!("COMMENT ON TRIGGER {name} ON {table} IS '{literal}'"),
        )?;
        count += 1;
    }
    Ok(count)
}

pub(super) fn execute(tx: &mut Transaction<'_>, statement: &str) -> Result<(), Error> {
    execute_one(tx, statement).map_err(|error| database_error(statement, error))
}

fn execute_one(tx: &mut Transaction<'_>, statement: &str) -> Result<(), ::postgres::Error> {
    tx.execute(statement, &[]).map(|_| ())
}

impl Trigger {
    fn drop_sql(&self) -> String {
        format!(
            "DROP TRIGGER {} ON {} RESTRICT",
            quote_identifier(&self.name),
            qualified(&self.table)
        )
    }
}
