use std::{borrow::Cow, collections::BTreeSet};

use sqlparser::ast::{
    ArrayElemTypeDef, BinaryOperator, CastKind, DataType, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, Ident, InTarget, ObjectNamePart, TrimWhereField,
    UnaryOperator, Value,
};
#[cfg(feature = "postgres")]
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser, tokenizer::Token};

use crate::{Error, model::Table};

use super::super::{
    parser::identifier,
    sql::{canonical_type, normalize_number},
    types::canonical_external_name,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::postgres) struct NormalizedExpression {
    pub(in crate::postgres) key: String,
    pub(in crate::postgres) columns: BTreeSet<String>,
    pub(in crate::postgres) enum_literals: BTreeSet<(String, String)>,
}

#[cfg(feature = "postgres")]
pub(in crate::postgres) fn parse_expression(sql: &str) -> Result<Expr, Error> {
    use super::super::parser::invalid_sql;

    let mut parser = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(sql)
        .map_err(invalid_sql)?;
    let expression = parser.parse_expr().map_err(invalid_sql)?;
    if parser.peek_token_ref().token != Token::EOF {
        return Err(unsupported());
    }
    Ok(expression)
}

pub(in crate::postgres) fn normalize_expression(
    expression: &Expr,
    table: &Table,
) -> Result<NormalizedExpression, Error> {
    normalize(expression, table, false)
}

pub(super) fn normalize_check(
    expression: &Expr,
    table: &Table,
) -> Result<NormalizedExpression, Error> {
    normalize(expression, table, true)
}

fn normalize(
    expression: &Expr,
    table: &Table,
    require_boolean: bool,
) -> Result<NormalizedExpression, Error> {
    let mut normalizer = Normalizer {
        table,
        columns: BTreeSet::new(),
        enum_literals: BTreeSet::new(),
    };
    let operand = normalizer.operand(expression)?;
    let operand = if require_boolean {
        boolean_operand(operand)?
    } else {
        operand
    };
    Ok(NormalizedExpression {
        key: operand.key(),
        columns: normalizer.columns,
        enum_literals: normalizer.enum_literals,
    })
}

struct Normalizer<'a> {
    table: &'a Table,
    columns: BTreeSet<String>,
    enum_literals: BTreeSet<(String, String)>,
}

struct Operand {
    value: OperandValue,
    data_type: Option<String>,
}

enum OperandValue {
    Sql(String),
    Logical(BinaryOperator, Vec<Operand>),
    TextRelabel(Box<Operand>),
    Number(String),
    String(String),
    Boolean(bool),
    Null,
}

impl Operand {
    fn new(value: OperandValue, data_type: Option<&str>) -> Self {
        Self {
            value,
            data_type: data_type.map(str::to_owned),
        }
    }

    fn sql(key: String, data_type: Option<&str>) -> Self {
        Self::new(OperandValue::Sql(key), data_type)
    }

    fn boolean(key: String) -> Self {
        Self::sql(key, Some("boolean"))
    }

    fn is_literal(&self) -> bool {
        !matches!(
            self.value,
            OperandValue::Sql(_) | OperandValue::Logical(..) | OperandValue::TextRelabel(_)
        )
    }

    fn key(self) -> String {
        let literal = match self.value {
            OperandValue::Sql(key) => return key,
            OperandValue::TextRelabel(inner) => return format!("({}::text)", inner.key()),
            OperandValue::Logical(op, children) => {
                let keys = children.into_iter().map(Self::key).collect::<Vec<_>>();
                return format!("({})", keys.join(&format!(" {op} ")));
            }
            OperandValue::Number(value) => value,
            OperandValue::String(value) => format!("'{}'", value.replace('\'', "''")),
            OperandValue::Boolean(value) => value.to_string(),
            OperandValue::Null => "NULL".into(),
        };
        match self.data_type {
            Some(data_type) => format!("({literal}::{data_type})"),
            None => literal,
        }
    }
}

