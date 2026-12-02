use std::borrow::Cow;

use sqlparser::ast::{
    BinaryOperator, CastKind, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentClause, FunctionArguments, Ident, InTarget, ObjectNamePart, UnaryOperator,
    Value, ValueWithSpan, WindowFrameBound, WindowType,
};

use super::{
    Analyzer, ExprType, QueryTypeError, error_unsupported,
    resolve::{Ctes, Scope},
    type_mismatch,
};

mod catalog;
mod dialect;

use crate::schema::{ColumnType, IntegerWidth};
pub(super) use dialect::Sqlite;

const INTEGER: ExprType = ExprType::Known(ColumnType::Integer(IntegerWidth::Big));
const REAL: ExprType = ExprType::Known(ColumnType::Double);
const TEXT: ExprType = ExprType::Known(ColumnType::Text);
const BLOB: ExprType = ExprType::Known(ColumnType::Bytes);

type Inferred = Result<ExprType, QueryTypeError>;

pub(super) fn expression(
    analyzer: &Analyzer<'_, Sqlite>,
    expr: &Expr,
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Inferred {
    let infer = |expr: &Expr| analyzer.expr(expr, scope, ctes);
    match expr {
        Expr::Value(value) => match value.value {
            Value::Boolean(value) => {
                let ident = Ident::new(if value { "true" } else { "false" });
                match scope.resolve(analyzer, &[ident]) {
                    Err(QueryTypeError::UnknownColumn { .. }) => Ok(INTEGER),
                    resolved => resolved,
                }
            }
            _ => literal(value),
        },
        Expr::BinaryOp { left, op, right } => binary(left, op, right, &infer),
        Expr::UnaryOp { op, expr } => unary(op, expr, infer(expr)?),
        Expr::Cast {
            kind: CastKind::Cast,
            expr,
            data_type,
            format: None,
        } => Ok(cast_type(data_type, infer(expr)?)),
        Expr::Collate { expr, .. } => infer(expr),
        Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr) => infer(expr).map(|_| INTEGER),
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            check_operands([left.as_ref(), right.as_ref()], &infer).map(|()| INTEGER)
        }
        Expr::Between {
            expr, low, high, ..
        } => check_operands([expr.as_ref(), low.as_ref(), high.as_ref()], &infer).map(|()| INTEGER),
        Expr::Like {
            expr,
            pattern,
            escape_char,
            any: false,
            ..
        } => check_operands(
            [expr.as_ref(), pattern.as_ref()]
                .into_iter()
                .chain(escape_char.as_deref()),
            &infer,
        )
        .map(|()| INTEGER),
        Expr::RLike { regexp: true, .. } => Err(QueryTypeError::UnknownFunction {
            name: "regexp".into(),
        }),
        Expr::In {
            expr,
            target,
            global: false,
            ..
        } => {
            infer(expr)?;
            match target {
                InTarget::List(list) => check_operands(list, &infer).map(|()| INTEGER),
                InTarget::Subquery(query) => {
                    analyzer.scalar_subquery(query, scope, ctes)?;
                    Ok(INTEGER)
                }
                InTarget::Table { name, args: None } => {
                    let from_cte = match name.0.as_slice() {
                        [ObjectNamePart::Identifier(ident)] => {
                            ctes.lookup(analyzer, &analyzer.identifier(ident))?
                        }
                        _ => None,
                    };
                    let count = match from_cte {
                        Some(columns) => columns.len(),
                        None => analyzer.relation_path(name)?.1.len(),
                    };
                    if count != 1 {
                        return Err(type_mismatch("SQLite IN table must have one column"));
                    }
                    Ok(INTEGER)
                }
                _ => Err(error_unsupported("SQLite IN table or array target")),
            }
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(operand) = operand {
                infer(operand)?;
            }
            let mut result = ExprType::Null;
            for when in conditions {
                infer(&when.condition)?;
                result = merge(result, infer(&when.result)?);
            }
            if let Some(else_result) = else_result {
                result = merge(result, infer(else_result)?);
            }
            Ok(result)
        }
        Expr::Function(call) => function(call, &infer),
        Expr::Substring {
            expr,
            substring_from: Some(start),
            substring_for,
            special: true,
            ..
        } => {
            infer(start)?;
            if let Some(length) = substring_for {
                infer(length)?;
            }
            Ok(substring_type(infer(expr)?))
        }
        Expr::Trim {
            expr,
            trim_where: None,
            trim_what: None,
            trim_characters,
        } if trim_characters
            .as_ref()
            .is_none_or(|extra| extra.len() <= 1) =>
        {
            check_operands(
                std::iter::once(expr.as_ref()).chain(trim_characters.iter().flatten()),
                &infer,
            )
            .map(|()| TEXT)
        }
        _ => Err(error_unsupported(format!("SQLite expression {expr}"))),
    }
}

