use postgres::{Transaction, types::Type};
use sha2::{Digest, Sha256};

use crate::Error;
use crate::postgres::{adapter::TRANSACTION_SETTINGS, database_error};

/// A versioned PostgreSQL migration that accompanies declarative reconciliation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MigrationException<'a> {
    /// A positive version unique to the manifest, listed in increasing order.
    pub version: i64,
    /// When to run the exception relative to reconciliation.
    pub phase: ExceptionPhase,
    /// Whether the exception also applies to a fresh installation.
    pub scope: ExceptionScope,
    /// The SQL to execute before checking the postcondition, if any.
    pub action: ExceptionAction<'a>,
    /// A SELECT that returns exactly one row containing one non-null true boolean.
    pub check: &'a str,
}

/// Where an exception runs within the migration transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExceptionPhase {
    /// Before the declarative migration, for changes to the existing layout.
    BeforeReconcile,
    /// After expansion and before contracting the existing layout.
    AfterExpand,
    /// After all declarative reconciliation.
    AfterReconcile,
}

/// Which databases receive an exception.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExceptionScope {
    /// Run on an existing installation.
    UpgradeOnly,
    /// Run on both fresh and existing installations.
    AllInstalls,
}

/// What the exception does before verifying its postcondition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExceptionAction<'a> {
    /// Trusted PostgreSQL maintenance SQL. The migrator owns the transaction.
    /// Use dollar quoting for routine bodies containing semicolons.
    Sql(&'a str),
    /// Verify the postcondition without an action.
    VerifyOnly,
}

pub(super) fn validate(manifest: &[MigrationException<'_>]) -> Result<(), Error> {
    let mut previous_version = 0;
    for script in manifest {
        if script.version <= previous_version {
            return Err(invalid(
                script,
                "versions must be positive and strictly increasing",
            ));
        }
        previous_version = script.version;
        if let ExceptionAction::Sql(sql) = script.action {
            validate_action(sql).map_err(|reason| invalid(script, reason))?;
        }
        check_select(script.check).map_err(|reason| invalid(script, reason))?;
    }
    Ok(())
}

pub(super) fn checksum(script: &MigrationException<'_>) -> [u8; 32] {
    let phase = match script.phase {
        ExceptionPhase::BeforeReconcile => 0,
        ExceptionPhase::AfterExpand => 1,
        ExceptionPhase::AfterReconcile => 2,
    };
    let scope = match script.scope {
        ExceptionScope::UpgradeOnly => 0,
        ExceptionScope::AllInstalls => 1,
    };
    let mut hash = Sha256::new();
    hash.update(b"schema_conform/PostgreSQL migration exception/v1");
    hash.update(script.version.to_be_bytes());
    hash.update([phase, scope]);
    match script.action {
        ExceptionAction::Sql(sql) => {
            hash.update([1]);
            hash_field(&mut hash, sql);
        }
        ExceptionAction::VerifyOnly => hash.update([0]),
    }
    hash_field(&mut hash, script.check);
    hash.finalize().into()
}

fn hash_field(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value.as_bytes());
}

pub(super) fn run(tx: &mut Transaction<'_>, script: &MigrationException<'_>) -> Result<(), Error> {
    if let ExceptionAction::Sql(sql) = script.action {
        tx.batch_execute(sql).map_err(|source| {
            database_error(
                &format!("run PostgreSQL migration exception {}", script.version),
                source,
            )
        })?;
        // A trusted routine called by the script may have changed transaction-local settings.
        configure(tx)?;
    }
    verify(tx, script)
}

pub(super) fn configure(tx: &mut Transaction<'_>) -> Result<(), Error> {
    tx.batch_execute(&format!(
        "{TRANSACTION_SETTINGS}; SET LOCAL client_encoding = 'UTF8'"
    ))
    .map_err(|source| database_error("configure PostgreSQL exception transaction", source))
}

pub(super) fn verify(
    tx: &mut Transaction<'_>,
    script: &MigrationException<'_>,
) -> Result<(), Error> {
    let select = check_select(script.check).map_err(|reason| invalid(script, reason))?;
    let sql = format!("SELECT * FROM (\n{select}\n) AS schema_conform_check LIMIT 2");
    let operation = format!("verify PostgreSQL migration exception {}", script.version);
    let db_error = |source| database_error(&operation, source);
    let mut check = tx
        .savepoint("schema_conform_exception_check")
        .map_err(db_error)?;
    // Validation code can call arbitrary functions. Discard transactional effects even on success.
    let result = evaluate(&mut check, script, &sql, db_error);
    let rollback = check.rollback().map_err(db_error);
    result?;
    rollback?;
    tx.batch_execute("RELEASE SAVEPOINT schema_conform_exception_check")
        .map_err(db_error)
}

