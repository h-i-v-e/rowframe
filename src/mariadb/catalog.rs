use std::collections::{BTreeMap, BTreeSet};

use mysql::prelude::Queryable;
use mysql::{Conn, Row};
use sqlparser::dialect::MySqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::Error;
use crate::model::{
    Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn,
    QualifiedName, Schema, Table,
};

use super::database_error;
use super::sql::{canonical_default, canonical_type};

const DATABASE_COLLATION: &str = r"
    SELECT SCHEMA_NAME, DEFAULT_COLLATION_NAME
      FROM information_schema.SCHEMATA
     WHERE SCHEMA_NAME = ?
";

const RELATIONS: &str = r"
    SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, ENGINE, TABLE_COLLATION, CREATE_OPTIONS
      FROM information_schema.TABLES
     WHERE TABLE_SCHEMA = ?
     ORDER BY TABLE_NAME, TABLE_TYPE
";

const COLUMNS: &str = r"
    SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA,
           COLLATION_NAME, IS_GENERATED, COLUMN_COMMENT
      FROM information_schema.COLUMNS
     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
       AND BINARY TABLE_SCHEMA = BINARY ? AND BINARY TABLE_NAME = BINARY ?
     ORDER BY ORDINAL_POSITION
";

const INDEXES: &str = r"
    SELECT INDEX_NAME, COLUMN_NAME, COLLATION, NON_UNIQUE, INDEX_TYPE,
           SUB_PART, INDEX_COMMENT, IGNORED
      FROM information_schema.STATISTICS
     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
       AND BINARY TABLE_SCHEMA = BINARY ? AND BINARY TABLE_NAME = BINARY ?
     ORDER BY INDEX_NAME, SEQ_IN_INDEX
";

const TABLE_CONSTRAINTS: &str = r"
    SELECT CONSTRAINT_NAME, CONSTRAINT_TYPE
      FROM information_schema.TABLE_CONSTRAINTS
     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
       AND BINARY TABLE_SCHEMA = BINARY ? AND BINARY TABLE_NAME = BINARY ?
       AND CONSTRAINT_TYPE NOT IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
     ORDER BY CONSTRAINT_NAME
";

const TRIGGERS: &str = r"
    SELECT EVENT_OBJECT_SCHEMA, EVENT_OBJECT_TABLE, TRIGGER_NAME
      FROM information_schema.TRIGGERS
     WHERE EVENT_OBJECT_SCHEMA = ?
     ORDER BY EVENT_OBJECT_TABLE, TRIGGER_NAME
";

const FOREIGN_KEYS: &str = r"
    SELECT k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME,
           k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME,
           r.UPDATE_RULE, r.DELETE_RULE, r.MATCH_OPTION
      FROM information_schema.KEY_COLUMN_USAGE AS k
      LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS AS r
        ON BINARY r.CONSTRAINT_SCHEMA = BINARY k.CONSTRAINT_SCHEMA
       AND BINARY r.TABLE_NAME = BINARY k.TABLE_NAME
       AND BINARY r.CONSTRAINT_NAME = BINARY k.CONSTRAINT_NAME
     WHERE k.REFERENCED_TABLE_NAME IS NOT NULL
       AND (k.TABLE_SCHEMA = ? OR k.REFERENCED_TABLE_SCHEMA = ?)
     ORDER BY k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION
";

const VIEWS: &str = r"
    SELECT TABLE_SCHEMA, TABLE_NAME, VIEW_DEFINITION
      FROM information_schema.VIEWS
     WHERE TABLE_SCHEMA NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys')
     ORDER BY TABLE_SCHEMA, TABLE_NAME
";

#[derive(Debug, Default, PartialEq)]
pub(super) struct LiveSchema {
    pub schema: Schema,
    pub inbound: Vec<InboundForeignKey>,
    pub views: BTreeMap<QualifiedName, Vec<QualifiedName>>,
    pub hash_indexes: BTreeMap<QualifiedName, BTreeSet<String>>,
    pub collations: BTreeMap<QualifiedName, String>,
    pub default_collation: String,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct InboundForeignKey {
    pub source_table: QualifiedName,
    pub name: String,
    pub source_columns: Vec<String>,
    pub referenced_table: QualifiedName,
    pub referenced_columns: Vec<String>,
}

#[derive(Clone, Copy)]
struct Namespace<'a> {
    database: &'a str,
    case_insensitive: bool,
}