impl Normalizer<'_> {
    fn operand(&mut self, expression: &Expr) -> Result<Operand, Error> {
        use BinaryOperator as Op;
        match expression {
            Expr::Nested(inner) => self.operand(inner),
            Expr::Identifier(ident) => self.column(ident),
            Expr::Value(value) => literal(&value.value),
            Expr::TypedString(value) if !value.uses_odbc_syntax => {
                let value_type = self.cast_type(&value.data_type)?;
                self.record_cast(literal(&value.value.value)?, &value_type)
            }
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
            } => {
                let target = self.cast_type(data_type)?;
                let operand = self.operand(expr)?;
                self.record_cast(operand, &target)
            }
            Expr::UnaryOp { op, expr } => {
                if *op == UnaryOperator::Minus
                    && let Expr::Value(value) = strip_nested(expr)
                    && let Value::Number(number, false) = &value.value
                {
                    return number_literal(&format!("-{number}"));
                }
                unary(*op, self.operand(expr)?)
            }
            Expr::BinaryOp { left, op, right } => {
                let (left, right) = (self.operand(left)?, self.operand(right)?);
                match op {
                    Op::And | Op::Or => {
                        Ok(logical(op, boolean_operand(left)?, boolean_operand(right)?))
                    }
                    op if comparison_operator(op) => {
                        self.compare_operands(&op.to_string(), left, right)
                    }
                    Op::Plus | Op::Minus | Op::Multiply | Op::Divide | Op::Modulo => {
                        arithmetic(op, left, right)
                    }
                    _ => Err(unsupported()),
                }
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let (op, lower, upper) = if *negated {
                    (Op::Or, "<", ">")
                } else {
                    (Op::And, ">=", "<=")
                };
                let lower = self.compare(lower, expr, low)?;
                let upper = self.compare(upper, expr, high)?;
                Ok(logical(&op, lower, upper))
            }
            Expr::In {
                expr,
                target: InTarget::List(list),
                negated,
                global: false,
            } => self.membership(expr, list, *negated, None),
            Expr::AnyOp {
                left,
                compare_op: Op::Eq,
                right,
                ..
            } => self.membership_array(left, right, false),
            Expr::AllOp {
                left,
                compare_op: Op::NotEq,
                right,
            } => self.membership_array(left, right, true),
            Expr::IsNull(expr) => self.test(expr, "IS NULL"),
            Expr::IsNotNull(expr) => self.test(expr, "IS NOT NULL"),
            Expr::IsTrue(expr) => self.test(expr, "IS TRUE"),
            Expr::IsNotTrue(expr) => self.test(expr, "IS NOT TRUE"),
            Expr::IsFalse(expr) => self.test(expr, "IS FALSE"),
            Expr::IsNotFalse(expr) => self.test(expr, "IS NOT FALSE"),
            Expr::IsUnknown(expr) => self.test(expr, "IS UNKNOWN"),
            Expr::IsNotUnknown(expr) => self.test(expr, "IS NOT UNKNOWN"),
            Expr::IsDistinctFrom(left, right) => self.distinct(left, right, false),
            Expr::IsNotDistinctFrom(left, right) => self.distinct(left, right, true),
            Expr::Like {
                negated,
                any: false,
                expr,
                pattern,
                escape_char: None,
            } => self.compare(if *negated { "!~~" } else { "~~" }, expr, pattern),
            Expr::ILike {
                negated,
                any: false,
                expr,
                pattern,
                escape_char: None,
            } => self.compare(if *negated { "!~~*" } else { "~~*" }, expr, pattern),
            Expr::Function(function) => self.function(function),
            Expr::Trim {
                expr,
                trim_where: None | Some(TrimWhereField::Both),
                trim_what: None,
                trim_characters: None,
            } => unary_function("btrim", self.operand(expr)?),
            _ => Err(unsupported()),
        }
    }

    fn column(&mut self, ident: &Ident) -> Result<Operand, Error> {
        let name = identifier(ident.clone())?;
        let column = self
            .table
            .columns
            .iter()
            .find(|column| column.name == name)
            .ok_or_else(|| {
                Error::InvalidSchema(format!("unknown PostgreSQL expression column {name:?}"))
            })?;
        let key = format!("\"{}\"", name.replace('"', "\"\""));
        self.columns.insert(name);
        Ok(Operand::sql(key, Some(&column_type(&column.data_type))))
    }

    fn test(&mut self, expression: &Expr, operator: &str) -> Result<Operand, Error> {
        Ok(Operand::boolean(format!(
            "({} {operator})",
            self.operand(expression)?.key()
        )))
    }

    fn distinct(&mut self, left: &Expr, right: &Expr, negated: bool) -> Result<Operand, Error> {
        if raw_null(right) || raw_null(left) {
            let expression = if raw_null(right) { left } else { right };
            return self.test(expression, if negated { "IS NULL" } else { "IS NOT NULL" });
        }
        let comparison = self.compare("IS DISTINCT FROM", left, right)?;
        if negated {
            unary(UnaryOperator::Not, comparison)
        } else {
            Ok(comparison)
        }
    }

    fn compare(&mut self, operator: &str, left: &Expr, right: &Expr) -> Result<Operand, Error> {
        let (left, right) = (self.operand(left)?, self.operand(right)?);
        self.compare_operands(operator, left, right)
    }

    fn compare_operands(
        &mut self,
        operator: &str,
        left: Operand,
        right: Operand,
    ) -> Result<Operand, Error> {
        let target = comparison_type(left.data_type.as_deref(), right.data_type.as_deref())?
            .unwrap_or("text")
            .to_owned();
        let left = self.comparison_operand(left, &target)?;
        let right = self.comparison_operand(right, &target)?;
        Ok(Operand::boolean(format!(
            "({} {operator} {})",
            left.key(),
            right.key()
        )))
    }

    fn comparison_operand(&mut self, operand: Operand, target: &str) -> Result<Operand, Error> {
        self.record_enum_label(&operand, target);
        comparison_operand(operand, target)
    }

    fn record_cast(&mut self, operand: Operand, target: &str) -> Result<Operand, Error> {
        self.record_enum_label(&operand, target);
        cast(operand, target)
    }

    fn record_enum_label(&mut self, operand: &Operand, target: &str) {
        if target.contains('.')
            && let OperandValue::String(label) = &operand.value
        {
            self.enum_literals
                .insert((target.to_owned(), label.clone()));
        }
    }

    fn cast_type(&self, data_type: &DataType) -> Result<String, Error> {
        let sql = data_type.to_string();
        if sql.eq_ignore_ascii_case("bpchar") {
            return Ok("bpchar".into());
        }
        if let DataType::Custom(name, _) = data_type {
            // Quoted names can refer to custom types. Never fold them into built-ins.
            if name.0.iter().any(|part| {
                matches!(part, ObjectNamePart::Identifier(ident) if ident.quote_style.is_some())
            }) {
                return self.custom_type(&sql);
            }
        }
        canonical_type(&sql)
            .map(Ok)
            .unwrap_or_else(|| self.custom_type(&sql))
    }

    fn custom_type(&self, sql: &str) -> Result<String, Error> {
        let name = canonical_external_name(sql).map_err(|_| unsupported())?;
        self.table
            .columns
            .iter()
            .any(|column| column_type(&column.data_type) == name)
            .then_some(name)
            .ok_or_else(unsupported)
    }

    fn membership_array(
        &mut self,
        left: &Expr,
        right: &Expr,
        negated: bool,
    ) -> Result<Operand, Error> {
        let (array, target) = match strip_nested(right) {
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type: DataType::Array(ArrayElemTypeDef::SquareBracket(element, None)),
                format: None,
            } => (strip_nested(expr), Some(self.cast_type(element)?)),
            array => (array, None),
        };
        let Expr::Array(array) = array else {
            return Err(unsupported());
        };
        self.membership(left, &array.elem, negated, target.as_deref())
    }

    fn membership(
        &mut self,
        left: &Expr,
        list: &[Expr],
        negated: bool,
        array_type: Option<&str>,
    ) -> Result<Operand, Error> {
        let left = self.operand(left)?;
        let mut values = list
            .iter()
            .map(|value| {
                let value = self.operand(value)?;
                if !value.is_literal() {
                    return Err(unsupported());
                }
                match array_type {
                    Some(target) => self.record_cast(value, target),
                    None => Ok(value),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        if values.is_empty() {
            return Err(unsupported());
        }
        if values.len() == 1 {
            return self.compare_operands(
                if negated { "<>" } else { "=" },
                left,
                values.pop().expect("one IN element"),
            );
        }

        let mut target = left.data_type.as_deref();
        for value in &values {
            target = comparison_type(target, value.data_type.as_deref())?;
        }
        let target = target.unwrap_or("text").to_owned();
        let left = self.comparison_operand(left, &target)?.key();
        let members = values
            .into_iter()
            .map(|value| self.comparison_operand(value, &target).map(Operand::key))
            .collect::<Result<Vec<_>, _>>()?
            .join(", ");
        let operator = if negated { "NOT IN" } else { "IN" };
        Ok(Operand::boolean(format!("({left} {operator} ({members}))")))
    }

    fn function(&mut self, function: &Function) -> Result<Operand, Error> {
        if function.uses_odbc_syntax
            || function.parameters != FunctionArguments::None
            || !function.within_group.is_empty()
            || function.filter.is_some()
            || function.null_treatment.is_some()
            || function.over.is_some()
        {
            return Err(unsupported());
        }
        let name = match function.name.0.as_slice() {
            [ObjectNamePart::Identifier(name)] => identifier(name.clone())?,
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(name),
            ] if identifier(schema.clone())? == "pg_catalog" => identifier(name.clone())?,
            _ => return Err(unsupported()),
        };
        let FunctionArguments::List(args) = &function.args else {
            return Err(unsupported());
        };
        let [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] = args.args.as_slice() else {
            return Err(unsupported());
        };
        if args.duplicate_treatment.is_some() || !args.clauses.is_empty() {
            return Err(unsupported());
        }
        unary_function(&name, self.operand(arg)?)
    }
}

fn strip_nested(mut expression: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expression {
        expression = inner;
    }
    expression
}

fn raw_null(expression: &Expr) -> bool {
    matches!(strip_nested(expression), Expr::Value(value) if value.value == Value::Null)
}

fn base_type(sql: &str) -> &str {
    if sql.starts_with("character varying(") {
        "character varying"
    } else if sql.starts_with("character(") {
        "bpchar"
    } else if sql.starts_with("numeric(") {
        "numeric"
    } else {
        sql
    }
}

fn column_type(sql: &str) -> Cow<'_, str> {
    let sql = base_type(sql);
    if sql.contains('.')
        && let Ok(name) = canonical_external_name(sql)
    {
        return Cow::Owned(name);
    }
    Cow::Borrowed(sql)
}