fn check_operands<'a>(
    operands: impl IntoIterator<Item = &'a Expr>,
    infer: &impl Fn(&Expr) -> Inferred,
) -> Result<(), QueryTypeError> {
    operands
        .into_iter()
        .try_for_each(|expr| infer(expr).map(|_| ()))
}

fn literal(value: &ValueWithSpan) -> Inferred {
    match &value.value {
        Value::Number(number, false) => Ok(if parse_integer(number).is_some() {
            INTEGER
        } else {
            REAL
        }),
        Value::SingleQuotedString(_) => Ok(TEXT),
        Value::HexStringLiteral(digits) => match hex_integer(value, digits) {
            Some(Ok(_)) => Ok(INTEGER),
            Some(Err(_)) => Err(error_unsupported(
                "SQLite hexadecimal integer outside 64 bits",
            )),
            None => Ok(BLOB),
        },
        _ => Err(error_unsupported(format!("SQLite literal {value}"))),
    }
}

fn without_underscores(digits: &str) -> Cow<'_, str> {
    if digits.contains('_') {
        Cow::Owned(digits.replace('_', ""))
    } else {
        Cow::Borrowed(digits)
    }
}

fn parse_integer(number: &str) -> Option<i64> {
    without_underscores(number).parse().ok()
}

fn hex_integer(
    value: &ValueWithSpan,
    digits: &str,
) -> Option<Result<i64, std::num::ParseIntError>> {
    // sqlparser uses the same literal variant for 0xAB and X'AB'.
    let width = value
        .span
        .end
        .column
        .saturating_sub(value.span.start.column);
    (width == digits.len() as u64 + 2)
        .then(|| u64::from_str_radix(&without_underscores(digits), 16).map(u64::cast_signed))
}

fn constant_integer(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::Number(number, false) => parse_integer(number),
            Value::HexStringLiteral(digits) => hex_integer(value, digits)?.ok(),
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => constant_integer(expr)
            .and_then(i64::checked_neg)
            .or_else(|| is_min_magnitude(expr).then_some(i64::MIN)),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        }
        | Expr::Nested(expr) => constant_integer(expr),
        Expr::BinaryOp { left, op, right } => {
            integer_math(op, constant_integer(left)?, constant_integer(right)?)
        }
        _ => None,
    }
}

fn is_min_magnitude(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner)
        | Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr: inner,
        } => is_min_magnitude(inner),
        Expr::Value(value) => matches!(
            &value.value,
            Value::Number(number, false)
                if without_underscores(number).trim_start_matches('0') == "9223372036854775808"
        ),
        _ => false,
    }
}

fn cast_type(data_type: &DataType, source: ExprType) -> ExprType {
    let name = match data_type {
        DataType::Unspecified => return source,
        DataType::Custom(name, _) => match name.0.as_slice() {
            [ObjectNamePart::Identifier(ident)] => ident.value.to_ascii_uppercase(),
            _ => name.to_string().to_ascii_uppercase(),
        },
        data_type => data_type
            .to_string()
            .split('(')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase(),
    };
    // SQLite applies affinity rules in this order, including for custom type names.
    if name.is_empty() {
        source
    } else if name.contains("INT") {
        INTEGER
    } else if ["CHAR", "CLOB", "TEXT"]
        .iter()
        .any(|part| name.contains(part))
    {
        TEXT
    } else if name.contains("BLOB") {
        BLOB
    } else if ["REAL", "FLOA", "DOUB"]
        .iter()
        .any(|part| name.contains(part))
    {
        REAL
    } else {
        ExprType::Dynamic
    }
}