impl Namespace<'_> {
    fn contains(self, database: &str) -> bool {
        if self.case_insensitive {
            self.database.to_lowercase() == database.to_lowercase()
        } else {
            self.database == database
        }
    }

    fn qualify(self, database: String, name: String) -> QualifiedName {
        let schema = if self.contains(&database) {
            self.database.to_owned()
        } else {
            database
        };
        let name = if self.case_insensitive {
            name.to_lowercase()
        } else {
            name
        };
        QualifiedName { schema, name }
    }
}

pub(super) fn inspect(
    conn: &mut Conn,
    database: &str,
    desired: &Schema,
    allow_drops: bool,
    case_insensitive: bool,
) -> Result<LiveSchema, Error> {
    let namespace = Namespace {
        database,
        case_insensitive,
    };
    let schema = Schema {
        schemas: BTreeSet::from([database.to_owned()]),
        ..Schema::default()
    };
    let mut live = LiveSchema {
        schema,
        default_collation: read_database_collation(conn, namespace)?,
        ..LiveSchema::default()
    };
    let inspected = inspect_tables(conn, namespace, desired, allow_drops, &mut live)?;
    let declares_foreign_key = desired.tables.values().any(|table| {
        table
            .constraints
            .iter()
            .any(|constraint| matches!(constraint.kind, ConstraintKind::ForeignKey { .. }))
    });
    if !inspected.is_empty() || declares_foreign_key {
        read_foreign_keys(conn, namespace, &inspected, &mut live)?;
    }
    if !inspected.is_empty() {
        read_triggers(conn, namespace, &inspected, &mut live.schema)?;
        live.views = read_views(conn, namespace, &inspected)?;
    }
    Ok(live)
}

fn read_database_collation(conn: &mut Conn, namespace: Namespace<'_>) -> Result<String, Error> {
    for row in rows(conn, DATABASE_COLLATION, (namespace.database,))? {
        let (name, collation): (String, String) = decode(row)?;
        if namespace.contains(&name) {
            return Ok(collation);
        }
    }
    Err(Error::Unsupported(format!(
        "MariaDB catalog does not expose the selected database {:?}",
        namespace.database
    )))
}

fn inspect_tables(
    conn: &mut Conn,
    namespace: Namespace<'_>,
    desired: &Schema,
    allow_drops: bool,
    live: &mut LiveSchema,
) -> Result<BTreeSet<QualifiedName>, Error> {
    let referenced: BTreeSet<_> = desired
        .tables
        .values()
        .flat_map(|table| &table.constraints)
        .filter_map(|constraint| match &constraint.kind {
            ConstraintKind::ForeignKey {
                referenced_table, ..
            } => Some(referenced_table),
            _ => None,
        })
        .collect();
    let drops_tables = allow_drops && desired.schemas.contains(namespace.database);
    let mut inspected = BTreeSet::new();
    for relation in rows(conn, RELATIONS, (namespace.database,))? {
        let (database, table_name, kind, engine, collation, options): Relation = decode(relation)?;
        if !namespace.contains(&database) {
            continue;
        }
        let name = namespace.qualify(database.clone(), table_name.clone());
        let declared = desired.tables.contains_key(&name);
        let base_table = matches!(kind.as_str(), "BASE TABLE" | "SYSTEM VERSIONED");
        let parent = referenced.contains(&name);
        if !declared && !base_table && !parent {
            continue;
        }
        let table = live.schema.tables.entry(name.clone()).or_default();
        if kind == "TEMPORARY" {
            if declared || parent {
                table.unsupported.push("temporary table".into());
            }
            continue;
        }
        let managed = declared || drops_tables;
        if managed || parent {
            if kind == "BASE TABLE" && engine.as_deref() == Some("InnoDB") {
                if let Some(options) = options.filter(|options| !options.is_empty()) {
                    table.unsupported.push(format!("table options {options:?}"));
                }
                let hash_indexes =
                    inspect_table(conn, &database, &table_name, collation.as_deref(), table)?;
                if let Some(collation) = collation {
                    live.collations.insert(name.clone(), collation);
                }
                if !hash_indexes.is_empty() {
                    live.hash_indexes.insert(name.clone(), hash_indexes);
                }
                if managed {
                    inspected.insert(name);
                }
            } else if let Some(engine) = engine.filter(|_| kind == "BASE TABLE") {
                table.unsupported.push(format!("storage engine {engine:?}"));
            } else {
                table.unsupported.push(format!("relation type {kind:?}"));
            }
        }
    }
    Ok(inspected)
}

