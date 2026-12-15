use sqlparser::ast::{
    AccessExpr, Array, BinaryOperator, CaseWhen, CastKind, CeilFloorKind, DataType, DateTimeField,
    Expr, ExtractSyntax, FunctionArg, FunctionArgExpr, FunctionArguments, InTarget, Subscript,
    TrimWhereField, UnaryOperator, Value,
};

use crate::{
    postgres::types::TypeReference,
    schema::{ColumnType, IntegerWidth},
};

use super::{
    Analyzer, Ctes, ExprType, QueryTypeError, Scope, error_unsupported,
    resolve::projection_nullable, type_mismatch,
};

mod catalog;
mod dialect;
mod from_functions;
mod functions;
mod overload;
mod row_bound;
mod table_syntax;
mod types;
mod variadic_syntax;

pub use dialect::ParsedQuery;
pub(super) use dialect::Postgres;
pub(crate) use dialect::{describe_postgres, infer_postgres};
use overload::{Candidate, Overload, Resolved};
pub(crate) use types::column as postgres_builtin_column;
pub(super) use types::common_type;
#[cfg(feature = "postgres-offline")]
pub(crate) use types::is_builtin_composite;

type Result<T = ExprType> = std::result::Result<T, QueryTypeError>;

pub(super) fn expression(
    analyzer: &Analyzer<'_, Postgres<'_>>,
    expr: &Expr,
    scope: &Scope<'_>,
    ctes: &Ctes<'_>,
) -> Result {
    ExpressionContext {
        analyzer,
        scope,
        ctes,
    }
    .expression(expr)
}

struct ExpressionContext<'a, 's> {
    analyzer: &'a Analyzer<'s, Postgres<'s>>,
    scope: &'a Scope<'a>,
    ctes: &'a Ctes<'a>,
}

impl ExpressionContext<'_, '_> {
    fn infer(&self, expr: &Expr) -> Result {
        self.analyzer.expr(expr, self.scope, self.ctes)
    }

    fn nullable(&self, expr: &Expr, ty: &ExprType) -> bool {
        match (expr, ty) {
            (Expr::Function(function), ExprType::Known(output)) => {
                if matches!(function.name.0.as_slice(), [name] if name.as_ident().is_some_and(|name| {
                    name.quote_style.is_none() && name.value.eq_ignore_ascii_case("coalesce")
                })) && let FunctionArguments::List(arguments) = &function.args
                {
                    return !arguments.args.iter().any(|argument| {
                        matches!(argument, FunctionArg::Unnamed(FunctionArgExpr::Expr(candidate))
                            if self.non_null_input(candidate, output))
                    });
                }
                !row_bound::is_count_star(self.analyzer, function)
            }
            (
                Expr::Cast {
                    kind: CastKind::Cast | CastKind::DoubleColon,
                    expr,
                    format: None,
                    ..
                },
                ExprType::Known(output),
            ) => !self.non_null_input(expr, output),
            (Expr::Subquery(query), _) => {
                !row_bound::has_guaranteed_count_row(self.analyzer, query)
            }
            _ => true,
        }
    }

    fn non_null_input(&self, expr: &Expr, output: &ColumnType) -> bool {
        self.infer(expr).is_ok_and(|input| {
            cast_preserves_non_null(&input, output)
                && !projection_nullable(self.analyzer, expr, &input, self.scope, self.ctes)
        })
    }