fn evaluate(
    tx: &mut Transaction<'_>,
    script: &MigrationException<'_>,
    sql: &str,
    db_error: impl Fn(postgres::Error) -> Error,
) -> Result<(), Error> {
    let query = tx.prepare(sql).map_err(&db_error)?;
    let [column] = query.columns() else {
        return Err(check_failed(script, "expected exactly one column"));
    };
    if column.type_() != &Type::BOOL {
        return Err(check_failed(script, "expected a boolean column"));
    }
    let rows = tx.query(&query, &[]).map_err(&db_error)?;
    let [row] = rows.as_slice() else {
        return Err(check_failed(script, "expected exactly one row"));
    };
    match row.try_get(0).map_err(db_error)? {
        Some(true) => Ok(()),
        Some(false) => Err(check_failed(script, "returned false")),
        None => Err(check_failed(script, "returned NULL")),
    }
}

fn invalid(script: &MigrationException<'_>, reason: &str) -> Error {
    Error::InvalidMigrationException {
        version: script.version,
        reason: reason.into(),
    }
}

fn check_failed(script: &MigrationException<'_>, reason: &str) -> Error {
    Error::MigrationExceptionCheckFailed {
        version: script.version,
        reason: reason.into(),
    }
}

fn validate_action(sql: &str) -> Result<(), &'static str> {
    let mut tokens = SqlTokens::new(sql)?;
    let mut command_seen = false;
    while let Some(head) = tokens.next().transpose()? {
        if matches!(head, Token::Semicolon(_)) {
            continue;
        }
        command_seen = true;
        if let Token::Word(head) = head {
            if keyword_is(
                head,
                &[
                    "ABORT",
                    "BEGIN",
                    "COMMIT",
                    "END",
                    "PREPARE",
                    "RELEASE",
                    "ROLLBACK",
                    "SAVEPOINT",
                    "START",
                ],
            ) {
                return Err("action SQL may not control the migration transaction");
            }
            if keyword_is(head, &["RESET", "DISCARD"]) {
                return Err("action SQL may not reset migration session settings");
            }
            if head.eq_ignore_ascii_case("SET") {
                validate_setting(&mut tokens)?;
            }
            if head.eq_ignore_ascii_case("COPY") {
                validate_copy(&mut tokens)?;
                continue;
            }
        }
        for token in tokens.by_ref() {
            if matches!(token?, Token::Semicolon(_)) {
                break;
            }
        }
    }
    command_seen
        .then_some(())
        .ok_or("action SQL must contain a statement")
}

fn validate_setting(tokens: &mut SqlTokens<'_>) -> Result<(), &'static str> {
    let mut name = tokens.next().transpose()?;
    if matches!(name, Some(Token::Word(word)) if keyword_is(word, &["LOCAL", "SESSION"])) {
        name = tokens.next().transpose()?;
    }
    let Some(Token::Word(name)) = name else {
        // Quoted names can use PostgreSQL Unicode escapes. Require a plain name here.
        return Err("SET in action SQL requires an unquoted setting name");
    };
    if keyword_is(
        name,
        &[
            "AUTHORIZATION",
            "BACKSLASH_QUOTE",
            "CHARACTERISTICS",
            "CLIENT_ENCODING",
            "NAMES",
            "ROLE",
            "SCHEMA",
            "SEARCH_PATH",
            "SESSION_AUTHORIZATION",
            "STANDARD_CONFORMING_STRINGS",
            "TRANSACTION",
            "TRANSACTION_DEFERRABLE",
            "TRANSACTION_ISOLATION",
            "TRANSACTION_READ_ONLY",
        ],
    ) {
        return Err("action SQL may not change migration transaction, identity or parser settings");
    }
    Ok(())
}

fn validate_copy(tokens: &mut SqlTokens<'_>) -> Result<(), &'static str> {
    let mut depth: usize = 0;
    let mut direction = false;
    for token in tokens {
        match token? {
            Token::Semicolon(_) => break,
            Token::OpenParen => depth += 1,
            Token::CloseParen => depth = depth.saturating_sub(1),
            Token::Word(word) if depth == 0 => {
                if direction && keyword_is(word, &["STDIN", "STDOUT"]) {
                    return Err("action SQL may not use streaming COPY");
                }
                direction = keyword_is(word, &["FROM", "TO"]);
            }
            _ => direction = false,
        }
    }
    Ok(())
}

fn check_select(sql: &str) -> Result<&str, &'static str> {
    const EXPECT_SELECT: &str = "check must be a single SELECT statement";
    let mut tokens = SqlTokens::new(sql)?;
    if !matches!(tokens.next().transpose()?, Some(Token::Word(word)) if keyword_is(word, &["SELECT", "WITH"]))
    {
        return Err(EXPECT_SELECT);
    }
    for token in tokens.by_ref() {
        if let Token::Semicolon(end) = token? {
            for extra in tokens {
                if !matches!(extra?, Token::Semicolon(_)) {
                    return Err(EXPECT_SELECT);
                }
            }
            return Ok(&sql[..end]);
        }
    }
    Ok(sql)
}

fn keyword_is(word: &str, choices: &[&str]) -> bool {
    choices
        .iter()
        .any(|choice| word.eq_ignore_ascii_case(choice))
}

enum Token<'a> {
    Word(&'a str),
    Semicolon(usize),
    OpenParen,
    CloseParen,
    Other,
}

// Scan statement boundaries using PostgreSQL quoting rules with standard_conforming_strings on.
// PostgreSQL validates the grammar and executes the SQL.
struct SqlTokens<'a> {
    len: usize,
    rest: &'a str,
}