fn literal(value: &Value) -> Result<Operand, Error> {
    use OperandValue as V;
    let string = match value {
        Value::Number(number, false) => return number_literal(number),
        Value::Null => return Ok(Operand::new(V::Null, None)),
        Value::Boolean(value) => return Ok(Operand::new(V::Boolean(*value), Some("boolean"))),
        Value::SingleQuotedString(string) | Value::EscapedStringLiteral(string) => string,
        Value::DollarQuotedString(string) => &string.value,
        _ => return Err(unsupported()),
    };
    Ok(Operand::new(V::String(string.clone()), None))
}

fn number_literal(number: &str) -> Result<Operand, Error> {
    let data_type = if number.parse::<i32>().is_ok() {
        "integer"
    } else if number.parse::<i64>().is_ok() {
        "bigint"
    } else {
        "numeric"
    };
    let number = normalize_number(number, data_type).ok_or_else(unsupported)?;
    Ok(Operand::new(OperandValue::Number(number), Some(data_type)))
}

fn integral(data_type: &str) -> bool {
    matches!(data_type, "smallint" | "integer" | "bigint")
}

fn numeric(data_type: &str) -> bool {
    integral(data_type)
        || matches!(
            data_type,
            "numeric" | "real" | "double precision" | "integral"
        )
}

