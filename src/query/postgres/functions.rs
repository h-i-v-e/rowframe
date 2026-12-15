use std::borrow::Cow;

use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArgumentClause,
    FunctionArguments, ObjectName, ObjectNamePart, Value, WindowFrameBound, WindowType,
};

use crate::postgres::query_routines::RoutineSignature;
use crate::query::{
    ExprType, Projection, error_unsupported, resolve::ExpressionSite, type_mismatch,
};
use crate::schema::{ColumnType, IntegerWidth};

use super::catalog::{self, FunctionKind, Signature};
use super::overload::{
    self, Candidate, CandidateResult, CatalogResolution, Overload, Resolved, TypeId, Variadic,
};
use super::{ExpressionContext, Result, types, variadic_syntax};

pub(super) enum TableFunctionResult {
    Scalar { ty: ExprType, name: Option<String> },
    Columns(Vec<Projection>),
    Record,
}

#[derive(Default)]
struct ArgumentNames {
    count: usize,
    // Positional calls need only the count, even when checking many overloads.
    by_position: Vec<Option<String>>,
    explicit_variadic: bool,
}

impl ArgumentNames {
    fn push(&mut self, name: Option<String>) {
        if name.is_some() && self.by_position.is_empty() {
            self.by_position.reserve(self.count + 1);
            self.by_position.resize(self.count, None);
        }
        if name.is_some() || !self.by_position.is_empty() {
            self.by_position.push(name);
        }
        self.count += 1;
    }
}

impl ExpressionContext<'_, '_> {
    pub(super) fn function(&self, function: &Function) -> Result {
        let (schema, name, keyword) = self.function_name(&function.name)?;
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
                return self.make_array(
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
        if names.explicit_variadic && (distinct || !function.within_group.is_empty()) {
            return Err(type_mismatch(
                "invalid clauses for a VARIADIC function call",
            ));
        }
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
                        && signature.details.direct_args != direct_count)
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
            && let Some(result) = self.plain_function_candidates(
                schema.as_deref(),
                &name,
                &names,
                &inputs,
                &mut candidates,
            )
        {
            return result;
        }
        let name = function.name.to_string();
        let resolved = overload::resolve(
            self.analyzer,
            &name,
            &inputs,
            candidates,
            Overload::Function,
        )?;
        if self.scope.site != ExpressionSite::Ordinary
            && let Resolved::Catalog(resolution) = &resolved
        {
            validate_function_site(self.scope.site, resolution.declaration())?;
        }
        resolved.result()
    }

    pub(super) fn table_function(
        &self,
        function: &ObjectName,
        args: &[FunctionArg],
    ) -> Result<TableFunctionResult> {
        let (schema, name, keyword) = self.function_name(function)?;
        if keyword && let Some(result) = self.conditional_function(&name, args) {
            return self.table_expression(result?);
        }
        let (names, inputs) = self.arguments(args)?;
        let mut candidates = Vec::new();
        if let Some(position) = self.search_position(schema.as_deref(), "pg_catalog") {
            candidates.extend(
                catalog::functions(&name)
                    .filter(|signature| {
                        matches!(
                            signature.kind,
                            FunctionKind::Regular | FunctionKind::SetReturning
                        )
                    })
                    .filter_map(|signature| builtin_candidate(signature, &names, position)),
            );
        }
        if let Some(ty) = self.plain_function_candidates(
            schema.as_deref(),
            &name,
            &names,
            &inputs,
            &mut candidates,
        ) {
            return self.table_expression(ty?);
        }

        let Resolved::Catalog(resolution) = overload::resolve(
            self.analyzer,
            &function.to_string(),
            &inputs,
            candidates,
            Overload::Function,
        )?
        else {
            unreachable!("a PostgreSQL function resolves through the catalog");
        };
        self.table_function_result(&resolution)
    }

    fn table_expression(&self, ty: ExprType) -> Result<TableFunctionResult> {
        if let ExprType::Known(data_type) = &ty
            && let Some(composite) = self.table_function_composite(data_type)?
        {
            return Ok(composite);
        }
        Ok(TableFunctionResult::Scalar { ty, name: None })
    }