impl<'a> SqlTokens<'a> {
    fn new(sql: &'a str) -> Result<Self, &'static str> {
        if sql.contains('\0') {
            return Err("SQL may not contain a NUL byte");
        }
        Ok(Self {
            len: sql.len(),
            rest: sql,
        })
    }

    fn read(&mut self) -> Result<Option<Token<'a>>, &'static str> {
        loop {
            self.rest = self.rest.trim_start_matches(pg_space);
            if let Some(after) = line_comment(self.rest) {
                self.rest = after;
            } else if let Some(body) = self.rest.strip_prefix("/*") {
                self.rest = skip_block_comment(body)?;
            } else {
                break;
            }
        }

        let Some(first) = self.rest.chars().next() else {
            return Ok(None);
        };
        let tail = &self.rest[first.len_utf8()..];
        let token = match first {
            ';' => {
                let offset = self.len - self.rest.len();
                self.rest = tail;
                Token::Semicolon(offset)
            }
            '\'' | '"' => {
                self.rest = skip_quoted(tail, first, QuoteStyle::Standard)?;
                Token::Other
            }
            '$' => {
                self.rest = skip_dollar_quote(self.rest)?;
                Token::Other
            }
            '(' => {
                self.rest = tail;
                Token::OpenParen
            }
            ')' => {
                self.rest = tail;
                Token::CloseParen
            }
            c if identifier_start(c) => {
                let end = self
                    .rest
                    .find(|ch| !identifier_part(ch))
                    .unwrap_or(self.rest.len());
                let (word, rest) = self.rest.split_at(end);
                self.rest = rest;
                if matches!(word, "u" | "U")
                    && let Some(quoted) = rest.strip_prefix('&')
                    && let Some(delimiter @ ('\'' | '"')) = quoted.chars().next()
                {
                    self.rest = skip_quoted(&quoted[1..], delimiter, QuoteStyle::Standard)?;
                    return Ok(Some(Token::Other));
                }
                if let Some(body) = rest.strip_prefix('\'') {
                    let style = match word {
                        "e" | "E" => Some(QuoteStyle::Escape),
                        "x" | "X" | "b" | "B" => Some(QuoteStyle::Bit),
                        _ => None,
                    };
                    if let Some(style) = style {
                        self.rest = skip_quoted(body, '\'', style)?;
                        return Ok(Some(Token::Other));
                    }
                }
                Token::Word(word)
            }
            _ => {
                self.rest = tail;
                Token::Other
            }
        };
        Ok(Some(token))
    }
}

impl<'a> Iterator for SqlTokens<'a> {
    type Item = Result<Token<'a>, &'static str>;

    fn next(&mut self) -> Option<Self::Item> {
        self.read().transpose()
    }
}

fn pg_space(ch: char) -> bool {
    ch.is_ascii_whitespace() || ch == '\x0b'
}

fn identifier_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || !ch.is_ascii()
}

fn identifier_part(ch: char) -> bool {
    identifier_start(ch) || ch.is_ascii_digit() || ch == '$'
}

fn line_comment(sql: &str) -> Option<&str> {
    let body = sql.strip_prefix("--")?;
    Some(body.find(['\n', '\r']).map_or("", |end| &body[end..]))
}

fn skip_block_comment(mut body: &str) -> Result<&str, &'static str> {
    let mut depth = 1;
    while let Some(at) = body.find(['/', '*']) {
        let suffix = &body[at..];
        if let Some(after) = suffix.strip_prefix("*/") {
            depth -= 1;
            if depth == 0 {
                return Ok(after);
            }
            body = after;
        } else if let Some(after) = suffix.strip_prefix("/*") {
            depth += 1;
            body = after;
        } else {
            body = &suffix[1..];
        }
    }
    Err("unterminated SQL block comment")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteStyle {
    Standard,
    Escape,
    Bit,
}