fn textual(data_type: &str) -> bool {
    matches!(data_type, "text" | "character varying")
}

fn cast(mut operand: Operand, target: &str) -> Result<Operand, Error> {
    use OperandValue as V;
    let input = operand.data_type.as_deref();
    if input == Some(target) {
        return Ok(operand);
    }
    match &mut operand.value {
        V::Null if target == base_type(target) => {}
        V::Number(value) if numeric(target) => {
            *value = convert_number(value, input, target).ok_or_else(unsupported)?;
        }
        V::String(value) if numeric(target) && input.is_none() => {
            let value = value.trim_ascii();
            let number = match target {
                "smallint" => value.parse::<i16>().ok().map(|value| value.to_string()),
                "integer" => value.parse::<i32>().ok().map(|value| value.to_string()),
                "bigint" => value.parse::<i64>().ok().map(|value| value.to_string()),
                _ => number_cast(value, target),
            }
            .ok_or_else(unsupported)?;
            operand.value = V::Number(number);
        }
        V::String(value) if target == "boolean" && input.is_none() => {
            operand.value = V::Boolean(match value.trim_ascii().to_ascii_lowercase().as_str() {
                "t" | "true" | "1" | "on" | "yes" => true,
                "f" | "false" | "0" | "off" | "no" => false,
                _ => return Err(unsupported()),
            });
        }
        V::String(_) if input.is_none() && target == base_type(target) => {}
        V::String(_) if input.is_some_and(textual) && textual(target) => {}
        _ if target == "text" && input == Some("character varying") => {
            return Ok(Operand::new(
                V::TextRelabel(Box::new(operand)),
                Some("text"),
            ));
        }
        _ => {
            let key = format!("({}::{target})", operand.key());
            return Ok(Operand::sql(key, Some(base_type(target))));
        }
    }
    operand.data_type = Some(target.to_owned());
    Ok(operand)
}

