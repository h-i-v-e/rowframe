use sqlparser::ast::{
    FunctionArg, FunctionArgExpr, Ident, ObjectName, TableAlias, TableAliasColumnDef, TableFactor,
};

use crate::schema::{ColumnType, IntegerWidth};

use super::{
    ExpressionContext, Result,
    functions::TableFunctionResult,
    table_syntax::{RowsFromItem, is_anonymous_alias, rows_from_location},
    types,
};
use crate::query::{ExprType, Projection, error_unsupported, resolve::Relation, type_mismatch};

pub(super) fn is_table_function(factor: &TableFactor) -> bool {
    matches!(
        factor,
        TableFactor::Table { args: Some(_), .. } | TableFactor::Function { .. }
    )
}

pub(super) fn bind(context: &ExpressionContext<'_, '_>, factor: &TableFactor) -> Result<Relation> {
    let (name, args, with_ordinality, alias) = match factor {
        TableFactor::Table {
            name,
            args: Some(args),
            with_ordinality,
            alias,
            with_hints,
            version: None,
            partitions,
            json_path: None,
            sample: None,
            index_directives,
            inheritance: None,
        } if args.settings.is_none()
            && with_hints.is_empty()
            && partitions.is_empty()
            && index_directives.is_empty() =>
        {
            (name, args.args.as_slice(), *with_ordinality, alias)
        }
        TableFactor::Function {
            name,
            args,
            with_ordinality,
            alias,
            ..
        } => (name, args.as_slice(), *with_ordinality, alias),
        _ => {
            return Err(error_unsupported(
                "table-valued function or table expression",
            ));
        }
    };
    let syntax = context.analyzer.dialect.table_syntax;
    if let Some(items) =
        rows_from_location(name).and_then(|location| syntax.rows_from.get(&location))
    {
        return bind_items(context, items, with_ordinality, alias.as_ref());
    }
    let item = Call {
        name,
        args,
        definitions: &[],
    };
    bind_calls(
        context,
        std::iter::once(item),
        with_ordinality,
        alias.as_ref(),
    )
}

struct Call<'a> {
    name: &'a ObjectName,
    args: &'a [FunctionArg],
    definitions: &'a [TableAliasColumnDef],
}

fn bind_items(
    context: &ExpressionContext<'_, '_>,
    items: &[RowsFromItem],
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<Relation> {
    let calls = items.iter().map(|item| Call {
        name: &item.name,
        args: &item.args,
        definitions: &item.definitions,
    });
    bind_calls(context, calls, with_ordinality, alias)
}

fn bind_calls<'a>(
    context: &ExpressionContext<'_, '_>,
    mut calls: impl ExactSizeIterator<Item = Call<'a>>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<Relation> {
    let multiple = calls.len() > 1;
    let first = calls.next().expect("table function list is nonempty");
    let default_name = function_name(context, first.name)?;
    let qualifier = alias
        .filter(|alias| !is_anonymous_alias(alias))
        .map(|alias| context.analyzer.identifier(&alias.name));
    let typed_alias = alias.filter(|alias| alias.columns.iter().any(|col| col.data_type.is_some()));
    if let Some(alias) = typed_alias
        && (with_ordinality || multiple || !first.definitions.is_empty() || alias.at.is_some())
    {
        return Err(type_mismatch(
            "place record column definitions inside ROWS FROM",
        ));
    }
    let scalar_name = if multiple { None } else { qualifier.as_deref() };
    let mut columns = call_columns(
        context,
        first,
        typed_alias.map(|alias| alias.columns.as_slice()),
        scalar_name,
    )?;
    for call in calls {
        columns.extend(call_columns(context, call, None, None)?);
    }
    if multiple {
        for column in &mut columns {
            column.nullable = true;
        }
    }
    if with_ordinality {
        columns.push(column(
            "ordinality".into(),
            ExprType::Known(ColumnType::Integer(IntegerWidth::Big)),
            false,
        ));
    }
    if let Some(alias) = alias.filter(|_| typed_alias.is_none()) {
        let mut relation = Relation::new(columns, None);
        relation.apply_alias(context.analyzer, alias)?;
        Ok(relation)
    } else {
        Ok(Relation::new(
            columns,
            Some(vec![qualifier.unwrap_or(default_name)]),
        ))
    }
}