    fn table_function_composite(
        &self,
        data_type: &ColumnType,
    ) -> Result<Option<TableFunctionResult>> {
        let dialect = &self.analyzer.dialect;
        if let Some(columns) = dialect.schema.postgres_composite_columns(data_type) {
            let columns = columns
                .map(|(name, ty)| function_column(name, ty.clone()))
                .collect();
            return Ok(Some(TableFunctionResult::Columns(columns)));
        }
        if let Some(identity) = data_type.postgres_base_type_name()
            && (types::is_builtin_composite(identity)
                || (identity.starts_with("pg_catalog.")
                    && !dialect.custom_types.contains(identity)))
        {
            return Err(error_unsupported(format!(
                "PostgreSQL composite fields for {identity} require catalog metadata"
            )));
        }
        Ok(None)
    }

    fn table_function_result(
        &self,
        resolution: &CatalogResolution<'_>,
    ) -> Result<TableFunctionResult> {
        let data_type = resolution.result()?;
        if let Some(composite) = self.table_function_composite(&data_type)? {
            return Ok(composite);
        }

        let record = data_type.postgres_base_type_name() == Some("record");
        let name = match resolution.declaration() {
            CandidateResult::Builtin { columns, .. } => {
                if record && columns.len() >= 2 {
                    return columns
                        .iter()
                        .copied()
                        .map(|(name, data_type)| {
                            resolution
                                .builtin_column(data_type)
                                .map(|ty| function_column(name, ty))
                        })
                        .collect::<Result<Vec<_>>>()
                        .map(TableFunctionResult::Columns);
                }
                columns.first().map(|&(name, _)| name)
            }
            CandidateResult::Routine(signature) => {
                let columns = signature.result.columns.as_deref().unwrap_or_default();
                if record && columns.len() >= 2 {
                    return routine_projections(
                        columns
                            .iter()
                            .map(|column| (column.name.as_str(), &column.data_type)),
                        resolution,
                    );
                }
                columns.first().map(|column| column.name.as_str())
            }
            CandidateResult::Registered(_) => None,
        };
        if record {
            return Ok(TableFunctionResult::Record);
        }
        Ok(TableFunctionResult::Scalar {
            ty: ExprType::Known(data_type),
            name: name.map(str::to_owned),
        })
    }