fn convert_number(value: &str, source: Option<&str>, target: &str) -> Option<String> {
    match (source, target) {
        (Some("real"), "double precision") => {
            Some(f64::from(value.parse::<f32>().ok()?).to_string())
        }
        (Some("double precision"), "real") => {
            let input = value.parse::<f64>().ok()?;
            let output = input as f32;
            (output.is_finite() && (output != 0.0 || input == 0.0)).then(|| output.to_string())
        }
        (Some("real" | "double precision"), other)
            if !matches!(other, "real" | "double precision") =>
        {
            None
        }
        _ => number_cast(value, target),
    }
}

fn number_cast(value: &str, target: &str) -> Option<String> {
    match target {
        "real" => value
            .parse::<f32>()
            .ok()
            .filter(|output| output.is_finite() && (*output != 0.0 || zero_literal(value)))
            .map(|value| value.to_string()),
        "double precision" => value
            .parse::<f64>()
            .ok()
            .filter(|output| output.is_finite() && (*output != 0.0 || zero_literal(value)))
            .map(|value| value.to_string()),
        _ => normalize_number(value, target),
    }
}

fn zero_literal(value: &str) -> bool {
    value
        .split(['e', 'E'])
        .next()
        .is_some_and(|mantissa| !mantissa.bytes().any(|digit| matches!(digit, b'1'..=b'9')))
}

fn unary(op: UnaryOperator, operand: Operand) -> Result<Operand, Error> {
    match (op, operand.value) {
        (UnaryOperator::Minus, OperandValue::Number(value)) => {
            let number = value
                .strip_prefix('-')
                .map_or_else(|| format!("-{value}"), str::to_owned);
            let data_type = operand.data_type.as_deref().ok_or_else(unsupported)?;
            let number = number_cast(&number, data_type).ok_or_else(unsupported)?;
            Ok(Operand::new(OperandValue::Number(number), Some(data_type)))
        }
        (UnaryOperator::Plus, value) if operand.data_type.as_deref().is_some_and(numeric) => {
            Ok(Operand {
                value,
                data_type: operand.data_type,
            })
        }
        (UnaryOperator::Not, value) => {
            let operand = boolean_operand(Operand {
                value,
                data_type: operand.data_type,
            })?;
            Ok(Operand::boolean(format!("(NOT {})", operand.key())))
        }
        (UnaryOperator::Minus, value) => {
            let operand = Operand {
                value,
                data_type: operand.data_type,
            };
            let data_type = operand.data_type.clone();
            let key = format!("({op} {})", operand.key());
            Ok(Operand {
                value: OperandValue::Sql(key),
                data_type,
            })
        }
        _ => Err(unsupported()),
    }
}

fn boolean_operand(operand: Operand) -> Result<Operand, Error> {
    match operand.data_type.as_deref() {
        None => cast(operand, "boolean"),
        Some("boolean") => Ok(operand),
        _ => Err(unsupported()),
    }
}

fn logical(op: &BinaryOperator, left: Operand, right: Operand) -> Operand {
    let mut children = Vec::new();
    for operand in [left, right] {
        match operand.value {
            OperandValue::Logical(child_op, items) if &child_op == op => children.extend(items),
            _ => children.push(operand),
        }
    }
    Operand::new(OperandValue::Logical(op.clone(), children), Some("boolean"))
}