fn call_columns(
    context: &ExpressionContext<'_, '_>,
    call: Call<'_>,
    definitions: Option<&[TableAliasColumnDef]>,
    scalar_name: Option<&str>,
) -> Result<Vec<Projection>> {
    let definitions = definitions.unwrap_or(call.definitions);
    let default_name = function_name(context, call.name)?;
    if is_multi_array_unnest(&call, &default_name, definitions) {
        // PostgreSQL expands the unqualified multi-array form to independent
        // pg_catalog.unnest calls and fills the shorter results with NULLs.
        let builtin = ObjectName::from(vec![Ident::new("pg_catalog"), Ident::new("unnest")]);
        let mut columns = Vec::with_capacity(call.args.len());
        for arg in call.args {
            let mut group =
                function_columns(context, &builtin, std::slice::from_ref(arg), &[], None)?;
            for column in &mut group {
                column.nullable = true;
            }
            columns.append(&mut group);
        }
        return Ok(columns);
    }
    function_columns(context, call.name, call.args, definitions, scalar_name)
}

fn is_multi_array_unnest(call: &Call<'_>, name: &str, definitions: &[TableAliasColumnDef]) -> bool {
    name == "unnest"
        && call.name.0.len() == 1
        && call.args.len() > 1
        && definitions.is_empty()
        && call
            .args
            .iter()
            .all(|arg| matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Expr(_))))
}

fn function_columns(
    context: &ExpressionContext<'_, '_>,
    name: &ObjectName,
    args: &[FunctionArg],
    definitions: &[TableAliasColumnDef],
    scalar_name: Option<&str>,
) -> Result<Vec<Projection>> {
    match context.table_function(name, args)? {
        TableFunctionResult::Record => record_columns(context, definitions),
        _ if !definitions.is_empty() => Err(type_mismatch(
            "a column definition list requires a function returning an anonymous record",
        )),
        TableFunctionResult::Columns(columns) => Ok(columns),
        TableFunctionResult::Scalar { ty, name: output } => {
            let name = match (output, scalar_name) {
                (Some(name), _) => name,
                (None, Some(alias)) => alias.into(),
                (None, None) => function_name(context, name)?,
            };
            Ok(vec![column(name, ty, true)])
        }
    }
}

fn record_columns(
    context: &ExpressionContext<'_, '_>,
    definitions: &[TableAliasColumnDef],
) -> Result<Vec<Projection>> {
    if definitions.is_empty() {
        return Err(type_mismatch(
            "an anonymous record table function requires a typed column definition list",
        ));
    }
    let mut columns: Vec<Projection> = Vec::with_capacity(definitions.len());
    for definition in definitions {
        let ty = definition.data_type.as_ref().ok_or_else(|| {
            type_mismatch("every anonymous record column definition needs a PostgreSQL type")
        })?;
        let name = context.analyzer.identifier(&definition.name);
        if columns
            .iter()
            .any(|column| column.name.as_deref() == Some(&name))
        {
            return Err(type_mismatch(format!("duplicate record column {name}")));
        }
        let ty = context.data_type(ty)?;
        // The type resolver also handles function results, where void is valid.
        if types::id(&ty) == Some("void") {
            return Err(type_mismatch(format!(
                "record column {name} has pseudo-type void"
            )));
        }
        if context
            .analyzer
            .dialect
            .table_syntax
            .collated_columns
            .contains(&definition.name.span.start)
            && !types::is_collatable(&ty)
        {
            return Err(type_mismatch(format!(
                "record column {name} has a collation on noncollatable type {ty:?}"
            )));
        }
        columns.push(column(name, ExprType::Known(ty), true));
    }
    Ok(columns)
}

fn function_name(context: &ExpressionContext<'_, '_>, name: &ObjectName) -> Result<String> {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(|ident| context.analyzer.identifier(ident))
        .ok_or_else(|| error_unsupported("functional identifier"))
}

fn column(name: String, ty: ExprType, nullable: bool) -> Projection {
    Projection {
        name: Some(name),
        ty,
        span: None,
        nullable,
    }
}
