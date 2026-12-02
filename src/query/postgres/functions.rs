use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArgumentClause,
    FunctionArguments, ObjectNamePart, Value, WindowFrameBound, WindowType,
};

use crate::query::{ExprType, error_unsupported, type_mismatch};
use crate::schema::{ColumnType, IntegerWidth};

use super::catalog::{self, FunctionKind, Signature};
use super::overload::{self, Candidate, Overload};
use super::{ExpressionContext, Result, make_array, types};

impl ExpressionContext<'_, '_> {
    pub(super) fn function(&self, function: &Function) -> Result {
        let (schema, name, keyword) = self.function_name(function)?;
        if function.uses_odbc_syntax
            || !matches!(function.parameters, FunctionArguments::None)
            || function.null_treatment.is_some()
        {
            return Err(error_unsupported(format!(
                "PostgreSQL function call {function}"
            )));
        }
        if let FunctionArguments::Subquery(query) = &function.args {
            if keyword && name == "array" {
                return make_array(
                    self.analyzer
                        .scalar_subquery(query, self.scope, self.ctes)?,
                );
            }
            return Err(error_unsupported(format!(
                "PostgreSQL function call {function}"
            )));
        }
        let arguments = match &function.args {
            FunctionArguments::List(arguments) => Some(arguments),
            _ => None,
        };
        let args = arguments.map_or(&[][..], |args| args.args.as_slice());
        if keyword && let Some(result) = self.special_function(&name, args, function) {
            return result;
        }

        self.function_clauses(function)?;
        let inline_order = arguments.is_some_and(|args| {
            args.clauses
                .iter()
                .any(|clause| matches!(clause, FunctionArgumentClause::OrderBy(_)))
        });
        let distinct = arguments.is_some_and(|args| args.duplicate_treatment.is_some());
        let star = matches!(args, [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)]);
        let (mut names, mut inputs) = self.arguments(if star { &[] } else { args })?;
        let direct_count = inputs.len();
        for order in &function.within_group {
            names.push(None);
            inputs.push(self.infer(&order.expr)?);
        }

