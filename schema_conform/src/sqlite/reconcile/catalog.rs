use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;

use crate::Error;
use crate::sqlite::{
    database_error,
    native::tokens,
    sql::{qualified, quote_identifier},
    storage::STORAGE_CONSTRAINT_PREFIX,
};

pub(super) struct Catalog {
    pub tables: BTreeMap<String, TableEntry>,
    pub indexes: BTreeMap<String, Index>,
    pub dependents: Vec<Dependent>,
}

pub(super) struct TableEntry {
    pub name: String,
    sql: String,
    pub ordinary: bool,
    without_rowid: bool,
}

pub(super) struct Index {
    pub name: String,
    pub table: String,
    sql: String,
}

pub(super) struct Dependent {
    pub name: String,
    pub table: String,
    pub trigger: bool,
    pub temporary: bool,
    sql: String,
}

impl Catalog {
    pub fn inspect(connection: &Connection) -> Result<Self, Error> {
        let metadata = inspect_table_metadata(connection)?;
        let mut catalog = Self {
            tables: BTreeMap::new(),
            indexes: BTreeMap::new(),
            dependents: Vec::new(),
        };
        catalog.read_objects(connection, &metadata, false)?;
        catalog.read_objects(connection, &metadata, true)?;
        Ok(catalog)
    }

    pub fn contains_name(&self, name: &str) -> bool {
        self.tables.contains_key(name)
            || self.indexes.contains_key(name)
            || self
                .dependents
                .iter()
                .any(|object| !object.temporary && object.name.eq_ignore_ascii_case(name))
    }

    fn read_objects(
        &mut self,
        connection: &Connection,
        metadata: &BTreeMap<String, (bool, bool)>,
        temporary: bool,
    ) -> Result<(), Error> {
        let query = if temporary {
            "SELECT type, name, tbl_name, sql FROM temp.sqlite_schema
             WHERE type IN ('view', 'trigger') ORDER BY rowid"
        } else {
            "SELECT type, name, tbl_name, sql FROM main.sqlite_schema
             WHERE sql IS NOT NULL AND substr(name, 1, 7) <> 'sqlite_' ORDER BY rowid"
        };
        let mut statement = connection.prepare(query).map_err(read_error)?;
        let mut rows = statement.query([]).map_err(read_error)?;
        while let Some(row) = rows.next().map_err(read_error)? {
            let kind: String = row.get(0).map_err(read_error)?;
            let name: String = row.get(1).map_err(read_error)?;
            let table: String = row.get(2).map_err(read_error)?;
            let sql: String = row.get(3).map_err(read_error)?;
            match kind.as_str() {
                "table" => {
                    let key = name.to_ascii_lowercase();
                    let &(ordinary, without_rowid) = metadata
                        .get(&key)
                        .ok_or_else(|| unsupported_definition(&name))?;
                    self.tables.insert(
                        key,
                        TableEntry {
                            name,
                            sql,
                            ordinary,
                            without_rowid,
                        },
                    );
                }
                "index" => {
                    self.indexes
                        .insert(name.to_ascii_lowercase(), Index { name, table, sql });
                }
                "view" | "trigger" => self.dependents.push(Dependent {
                    name,
                    table,
                    trigger: kind == "trigger",
                    temporary,
                    sql,
                }),
                _ => return Err(unsupported_definition(&name)),
            }
        }
        Ok(())
    }
}

fn inspect_table_metadata(
    connection: &Connection,
) -> Result<BTreeMap<String, (bool, bool)>, Error> {
    let mut statement = connection
        .prepare("PRAGMA main.table_list")
        .map_err(read_error)?;
    let rows = statement
        .query_map([], |row| {
            let name: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let without_rowid: bool = row.get(4)?;
            Ok((name.to_ascii_lowercase(), (kind == "table", without_rowid)))
        })
        .map_err(read_error)?;
    rows.collect::<Result<_, _>>().map_err(read_error)
}

pub(super) struct Table<'a> {
    pub name: &'a str,
    pub columns: Vec<Column<'a>>,
    constraints: Vec<&'a str>,
    options: &'a str,
    pub without_rowid: bool,
    pub rowid_alias: Option<usize>,
    pub autoincrement: bool,
}

pub(super) struct Column<'a> {
    pub name: String,
    pub sql: &'a str,
    pub writable: bool,
    declared_type: String,
}

