use mysql::{Conn, Row, prelude::Queryable};

use crate::Error;

use super::{
    database_error,
    native::programs::{Kind, Program},
    session::Session,
    sql::quote_identifier,
    with_progress,
};

pub(super) fn apply(
    connection: &mut Conn,
    session: &Session,
    programs: &[Program],
    mut completed: usize,
) -> Result<usize, Error> {
    let ordered = programs
        .iter()
        .filter(|program| program.kind != Kind::Trigger)
        .chain(
            programs
                .iter()
                .filter(|program| program.kind == Kind::Trigger),
        );
    for program in ordered {
        if let Some(statement) =
            plan(connection, session, program).map_err(|error| with_progress(error, completed))?
        {
            connection
                .exec_drop(&statement, ())
                .map_err(|error| with_progress(database_error(&statement, error), completed))?;
            completed += 1;
            if plan(connection, session, program)
                .map_err(|error| with_progress(error, completed))?
                .is_some()
            {
                return Err(with_progress(
                    Error::Unsupported(format!(
                        "MariaDB {} {} did not converge",
                        program.kind.keyword(),
                        program.qualified(&session.database)
                    )),
                    completed,
                ));
            }
        }
    }
    Ok(completed)
}

fn plan(
    connection: &mut Conn,
    session: &Session,
    program: &Program,
) -> Result<Option<String>, Error> {
    let live = inspect(connection, session, program)?;
    let current_user = if program.uses_current_definer() {
        let user: String = connection
            .query_first("SELECT CURRENT_USER()")
            .map_err(|error| database_error("read MariaDB routine definer", error))?
            .ok_or_else(|| {
                Error::Unsupported("MariaDB did not return the current definer".into())
            })?;
        let (account, host) = user.rsplit_once('@').ok_or_else(|| {
            Error::Unsupported("MariaDB returned an unrecognized routine definer".into())
        })?;
        Some(format!(
            "{}@{}",
            quote_identifier(account),
            quote_identifier(host)
        ))
    } else {
        None
    };
    let order = if let Some(trigger) = program.trigger() {
        trigger_order(connection, session, trigger)?
    } else {
        Vec::new()
    };
    if let Some(live) = &live
        && program.matches(live, current_user.as_deref())
        && position_matches(program, &order)
    {
        return Ok(None);
    }
    let position = program
        .position
        .as_ref()
        .map(|(follows, name)| (*follows, name.as_str()))
        .or_else(|| existing_position(program, &order));
    Ok(Some(program.create(
        &session.database,
        live.as_ref(),
        position,
    )))
}

fn inspect(
    connection: &mut Conn,
    session: &Session,
    program: &Program,
) -> Result<Option<Program>, Error> {
    let statement = format!(
        "SHOW CREATE {} {}",
        program.kind.keyword(),
        program.qualified(&session.database)
    );
    let row = match connection.query_first::<Row, _>(&statement) {
        Ok(row) => row,
        Err(mysql::Error::MySqlError(error)) if matches!(error.code, 1305 | 1360) => None,
        Err(error) => return Err(database_error(&statement, error)),
    };
    row.map(|row| {
        let definition = row.get::<String, _>(2).ok_or_else(|| {
            Error::Unsupported(format!(
                "MariaDB did not expose a definition for {}",
                program.qualified(&session.database)
            ))
        })?;
        let no_backslash_escapes = row.get::<String, _>(1).is_some_and(|mode| {
            mode.split(',')
                .any(|setting| setting == "NO_BACKSLASH_ESCAPES")
        });
        Program::from_catalog(
            &definition,
            &session.database,
            session.case_insensitive,
            !no_backslash_escapes,
        )
    })
    .transpose()
}

fn trigger_order(
    connection: &mut Conn,
    session: &Session,
    (table, timing, event): (&str, &str, &str),
) -> Result<Vec<String>, Error> {
    connection
        .exec_map(
            "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS
          WHERE BINARY TRIGGER_SCHEMA = BINARY ? AND BINARY EVENT_OBJECT_TABLE = BINARY ?
            AND ACTION_TIMING = ? AND EVENT_MANIPULATION = ?
          ORDER BY ACTION_ORDER",
            (&session.database, table, timing, event),
            |name| name,
        )
        .map_err(|error| database_error("inspect MariaDB trigger order", error))
}

fn position_matches(program: &Program, order: &[String]) -> bool {
    let Some((follows, target)) = &program.position else {
        return true;
    };
    let position = |name| order.iter().position(|trigger| trigger == name);
    position(&program.name)
        .zip(position(target))
        .is_some_and(|(current, target)| {
            if *follows {
                current > target
            } else {
                current < target
            }
        })
}

fn existing_position<'a>(program: &Program, order: &'a [String]) -> Option<(bool, &'a str)> {
    let index = order.iter().position(|name| name == &program.name)?;
    if index > 0 {
        Some((true, &order[index - 1]))
    } else {
        order.get(index + 1).map(|next| (false, next.as_str()))
    }
}