    fn function_name(&self, function: &ObjectName) -> Result<(Option<String>, String, bool)> {
        match function.0.as_slice() {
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
                "PostgreSQL function name {function}"
            ))),
        }
    }

    fn conditional_function(&self, name: &str, args: &[FunctionArg]) -> Option<Result> {
        Some(match name {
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
            _ => return None,
        })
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
        if let Some(result) = self.conditional_function(name, args) {
            return Some(result);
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
            "grouping" if self.scope.site != ExpressionSite::Ordinary => {
                Err(type_mismatch("grouping operations are not allowed here"))
            }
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

    fn arguments(&self, args: &[FunctionArg]) -> Result<(ArgumentNames, Vec<ExprType>)> {
        let mut names = ArgumentNames::default();
        let mut inputs = Vec::with_capacity(args.len());
        for (index, arg) in args.iter().enumerate() {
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
                } => (Some(name), arg),
                _ => {
                    return Err(error_unsupported(format!(
                        "PostgreSQL function argument {arg}"
                    )));
                }
            };
            if name.is_some_and(variadic_syntax::is_explicit) {
                if index + 1 != args.len() {
                    return Err(type_mismatch(
                        "VARIADIC must mark the last function argument",
                    ));
                }
                names.explicit_variadic = true;
            }
            let name = name
                .filter(|name| !variadic_syntax::is_positional(name))
                .map(|name| self.analyzer.identifier(name));
            if name.is_none() && !names.by_position.is_empty() {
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

    fn plain_function_candidates<'a>(
        &'a self,
        schema: Option<&str>,
        name: &str,
        names: &ArgumentNames,
        inputs: &[ExprType],
        candidates: &mut Vec<Candidate<'a>>,
    ) -> Option<Result> {
        for (namespace, signatures) in self.analyzer.dialect.schema.postgres_routines(name, schema)
        {
            if let Some(position) = self.search_position(schema, namespace) {
                candidates.extend(
                    signatures
                        .iter()
                        .filter_map(|signature| routine_candidate(signature, names, position)),
                );
            }
        }
        if !names.by_position.is_empty() {
            return None;
        }
        self.registered_functions(schema, name, inputs.len(), candidates);
        if schema.is_some_and(|schema| schema != "pg_catalog")
            || candidates
                .iter()
                .any(|candidate| candidate.has_exact_args(inputs))
        {
            return None;
        }
        self.function_cast(name, inputs)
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
        for function in &self.analyzer.options.functions {
            if function.name != name || function.args.len() != arity {
                continue;
            }
            let Some(search_position) = self.search_position(schema, &function.schema) else {
                continue;
            };
            let args = function
                .args
                .iter()
                .map(TypeId::declared)
                .collect::<Vec<_>>();
            if candidates.iter().any(|candidate| {
                candidate.search_position == search_position
                    && matches!(candidate.result, CandidateResult::Routine(signature)
                        if signature.args.len() == args.len() && signature.args.iter().zip(&args)
                            .all(|(declared, id)| TypeId::declared(&declared.data_type) == *id))
            }) {
                continue;
            }
            candidates.push(Candidate {
                args: Cow::Owned(args),
                result: CandidateResult::Registered(&function.output),
                variadic: Variadic::None,
                search_position,
            });
        }
    }

    pub(super) fn builtin(&self, name: &str, inputs: &[ExprType]) -> Result {
        let names = ArgumentNames {
            count: inputs.len(),
            ..ArgumentNames::default()
        };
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

// Check the selected overload. A scalar overload with the same name remains legal.
fn validate_function_site(site: ExpressionSite, declaration: CandidateResult<'_>) -> Result<()> {
    let kind = match declaration {
        CandidateResult::Builtin { kind, .. } => kind,
        CandidateResult::Routine(signature) if signature.returns_set => FunctionKind::SetReturning,
        _ => return Ok(()),
    };
    let kind = match kind {
        FunctionKind::Regular => return Ok(()),
        FunctionKind::SetReturning if site == ExpressionSite::TableArgument => {
            return Err(type_mismatch(
                "set-returning functions must appear at top level of FROM",
            ));
        }
        FunctionKind::SetReturning => "set-returning",
        FunctionKind::Window => "window",
        _ => "aggregate",
    };
    let context = match site {
        ExpressionSite::TableArgument => "functions in FROM",
        ExpressionSite::RowFilter => "row filters",
        ExpressionSite::Ordinary => return Ok(()),
    };
    Err(type_mismatch(format!(
        "{kind} functions are not allowed in {context}"
    )))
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
        FunctionKind::Regular | FunctionKind::SetReturning => {
            function.filter.is_none() && !inline_order && !distinct && !star
        }
        FunctionKind::Aggregate => true,
        _ => false,
    }
}

fn builtin_candidate<'a>(
    signature: &'static Signature,
    supplied_names: &ArgumentNames,
    search_position: usize,
) -> Option<Candidate<'a>> {
    let details = signature.details;
    let mut args = Cow::Borrowed(signature.args);
    let variadic = candidate_arguments(
        &mut args,
        supplied_names,
        details.named_args.iter().copied().map(Some),
        signature.args.len() - details.default_count,
        details.variadic.map(TypeId::Builtin),
    )?;
    Some(Candidate {
        args,
        result: CandidateResult::Builtin {
            data_type: signature.result,
            columns: details.output_columns,
            kind: signature.kind,
        },
        variadic,
        search_position,
    })
}