impl TableEntry {
    pub fn definition(&self, connection: &Connection) -> Result<Table<'_>, Error> {
        if !self.ordinary {
            return Err(unsupported_definition(&self.name));
        }
        let (mut clauses, options) =
            table_clauses(&self.sql).ok_or_else(|| unsupported_definition(&self.name))?;
        let table = quote_identifier(&self.name);
        let mut statement = connection
            .prepare(&format!("PRAGMA main.table_xinfo({table})"))
            .map_err(read_error)?;
        let mut rows = statement.query([]).map_err(read_error)?;
        let mut columns = Vec::new();
        let mut rowid_candidate = None;
        while let Some(row) = rows.next().map_err(read_error)? {
            let name: String = row.get(1).map_err(read_error)?;
            let declared_type: String = row.get(2).map_err(read_error)?;
            let primary_key: i64 = row.get(5).map_err(read_error)?;
            let hidden: i64 = row.get(6).map_err(read_error)?;
            let sql = clauses
                .get(columns.len())
                .copied()
                .filter(|clause| {
                    tokens(clause)
                        .next()
                        .is_some_and(|token| matches_identifier(token, &name))
                })
                .ok_or_else(|| unsupported_definition(&self.name))?;
            if !self.without_rowid
                && primary_key == 1
                && declared_type.eq_ignore_ascii_case("INTEGER")
            {
                rowid_candidate = Some(columns.len());
            }
            columns.push(Column {
                name,
                sql,
                writable: hidden == 0,
                declared_type,
            });
        }
        if columns.is_empty() {
            return Err(unsupported_definition(&self.name));
        }
        let rowid_alias = match rowid_candidate {
            Some(candidate) if !has_primary_key_index(connection, &self.name)? => Some(candidate),
            _ => None,
        };
        let autoincrement = rowid_alias.is_some_and(|alias| {
            tokens(columns[alias].sql).any(|token| token.eq_ignore_ascii_case("AUTOINCREMENT"))
        });

        Ok(Table {
            name: &self.name,
            constraints: clauses.split_off(columns.len()),
            columns,
            options,
            without_rowid: self.without_rowid,
            rowid_alias,
            autoincrement,
        })
    }
}

impl<'a> Column<'a> {
    pub fn unmarked_storage(&self) -> &str {
        if self.declared_type.is_empty() {
            "untyped storage"
        } else {
            &self.declared_type
        }
    }

