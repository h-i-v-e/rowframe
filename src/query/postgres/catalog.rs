//! Offline signatures extracted from the PostgreSQL 18.0 bootstrap catalog.
//!
//! Sources in the upstream `REL_18_0` tag are `src/include/catalog/pg_type.dat`,
//! `pg_proc.dat`, `pg_operator.dat`, `pg_cast.dat`, `pg_range.dat`,
//! `pg_aggregate.dat` and `src/backend/catalog/system_functions.sql`.
//! See `catalog/COPYRIGHT` for the PostgreSQL license.

use std::sync::OnceLock;

use crate::postgres::types::builtin_type_row;

struct Table {
    data: &'static str,
    rows: OnceLock<Vec<&'static str>>,
}

impl Table {
    const fn new(data: &'static str) -> Self {
        Self {
            data,
            rows: OnceLock::new(),
        }
    }

    fn matching<'a>(
        &'a self,
        key: &str,
    ) -> impl Iterator<Item = std::str::Split<'static, char>> + use<'a> {
        let rows = self.rows.get_or_init(|| self.data.lines().collect());
        let row_key = |row: &&'static str| row.split_once('\t').expect("catalog row key").0;
        let start = rows.partition_point(|row| row_key(row) < key);
        let count = rows[start..].partition_point(|row| row_key(row) == key);
        rows[start..start + count].iter().map(|row| row.split('\t'))
    }
}

static FUNCTIONS: Table = Table::new(include_str!("catalog/functions.tsv"));
static OPERATORS: Table = Table::new(include_str!("catalog/operators.tsv"));
static CASTS: Table = Table::new(include_str!("catalog/casts.tsv"));
static RANGES: &str = include_str!("catalog/ranges.tsv");

pub(super) struct PgType {
    pub name: &'static str,
    pub category: u8,
    pub preferred: bool,
    pub pseudo: bool,
    pub array: Option<&'static str>,
    pub element: Option<&'static str>,
}

pub(super) fn pg_type(name: &str) -> Option<PgType> {
    let mut fields = builtin_type_row(name)?.split('\t');
    let name = fields.next()?;
    let category = fields.next()?.as_bytes()[0];
    Some(PgType {
        name,
        category: category.to_ascii_uppercase(),
        preferred: category.is_ascii_lowercase(),
        pseudo: fields.next()? == "p",
        array: fields.next().filter(|field| !field.is_empty()),
        element: fields.next().filter(|field| !field.is_empty()),
    })
}

pub(super) struct Signature {
    pub args: &'static str,
    pub result: &'static str,
    pub variadic: Option<&'static str>,
    pub kind: FunctionKind,
    pub default_count: usize,
    pub named_args: &'static str,
    pub direct_args: usize,
    // Space-separated name:type pairs extracted from pg_proc OUT, INOUT and TABLE arguments.
    pub output_columns: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FunctionKind {
    Regular,
    // The signature table uses "s" for ordinary functions with pg_proc.proretset.
    SetReturning,
    Aggregate,
    Window,
    Ordered,
    Hypothetical,
}

pub(super) fn functions(name: &str) -> impl Iterator<Item = Signature> + use<> {
    FUNCTIONS.matching(name).filter_map(|mut fields| {
        fields.next()?;
        Some(Signature {
            args: fields.next()?,
            result: fields.next()?,
            variadic: fields.next().filter(|field| !field.is_empty()),
            kind: match fields.next()? {
                "s" => FunctionKind::SetReturning,
                "a" => FunctionKind::Aggregate,
                "w" => FunctionKind::Window,
                "o" => FunctionKind::Ordered,
                "h" => FunctionKind::Hypothetical,
                _ => FunctionKind::Regular,
            },
            default_count: fields.next()?.parse().ok()?,
            named_args: fields.next()?,
            direct_args: fields.next()?.parse().ok()?,
            output_columns: fields.next().unwrap_or_default(),
        })
    })
}

pub(super) fn operators(name: &str) -> impl Iterator<Item = (&'static str, &'static str)> + use<> {
    OPERATORS.matching(name).filter_map(|mut fields| {
        fields.next()?;
        Some((fields.next()?, fields.next()?))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

pub(super) fn cast(source: &str, target: &str) -> Option<(Coercion, bool)> {
    CASTS.matching(source).find_map(|mut fields| {
        fields.next()?;
        (fields.next()? == target).then_some(())?;
        let context = match fields.next()? {
            "i" => Coercion::Implicit,
            "a" => Coercion::Assignment,
            "e" => Coercion::Explicit,
            _ => return None,
        };
        Some((context, fields.next()? == "b"))
    })
}

pub(super) struct Range {
    pub range: &'static str,
    pub subtype: &'static str,
    pub multirange: &'static str,
}

pub(super) fn range(name: &str) -> Option<Range> {
    RANGES.lines().find_map(|line| {
        let mut fields = line.split('\t');
        let range = fields.next()?;
        let subtype = fields.next()?;
        let multirange = fields.next()?;
        (range == name || multirange == name).then_some(Range {
            range,
            subtype,
            multirange,
        })
    })
}
