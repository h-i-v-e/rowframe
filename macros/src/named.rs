use std::{collections::BTreeMap, fmt, fmt::Write, ops::Range};

#[cfg(feature = "sqlite")]
use sqlparser::dialect::SQLiteDialect;
use sqlparser::{
    dialect::{Dialect, PostgreSqlDialect},
    keywords::Keyword,
    tokenizer::{Location, Token, TokenWithSpan, Tokenizer},
};

#[derive(Debug)]
pub(crate) struct NamedSql {
    pub postgres: String,
    #[cfg(feature = "sqlite")]
    pub sqlite: String,
    pub names: Vec<String>,
    first_uses: Vec<Location>,
    replacements: Vec<Replacement>,
}

impl NamedSql {
    #[cfg(feature = "sqlite")]
    pub fn rewrite_sqlite(&self, sql: &str) -> Result<String, NamedSqlError> {
        let parameters = scan(sql, Backend::Sqlite)?;
        parameters.reject_native()?;

        let slots: BTreeMap<_, _> = self
            .names
            .iter()
            .enumerate()
            .map(|(slot, name)| (name.as_str(), slot))
            .collect();
        let mut used = vec![false; self.names.len()];
        let mut output = Splice::new(sql);
        for parameter in parameters.named {
            let Some(&slot) = slots.get(parameter.name) else {
                return Err(NamedSqlError {
                    message: format!(
                        "SQLite override uses unknown named parameter `:{}`",
                        parameter.name
                    ),
                    location: Some(parameter.location),
                });
            };
            used[slot] = true;
            output.push(&parameter.bytes, '?', slot);
        }
        if let Some((name, _)) = self.names.iter().zip(used).find(|&(_, used)| !used) {
            return Err(NamedSqlError {
                message: format!("SQLite override does not use named parameter `:{name}`"),
                location: None,
            });
        }
        Ok(output.finish())
    }

    pub fn original_location(&self, line: u64, column: u64) -> (u64, u64) {
        let rewritten = Location::new(line, column);
        let i = self
            .replacements
            .partition_point(|replacement| replacement.rewritten_start <= rewritten);
        let Some(previous) = self.replacements[..i].last() else {
            return (line, column);
        };
        if previous.rewritten_start.line != line {
            return (line, column);
        }
        if column < previous.rewritten_end {
            (line, previous.original_start.column)
        } else {
            (
                line,
                previous.original_end + (column - previous.rewritten_end),
            )
        }
    }

    pub fn location(&self, name: &str) -> Option<(u64, u64)> {
        let slot = self.names.iter().position(|candidate| candidate == name)?;
        let location = self.first_uses[slot];
        Some((location.line, location.column))
    }
}

#[derive(Debug)]
struct Replacement {
    original_start: Location,
    original_end: u64,
    rewritten_start: Location,
    rewritten_end: u64,
}

#[derive(Debug)]
pub(crate) struct NamedSqlError {
    message: String,
    location: Option<Location>,
}