    pub fn storage_encoding(&self) -> Option<&'a str> {
        let mut parts = tokens(self.sql).skip(1).peekable();
        let mut depth = 0_usize;
        while let Some(token) = parts.next() {
            match token {
                "(" => depth += 1,
                ")" => depth -= 1,
                token if depth == 0 && token.eq_ignore_ascii_case("CONSTRAINT") => {
                    let name = parts.next()?;
                    if let Some(encoding) = name
                        .strip_prefix('"')
                        .and_then(|name| name.strip_suffix('"'))
                        .and_then(|name| name.strip_prefix(STORAGE_CONSTRAINT_PREFIX))
                        .filter(|encoding| !encoding.is_empty())
                        && parts
                            .next_if(|token| token.eq_ignore_ascii_case("CHECK"))
                            .is_some()
                    {
                        return Some(encoding);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

fn has_primary_key_index(connection: &Connection, table: &str) -> Result<bool, Error> {
    let table = quote_identifier(table);
    let mut statement = connection
        .prepare(&format!("PRAGMA main.index_list({table})"))
        .map_err(read_error)?;
    let mut rows = statement.query([]).map_err(read_error)?;
    while let Some(row) = rows.next().map_err(read_error)? {
        let origin: String = row.get(3).map_err(read_error)?;
        if origin == "pk" {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Table<'_> {
    pub fn omitted_columns<'a>(&'a self, desired: &Self) -> Vec<&'a Column<'a>> {
        self.columns
            .iter()
            .filter(|column| desired.column(&column.name).is_none())
            .collect()
    }

    pub fn column(&self, name: &str) -> Option<&Column<'_>> {
        self.columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
    }

    pub fn matches(&self, desired: &Self, allow_drops: bool) -> bool {
        equivalent(self.options, desired.options)
            && self.constraints.len() == desired.constraints.len()
            && self
                .constraints
                .iter()
                .zip(&desired.constraints)
                .all(|(left, right)| equivalent(left, right))
            && equivalent_iterators(
                self.columns
                    .iter()
                    .filter(|column| allow_drops || desired.column(&column.name).is_some()),
                desired.columns.iter(),
                |left, right| {
                    left.name.eq_ignore_ascii_case(&right.name)
                        && equivalent_tokens(tokens(left.sql).skip(1), tokens(right.sql).skip(1))
                },
            )
    }

    pub fn create(&self, name: &str, preserved: &[&Column<'_>]) -> String {
        let parts = self
            .columns
            .iter()
            .chain(preserved.iter().copied())
            .map(|column| column.sql)
            .chain(self.constraints.iter().copied())
            .collect::<Vec<_>>()
            .join("\n, ");
        format!(
            "CREATE TABLE {} (\n{parts}\n){}",
            qualified(name),
            self.options
        )
    }
}

impl Index {
    pub fn matches(&self, desired: &Self) -> Result<bool, Error> {
        let (unique, body) = self.definition()?;
        let (desired_unique, desired_body) = desired.definition()?;
        Ok(self.table.eq_ignore_ascii_case(&desired.table)
            && unique == desired_unique
            && equivalent(body, desired_body))
    }

    pub fn create(&self) -> Result<String, Error> {
        let (unique, body) = self.definition()?;
        let unique = if unique { "UNIQUE " } else { "" };
        Ok(format!(
            "CREATE {unique}INDEX {} ON {} {body}",
            qualified(&self.name),
            quote_identifier(&self.table),
        ))
    }

    fn definition(&self) -> Result<(bool, &str), Error> {
        let unique = tokens(&self.sql)
            .nth(1)
            .is_some_and(|token| token.eq_ignore_ascii_case("UNIQUE"));
        let inner = after_object_name(&self.sql, "INDEX")
            .and_then(|suffix| tokens(suffix).find(|token| *token == "("))
            .ok_or_else(|| unsupported_definition(&self.name))?;
        Ok((unique, &self.sql[offset(&self.sql, inner)..]))
    }
}

impl Dependent {
    pub fn matches_trigger(&self, other: &Self) -> bool {
        self.table.eq_ignore_ascii_case(&other.table)
            && after_object_name(&self.sql, "TRIGGER")
                .zip(after_object_name(&other.sql, "TRIGGER"))
                .is_some_and(|(left, right)| equivalent(left, right))
    }

    pub fn mentions(&self, name: &str) -> bool {
        tokens(&self.sql).any(|token| matches_identifier(token, name))
    }

    pub fn targets_table(&self, table: &str) -> bool {
        self.trigger
            && self.table.eq_ignore_ascii_case(table)
            && self.trigger_target().is_none_or(|(schema, _)| {
                schema.is_none_or(|schema| matches_identifier(schema, "main"))
            })
    }

    pub fn references_table(&self, table: &str) -> bool {
        if self.targets_table(table) {
            return true;
        }
        let body = if self.trigger {
            self.trigger_target()
                .map_or(self.sql.as_str(), |(_, body)| body)
        } else {
            after_object_name(&self.sql, "VIEW").unwrap_or(&self.sql)
        };
        references_main_table(body, table)
    }

    fn trigger_target(&self) -> Option<(Option<&str>, &str)> {
        let suffix = after_object_name(&self.sql, "TRIGGER")?;
        let mut tokens = tokens(suffix).peekable();
        tokens.find(|token| token.eq_ignore_ascii_case("ON"))?;
        let first = tokens.next()?;
        let (schema, name) = if tokens.next_if_eq(&".").is_some() {
            (Some(first), tokens.next()?)
        } else {
            (None, first)
        };
        Some((schema, &suffix[offset(suffix, name) + name.len()..]))
    }

    pub fn create_trigger(&self) -> Result<String, Error> {
        let suffix = after_object_name(&self.sql, "TRIGGER")
            .ok_or_else(|| unsupported_definition(&self.name))?;
        Ok(format!("CREATE TRIGGER {} {suffix}", qualified(&self.name)))
    }
}

fn references_main_table(sql: &str, table: &str) -> bool {
    let mut tokens = tokens(sql).peekable();
    let mut source_lists = BTreeSet::new();
    let mut depth: usize = 0;
    let mut expect_table = false;
    while let Some(token) = tokens.next() {
        if expect_table && token.eq_ignore_ascii_case("OR") {
            tokens.next(); // UPDATE OR ABORT, etc.
            continue;
        }
        if expect_table && token == "(" {
            depth += 1;
            source_lists.insert(depth);
            continue;
        }
        if expect_table {
            expect_table = false;
            if tokens.next_if_eq(&".").is_some() {
                if let Some(name) = tokens.next()
                    && matches_identifier(token, "main")
                    && matches_identifier(name, table)
                {
                    return true;
                }
                continue;
            }
            if matches_identifier(token, table) {
                return true;
            }
        }

        if token.eq_ignore_ascii_case("FROM") {
            source_lists.insert(depth);
            expect_table = true;
        } else if ["JOIN", "INTO", "UPDATE"]
            .iter()
            .any(|word| token.eq_ignore_ascii_case(word))
            || (token == "," && source_lists.contains(&depth))
        {
            expect_table = true;
        } else if token == "(" {
            depth += 1;
        } else if token == ")" {
            source_lists.remove(&depth);
            depth = depth.saturating_sub(1);
        } else if [
            "SELECT",
            "VALUES",
            "WHERE",
            "GROUP",
            "HAVING",
            "WINDOW",
            "ORDER",
            "LIMIT",
            "RETURNING",
            "UNION",
            "INTERSECT",
            "EXCEPT",
            ";",
        ]
        .iter()
        .any(|word| token.eq_ignore_ascii_case(word))
        {
            source_lists.remove(&depth);
        }
    }
    false
}

fn table_clauses(sql: &str) -> Option<(Vec<&str>, &str)> {
    let suffix = after_object_name(sql, "TABLE")?;
    let mut parts = tokens(suffix);
    let open = parts.next().filter(|token| *token == "(")?;
    let mut start = offset(suffix, open) + 1;
    let mut clauses = Vec::new();
    let mut depth = 0;
    for token in parts {
        match token {
            "(" => depth += 1,
            ")" if depth == 0 => {
                let end = offset(suffix, token);
                clauses.push(suffix[start..end].trim_ascii());
                return Some((clauses, &suffix[end + 1..]));
            }
            ")" => depth -= 1,
            "," if depth == 0 => {
                let end = offset(suffix, token);
                clauses.push(suffix[start..end].trim_ascii());
                start = end + 1;
            }
            _ => {}
        }
    }
    None
}

fn after_object_name<'a>(sql: &'a str, kind: &str) -> Option<&'a str> {
    let mut tokens = tokens(sql).peekable();
    tokens.find(|token| token.eq_ignore_ascii_case(kind))?;
    let mut name = tokens.next()?;
    if name.eq_ignore_ascii_case("IF") {
        tokens.next()?;
        tokens.next()?;
        name = tokens.next()?;
    }
    if tokens.peek() == Some(&".") {
        tokens.next()?;
        name = tokens.next()?;
    }
    Some(&sql[offset(sql, name) + name.len()..])
}

fn offset(sql: &str, part: &str) -> usize {
    part.as_ptr().addr() - sql.as_ptr().addr()
}

fn matches_identifier(token: &str, identifier: &str) -> bool {
    for (open, close, doubled) in [
        ('"', '"', "\"\""),
        ('`', '`', "``"),
        ('[', ']', ""),
        ('\'', '\'', "''"),
    ] {
        if let Some(quoted) = token
            .strip_prefix(open)
            .and_then(|token| token.strip_suffix(close))
        {
            return if doubled.is_empty() || !quoted.contains(doubled) {
                quoted.eq_ignore_ascii_case(identifier)
            } else {
                quoted
                    .replace(doubled, &close.to_string())
                    .eq_ignore_ascii_case(identifier)
            };
        }
    }
    token.eq_ignore_ascii_case(identifier)
}

fn equivalent(left: &str, right: &str) -> bool {
    equivalent_tokens(tokens(left), tokens(right))
}

fn equivalent_tokens<'a, 'b>(
    left: impl Iterator<Item = &'a str>,
    right: impl Iterator<Item = &'b str>,
) -> bool {
    equivalent_iterators(left, right, |left, right| {
        // Preserve literal contents, including SQLite's double-quoted string fallback.
        if left.starts_with(['\'', '"', '`', '[']) || right.starts_with(['\'', '"', '`', '[']) {
            left == right
        } else {
            left.eq_ignore_ascii_case(right)
        }
    })
}

fn equivalent_iterators<L: Copy, R: Copy>(
    mut left: impl Iterator<Item = L>,
    mut right: impl Iterator<Item = R>,
    equivalent: impl Fn(L, R) -> bool,
) -> bool {
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) if equivalent(left, right) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn unsupported_definition(name: &str) -> Error {
    Error::Unsupported(format!(
        "SQLite object {name} has an unsupported definition"
    ))
}

fn read_error(source: rusqlite::Error) -> Error {
    database_error("read SQLite catalog", source)
}