fn unary(op: &UnaryOperator, expr: &Expr, input: ExprType) -> Inferred {
    match op {
        UnaryOperator::Not | UnaryOperator::BitwiseNot => Ok(INTEGER),
        UnaryOperator::Plus => Ok(input),
        UnaryOperator::Minus if is_min_magnitude(expr) => Ok(INTEGER),
        UnaryOperator::Minus => match input {
            REAL | ExprType::Null => Ok(input),
            INTEGER => Ok(match constant_integer(expr) {
                Some(i64::MIN) => REAL,
                Some(_) => INTEGER,
                None => ExprType::Dynamic,
            }),
            _ => Ok(ExprType::Dynamic),
        },
        _ => Err(error_unsupported(format!("SQLite unary operator {op}"))),
    }
}

fn binary(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    infer: &impl Fn(&Expr) -> Inferred,
) -> Inferred {
    use BinaryOperator::*;
    let left_type = infer(left)?;
    let right_type = infer(right)?;
    match op {
        Eq | NotEq | Gt | GtEq | Lt | LtEq | Is | IsNot | And | Or | Glob | Match | BitwiseAnd
        | BitwiseOr | PGBitwiseShiftLeft | PGBitwiseShiftRight => Ok(INTEGER),
        Regexp => Err(QueryTypeError::UnknownFunction {
            name: "regexp".into(),
        }),
        StringConcat | Arrow => Ok(TEXT),
        LongArrow => Ok(ExprType::Dynamic),
        Plus | Minus | Multiply | Divide | Modulo => Ok(match (left_type, right_type) {
            (REAL, _) | (_, REAL) => REAL,
            (INTEGER, ExprType::Null) | (ExprType::Null, INTEGER) => INTEGER,
            (INTEGER, INTEGER) => integer_math_type(op, left, right),
            (ExprType::Null, _) | (_, ExprType::Null) => ExprType::Null,
            _ => ExprType::Dynamic,
        }),
        _ => Err(error_unsupported(format!("SQLite binary operator {op}"))),
    }
}

fn integer_math_type(op: &BinaryOperator, left: &Expr, right: &Expr) -> ExprType {
    use BinaryOperator::*;
    let left = constant_integer(left);
    let right = constant_integer(right);
    match (op, left, right) {
        (Modulo, _, _)
        | (Plus, Some(0), _)
        | (Plus | Minus, _, Some(0))
        | (Multiply, Some(0 | 1), _)
        | (Multiply, _, Some(0 | 1))
        | (Divide, _, Some(0)) => INTEGER,
        (_, Some(left), Some(right)) => {
            if integer_math(op, left, right).is_some() {
                INTEGER
            } else {
                REAL
            }
        }
        (Divide, Some(left), _) if left != i64::MIN => INTEGER,
        (Divide, _, Some(right)) if right != -1 => INTEGER,
        _ => ExprType::Dynamic,
    }
}

fn integer_math(op: &BinaryOperator, left: i64, right: i64) -> Option<i64> {
    use BinaryOperator::*;
    match op {
        Plus => left.checked_add(right),
        Minus => left.checked_sub(right),
        Multiply => left.checked_mul(right),
        Divide => left.checked_div(right),
        Modulo if right == -1 => Some(0),
        Modulo => left.checked_rem(right),
        _ => None,
    }
}

pub(super) fn common_type(types: &[ExprType]) -> Inferred {
    let mut types = types.iter().filter(|ty| **ty != ExprType::Null);
    let Some(first) = types.next() else {
        return Ok(ExprType::Null);
    };
    if types.all(|ty| ty == first) {
        Ok(first.clone())
    } else {
        Ok(ExprType::Dynamic)
    }
}

fn merge(first: ExprType, second: ExprType) -> ExprType {
    match (first, second) {
        (ExprType::Null, other) | (other, ExprType::Null) => other,
        (first, second) if first == second => first,
        _ => ExprType::Dynamic,
    }
}