fn skip_quoted(mut body: &str, delimiter: char, style: QuoteStyle) -> Result<&str, &'static str> {
    while let Some(at) =
        body.find(|ch| ch == delimiter || (style == QuoteStyle::Escape && ch == '\\'))
    {
        let suffix = &body[at + 1..];
        if body.as_bytes()[at] == b'\\' {
            let next = suffix
                .chars()
                .next()
                .ok_or("unterminated SQL escape string")?;
            body = &suffix[next.len_utf8()..];
        } else if let Some(after) = suffix
            .strip_prefix(delimiter)
            .filter(|_| style != QuoteStyle::Bit)
        {
            body = after;
        } else if let Some(after) = continued_string(suffix).filter(|_| delimiter == '\'') {
            body = after;
        } else {
            return Ok(suffix);
        }
    }
    Err("unterminated SQL quoted value")
}

fn continued_string(mut rest: &str) -> Option<&str> {
    let mut newline = false;
    loop {
        let trimmed = rest.trim_start_matches(pg_space);
        newline |= rest[..rest.len() - trimmed.len()].contains(['\n', '\r']);
        rest = trimmed;
        if let Some(after) = line_comment(rest) {
            rest = after;
        } else {
            return rest.strip_prefix('\'').filter(|_| newline);
        }
    }
}

fn skip_dollar_quote(sql: &str) -> Result<&str, &'static str> {
    let tail = &sql[1..];
    let tag_len = if tail.starts_with('$') {
        0
    } else if tail.starts_with(identifier_start) {
        tail.find(|ch| ch == '$' || !identifier_part(ch))
            .unwrap_or(tail.len())
    } else {
        return Ok(tail);
    };
    let Some(body) = tail[tag_len..].strip_prefix('$') else {
        return Ok(tail);
    };
    let delimiter = &sql[..tag_len + 2];
    body.split_once(delimiter)
        .map(|(_, after)| after)
        .ok_or("unterminated SQL dollar-quoted string")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_transaction_commands_outside_quoted_text() {
        for sql in [
            "; /* comment /* COMMIT */ */ START TRANSACTION ",
            "SELECT 1; -- ignored\r CoMmIt AND CHAIN",
            "END",
            "ABORT",
            "ROLLBACK PREPARED 'elsewhere'",
            "COMMIT PREPARED 'elsewhere'",
            "PREPARE TRANSACTION 'elsewhere'",
            "SAVEPOINT here",
            "RELEASE here",
            "SET LOCAL TRANSACTION READ ONLY",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
            "SET STANDARD_conforming_strings OFF",
            "SET \"client_encoding\" TO 'SQL_ASCII'",
            r#"SET U&"standard_conforming_string\0073" = off"#,
            "SET NAMES 'SQL_ASCII'",
            "RESET ALL",
            "DISCARD ALL",
            "COPY target (id) FROM STDIN",
            "COPY (TABLE target) TO STDOUT",
        ] {
            assert!(validate_action(sql).is_err(), "{sql:?}");
        }
        for sql in [
            "SELECT 'a''; COMMIT'; SELECT 2",
            "SELECT E'a\\'; COMMIT'; SELECT 2",
            "SELECT E'a'-- continuation\n'\\'; COMMIT'; SELECT 2",
            "SELECT $$; COMMIT;$$, $é$ ABORT; $é$; SELECT 2",
            "COPY (SELECT x FROM stdin) TO '/tmp/target'",
            "SELECT 1 AS \"begin; release\"; /* nested /* COMMIT */ BEGIN */ SELECT 2",
            "DO $body$ BEGIN PERFORM 1; END $body$; SET LOCAL lock_timeout = '5s'",
        ] {
            assert_eq!(validate_action(sql), Ok(()), "{sql:?}");
        }
    }

    #[test]
    fn identifies_one_check_select() {
        assert_eq!(
            check_select("/* preface */ SELECT ';' <> ''; -- suffix"),
            Ok("/* preface */ SELECT ';' <> ''"),
        );
        assert!(check_select("WITH value AS (SELECT TRUE) SELECT * FROM value").is_ok());
        assert!(check_select("SELECT TRUE; SELECT TRUE").is_err());
        assert!(check_select("DELETE FROM t RETURNING TRUE").is_err());
        assert!(check_select("SELECT $body$never closed").is_err());
        assert!(check_select("SELECT TRUE \0").is_err());
        assert!(validate_action("-- nothing to do\n; /* nothing */;").is_err());
    }
}