fn routine_candidate<'a>(
    signature: &'a RoutineSignature,
    supplied_names: &ArgumentNames,
    search_position: usize,
) -> Option<Candidate<'a>> {
    let mut args = Cow::Owned(
        signature
            .args
            .iter()
            .map(|arg| TypeId::declared(&arg.data_type))
            .collect(),
    );
    let minimum = signature
        .args
        .iter()
        .take_while(|arg| !arg.defaulted)
        .count();
    let variadic = signature
        .args
        .last()
        .filter(|arg| arg.variadic)
        .and_then(|arg| TypeId::declared(&arg.data_type).variadic_element());
    let variadic = candidate_arguments(
        &mut args,
        supplied_names,
        signature.args.iter().map(|arg| arg.name.as_deref()),
        minimum,
        variadic,
    )?;
    Some(Candidate {
        args,
        result: CandidateResult::Routine(signature),
        variadic,
        search_position,
    })
}

fn candidate_arguments<'a>(
    args: &mut Cow<'a, [TypeId<'a>]>,
    supplied: &ArgumentNames,
    declared_names: impl Iterator<Item = Option<&'a str>>,
    minimum: usize,
    variadic: Option<TypeId<'a>>,
) -> Option<Variadic> {
    let count = supplied.count;
    let explicit_any = supplied.explicit_variadic && variadic == Some(TypeId::Builtin("any"));
    if !supplied.by_position.is_empty() {
        // PostgreSQL cannot match named arguments against expanded variadics.
        if count > args.len() || (variadic.is_some() && !supplied.explicit_variadic) {
            return None;
        }
        let declared: Vec<_> = declared_names.collect();
        if declared.len() != args.len() {
            return None;
        }
        let mut used = vec![false; args.len()];
        let mut reordered = Vec::with_capacity(count);
        let mut last_position = 0;
        for (index, name) in supplied.by_position.iter().enumerate() {
            let position = match name {
                Some(name) => declared
                    .iter()
                    .position(|candidate| *candidate == Some(name))?,
                None => index,
            };
            if std::mem::replace(&mut used[position], true) {
                return None;
            }
            reordered.push(args[position]);
            last_position = position;
        }
        if !used[..minimum].iter().all(|matched| *matched) {
            return None;
        }
        *args = Cow::Owned(reordered);
        if supplied.explicit_variadic && last_position + 1 != count {
            return Some(Variadic::Misplaced);
        }
    } else if !supplied.explicit_variadic
        && count >= args.len()
        && let Some(variadic) = variadic
    {
        let args = args.to_mut();
        args.pop();
        args.resize(count, variadic);
        return Some(Variadic::Expanded);
    } else if count >= minimum && count <= args.len() {
        match args {
            Cow::Borrowed(slice) => *slice = &slice[..count],
            Cow::Owned(args) => args.truncate(count),
        }
    } else {
        return None;
    }
    Some(if explicit_any {
        Variadic::ExplicitAny
    } else {
        Variadic::None
    })
}

fn routine_projections<'a>(
    columns: impl Iterator<Item = (&'a str, &'a ColumnType)>,
    resolution: &CatalogResolution<'_>,
) -> Result<TableFunctionResult> {
    columns
        .map(|(name, data_type)| {
            resolution
                .declared_column(data_type)
                .map(|ty| function_column(name, ty))
        })
        .collect::<Result<Vec<_>>>()
        .map(TableFunctionResult::Columns)
}

fn function_column(name: &str, data_type: ColumnType) -> Projection {
    Projection {
        name: Some(name.to_owned()),
        ty: ExprType::Known(data_type),
        span: None,
        nullable: true,
    }
}

#[cfg(test)]
#[test]
fn positional_builtins_borrow_their_argument_types() {
    let signature = catalog::functions("make_interval").next().unwrap();
    for count in 0..=signature.args.len() {
        let names = ArgumentNames {
            count,
            ..ArgumentNames::default()
        };
        let candidate = builtin_candidate(signature, &names, 0).unwrap();
        assert!(matches!(candidate.args, Cow::Borrowed(_)));
        assert_eq!(&*candidate.args, &signature.args[..count]);
    }
}