fn substring_type(input: ExprType) -> ExprType {
    match input {
        BLOB | ExprType::Null | ExprType::Dynamic => input,
        ExprType::Parameter(_) => ExprType::Dynamic,
        _ => TEXT,
    }
}

fn function(call: &Function, infer: &impl Fn(&Expr) -> Inferred) -> Inferred {
    let [ObjectNamePart::Identifier(name)] = call.name.0.as_slice() else {
        return Err(unknown_function(call));
    };
    let name = name.value.to_ascii_lowercase();
    let raw_args = function_arguments(call, infer)?;
    let args = raw_args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => infer(expr),
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard)
                if name == "count" && raw_args.len() == 1 =>
            {
                Ok(ExprType::Null)
            }
            _ => Err(error_unsupported(
                "SQLite named or wildcard function argument",
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result = if call.over.is_some() {
        window_result(&name, args)
    } else {
        function_result(&name, args, raw_args)
    };
    result.ok_or_else(|| unknown_function(call))
}

fn function_arguments<'a>(
    call: &'a Function,
    infer: &impl Fn(&Expr) -> Inferred,
) -> Result<&'a [FunctionArg], QueryTypeError> {
    if call.uses_odbc_syntax
        || !matches!(call.parameters, FunctionArguments::None)
        || call.null_treatment.is_some()
        || !call.within_group.is_empty()
    {
        return Err(error_unsupported(format!("SQLite function syntax {call}")));
    }
    if let Some(filter) = &call.filter {
        infer(filter)?;
    }
    if let Some(WindowType::WindowSpec(window)) = &call.over {
        for expr in &window.partition_by {
            infer(expr)?;
        }
        for item in &window.order_by {
            infer(&item.expr)?;
        }
        if let Some(frame) = &window.window_frame {
            for bound in std::iter::once(&frame.start_bound).chain(frame.end_bound.as_ref()) {
                if let WindowFrameBound::Preceding(Some(expr))
                | WindowFrameBound::Following(Some(expr)) = bound
                {
                    infer(expr)?;
                }
            }
        }
    }
    match &call.args {
        FunctionArguments::List(args) => {
            for clause in &args.clauses {
                let FunctionArgumentClause::OrderBy(ordering) = clause else {
                    return Err(error_unsupported(format!(
                        "SQLite function argument clause {clause}"
                    )));
                };
                for item in ordering {
                    infer(&item.expr)?;
                }
            }
            Ok(&args.args)
        }
        FunctionArguments::None => Ok(&[]),
        FunctionArguments::Subquery(_) => Err(error_unsupported("SQLite function argument syntax")),
    }
}

fn window_result(name: &str, args: Vec<ExprType>) -> Option<ExprType> {
    let result = match (name, args.len()) {
        ("row_number" | "rank" | "dense_rank", 0) | ("ntile", 1) => INTEGER,
        ("percent_rank" | "cume_dist", 0) => REAL,
        ("first_value" | "last_value", 1) | ("nth_value", 2) | ("lag" | "lead", 1..=2) => {
            args.into_iter().next()?
        }
        ("lag" | "lead", 3) => {
            let mut args = args.into_iter();
            merge(args.next()?, args.nth(1)?)
        }
        _ => aggregate_result(name, args)?,
    };
    Some(result)
}

fn aggregate_result(name: &str, args: Vec<ExprType>) -> Option<ExprType> {
    let result = match (name, args.len()) {
        ("count", 0..=1) => INTEGER,
        ("avg" | "total", 1) => REAL,
        ("group_concat", 1..=2)
        | ("string_agg" | "json_group_object", 2)
        | ("json_group_array", 1) => TEXT,
        ("jsonb_group_array", 1) | ("jsonb_group_object", 2) => BLOB,
        ("min" | "max", 1) => args.into_iter().next()?,
        ("sum", 1) => match args.into_iter().next()? {
            input @ (INTEGER | REAL | ExprType::Null) => input,
            _ => ExprType::Dynamic,
        },
        _ => return None,
    };
    Some(result)
}