fn comparison_operator(op: &BinaryOperator) -> bool {
    use BinaryOperator::*;
    matches!(
        op,
        Eq | NotEq
            | Gt
            | Lt
            | GtEq
            | LtEq
            | PGRegexMatch
            | PGRegexIMatch
            | PGRegexNotMatch
            | PGRegexNotIMatch
            | PGLikeMatch
            | PGILikeMatch
            | PGNotLikeMatch
            | PGNotILikeMatch
    )
}

fn arithmetic(op: &BinaryOperator, left: Operand, right: Operand) -> Result<Operand, Error> {
    let decimal = |ty: &&str| integral(ty) || *ty == "numeric";
    let left_type = left
        .data_type
        .as_deref()
        .filter(decimal)
        .ok_or_else(unsupported)?;
    let right_type = right
        .data_type
        .as_deref()
        .filter(decimal)
        .ok_or_else(unsupported)?;
    let data_type = ["numeric", "bigint", "integer", "smallint"]
        .into_iter()
        .find(|ty| *ty == left_type || *ty == right_type)
        .ok_or_else(unsupported)?;
    // PostgreSQL casts integral operands explicitly for numeric arithmetic.
    let (left, right) = if data_type == "numeric" {
        (
            comparison_operand(left, data_type)?,
            comparison_operand(right, data_type)?,
        )
    } else {
        (left, right)
    };
    Ok(Operand::sql(
        format!("({} {op} {})", left.key(), right.key()),
        Some(data_type),
    ))
}

fn comparison_type<'a>(
    left: Option<&'a str>,
    right: Option<&'a str>,
) -> Result<Option<&'a str>, Error> {
    match (left, right) {
        (None, None) => Ok(None),
        (Some(left), Some(right)) if numeric(left) && numeric(right) => {
            let target = ["double precision", "real", "numeric"]
                .into_iter()
                .find(|ty| *ty == left || *ty == right)
                .unwrap_or("integral");
            Ok(Some(if target == "real" && left != right {
                "double precision"
            } else {
                target
            }))
        }
        (Some(left), Some(right)) if textual(left) && textual(right) => Ok(Some("text")),
        (Some(left), Some(right)) if left != right => Err(unsupported()),
        (Some(known), _) | (_, Some(known)) => {
            Ok(Some(if textual(known) { "text" } else { known }))
        }
    }
}

fn comparison_operand(mut operand: Operand, target: &str) -> Result<Operand, Error> {
    let input = operand.data_type.as_deref();
    match (input, &mut operand.value) {
        (None, OperandValue::Null) if target == "integral" => cast(operand, "integer"),
        (None, _) => cast(operand, target),
        (Some(input), OperandValue::Number(value)) if numeric(input) && numeric(target) => {
            if target != "integral" {
                *value = convert_number(value, Some(input), target).ok_or_else(unsupported)?;
            }
            operand.data_type = Some(target.to_owned());
            Ok(operand)
        }
        (Some(input), OperandValue::Null) if integral(input) && target == "integral" => {
            cast(operand, "integer")
        }
        (Some(input), _) if integral(input) && target == "numeric" => cast(operand, target),
        (Some(input), _) if textual(input) && target == "text" => text_operand(operand),
        _ => Ok(operand),
    }
}

fn text_operand(operand: Operand) -> Result<Operand, Error> {
    let textual = cast(operand, "text")?;
    // An implicit varchar relabel does not affect the containing text operation.
    match textual.value {
        OperandValue::TextRelabel(inner) => Ok(*inner),
        _ => Ok(textual),
    }
}

fn unary_function(name: &str, operand: Operand) -> Result<Operand, Error> {
    let result_type = match name {
        "lower" | "upper" | "btrim" => "text",
        "length" | "char_length" | "character_length" => "integer",
        _ => return Err(unsupported()),
    };
    let input = operand.data_type.as_deref();
    let argument = match input {
        None => text_operand(operand)?,
        Some(input) if textual(input) => text_operand(operand)?,
        Some("bytea") if name == "length" => {
            return Ok(Operand::sql(
                format!("length({}::bytea)", operand.key()),
                Some(result_type),
            ));
        }
        _ => return Err(unsupported()),
    };
    Ok(Operand::sql(
        format!("{name}({})", argument.key()),
        Some(result_type),
    ))
}

fn unsupported() -> Error {
    Error::Unsupported("PostgreSQL CHECK or index expression".into())
}
