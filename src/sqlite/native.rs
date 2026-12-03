use std::{
    borrow::Cow,
    iter::{self, Peekable},
};

use rusqlite::{
    Batch, Connection, ErrorCode,
    fallible_iterator::FallibleIterator,
    hooks::{AuthAction, AuthContext, Authorization},
};

use crate::Error;

use super::sql::qualified;

enum Kind {
    Table,
    Index,
    Trigger,
}

pub(crate) fn load(scratch: &mut Connection, sql: &str) -> Result<(), Error> {
    if sql.contains('\0') {
        return Err(Error::InvalidSchema("SQL contains a NUL byte".into()));
    }

    let mut tables = Vec::new();
    let mut indexes = Vec::new();
    let mut triggers = Vec::new();
    let mut start = 0;
    let mut trigger = false;
    let mut previous = "";
    let mut before_previous = "";
    let mut statement_tokens = 0;
    for token in tokens(sql).chain(iter::once(&sql[sql.len()..])) {
        if statement_tokens == 1 && token.eq_ignore_ascii_case("TRIGGER") {
            trigger = previous.eq_ignore_ascii_case("CREATE");
        }
        let end_of_trigger = before_previous == ";" && previous.eq_ignore_ascii_case("END");
        if !token.is_empty() && (token != ";" || (trigger && !end_of_trigger)) {
            before_previous = previous;
            previous = token;
            statement_tokens += 1;
            continue;
        }
        let end = offset_in(sql, token);
        if let Some((kind, declaration)) = declaration(&sql[start..end])? {
            match kind {
                Kind::Table => tables.push(declaration),
                Kind::Index => indexes.push(declaration),
                Kind::Trigger => triggers.push(declaration),
            }
        }
        start = end + 1;
        statement_tokens = 0;
        trigger = false;
        previous = "";
        before_previous = "";
    }

    scratch
        .authorizer(Some(|context: AuthContext<'_>| authorize(context, false)))
        .map_err(declaration_error)?;
    let result = tables
        .into_iter()
        .chain(indexes)
        .try_for_each(|sql| execute_declaration(scratch, &sql))
        .and_then(|()| {
            scratch
                .authorizer(Some(|context: AuthContext<'_>| authorize(context, true)))
                .map_err(declaration_error)?;
            validate_defaults(scratch)
        })
        .and_then(|()| {
            scratch
                .authorizer(Some(|context: AuthContext<'_>| authorize(context, false)))
                .map_err(declaration_error)?;
            triggers
                .into_iter()
                .try_for_each(|sql| execute_declaration(scratch, &sql))
        });
    let cleared = scratch
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .map_err(declaration_error);
    result.and(cleared)
}

fn validate_defaults(scratch: &Connection) -> Result<(), Error> {
    let mut tables = scratch
        .prepare(
            "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
        )
        .map_err(declaration_error)?;
    let names = tables
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(declaration_error)?;
    for name in names {
        let table = name.map_err(declaration_error)?;
        // SQLite resolves functions in DEFAULT expressions when compiling an insert.
        scratch
            .prepare(&format!(
                "EXPLAIN INSERT INTO {} DEFAULT VALUES",
                qualified(&table)
            ))
            .map_err(|source| {
                Error::InvalidSchema(format!("SQLite defaults for table {table}: {source}"))
            })?;
    }
    Ok(())
}

fn execute_declaration(scratch: &Connection, sql: &str) -> Result<(), Error> {
    let mut batch = Batch::new(scratch, sql);
    let Some(mut statement) = batch.next().map_err(declaration_error)? else {
        return Err(Error::InvalidSchema("missing SQLite declaration".into()));
    };
    if batch.next().map_err(declaration_error)?.is_some() {
        return Err(unsupported_declaration());
    }
    statement.execute([]).map(|_| ()).map_err(declaration_error)
}

fn declaration_error(source: rusqlite::Error) -> Error {
    match source.sqlite_error_code() {
        Some(ErrorCode::AuthorizationForStatementDenied) => unsupported_declaration(),
        _ => Error::InvalidSchema(format!("SQLite declaration: {source}")),
    }
}

fn declaration(sql: &str) -> Result<Option<(Kind, Cow<'_, str>)>, Error> {
    let mut tokens = tokens(sql).peekable();
    if tokens.peek().is_none() {
        return Ok(None);
    }
    if !consume(&mut tokens, "CREATE") {
        return Err(unsupported_declaration());
    }

    let kind = if consume(&mut tokens, "TABLE") {
        Kind::Table
    } else if consume(&mut tokens, "TRIGGER") {
        Kind::Trigger
    } else {
        consume(&mut tokens, "UNIQUE");
        if !consume(&mut tokens, "INDEX") {
            return Err(unsupported_declaration());
        }
        Kind::Index
    };

    let statement = omit_if_not_exists(sql, &mut tokens)?;
    validate_object_name(&mut tokens)?;
    if matches!(kind, Kind::Table) && !consume(&mut tokens, "(") {
        return Err(Error::Unsupported(
            "SQLite CREATE TABLE requires an ordinary parenthesized column list".into(),
        ));
    }

    Ok(Some((kind, statement)))
}

fn omit_if_not_exists<'a>(
    sql: &'a str,
    tokens: &mut Peekable<impl Iterator<Item = &'a str>>,
) -> Result<Cow<'a, str>, Error> {
    let Some(first) = tokens.next_if(|token| token.eq_ignore_ascii_case("IF")) else {
        return Ok(Cow::Borrowed(sql));
    };
    if !consume(tokens, "NOT") {
        return Err(Error::InvalidSchema("expected IF NOT EXISTS".into()));
    }
    let Some(last) = tokens.next_if(|token| token.eq_ignore_ascii_case("EXISTS")) else {
        return Err(Error::InvalidSchema("expected IF NOT EXISTS".into()));
    };

    // Normalize this modifier so SQLite reports duplicate declarations.
    let start = offset_in(sql, first);
    let end = offset_in(sql, last) + last.len();
    let mut statement = String::with_capacity(sql.len() - (end - start));
    statement.push_str(&sql[..start]);
    statement.push_str(&sql[end..]);
    Ok(Cow::Owned(statement))
}

fn validate_object_name<'a>(
    tokens: &mut Peekable<impl Iterator<Item = &'a str>>,
) -> Result<(), Error> {
    let name = tokens
        .next()
        .ok_or_else(|| Error::InvalidSchema("missing SQLite object name".into()))?;
    if consume(tokens, ".") {
        let schema = match name.as_bytes() {
            [b'[', .., b']'] | [b'"', .., b'"'] | [b'`', .., b'`'] | [b'\'', .., b'\''] => {
                &name[1..name.len() - 1]
            }
            _ => name,
        };
        if !schema.eq_ignore_ascii_case("main") {
            return Err(Error::Unsupported(
                "SQLite declarations must use the main schema".into(),
            ));
        }
        tokens
            .next()
            .ok_or_else(|| Error::InvalidSchema("missing SQLite object name".into()))?;
    }
    Ok(())
}

fn unsupported_declaration() -> Error {
    Error::Unsupported(
        "SQLite schema accepts CREATE TABLE, CREATE INDEX, and CREATE TRIGGER declarations".into(),
    )
}

fn consume<'a>(tokens: &mut Peekable<impl Iterator<Item = &'a str>>, expected: &str) -> bool {
    tokens
        .next_if(|token| token.eq_ignore_ascii_case(expected))
        .is_some()
}

fn authorize(context: AuthContext<'_>, preparing_defaults: bool) -> Authorization {
    if context.accessor.is_some() {
        return Authorization::Deny;
    }
    // SQLite writes sqlite_master entries during CREATE and populates new indexes.
    let allowed = match context.action {
        AuthAction::CreateTable { .. }
        | AuthAction::CreateIndex { .. }
        | AuthAction::CreateTrigger { .. }
        | AuthAction::Read { .. }
        | AuthAction::Reindex { .. }
        | AuthAction::Insert {
            table_name: "sqlite_master",
        }
        | AuthAction::Update {
            table_name: "sqlite_master",
            ..
        } => context.database_name == Some("main"),
        AuthAction::Insert { .. } if preparing_defaults => context.database_name == Some("main"),
        AuthAction::Select => preparing_defaults,
        AuthAction::Function { function_name } => {
            !function_name.eq_ignore_ascii_case("load_extension")
        }
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

pub(super) fn tokens(mut sql: &str) -> impl Iterator<Item = &str> {
    // Leave SQL grammar validation to SQLite. These tokens locate declaration
    // boundaries and let catalog consumers retain the exact source text.
    iter::from_fn(move || {
        sql = skip_trivia(sql);
        let first = sql.chars().next()?;
        let end = match first {
            '\'' | '"' | '`' => quoted_end(sql, first),
            '[' => sql.find(']').map_or(sql.len(), |end| end + 1),
            _ if identifier_char(first) => sql.find(|c| !identifier_char(c)).unwrap_or(sql.len()),
            _ => first.len_utf8(),
        };
        let (token, rest) = sql.split_at(end);
        sql = rest;
        Some(token)
    })
}

fn offset_in(source: &str, token: &str) -> usize {
    token.as_ptr().addr() - source.as_ptr().addr()
}

fn skip_trivia(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start_matches([' ', '\t', '\n', '\r', '\x0c', '\u{feff}']);
        if let Some(comment) = sql.strip_prefix("--") {
            sql = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = sql.strip_prefix("/*").filter(|rest| !rest.is_empty()) {
            sql = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            return sql;
        }
    }
}

fn quoted_end(sql: &str, quote: char) -> usize {
    let mut offset = 1;
    while let Some(next) = sql[offset..].find(quote) {
        offset += next + 1;
        if !sql[offset..].starts_with(quote) {
            return offset;
        }
        offset += 1;
    }
    sql.len()
}

fn identifier_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$') || !c.is_ascii()
}