impl fmt::Display for NamedSqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(location) = self.location {
            write!(
                f,
                " at SQL line {}, column {}",
                location.line, location.column
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for NamedSqlError {}

pub(crate) fn rewrite(sql: &str) -> Result<Option<NamedSql>, NamedSqlError> {
    let parameters = scan(sql, Backend::Postgres)?;
    if parameters.named.is_empty() {
        return Ok(None);
    }
    parameters.reject_native()?;

    let mut names = Vec::new();
    let mut first_uses = Vec::new();
    let mut slots = BTreeMap::new();
    let mut replacements: Vec<Replacement> = Vec::with_capacity(parameters.named.len());
    let mut postgres = Splice::new(sql);
    #[cfg(feature = "sqlite")]
    let mut sqlite = Splice::new(sql);
    for parameter in parameters.named {
        let slot = *slots.entry(parameter.name).or_insert_with(|| {
            let slot = names.len();
            names.push(parameter.name.to_owned());
            first_uses.push(parameter.location);
            slot
        });
        let width = postgres.push(&parameter.bytes, '$', slot);
        #[cfg(feature = "sqlite")]
        sqlite.push(&parameter.bytes, '?', slot);

        let original = parameter.location;
        let rewritten_column = replacements
            .last()
            .filter(|replacement| replacement.original_start.line == original.line)
            .map_or(original.column, |previous| {
                previous.rewritten_end + (original.column - previous.original_end)
            });
        replacements.push(Replacement {
            original_start: original,
            original_end: parameter.end_column,
            rewritten_start: Location::new(original.line, rewritten_column),
            rewritten_end: rewritten_column + width as u64,
        });
    }
    Ok(Some(NamedSql {
        postgres: postgres.finish(),
        #[cfg(feature = "sqlite")]
        sqlite: sqlite.finish(),
        names,
        first_uses,
        replacements,
    }))
}

#[cfg(feature = "sqlite")]
pub(crate) fn sqlite_positional(sql: &str, dialect: Backend) -> Result<String, NamedSqlError> {
    let tokens = tokenize(sql, dialect)?;
    let mut cursor = SourceCursor::new(sql);
    let mut output = String::with_capacity(sql.len());
    let mut copied = 0;
    for token in tokens {
        let Token::Placeholder(value) = token.token else {
            continue;
        };
        let Some(slot) = value.strip_prefix('$') else {
            continue;
        };
        if slot.is_empty() || !slot.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let start = cursor.advance_to(token.span.start);
        output.push_str(&sql[copied..start]);
        output.push('?');
        copied = start + 1;
    }
    output.push_str(&sql[copied..]);
    Ok(output)
}

struct Splice<'a> {
    source: &'a str,
    output: String,
    copied: usize,
}

impl<'a> Splice<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            output: String::with_capacity(source.len()),
            copied: 0,
        }
    }

    fn push(&mut self, bytes: &Range<usize>, prefix: char, slot: usize) -> usize {
        self.output.push_str(&self.source[self.copied..bytes.start]);
        let start = self.output.len();
        write!(&mut self.output, "{prefix}{}", slot + 1).expect("writing to a String succeeds");
        self.copied = bytes.end;
        self.output.len() - start
    }

    fn finish(mut self) -> String {
        self.output.push_str(&self.source[self.copied..]);
        self.output
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Backend {
    Postgres,
    #[cfg(feature = "sqlite")]
    Sqlite,
}

struct Parameters<'a> {
    named: Vec<Occurrence<'a>>,
    native: Option<Location>,
}

impl Parameters<'_> {
    fn reject_native(&self) -> Result<(), NamedSqlError> {
        match self.native {
            Some(location) => Err(NamedSqlError {
                message: "cannot mix named SQL parameters with native bind placeholders".into(),
                location: Some(location),
            }),
            None => Ok(()),
        }
    }
}

struct Occurrence<'a> {
    name: &'a str,
    bytes: Range<usize>,
    location: Location,
    end_column: u64,
}

#[derive(Clone, Copy)]
enum Delimiter {
    Paren,
    Array,
    Subscript,
}

fn tokenize(sql: &str, backend: Backend) -> Result<Vec<TokenWithSpan>, NamedSqlError> {
    let dialect: &dyn Dialect = match backend {
        Backend::Postgres => &PostgreSqlDialect {},
        #[cfg(feature = "sqlite")]
        Backend::Sqlite => &SQLiteDialect {},
    };
    Tokenizer::new(dialect, sql)
        .with_unescape(false)
        .tokenize_with_location()
        .map_err(|error| NamedSqlError {
            message: error.message,
            location: Some(error.location),
        })
}

