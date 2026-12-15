//! Offline PostgreSQL signatures. Regenerate with tools/generate-postgres-catalog.pl.
//! See catalog/COPYRIGHT for the PostgreSQL license.

use super::overload::TypeId::{self, Builtin};
pub(super) use crate::postgres::types::{PgType, pg_type};
use FunctionKind::*;

pub(super) type Inputs = &'static [TypeId<'static>];
pub(super) type OutputColumns = &'static [(&'static str, &'static str)];
type Operator = (Inputs, &'static str);
type Cast = ((&'static str, &'static str), (Coercion, bool));

pub(super) struct Signature {
    pub args: Inputs,
    pub result: &'static str,
    pub kind: FunctionKind,
    pub details: &'static Details,
}

// Keep uncommon metadata out of the thousands of simple signatures.
pub(super) struct Details {
    pub variadic: Option<&'static str>,
    pub default_count: usize,
    pub named_args: &'static [&'static str],
    pub direct_args: usize,
    pub output_columns: OutputColumns,
}

const EMPTY: Details = Details {
    variadic: None,
    default_count: 0,
    named_args: &[],
    direct_args: 0,
    output_columns: &[],
};

const fn signature(
    args: Inputs,
    result: &'static str,
    kind: FunctionKind,
    details: &'static Details,
) -> Signature {
    Signature {
        args,
        result,
        kind,
        details,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FunctionKind {
    Regular,
    SetReturning,
    Aggregate,
    Window,
    Ordered,
    Hypothetical,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

pub(super) struct Range {
    pub range: &'static str,
    pub subtype: &'static str,
    pub multirange: &'static str,
}

include!("catalog/builtins.rs");

fn overloads<T>(groups: &'static [(&str, &[T])], name: &str) -> &'static [T] {
    groups
        .binary_search_by_key(&name, |row| row.0)
        .map_or(&[], |index| groups[index].1)
}

pub(super) fn functions(name: &str) -> std::slice::Iter<'static, Signature> {
    overloads(FUNCTIONS, name).iter()
}

pub(super) fn operators(name: &str) -> impl Iterator<Item = Operator> + use<> {
    overloads(OPERATORS, name).iter().copied()
}

pub(super) fn cast(source: &str, target: &str) -> Option<(Coercion, bool)> {
    let index = CASTS
        .binary_search_by_key(&(source, target), |row| row.0)
        .ok()?;
    Some(CASTS[index].1)
}

pub(super) fn range(name: &str) -> Option<&'static Range> {
    RANGES
        .iter()
        .find(|row| row.range == name || row.multirange == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_keys_are_strictly_sorted() {
        assert!(FUNCTIONS.is_sorted_by(|a, b| a.0 < b.0));
        assert!(OPERATORS.is_sorted_by(|a, b| a.0 < b.0));
        assert!(CASTS.is_sorted_by(|a, b| a.0 < b.0));
    }

    #[test]
    fn generated_signatures_are_consistent() {
        for &(name, signatures) in FUNCTIONS {
            assert!(!signatures.is_empty());
            for signature in signatures {
                let args = signature.args;
                let details = signature.details;
                assert!(details.default_count <= args.len(), "{name}");
                assert!(details.direct_args <= args.len(), "{name}");
                assert!(
                    details.named_args.is_empty() || details.named_args.len() == args.len(),
                    "{name}"
                );
                assert!(
                    args.iter()
                        .all(|arg| matches!(arg, Builtin(ty) if pg_type(ty).is_some())),
                    "{name}"
                );
                assert!(pg_type(signature.result).is_some(), "{name}");
                for &(_, ty) in details.output_columns {
                    assert!(pg_type(ty).is_some(), "{name} returns unknown {ty}");
                }
                if let Some(ty) = details.variadic {
                    assert!(!args.is_empty() && pg_type(ty).is_some(), "{name}");
                }
            }
        }
    }
}