    fn expression(&self, expr: &Expr) -> Result {
        match expr {
            Expr::Value(value) => literal(&value.value),
            Expr::TypedString(literal) if !literal.uses_odbc_syntax => {
                self.data_type(&literal.data_type).map(ExprType::Known)
            }
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
                ..
            } => {
                let target = self.data_type(data_type)?;
                self.cast(expr, &target)
            }
            Expr::UnaryOp { op, expr } => self.unary(*op, expr),
            Expr::BinaryOp { left, op, right } => self.binary(left, op, right),
            Expr::IsTrue(operand)
            | Expr::IsNotTrue(operand)
            | Expr::IsFalse(operand)
            | Expr::IsNotFalse(operand)
            | Expr::IsUnknown(operand)
            | Expr::IsNotUnknown(operand) => {
                self.predicate(operand)?;
                Ok(self.analyzer.boolean())
            }
            Expr::IsNull(operand) | Expr::IsNotNull(operand) => {
                self.infer(operand)?;
                Ok(self.analyzer.boolean())
            }
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => self
                .operator("=", &[self.infer(left)?, self.infer(right)?])?
                .result(),
            Expr::IsJson { expr, .. } => {
                let ty = self.infer(expr)?;
                match types::expr_id(&ty)? {
                    Some("bytea" | "json" | "jsonb") => {}
                    _ => self.require(&ty, &ColumnType::Text)?,
                }
                Ok(self.analyzer.boolean())
            }
            Expr::IsNormalized { expr, .. } => {
                self.require(&self.infer(expr)?, &ColumnType::Text)?;
                Ok(self.analyzer.boolean())
            }
            Expr::In {
                expr,
                target,
                global: false,
                ..
            } => self.in_target(expr, target),
            Expr::Between {
                expr, low, high, ..
            } => {
                let inputs = [self.infer(expr)?, self.infer(low)?, self.infer(high)?];
                self.operator(">=", &inputs[..2])?;
                self.operator("<=", &[self.refresh(&inputs[0]), inputs[2].clone()])?;
                Ok(self.analyzer.boolean())
            }
            Expr::Like {
                expr,
                pattern,
                escape_char,
                any: false,
                ..
            } => self.pattern_match("~~", expr, pattern, escape_char.as_deref()),
            Expr::ILike {
                expr,
                pattern,
                escape_char,
                any: false,
                ..
            } => self.pattern_match("~~*", expr, pattern, escape_char.as_deref()),
            Expr::SimilarTo {
                expr,
                pattern,
                escape_char,
                ..
            } => self.pattern_match("~", expr, pattern, escape_char.as_deref()),
            Expr::AnyOp {
                left,
                compare_op,
                right,
                ..
            }
            | Expr::AllOp {
                left,
                compare_op,
                right,
            } => self.quantified(left, compare_op, right),
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => self.case(operand.as_deref(), conditions, else_result.as_deref()),
            Expr::Function(function) => self.function(function),
            Expr::Array(array) => self.array(array, None),
            Expr::CompoundFieldAccess { root, access_chain } => self.subscript(root, access_chain),
            Expr::AtTimeZone {
                timestamp,
                time_zone,
            } => self.builtin(
                "timezone",
                &[self.infer(time_zone)?, self.infer(timestamp)?],
            ),
            Expr::Extract {
                expr,
                syntax: ExtractSyntax::From,
                ..
            } => self.builtin(
                "extract",
                &[ExprType::Known(ColumnType::Text), self.infer(expr)?],
            ),
            Expr::Interval(interval) => {
                self.require(&self.infer(&interval.value)?, &ColumnType::Text)?;
                types::column("interval").map(ExprType::Known)
            }
            Expr::Ceil {
                expr,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => self.builtin("ceil", &[self.infer(expr)?]),
            Expr::Floor {
                expr,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => self.builtin("floor", &[self.infer(expr)?]),
            Expr::Position { expr, r#in } => {
                self.builtin("position", &[self.infer(r#in)?, self.infer(expr)?])
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                shorthand,
                ..
            } => {
                let name = if *shorthand { "substr" } else { "substring" };
                if let (None, Some(length)) = (substring_from, substring_for) {
                    return self.builtin(
                        name,
                        &[
                            self.infer(expr)?,
                            ExprType::Known(ColumnType::Integer(IntegerWidth::Regular)),
                            self.infer(length)?,
                        ],
                    );
                }
                self.builtin_exprs(
                    name,
                    std::iter::once(expr.as_ref())
                        .chain(substring_from.as_deref())
                        .chain(substring_for.as_deref()),
                )
            }
            Expr::Overlay {
                expr,
                overlay_what,
                overlay_from,
                overlay_for,
            } => self.builtin_exprs(
                "overlay",
                [expr.as_ref(), overlay_what.as_ref(), overlay_from.as_ref()]
                    .into_iter()
                    .chain(overlay_for.as_deref()),
            ),
            Expr::Trim {
                expr,
                trim_where,
                trim_what,
                trim_characters,
            } => {
                let name = match trim_where {
                    Some(TrimWhereField::Leading) => "ltrim",
                    Some(TrimWhereField::Trailing) => "rtrim",
                    _ => "btrim",
                };
                let chars = trim_characters.iter().flatten();
                self.builtin_exprs(
                    name,
                    [expr.as_ref()]
                        .into_iter()
                        .chain(trim_what.as_deref())
                        .chain(chars),
                )
            }
            Expr::Collate { expr, .. } => {
                let ty = self.infer(expr)?;
                self.require(&ty, &ColumnType::Text)?;
                Ok(ty)
            }
            Expr::Tuple(fields) => {
                for field in fields {
                    self.infer(field)?;
                }
                types::column("record").map(ExprType::Known)
            }
            _ => Err(error_unsupported(format!("PostgreSQL expression {expr}"))),
        }
    }

    fn predicate(&self, expr: &Expr) -> Result<()> {
        self.analyzer.predicate(expr, self.scope, self.ctes)
    }

    fn data_type(&self, data_type: &DataType) -> Result<ColumnType> {
        let Some(reference) = TypeReference::parse(data_type) else {
            return types::data_type(data_type);
        };
        let dialect = &self.analyzer.dialect;
        let unsupported = || error_unsupported(format!("PostgreSQL type {data_type}"));
        for schema in reference.schemas(&self.analyzer.options.search_path) {
            if schema == "pg_catalog" && reference.is_builtin() {
                if reference.has_modifiers() {
                    return types::data_type(data_type);
                }
                let column = types::column(&reference.name)?;
                if !reference.array || matches!(column, ColumnType::Array(_)) {
                    return Ok(column);
                }
                let array = ColumnType::Array(Box::new(column));
                return types::id(&array)
                    .is_some()
                    .then_some(array)
                    .ok_or_else(unsupported);
            }
            if let Some(spelling) = dialect.custom_types.query_type(&reference, schema) {
                return spelling
                    .map(ColumnType::from_postgres)
                    .ok_or_else(unsupported);
            }
            if let Some(ty) = dialect.schema.postgres_composite_type(&reference, schema) {
                return Ok(ty);
            }
        }
        Err(unsupported())
    }

    fn require(&self, ty: &ExprType, expected: &ColumnType) -> Result<()> {
        let expected_id = types::id(expected).expect("required PostgreSQL type");
        if let Some(source) = types::expr_id(ty)?
            && !types::implicitly_casts(source, expected_id)
        {
            return Err(type_mismatch(format!(
                "expected {expected_id}, got {source}"
            )));
        }
        self.analyzer.constrain(ty, expected)
    }

    fn refresh(&self, ty: &ExprType) -> ExprType {
        match ty {
            ExprType::Parameter(name) => self
                .analyzer
                .parameter(name)
                .map_or_else(|| ty.clone(), ExprType::Known),
            _ => ty.clone(),
        }
    }

    fn unary(&self, op: UnaryOperator, expr: &Expr) -> Result {
        if op == UnaryOperator::Not {
            self.predicate(expr)?;
            return Ok(self.analyzer.boolean());
        }
        if op == UnaryOperator::Minus
            && let Expr::Value(value) = expr
            && let Value::Number(number, false) = &value.value
        {
            return Ok(numeric_literal(number, true));
        }
        if matches!(
            op,
            UnaryOperator::BangNot | UnaryOperator::PGPostfixFactorial
        ) {
            return Err(error_unsupported(format!("PostgreSQL unary operator {op}")));
        }
        self.operator(&op.to_string(), &[self.infer(expr)?])?
            .result()
    }

    fn binary(&self, left: &Expr, op: &BinaryOperator, right: &Expr) -> Result {
        if matches!(op, BinaryOperator::And | BinaryOperator::Or) {
            self.predicate(left)?;
            self.predicate(right)?;
            return Ok(self.analyzer.boolean());
        }
        let op = operator_name(op)?;
        self.operator(&op, &[self.infer(left)?, self.infer(right)?])?
            .result()
    }

    fn operator<'a>(&self, name: &str, inputs: &'a [ExprType]) -> Result<Resolved<'a>> {
        if matches!(name, "=" | "<>" | "<" | ">" | "<=" | ">=")
            && let Some(argument) = inputs.iter().find_map(|input| match input {
                ExprType::Known(ty) if self.analyzer.dialect.is_enum_type(ty) => Some(ty),
                _ => None,
            })
        {
            for input in inputs {
                match input {
                    ExprType::Known(ty) if ty == argument => {}
                    ExprType::Parameter(_) | ExprType::UnknownString | ExprType::Null => {
                        self.analyzer.constrain(input, argument)?;
                    }
                    _ => {
                        return Err(type_mismatch(format!(
                            "no PostgreSQL overload for {name} with arguments {inputs:?}"
                        )));
                    }
                }
            }
            return Ok(Resolved::EnumComparison(argument.clone()));
        }
        let candidates = catalog::operators(name)
            .filter_map(|(args, result)| {
                let candidate = Candidate::operator(args, result);
                (candidate.args.len() == inputs.len()).then_some(candidate)
            })
            .collect();
        overload::resolve(self.analyzer, name, inputs, candidates, Overload::Operator)
    }

    fn quantified(&self, left: &Expr, op: &BinaryOperator, right: &Expr) -> Result {
        let left = self.infer(left)?;
        let right_type = self.infer(right)?;
        let scalar_subquery = matches!(right, Expr::Subquery(_));
        let right_element = if scalar_subquery {
            right_type.clone()
        } else {
            match &right_type {
                ExprType::Known(ColumnType::Array(element)) => ExprType::Known(*element.clone()),
                ExprType::Known(ty) => {
                    let element = types::id(ty)
                        .and_then(catalog::pg_type)
                        .and_then(|ty| ty.element)
                        .ok_or_else(|| {
                            type_mismatch(
                                "right operand of ANY/ALL must be an array or scalar subquery",
                            )
                        })?;
                    ExprType::Known(types::column(element)?)
                }
                ExprType::Dynamic => {
                    return Err(type_mismatch("cannot determine ANY/ALL array type"));
                }
                _ => ExprType::Null,
            }
        };
        let inputs = [left, right_element];
        let resolved = self.operator(&operator_name(op)?, &inputs)?;
        if !scalar_subquery && matches!(right_type, ExprType::Parameter(_)) {
            let element = resolved
                .argument(1)?
                .ok_or_else(|| type_mismatch("cannot determine ANY/ALL array element type"))?;
            if let ExprType::Known(array) = self.make_array(ExprType::Known(element))? {
                self.analyzer.constrain(&right_type, &array)?;
            }
        }
        let result = resolved.result()?;
        self.require(&result, &ColumnType::Boolean)?;
        Ok(result)
    }

    fn in_target(&self, expr: &Expr, target: &InTarget) -> Result {
        let left = self.infer(expr)?;
        match target {
            InTarget::Subquery(query) => {
                let right = self
                    .analyzer
                    .scalar_subquery(query, self.scope, self.ctes)?;
                self.operator("=", &[left, right])?;
            }
            InTarget::List(values) if !values.is_empty() => {
                for value in values {
                    self.operator("=", &[self.refresh(&left), self.infer(value)?])?;
                }
            }
            _ => return Err(error_unsupported("PostgreSQL IN target")),
        }
        Ok(self.analyzer.boolean())
    }

    fn pattern_match(
        &self,
        op: &str,
        value: &Expr,
        pattern: &Expr,
        escape: Option<&Expr>,
    ) -> Result {
        let value = self.infer(value)?;
        let pattern = self.infer(pattern)?;
        let escape = escape.map(|expr| self.infer(expr)).transpose()?;
        let pattern = match (op, escape) {
            ("~", Some(escape)) => self.builtin("similar_to_escape", &[pattern, escape])?,
            ("~", None) => self.builtin("similar_to_escape", &[pattern])?,
            (_, Some(escape)) => self.builtin("like_escape", &[pattern, escape])?,
            (_, None) => pattern,
        };
        self.operator(op, &[value, pattern])?.result()
    }

    fn case(
        &self,
        operand: Option<&Expr>,
        branches: &[CaseWhen],
        fallback: Option<&Expr>,
    ) -> Result {
        let operand = operand.map(|expr| self.infer(expr)).transpose()?;
        let operand = operand.map(|ty| match ty {
            ExprType::UnknownString | ExprType::Null => ExprType::Known(ColumnType::Text),
            ty => ty,
        });
        let mut outputs = Vec::with_capacity(branches.len() + 1);
        for branch in branches {
            if let Some(operand) = &operand {
                self.operator(
                    "=",
                    &[self.refresh(operand), self.infer(&branch.condition)?],
                )?;
            } else {
                self.predicate(&branch.condition)?;
            }
            outputs.push(self.infer(&branch.result)?);
        }
        outputs.insert(
            0,
            fallback
                .map(|expr| self.infer(expr))
                .transpose()?
                .unwrap_or(ExprType::Null),
        );
        // PostgreSQL considers ELSE first during result type resolution.
        self.analyzer.common_type(&outputs)
    }

    fn cast(&self, expr: &Expr, target: &ColumnType) -> Result {
        let mut expr = expr;
        while let Expr::Nested(inner) = expr {
            expr = inner;
        }
        if let (Expr::Array(array), ColumnType::Array(element)) = (expr, target) {
            return self.array(array, Some(element));
        }
        let source = self.infer(expr)?;
        if let ExprType::Known(source) = &source
            && !types::can_cast(source, target)
        {
            return Err(type_mismatch(format!(
                "cannot cast {source:?} to {target:?}"
            )));
        }
        if matches!(source, ExprType::Dynamic) {
            return Err(error_unsupported("dynamic PostgreSQL expression"));
        }
        self.analyzer.constrain(&source, target)?;
        Ok(ExprType::Known(target.clone()))
    }

    fn array(&self, array: &Array, target_element: Option<&ColumnType>) -> Result {
        let element_type = if let Some(target) = target_element {
            for element in &array.elem {
                if let Expr::Array(inner) = element {
                    self.array(inner, Some(target))?;
                } else {
                    self.cast(element, target)?;
                }
            }
            ExprType::Known(target.clone())
        } else {
            if array.elem.is_empty() {
                return Err(type_mismatch(
                    "cannot determine the element type of an empty array",
                ));
            }
            let elements = array
                .elem
                .iter()
                .map(|expr| self.infer(expr))
                .collect::<Result<Vec<_>>>()?;
            self.analyzer.common_type(&elements)?
        };
        self.make_array(element_type)
    }

    fn make_array(&self, element: ExprType) -> Result {
        match element {
            ExprType::Known(ty @ ColumnType::Array(_)) => Ok(ExprType::Known(ty)),
            ExprType::Known(element) => {
                let dialect = &self.analyzer.dialect;
                let custom = element
                    .postgres_base_type_name()
                    .is_some_and(|name| dialect.custom_types.contains(name))
                    || dialect
                        .schema
                        .postgres_composite_columns(&element)
                        .is_some();
                let array = ColumnType::Array(Box::new(element));
                if types::id(&array).is_some() || custom {
                    Ok(ExprType::Known(array))
                } else {
                    Err(type_mismatch(
                        "PostgreSQL type has no corresponding array type",
                    ))
                }
            }
            _ => Err(type_mismatch(
                "cannot resolve PostgreSQL array element type",
            )),
        }
    }

    fn subscript(&self, root: &Expr, chain: &[AccessExpr]) -> Result {
        if matches!(root, Expr::Array(_)) {
            return Err(error_unsupported(
                "PostgreSQL requires parentheses around a subscripted array constructor",
            ));
        }
        // SQLparser represents a qualified column before a subscript as
        // an identifier followed by dot accesses. Parenthesized expressions
        // remain separate, since their dots select composite fields.
        let (root, chain) = if let Expr::Identifier(qualifier) = root
            && matches!(chain.first(), Some(AccessExpr::Dot(Expr::Identifier(_))))
        {
            let path: Vec<_> = std::iter::once(self.analyzer.identifier(qualifier))
                .chain(chain.iter().map_while(|access| match access {
                    AccessExpr::Dot(Expr::Identifier(name)) => Some(self.analyzer.identifier(name)),
                    _ => None,
                }))
                .collect();
            let ty = self.scope.lookup(self.analyzer, &path)?.ty.clone();
            (ty, &chain[path.len() - 1..])
        } else {
            (self.infer(root)?, chain)
        };
        let ExprType::Known(root) = root else {
            return Err(type_mismatch(
                "cannot determine the type of subscripted expression",
            ));
        };
        if chain.is_empty() {
            return Ok(ExprType::Known(root));
        }
        let id = types::id(&root);
        let element = match &root {
            ColumnType::Array(element) => *element.clone(),
            ColumnType::Json { binary: true } => root.clone(),
            _ => {
                let element = id
                    .and_then(catalog::pg_type)
                    .and_then(|ty| ty.element)
                    .ok_or_else(|| type_mismatch("cannot subscript this PostgreSQL type"))?;
                types::column(element)?
            }
        };
        let mut sliced = false;
        for access in chain {
            match access {
                AccessExpr::Subscript(Subscript::Index { index }) => {
                    let ty = self.infer(index)?;
                    if id == Some("jsonb")
                        && !types::expr_id(&ty)?
                            .is_some_and(|source| types::implicitly_casts(source, "int4"))
                    {
                        self.require(&ty, &ColumnType::Text)?;
                    } else if id == Some("jsonb") {
                        self.require(&ty, &ColumnType::Integer(IntegerWidth::Regular))?;
                    } else {
                        self.array_index(&ty)?;
                    }
                }
                AccessExpr::Subscript(Subscript::Slice {
                    lower_bound,
                    upper_bound,
                    stride: None,
                }) if id != Some("jsonb") => {
                    for bound in lower_bound.iter().chain(upper_bound) {
                        self.array_index(&self.infer(bound)?)?;
                    }
                    sliced = true;
                }
                _ => return Err(error_unsupported("PostgreSQL field access")),
            }
        }
        Ok(ExprType::Known(if sliced { root } else { element }))
    }

    fn array_index(&self, ty: &ExprType) -> Result<()> {
        if let Some(source) = types::expr_id(ty)?
            && !types::assignment_casts(source, "int4")
        {
            return Err(type_mismatch(format!(
                "expected an integer array index, got {source}"
            )));
        }
        self.analyzer
            .constrain(ty, &ColumnType::Integer(IntegerWidth::Regular))
    }
}

fn cast_preserves_non_null(input: &ExprType, output: &ColumnType) -> bool {
    match input {
        ExprType::Known(input) => {
            if input == output {
                return true;
            }
            let (Some(source), Some(target)) = (types::id(input), types::id(output)) else {
                return false;
            };
            source == target
                || catalog::cast(source, target).is_some_and(|(_, binary)| binary)
                || matches!(
                    (input, output),
                    (
                        ColumnType::Integer(_)
                            | ColumnType::Decimal { .. }
                            | ColumnType::Real
                            | ColumnType::Double,
                        ColumnType::Integer(_)
                            | ColumnType::Decimal { .. }
                            | ColumnType::Real
                            | ColumnType::Double,
                    )
                )
        }
        ExprType::UnknownString => {
            matches!(types::id(output), Some("text" | "varchar" | "bpchar"))
        }
        _ => false,
    }
}

fn operator_name(op: &BinaryOperator) -> Result<String> {
    match op {
        BinaryOperator::PGCustomBinaryOperator(parts) => match parts.as_slice() {
            [name] => Ok(name.clone()),
            [schema, name] if schema == "pg_catalog" || schema == "\"pg_catalog\"" => {
                Ok(name.clone())
            }
            _ => Err(error_unsupported(format!("PostgreSQL operator {op}"))),
        },
        BinaryOperator::NotEq => Ok("<>".into()),
        _ => Ok(op.to_string()),
    }
}

fn literal(value: &Value) -> Result {
    match value {
        Value::Boolean(_) => Ok(ExprType::Known(ColumnType::Boolean)),
        Value::Number(number, false) => Ok(numeric_literal(number, false)),
        Value::SingleQuotedString(_)
        | Value::DollarQuotedString(_)
        | Value::EscapedStringLiteral(_)
        | Value::UnicodeStringLiteral(_)
        | Value::NationalStringLiteral(_) => Ok(ExprType::UnknownString),
        Value::SingleQuotedByteStringLiteral(_) | Value::HexStringLiteral(_) => {
            types::column("bit").map(ExprType::Known)
        }
        _ => Err(error_unsupported(format!("PostgreSQL literal {value}"))),
    }
}

fn numeric_literal(number: &str, negative: bool) -> ExprType {
    use std::borrow::Cow;

    let digits = if number.contains('_') {
        Cow::Owned(number.replace('_', ""))
    } else {
        Cow::Borrowed(number)
    };
    let (base, integer) = match digits.as_bytes() {
        [b'0', b'x' | b'X', ..] => (16, &digits[2..]),
        [b'0', b'o' | b'O', ..] => (8, &digits[2..]),
        [b'0', b'b' | b'B', ..] => (2, &digits[2..]),
        _ => (10, digits.as_ref()),
    };
    let magnitude = u64::from_str_radix(integer, base).ok();
    let allowance = u64::from(negative);
    let ty = match magnitude {
        Some(value) if value <= i32::MAX as u64 + allowance => {
            ColumnType::Integer(IntegerWidth::Regular)
        }
        Some(value) if value <= i64::MAX as u64 + allowance => {
            ColumnType::Integer(IntegerWidth::Big)
        }
        _ => ColumnType::Decimal {
            precision: None,
            scale: None,
        },
    };
    ExprType::Known(ty)
}