fn scan(sql: &str, backend: Backend) -> Result<Parameters<'_>, NamedSqlError> {
    let tokens = tokenize(sql, backend)?;
    let mut tokens = tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)))
        .peekable();
    let mut parameters = Parameters {
        named: Vec::new(),
        native: None,
    };
    let mut delimiters = Vec::new();
    let mut previous: Option<&Token> = None;
    let mut cursor = SourceCursor::new(sql);
    while let Some(token) = tokens.next() {
        match &token.token {
            Token::LParen => delimiters.push(Delimiter::Paren),
            Token::RParen | Token::RBracket => {
                delimiters.pop();
            }
            Token::LBracket => {
                let constructor = matches!(previous, Some(Token::Word(word)) if word.keyword == Keyword::ARRAY && word.quote_style.is_none());
                let nested_array = matches!(delimiters.last(), Some(Delimiter::Array))
                    && matches!(previous, Some(Token::LBracket | Token::Comma));
                delimiters.push(if constructor || nested_array {
                    Delimiter::Array
                } else {
                    Delimiter::Subscript
                });
            }
            // A bare colon in a PostgreSQL subscript is a slice delimiter. Use
            // arr[(:index)] or arr[lower:(:upper)] to bind an index or bound.
            Token::Colon if !matches!(delimiters.last(), Some(Delimiter::Subscript)) => {
                if let Some(next) = tokens
                    .peek()
                    .filter(|next| token.span.end == next.span.start)
                {
                    match &next.token {
                        Token::Word(word) if word.quote_style.is_none() => {
                            let start = cursor.advance_to(token.span.start);
                            let end = cursor.advance_to(next.span.end);
                            parameters.named.push(Occurrence {
                                name: &sql[start + 1..end],
                                bytes: start..end,
                                location: token.span.start,
                                end_column: next.span.end.column,
                            });
                            tokens.next();
                        }
                        #[cfg(feature = "sqlite")]
                        Token::Number(..) if matches!(backend, Backend::Sqlite) => {
                            parameters.native.get_or_insert(token.span.start);
                        }
                        _ => {}
                    }
                }
            }
            Token::Placeholder(_) => {
                parameters.native.get_or_insert(token.span.start);
            }
            #[cfg(feature = "sqlite")]
            Token::AtSign
                if matches!(backend, Backend::Sqlite)
                    && tokens
                        .peek()
                        .is_some_and(|next| sqlite_at_parameter(token, next)) =>
            {
                parameters.native.get_or_insert(token.span.start);
            }
            _ => {}
        }
        previous = Some(&token.token);
    }
    Ok(parameters)
}

#[cfg(feature = "sqlite")]
fn sqlite_at_parameter(at: &TokenWithSpan, next: &TokenWithSpan) -> bool {
    at.span.end == next.span.start
        && match &next.token {
            Token::Word(word) => word.quote_style.is_none(),
            Token::Number(..) | Token::Placeholder(_) => true,
            _ => false,
        }
}

struct SourceCursor<'a> {
    sql: &'a str,
    offset: usize,
    location: Location,
}

impl<'a> SourceCursor<'a> {
    fn new(sql: &'a str) -> Self {
        Self {
            sql,
            offset: 0,
            location: Location::new(1, 1),
        }
    }

    fn advance_to(&mut self, location: Location) -> usize {
        // Match the tokenizer's one-based Unicode scalar columns and LF line breaks.
        for ch in self.sql[self.offset..].chars() {
            if self.location == location {
                break;
            }
            self.offset += ch.len_utf8();
            if ch == '\n' {
                self.location = Location::new(self.location.line + 1, 1);
            } else {
                self.location.column += 1;
            }
        }
        debug_assert_eq!(self.location, location);
        self.offset
    }
}

#[cfg(test)]
mod tests {
    use super::rewrite;

    #[test]
    fn splices_named_tokens_and_preserves_other_postgres_text() {
        let sql = r#"SELECT :user_id::INT8, ':text'' :still_text', "column:name",
    $$:raw$$, $tag$:tagged$tag$, E'escape\' :literal',
    /* :outer /* :nested */ :still_comment */ :type, :user_id, :User_id,
    json ? :key -- :comment $4
"#;
        let named = rewrite(sql).unwrap().unwrap();
        let postgres = r#"SELECT $1::INT8, ':text'' :still_text', "column:name",
    $$:raw$$, $tag$:tagged$tag$, E'escape\' :literal',
    /* :outer /* :nested */ :still_comment */ $2, $1, $3,
    json ? $4 -- :comment $4
"#;
        assert_eq!(named.names, ["user_id", "type", "User_id", "key"]);
        assert_eq!(named.postgres, postgres);
        #[cfg(feature = "sqlite")]
        assert_eq!(
            named.sqlite,
            postgres
                .replace("$1", "?1")
                .replace("$2", "?2")
                .replace("$3", "?3")
                .replace("json ? $4", "json ? ?4")
        );
    }