fn function_result(name: &str, args: Vec<ExprType>, raw_args: &[FunctionArg]) -> Option<ExprType> {
    let result = match (name, args.len()) {
        ("changes" | "last_insert_rowid" | "random" | "total_changes", 0)
        | ("length" | "octet_length" | "sign" | "unicode" | "subtype", 1)
        | ("sqlite_compileoption_used" | "json_error_position", 1)
        | ("glob" | "instr", 2)
        | ("like", 2..=3)
        | ("json_array_length" | "json_valid", 1..=2) => INTEGER,
        (
            "current_date" | "current_time" | "current_timestamp" | "sqlite_source_id"
            | "sqlite_version",
            0,
        )
        | (
            "date" | "time" | "datetime" | "char" | "format" | "printf" | "json_array" | "strftime",
            _,
        )
        | ("concat", 1..)
        | ("concat_ws", 2..)
        | ("replace", 3)
        | ("trim" | "ltrim" | "rtrim" | "json_type" | "json_pretty", 1..=2)
        | ("upper" | "lower" | "hex" | "quote" | "typeof" | "soundex", 1)
        | ("sqlite_compileoption_get" | "json" | "json_quote", 1)
        | ("json_patch" | "timediff" | "->", 2)
        | ("json_remove", 1..)
        | ("json_extract", 3..) => TEXT,
        ("json_object", n) if n % 2 == 0 => TEXT,
        ("randomblob" | "zeroblob" | "jsonb", 1)
        | ("unhex", 1..=2)
        | ("jsonb_patch", 2)
        | ("jsonb_remove", 1..)
        | ("jsonb_extract", 3..) => BLOB,
        ("jsonb_object", n) if n % 2 == 0 => BLOB,
        ("jsonb_array", _) => BLOB,
        ("jsonb_insert" | "jsonb_set" | "jsonb_replace", n) if n % 2 == 1 => BLOB,
        ("json_insert" | "json_set" | "json_replace", n) if n % 2 == 1 => TEXT,
        ("julianday", _) | ("round", 1..=2) => REAL,
        ("abs", 1) => match args.into_iter().next()? {
            INTEGER => INTEGER,
            REAL | TEXT | BLOB => REAL,
            ExprType::Null => ExprType::Null,
            _ => ExprType::Dynamic,
        },
        ("min" | "max" | "coalesce", 2..) | ("ifnull", 2) => {
            args.into_iter().fold(ExprType::Null, merge)
        }
        ("iif", 3) => {
            let mut results = args.into_iter().skip(1);
            merge(results.next()?, results.next()?)
        }
        ("nullif" | "likelihood", 2) | ("likely" | "unlikely", 1) => args.into_iter().next()?,
        ("substr" | "substring", 2..=3) => substring_type(args.into_iter().next()?),
        ("json_extract" | "jsonb_extract" | "->>", 2) => ExprType::Dynamic,
        ("json_extract" | "jsonb_extract", 0..=1)
        | ("json_remove" | "jsonb_remove" | "json_set" | "jsonb_set", 0)
        | ("json_insert" | "jsonb_insert" | "json_replace" | "jsonb_replace", 0) => ExprType::Null,
        ("unixepoch", _) => unixepoch_type(raw_args, &args),
        _ => aggregate_result(name, args)?,
    };
    Some(result)
}

fn unixepoch_type(raw_args: &[FunctionArg], args: &[ExprType]) -> ExprType {
    let mut result = INTEGER;
    for (raw, inferred) in raw_args.iter().zip(args) {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = raw else {
            continue;
        };
        if let Expr::Value(value) = expr
            && let Value::SingleQuotedString(text) = &value.value
        {
            if text.eq_ignore_ascii_case("subsec") || text.eq_ignore_ascii_case("subsecond") {
                return REAL;
            }
        } else if matches!(
            *inferred,
            TEXT | BLOB | ExprType::Dynamic | ExprType::Parameter(_)
        ) {
            result = ExprType::Dynamic;
        }
    }
    result
}

fn unknown_function(call: &Function) -> QueryTypeError {
    QueryTypeError::UnknownFunction {
        name: call.name.to_string(),
    }
}