type Relation = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn inspect_table(
    conn: &mut Conn,
    database: &str,
    name: &str,
    collation: Option<&str>,
    table: &mut Table,
) -> Result<BTreeSet<String>, Error> {
    let arguments = (database, name, database, name);
    for row in rows(conn, COLUMNS, arguments)? {
        read_column(row, collation, table)?;
    }
    let hash_indexes = read_indexes(conn, arguments, table)?;
    for row in rows(conn, TABLE_CONSTRAINTS, arguments)? {
        let (name, kind): (String, String) = decode(row)?;
        table
            .unsupported
            .push(format!("{kind} constraint {name:?}"));
    }
    Ok(hash_indexes)
}

type ColumnRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    String,
    String,
);

fn read_column(row: Row, table_collation: Option<&str>, table: &mut Table) -> Result<(), Error> {
    let (name, raw_type, nullable, raw_default, extra, collation, generated, comment): ColumnRow =
        decode(row)?;
    let data_type = canonical_type(&raw_type).unwrap_or_else(|| {
        table
            .unsupported
            .push(format!("column {name:?} uses type {raw_type:?}"));
        raw_type
    });
    if collation.is_some() && collation.as_deref() != table_collation {
        table
            .unsupported
            .push(format!("column {name:?} uses a nondefault collation"));
    }
    if generated != "NEVER" {
        table
            .unsupported
            .push(format!("column {name:?} is a generated expression"));
    }
    if !comment.is_empty() {
        table
            .unsupported
            .push(format!("column {name:?} has a comment"));
    }
    let generation = match extra.as_str() {
        "auto_increment" => Generation::IdentityByDefault,
        "" => Generation::None,
        _ => {
            table
                .unsupported
                .push(format!("column {name:?} uses options {extra:?}"));
            Generation::None
        }
    };
    let default = raw_default.and_then(|expression| {
        if generation == Generation::IdentityByDefault {
            return None;
        }
        canonical_catalog_default(&expression, &data_type).unwrap_or_else(|| {
            table
                .unsupported
                .push(format!("column {name:?} uses default {expression:?}"));
            Some(expression)
        })
    });
    table.columns.push(Column {
        name,
        data_type,
        nullable: nullable == "YES",
        default,
        generation,
    });
    Ok(())
}

fn canonical_catalog_default(sql: &str, data_type: &str) -> Option<Option<String>> {
    if !sql.starts_with('\'') {
        return canonical_default(sql, data_type);
    }
    // COLUMN_DEFAULT serializes strings with backslash escaping even when the
    // migration session emits literals in NO_BACKSLASH_ESCAPES mode.
    let tokens = Tokenizer::new(&MySqlDialect {}, sql).tokenize().ok()?;
    let [Token::SingleQuotedString(literal)] = tokens.as_slice() else {
        return None;
    };
    let literal = format!("'{}'", literal.replace('\'', "''"));
    canonical_default(&literal, data_type)
}

type IndexRow = (
    String,
    Option<String>,
    Option<String>,
    u8,
    String,
    Option<u64>,
    String,
    String,
);

struct PhysicalIndex {
    unique: bool,
    kind: String,
    columns: Vec<IndexColumn>,
    supported: bool,
}