    #[test]
    fn preserves_native_slices_and_binds_parenthesized_subscripts() {
        let sql = "SELECT a[low:high], a[:high], a[low:], a[:], a[(:idx)], \
                   a[low:(:high)], ARRAY[[:idx], [:high]], :ARRAY[:upper]";
        let named = rewrite(sql).unwrap().unwrap();
        assert_eq!(named.names, ["idx", "high", "ARRAY"]);
        assert_eq!(
            named.postgres,
            "SELECT a[low:high], a[:high], a[low:], a[:], a[($1)], \
             a[low:($2)], ARRAY[[$1], [$2]], $3[:upper]"
        );
    }

    #[test]
    fn maps_unicode_and_multiline_locations_after_shorter_and_longer_replacements() {
        let sql = "SELECT ':🍎', :long_name, :a, :b, :c, :d, :e, :f, :g, :h, :i, first\r\n\
                   \t:δx, :long_name, second";
        let named = rewrite(sql).unwrap().unwrap();
        for needle in ["'", "first", "second"] {
            let (line, column) = location_of(&named.postgres, needle);
            assert_eq!(
                named.original_location(line, column),
                location_of(sql, needle)
            );
        }
        for (rewritten, original) in [("$10", ":i"), ("$11", ":δx")] {
            let (line, column) = location_of(&named.postgres, rewritten);
            assert_eq!(
                named.original_location(line, column),
                location_of(sql, original)
            );
            assert_eq!(
                named.original_location(line, column + 1),
                location_of(sql, original)
            );
        }
        assert_eq!(
            named.location("long_name"),
            Some(location_of(sql, ":long_name"))
        );
        assert_eq!(named.location("δx"), Some(location_of(sql, ":δx")));
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn reorders_sqlite_overrides_with_exact_field_names() {
        let named = rewrite("SELECT :one, :Two, :one").unwrap().unwrap();
        assert_eq!(
            named
                .rewrite_sqlite("SELECT :Two, [:ignored], `:ignored`, ':ignored', :one, :Two")
                .unwrap(),
            "SELECT ?2, [:ignored], `:ignored`, ':ignored', ?1, ?2"
        );
        assert_eq!(
            named
                .rewrite_sqlite("SELECT :two, :one")
                .unwrap_err()
                .to_string(),
            "SQLite override uses unknown named parameter `:two` at SQL line 1, column 8"
        );
        assert_eq!(
            named.rewrite_sqlite("SELECT :one").unwrap_err().to_string(),
            "SQLite override does not use named parameter `:Two`"
        );
    }

    #[test]
    fn rejects_mixed_native_bindings_in_named_mode() {
        assert!(
            rewrite("SELECT $1::int, a[:upper], ':skip', : separated")
                .unwrap()
                .is_none()
        );
        let error = rewrite("SELECT $1, :one").unwrap_err();
        assert_eq!(
            error.to_string(),
            "cannot mix named SQL parameters with native bind placeholders at SQL line 1, column 8"
        );
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn preserves_numbered_slots_without_touching_strings_or_comments() {
        let sql = "SELECT $2, '$1 🍎', \"$3\", $1, $2 /* $3 */ -- $4\n, $10";
        assert_eq!(
            super::sqlite_positional(sql, super::Backend::Postgres).unwrap(),
            "SELECT ?2, '$1 🍎', \"$3\", ?1, ?2 /* $3 */ -- $4\n, ?10"
        );
        let sqlite = "SELECT $2, ?1, [$3], `$4`, $2";
        assert_eq!(
            super::sqlite_positional(sqlite, super::Backend::Sqlite).unwrap(),
            "SELECT ?2, ?1, [$3], `$4`, ?2"
        );
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn rejects_mixed_native_bindings_in_sqlite_overrides() {
        let named = rewrite("SELECT :one").unwrap().unwrap();
        for placeholder in ["?", "?3", "$1", "$two", "@two", ":1"] {
            let error = named
                .rewrite_sqlite(&format!("SELECT :one, {placeholder}"))
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "cannot mix named SQL parameters with native bind placeholders at SQL line 1, column 14"
            );
        }
    }

    fn location_of(sql: &str, needle: &str) -> (u64, u64) {
        let before = &sql[..sql.find(needle).unwrap()];
        let line = before.bytes().filter(|&ch| ch == b'\n').count() as u64 + 1;
        let column = before.rsplit('\n').next().unwrap().chars().count() as u64 + 1;
        (line, column)
    }
}