        let mut candidates = Vec::new();
        if let Some(search_position) = self.search_position(schema.as_deref(), "pg_catalog") {
            for signature in catalog::functions(&name) {
                if !function_kind_matches(signature.kind, function, inline_order, distinct, star)
                    || (signature.kind == FunctionKind::Ordered
                        && signature.direct_args != direct_count)
                    || (signature.kind == FunctionKind::Hypothetical
                        && direct_count != function.within_group.len())
                    || (name == "count" && !star && inputs.is_empty())
                {
                    continue;
                }
                if let Some(candidate) = builtin_candidate(signature, &names, search_position) {
                    candidates.push(candidate);
                }
            }
        }
        if !star
            && !inline_order
            && !distinct
            && function.over.is_none()
            && function.filter.is_none()
            && function.within_group.is_empty()
            && names.iter().all(Option::is_none)
        {
            self.registered_functions(schema.as_deref(), &name, inputs.len(), &mut candidates);
            let found_exact = candidates.iter().any(|candidate| {
                candidate.args.iter().zip(&inputs).all(|(target, input)| {
                    types::expr_id(input)
                        .ok()
                        .flatten()
                        .is_some_and(|source| source == *target)
                })
            });
            if !found_exact
                && (schema.is_none() || schema.as_deref() == Some("pg_catalog"))
                && let Some(result) = self.function_cast(&name, &inputs)
            {
                return result;
            }
        }
        let name = function.name.to_string();
        overload::resolve(
            self.analyzer,
            &name,
            &inputs,
            candidates,
            Overload::Function,
        )?
        .result()
    }

    fn function_name(&self, function: &Function) -> Result<(Option<String>, String, bool)> {
        match function.name.0.as_slice() {
            [ObjectNamePart::Identifier(name)] => Ok((
                None,
                self.analyzer.identifier(name),
                name.quote_style.is_none(),
            )),
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(name),
            ] => Ok((
                Some(self.analyzer.identifier(schema)),
                self.analyzer.identifier(name),
                false,
            )),
            _ => Err(error_unsupported(format!(
                "PostgreSQL function name {}",
                function.name
            ))),
        }
    }

    fn special_function(
        &self,
        name: &str,
        args: &[FunctionArg],
        function: &Function,
    ) -> Option<Result> {
        let special = matches!(
            name,
            "coalesce"
                | "nullif"
                | "least"
                | "greatest"
                | "grouping"
                | "row"
                | "json_array"
                | "json_object"
                | "json_scalar"
                | "current_date"
                | "current_time"
                | "localtime"
                | "current_timestamp"
                | "localtimestamp"
                | "current_catalog"
                | "current_role"
                | "user"
        );
        if !special {
            return None;
        }
        if function.filter.is_some()
            || function.over.is_some()
            || !function.within_group.is_empty()
            || matches!(&function.args, FunctionArguments::List(args) if args.duplicate_treatment.is_some() || !args.clauses.is_empty())
        {
            return Some(Err(type_mismatch(format!("invalid clauses for {name}"))));
        }
        Some(match name {
            "current_date" if matches!(function.args, FunctionArguments::None) => {
                Ok(ExprType::Known(ColumnType::Date))
            }
            "current_time" | "localtime" | "current_timestamp" | "localtimestamp" => {
                self.temporal_keyword(name, args, function)
            }
            "current_catalog" | "current_role" | "user"
                if matches!(function.args, FunctionArguments::None) =>
            {
                types::column("name").map(ExprType::Known)
            }
            "coalesce" | "least" | "greatest" if !args.is_empty() => self
                .positional_arguments(args)
                .and_then(|types| self.analyzer.common_type(&types)),
            "nullif" if args.len() == 2 => self.positional_arguments(args).and_then(|inputs| {
                let equality = self.operator("=", &inputs)?;
                equality
                    .argument(0)?
                    .map(ExprType::Known)
                    .ok_or_else(|| type_mismatch("cannot resolve NULLIF type"))
            }),
            "grouping" if !args.is_empty() => self
                .positional_arguments(args)
                .map(|_| ExprType::Known(ColumnType::Integer(IntegerWidth::Regular))),
            "row" => self
                .positional_arguments(args)
                .and_then(|_| types::column("record").map(ExprType::Known)),
            "json_array" => self.positional_arguments(args).map(|_| json()),
            "json_scalar" if args.len() == 1 => self.positional_arguments(args).map(|_| json()),
            "json_object" if args.is_empty() || args.iter().any(json_object_entry) => {
                self.json_object(args)
            }
            "json_object" => return None,
            _ => Err(type_mismatch(format!("invalid arguments to {name}"))),
        })
    }

    fn temporal_keyword(&self, name: &str, args: &[FunctionArg], function: &Function) -> Result {
        let precision = match args {
            [] if matches!(function.args, FunctionArguments::None) => None,
            [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(value)))] => match &value.value
            {
                Value::Number(precision, false) => Some(
                    precision
                        .parse::<u8>()
                        .map_err(|_| type_mismatch(format!("invalid PostgreSQL {name} precision")))?
                        .min(6),
                ),
                _ => {
                    return Err(type_mismatch(format!(
                        "invalid PostgreSQL {name} precision"
                    )));
                }
            },
            _ => {
                return Err(type_mismatch(format!(
                    "invalid PostgreSQL {name} precision"
                )));
            }
        };
        let with_time_zone = name.starts_with("current_");
        let column_type = if matches!(name, "current_time" | "localtime") {
            ColumnType::Time {
                precision,
                with_time_zone,
            }
        } else {
            ColumnType::Timestamp {
                precision,
                with_time_zone,
            }
        };
        Ok(ExprType::Known(column_type))
    }

    fn function_clauses(&self, function: &Function) -> Result<()> {
        if let Some(filter) = &function.filter {
            self.predicate(filter)?;
        }
        if let FunctionArguments::List(arguments) = &function.args {
            for clause in &arguments.clauses {
                match clause {
                    FunctionArgumentClause::OrderBy(order) => {
                        for item in order {
                            self.infer(&item.expr)?;
                        }
                    }
                    _ => {
                        return Err(error_unsupported(format!(
                            "PostgreSQL function argument clause {clause}"
                        )));
                    }
                }
            }
        }
        if let Some(WindowType::WindowSpec(window)) = &function.over {
            for expression in window
                .partition_by
                .iter()
                .chain(window.order_by.iter().map(|item| &item.expr))
            {
                self.infer(expression)?;
            }
            if let Some(frame) = &window.window_frame {
                for bound in std::iter::once(&frame.start_bound).chain(frame.end_bound.as_ref()) {
                    match bound {
                        WindowFrameBound::Preceding(Some(expr))
                        | WindowFrameBound::Following(Some(expr)) => {
                            self.infer(expr)?;
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn arguments(&self, args: &[FunctionArg]) -> Result<(Vec<Option<String>>, Vec<ExprType>)> {
        let mut names = Vec::with_capacity(args.len());
        let mut inputs = Vec::with_capacity(args.len());
        for arg in args {
            let (name, arg) = match arg {
                FunctionArg::Unnamed(arg) => (None, arg),
                FunctionArg::Named {
                    name,
                    arg,
                    operator: FunctionArgOperator::RightArrow | FunctionArgOperator::Assignment,
                }
                | FunctionArg::ExprNamed {
                    name: Expr::Identifier(name),
                    arg,
                    operator: FunctionArgOperator::RightArrow | FunctionArgOperator::Assignment,
                } => (Some(self.analyzer.identifier(name)), arg),
                _ => {
                    return Err(error_unsupported(format!(
                        "PostgreSQL function argument {arg}"
                    )));
                }
            };
            if name.is_none() && names.iter().any(Option::is_some) {
                return Err(type_mismatch(
                    "positional PostgreSQL function argument follows named argument",
                ));
            }
            let FunctionArgExpr::Expr(expr) = arg else {
                return Err(error_unsupported(format!(
                    "PostgreSQL function argument {arg}"
                )));
            };
            names.push(name);
            inputs.push(self.infer(expr)?);
        }
        Ok((names, inputs))
    }

    fn json_object(&self, args: &[FunctionArg]) -> Result {
        for entry in args {
            let FunctionArg::ExprNamed {
                name,
                arg: FunctionArgExpr::Expr(value),
                operator: FunctionArgOperator::Colon | FunctionArgOperator::Value,
            } = entry
            else {
                return Err(type_mismatch("expected a key-value pair in JSON_OBJECT"));
            };
            let key = self.infer(name)?;
            self.analyzer.constrain(&key, &ColumnType::Text)?;
            self.infer(value)?;
        }
        Ok(json())
    }

    fn positional_arguments(&self, args: &[FunctionArg]) -> Result<Vec<ExprType>> {
        args.iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => self.infer(expr),
                _ => Err(error_unsupported(format!("PostgreSQL argument {arg}"))),
            })
            .collect()
    }

    fn function_cast(&self, name: &str, inputs: &[ExprType]) -> Option<Result> {
        let [input] = inputs else {
            return None;
        };
        // PostgreSQL checks for a type name before trying non-exact overloads.
        let target = catalog::pg_type(name).filter(|ty| !ty.pseudo)?;
        let allowed = match types::expr_id(input) {
            Ok(None) => matches!(input, ExprType::Null | ExprType::UnknownString),
            Ok(Some(source)) => {
                types::binary_cast(source, name)
                    || ((target.category == b'S'
                        || catalog::pg_type(source).is_some_and(|ty| ty.category == b'S'))
                        && catalog::cast(source, name).is_none()
                        && types::explicitly_casts(source, name))
            }
            Err(error) => return Some(Err(error)),
        };
        allowed.then(|| types::column(name).map(ExprType::Known))
    }

    fn search_position(
        &self,
        explicit_schema: Option<&str>,
        candidate_schema: &str,
    ) -> Option<usize> {
        if let Some(schema) = explicit_schema {
            return (schema == candidate_schema).then_some(0);
        }
        if candidate_schema == "pg_catalog"
            && !self
                .analyzer
                .options
                .search_path
                .iter()
                .any(|name| name == "pg_catalog")
        {
            return Some(0);
        }
        if self.analyzer.options.search_path.is_empty() && candidate_schema == "public" {
            return Some(1);
        }
        self.analyzer
            .options
            .search_path
            .iter()
            .position(|candidate| candidate == candidate_schema)
            .map(|index| index + 1)
    }

    fn registered_functions<'a>(
        &'a self,
        schema: Option<&str>,
        name: &str,
        arity: usize,
        candidates: &mut Vec<Candidate<'a>>,
    ) {
        candidates.extend(
            self.analyzer
                .options
                .functions
                .iter()
                .filter_map(|function| {
                    if function.name != name || function.args.len() != arity {
                        return None;
                    }
                    let search_position = self.search_position(schema, &function.schema)?;
                    let args = function
                        .args
                        .iter()
                        .map(types::id)
                        .collect::<Option<Vec<_>>>()?;
                    Some(Candidate {
                        args,
                        result: "",
                        expanded_variadic: false,
                        search_position,
                        registered_result: Some(&function.output),
                    })
                }),
        );
    }

    pub(super) fn builtin(&self, name: &str, inputs: &[ExprType]) -> Result {
        let names = vec![None; inputs.len()];
        let candidates = catalog::functions(name)
            .filter_map(|signature| builtin_candidate(signature, &names, 0))
            .collect();
        overload::resolve(self.analyzer, name, inputs, candidates, Overload::Function)?.result()
    }

    pub(super) fn builtin_exprs<'a>(
        &self,
        name: &str,
        args: impl IntoIterator<Item = &'a Expr>,
    ) -> Result {
        let inputs = args
            .into_iter()
            .map(|arg| self.infer(arg))
            .collect::<Result<Vec<_>>>()?;
        self.builtin(name, &inputs)
    }
}

fn json() -> ExprType {
    ExprType::Known(ColumnType::Json { binary: false })
}

fn json_object_entry(arg: &FunctionArg) -> bool {
    matches!(
        arg,
        FunctionArg::ExprNamed {
            operator: FunctionArgOperator::Colon | FunctionArgOperator::Value,
            ..
        }
    )
}

fn function_kind_matches(
    kind: FunctionKind,
    function: &Function,
    inline_order: bool,
    distinct: bool,
    star: bool,
) -> bool {
    if !function.within_group.is_empty() {
        return matches!(kind, FunctionKind::Ordered | FunctionKind::Hypothetical)
            && function.over.is_none()
            && !inline_order
            && !distinct
            && !star;
    }
    if function.over.is_some() {
        return matches!(kind, FunctionKind::Window | FunctionKind::Aggregate)
            && (!star || kind == FunctionKind::Aggregate)
            && (function.filter.is_none() || kind == FunctionKind::Aggregate)
            && !inline_order
            && !distinct;
    }
    match kind {
        FunctionKind::Regular => function.filter.is_none() && !inline_order && !distinct && !star,
        FunctionKind::Aggregate => true,
        _ => false,
    }
}

fn builtin_candidate<'a>(
    signature: Signature,
    supplied_names: &[Option<String>],
    search_position: usize,
) -> Option<Candidate<'a>> {
    let mut args: Vec<_> = signature.args.split_ascii_whitespace().collect();
    let minimum = args.len() - signature.default_count;
    let supplied = supplied_names.len();
    let mut expanded_variadic = false;
    if supplied_names.iter().any(Option::is_some) {
        if supplied > args.len() {
            return None;
        }
        let declared: Vec<_> = signature.named_args.split_ascii_whitespace().collect();
        if declared.len() != args.len() {
            return None;
        }
        let mut used = vec![false; args.len()];
        let mut reordered = Vec::with_capacity(supplied);
        for (index, supplied_name) in supplied_names.iter().enumerate() {
            let position = match supplied_name {
                Some(name) => declared.iter().position(|candidate| *candidate == name)?,
                None => index,
            };
            if std::mem::replace(&mut used[position], true) {
                return None;
            }
            reordered.push(args[position]);
        }
        if !used[..minimum].iter().all(|matched| *matched) {
            return None;
        }
        args = reordered;
    } else if supplied >= args.len()
        && let Some(variadic) = signature.variadic
    {
        args.pop();
        args.resize(supplied, variadic);
        expanded_variadic = true;
    } else if supplied >= minimum && supplied <= args.len() {
        args.truncate(supplied);
    } else {
        return None;
    }
    Some(Candidate {
        args,
        result: signature.result,
        expanded_variadic,
        search_position,
        registered_result: None,
    })
}