fn read_indexes(
    conn: &mut Conn,
    arguments: (&str, &str, &str, &str),
    table: &mut Table,
) -> Result<BTreeSet<String>, Error> {
    let mut indexes = BTreeMap::new();
    for row in rows(conn, INDEXES, arguments)? {
        let (name, column, direction, non_unique, kind, prefix, comment, ignored): IndexRow =
            decode(row)?;
        let index = indexes.entry(name).or_insert_with(|| PhysicalIndex {
            unique: non_unique == 0,
            kind,
            columns: Vec::new(),
            supported: true,
        });
        index.supported &=
            prefix.is_none() && comment.is_empty() && ignored.eq_ignore_ascii_case("NO");
        let descending = match direction.as_deref() {
            Some("A") => false,
            Some("D") => true,
            None if index.kind == "HASH" => false,
            _ => {
                index.supported = false;
                false
            }
        };
        if let Some(name) = column {
            index.columns.push(IndexColumn {
                name,
                descending,
                nulls_first: !descending,
            });
        } else {
            index.supported = false;
        }
    }
    let mut hash_indexes = BTreeSet::new();
    for (name, index) in indexes {
        if index.kind == "HASH" {
            hash_indexes.insert(name.clone());
        }
        add_index(table, name, index);
    }
    Ok(hash_indexes)
}

fn add_index(table: &mut Table, name: String, index: PhysicalIndex) {
    let primary = name == "PRIMARY";
    // InnoDB uses a hash to enforce UNIQUE when a full column key is too wide.
    let long_unique = !primary && index.unique && index.kind == "HASH";
    if !index.supported
        || (index.kind != "BTREE" && !long_unique)
        || (primary && index.columns.iter().any(|column| column.descending))
    {
        table
            .unsupported
            .push(format!("index {name:?} has an unsupported definition"));
    } else if primary {
        table.constraints.push(Constraint {
            name: Some(name),
            kind: ConstraintKind::PrimaryKey(
                index
                    .columns
                    .into_iter()
                    .map(|column| column.name)
                    .collect(),
            ),
        });
    } else {
        table.indexes.push(Index {
            name,
            columns: index.columns,
            unique: index.unique,
        });
    }
}

fn read_triggers(
    conn: &mut Conn,
    namespace: Namespace<'_>,
    inspected: &BTreeSet<QualifiedName>,
    schema: &mut Schema,
) -> Result<(), Error> {
    for row in rows(conn, TRIGGERS, (namespace.database,))? {
        let (database, table, trigger): (String, String, String) = decode(row)?;
        let name = namespace.qualify(database, table);
        if inspected.contains(&name) {
            schema
                .tables
                .get_mut(&name)
                .expect("inspected table")
                .unsupported
                .push(format!("trigger {trigger:?}"));
        }
    }
    Ok(())
}

type ForeignKeyRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

struct ForeignKey {
    referenced_table: QualifiedName,
    columns: Vec<String>,
    referenced_columns: Vec<String>,
    actions: Option<(ForeignKeyAction, ForeignKeyAction)>,
}

fn read_foreign_keys(
    conn: &mut Conn,
    namespace: Namespace<'_>,
    inspected: &BTreeSet<QualifiedName>,
    live: &mut LiveSchema,
) -> Result<(), Error> {
    let mut foreign_keys = BTreeMap::new();
    for row in rows(conn, FOREIGN_KEYS, (namespace.database, namespace.database))? {
        let (
            schema,
            source,
            name,
            column,
            target_schema,
            target,
            target_column,
            update,
            delete,
            option,
        ): ForeignKeyRow = decode(row)?;
        let source = namespace.qualify(schema, source);
        let target = namespace.qualify(target_schema, target);
        if source.schema != namespace.database && !inspected.contains(&target) {
            continue;
        }
        let key = foreign_keys
            .entry((source, name))
            .or_insert_with(|| ForeignKey {
                referenced_table: target,
                columns: Vec::new(),
                referenced_columns: Vec::new(),
                actions: (option.as_deref() == Some("NONE"))
                    .then(|| action(update.as_deref()).zip(action(delete.as_deref())))
                    .flatten(),
            });
        key.columns.push(column);
        key.referenced_columns.push(target_column);
    }
    for ((source_table, name), key) in foreign_keys {
        if inspected.contains(&source_table) {
            add_foreign_key(&mut live.schema, &source_table, &name, &key);
        }
        live.inbound.push(InboundForeignKey {
            source_table,
            name,
            source_columns: key.columns,
            referenced_table: key.referenced_table,
            referenced_columns: key.referenced_columns,
        });
    }
    Ok(())
}

fn add_foreign_key(schema: &mut Schema, source: &QualifiedName, name: &str, key: &ForeignKey) {
    let table = schema.tables.get_mut(source).expect("inspected table");
    if let Some((on_update, on_delete)) = key.actions {
        table.constraints.push(Constraint {
            name: Some(name.to_owned()),
            kind: ConstraintKind::ForeignKey {
                columns: key.columns.clone(),
                referenced_table: key.referenced_table.clone(),
                referenced_columns: key.referenced_columns.clone(),
                on_update,
                on_delete,
            },
        });
    } else {
        table
            .unsupported
            .push(format!("foreign key {name:?} has unsupported actions"));
    }
}

fn action(action: Option<&str>) -> Option<ForeignKeyAction> {
    match action? {
        "NO ACTION" | "RESTRICT" => Some(ForeignKeyAction::NoAction),
        "CASCADE" => Some(ForeignKeyAction::Cascade),
        "SET NULL" => Some(ForeignKeyAction::SetNull),
        _ => None,
    }
}

fn read_views(
    conn: &mut Conn,
    namespace: Namespace<'_>,
    inspected: &BTreeSet<QualifiedName>,
) -> Result<BTreeMap<QualifiedName, Vec<QualifiedName>>, Error> {
    let mut dependencies = BTreeMap::<_, Vec<_>>::new();
    for row in rows(conn, VIEWS, ())? {
        let (database, name, definition): (String, String, Option<String>) = decode(row)?;
        let view = namespace.qualify(database, name);
        let tokens = definition.as_deref().and_then(|definition| {
            Tokenizer::new(&MySqlDialect {}, definition)
                .tokenize()
                .ok()
                .and_then(|mut tokens| {
                    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
                    (!tokens.is_empty()).then_some(tokens)
                })
        });
        for table in inspected {
            if tokens
                .as_ref()
                .is_none_or(|tokens| view_mentions(tokens, &view, table, namespace))
            {
                dependencies
                    .entry(table.clone())
                    .or_default()
                    .push(view.clone());
            }
        }
    }
    Ok(dependencies)
}

fn view_mentions(
    tokens: &[Token],
    view: &QualifiedName,
    table: &QualifiedName,
    ns: Namespace<'_>,
) -> bool {
    tokens.iter().enumerate().any(|(position, token)| {
        let Token::Word(word) = token else {
            return false;
        };
        let matches_name = if ns.case_insensitive {
            word.value.to_lowercase() == table.name
        } else {
            word.value == table.name
        };
        if !matches_name {
            return false;
        }
        match &tokens[..position] {
            [.., Token::Word(prefix), Token::Period] => ns.contains(&prefix.value),
            [.., Token::Word(previous)]
                if matches!(
                    previous.keyword,
                    Keyword::FROM | Keyword::JOIN | Keyword::STRAIGHT_JOIN
                ) =>
            {
                view.schema == table.schema
            }
            [.., Token::Comma | Token::LParen] => view.schema == table.schema,
            _ => false,
        }
    })
}

fn rows(conn: &mut Conn, sql: &str, params: impl Into<mysql::Params>) -> Result<Vec<Row>, Error> {
    conn.exec(sql, params)
        .map_err(|source| database_error(sql, source))
}

fn decode<T: mysql::prelude::FromRow>(row: Row) -> Result<T, Error> {
    mysql::from_row_opt(row).map_err(|source| {
        database_error(
            "decode MariaDB catalog row",
            mysql::Error::FromRowError(source.0),
        )
    })
}
