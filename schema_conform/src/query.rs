use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use sqlparser::{
    ast::{
        Expr, Ident, ObjectName, ObjectNamePart, Query, Spanned, Statement, Value, ValueWithSpan,
    },
    parser::ParserError,
    tokenizer::Location,
};

use crate::Error;
use crate::schema::ColumnType;
#[cfg(feature = "sqlite")]
use crate::{Schema, SqliteOptions};

mod dialect;
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
mod postgres;
mod resolve;
mod returning;
#[cfg(feature = "sqlite")]
mod sqlite;

use dialect::QueryDialect;
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub use postgres::ParsedQuery;
#[cfg(feature = "postgres-offline")]
pub(crate) use postgres::is_builtin_composite;
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub(crate) use postgres::postgres_builtin_column;
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub(crate) use postgres::{describe_postgres, infer_postgres};
use resolve::{Ctes, Scope};

/// The name and type of one projected column, in statement output order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResultColumn {
    /// Output alias or the inherited name of a column reference.
    pub name: String,
    /// Inferred PostgreSQL type or schema-derived SQLite representation.
    pub column_type: ColumnType,
}

/// The PostgreSQL output columns, parameters, and row bound of a statement.
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryDescription {
    /// Projected columns in statement output order.
    pub columns: Vec<DescribedColumn>,
    /// Whether the statement returns rows. A command without RETURNING has no output.
    pub returns_rows: bool,
    /// Distinct placeholders used by the statement, such as `$1`.
    pub parameters: Vec<String>,
    /// Inferred or hinted types, keyed by the placeholder spelling.
    /// Placeholders used only in skipped clauses may have no entry.
    pub parameter_types: BTreeMap<String, ColumnType>,
    /// A conservative upper bound on the number of returned rows.
    pub row_bound: RowBound,
}

/// A schema-based upper bound on the number of rows returned by a query.
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RowBound {
    /// The analysis did not establish a bound of one row.
    Unknown,
    /// The query can return zero or one row under the declared schema.
    AtMostOne,
}

/// The name, type and conservative nullability of one projected column.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DescribedColumn {
    /// Output alias or the inherited name of a column reference.
    pub name: String,
    /// Inferred PostgreSQL type.
    pub column_type: ColumnType,
    /// Whether the expression can yield NULL or its nullability is unknown.
    pub nullable: bool,
}

/// A position in the original SQL, using one-based lines and columns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuerySpan {
    /// Line containing the first token of the expression.
    pub start_line: u64,
    /// Column where the first token starts.
    pub start_column: u64,
    /// Line on which the source span ends.
    pub end_line: u64,
    /// Exclusive end column on `end_line`.
    pub end_column: u64,
}

/// Additional information available to schema-only query analysis.
#[derive(Clone, Debug, Default)]
pub struct QueryTypeOptions {
    /// PostgreSQL namespace lookup order. An empty list uses `public` for tables and types.
    /// Type lookup searches `pg_catalog` first unless this list explicitly places it elsewhere.
    pub search_path: Vec<String>,
    /// Hints keyed by SQL placeholder spelling, such as `$1`, `?1`, or `:name`.
    /// A hint keyed by `?` supplies the type for bare SQLite placeholders.
    /// SQLite hints use an integer, real, text, or blob representation.
    pub parameter_types: BTreeMap<String, ColumnType>,
    /// Additional scalar PostgreSQL signatures known to the caller.
    pub functions: Vec<QueryFunctionSignature>,
}

/// A function signature supplied by the caller for PostgreSQL analysis.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryFunctionSignature {
    /// Namespace used for qualified calls and search path lookup.
    pub schema: String,
    /// Unqualified function name as stored in the PostgreSQL catalog.
    pub name: String,
    /// Declared input types in call order. Register each overload separately.
    pub args: Vec<ColumnType>,
    /// Scalar type returned by this overload.
    pub output: ColumnType,
}

/// Failures encountered when inferring the result columns of a statement.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QueryTypeError {
    #[error("{0}")]
    /// The SQL parser rejected the statement.
    Parse(#[from] ParserError),
    #[error("expected exactly one SQL statement, got {count}")]
    /// Analysis accepts exactly one SQL statement.
    StatementCount {
        /// Number of statements found after parsing.
        count: usize,
    },
    #[error("cannot read the query schema: {0}")]
    /// The supplied schema could not provide the metadata required by the analyzer.
    Schema(#[from] Error),
    #[error("unknown table or relation {name}")]
    /// A referenced relation could not be resolved in the current scope.
    UnknownTable {
        /// Relation name used in the lookup.
        name: String,
    },
    #[error("unknown column {name}")]
    /// A column reference did not match an available input.
    UnknownColumn {
        /// Column reference that could not be resolved.
        name: String,
    },
    #[error("ambiguous column {name}")]
    /// Several visible inputs match the reference. Qualify it with a table alias.
    AmbiguousColumn {
        /// Ambiguous column reference.
        name: String,
    },
    #[error("unknown function signature {name}")]
    /// No visible function signature matched the call.
    UnknownFunction {
        /// Function whose lookup failed.
        name: String,
    },
    #[error("ambiguous function signature {name}")]
    /// Several overloads match. An explicit argument cast may disambiguate the call.
    AmbiguousFunction {
        /// Function with multiple viable signatures.
        name: String,
    },
    #[error("result column {position} needs an explicit alias")]
    /// A computed projection needs an explicit SQL alias to name its output.
    MissingColumnAlias {
        /// One-based projection position after wildcard expansion.
        position: usize,
        /// Location of the expression when the parser supplied source coordinates.
        span: Option<QuerySpan>,
    },
    #[error("cannot infer a single type for result column {name}")]
    /// The result has no single inferred type. Give the expression an explicit cast.
    IndeterminateColumnType {
        /// Output column whose type is indeterminate.
        name: String,
    },
    #[error("cannot infer the type of parameter {name}")]
    /// The surrounding expressions did not determine a placeholder type.
    UnresolvedParameter {
        /// Placeholder spelling accepted by [`QueryTypeOptions::parameter_types`].
        name: String,
    },
    #[error("query type mismatch: {message}")]
    /// An expression violates a type or argument constraint.
    TypeMismatch {
        /// Description of the incompatible expressions or argument types.
        message: String,
    },
    #[error("unsupported query construct: {feature}")]
    /// The analyzer cannot model this SQL construct.
    Unsupported {
        /// Construct or operation that prevented analysis.
        feature: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ExprType {
    Known(ColumnType),
    Null,
    #[cfg_attr(
        not(any(feature = "postgres", feature = "postgres-offline")),
        allow(dead_code)
    )]
    UnknownString,
    Parameter(String),
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    Dynamic,
}

#[derive(Clone, Debug)]
struct Projection {
    name: Option<String>,
    ty: ExprType,
    span: Option<QuerySpan>,
    nullable: bool,
}

struct Analyzer<'a, D: QueryDialect> {
    dialect: D,
    options: &'a QueryTypeOptions,
    parameters: RefCell<BTreeMap<String, Option<ColumnType>>>,
    parameter_locations: Option<RefCell<BTreeSet<Location>>>,
    allow_commands: bool,
}

#[cfg(feature = "sqlite")]
pub(crate) fn infer_sqlite(
    schema: &Schema,
    sql: &str,
    storage: &SqliteOptions,
    options: &QueryTypeOptions,
) -> Result<Vec<ResultColumn>, QueryTypeError> {
    let analyzer = Analyzer::new(sqlite::Sqlite::new(schema, storage)?, options);
    analyzer.infer(&single_statement(sqlite::Sqlite::parse(sql)?)?)
}

fn single_statement(statements: Vec<Statement>) -> Result<Statement, QueryTypeError> {
    let count = statements.len();
    let Ok([statement]): Result<[Statement; 1], _> = statements.try_into() else {
        return Err(QueryTypeError::StatementCount { count });
    };
    Ok(statement)
}

impl<'a, D: QueryDialect> Analyzer<'a, D> {
    fn new(dialect: D, options: &'a QueryTypeOptions) -> Self {
        Self {
            dialect,
            options,
            parameters: RefCell::default(),
            parameter_locations: None,
            allow_commands: false,
        }
    }

    fn infer(&self, statement: &Statement) -> Result<Vec<ResultColumn>, QueryTypeError> {
        Ok(self
            .analyze(statement)?
            .into_iter()
            .map(|column| ResultColumn {
                name: column.name,
                column_type: column.column_type,
            })
            .collect())
    }

    fn analyze(&self, statement: &Statement) -> Result<Vec<DescribedColumn>, QueryTypeError> {
        let projections = match statement {
            Statement::Query(query) => resolve::query(self, query, None, &Ctes::default())?,
            statement => returning::analyze(self, statement)?,
        };
        let columns = projections
            .into_iter()
            .enumerate()
            .map(|(index, projection)| {
                let name = projection.name.ok_or(QueryTypeError::MissingColumnAlias {
                    position: index + 1,
                    span: projection.span,
                })?;
                let column_type = match self.output_type(projection.ty) {
                    ExprType::Known(column_type) => column_type,
                    ExprType::Parameter(name) => {
                        return Err(QueryTypeError::UnresolvedParameter { name });
                    }
                    _ => return Err(QueryTypeError::IndeterminateColumnType { name }),
                };
                Ok(DescribedColumn {
                    name,
                    column_type,
                    nullable: projection.nullable,
                })
            })
            .collect::<Result<Vec<_>, QueryTypeError>>()?;
        if let Some((name, _)) = self.parameters.borrow().iter().find(|(_, ty)| ty.is_none()) {
            return Err(QueryTypeError::UnresolvedParameter { name: name.clone() });
        }
        Ok(columns)
    }

    fn expr(
        &self,
        expr: &Expr,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<ExprType, QueryTypeError> {
        match expr {
            Expr::Identifier(ident) => match self.dialect.value_identifier(ident) {
                Some(ty) => Ok(ExprType::Known(ty)),
                None => scope.resolve(self, std::slice::from_ref(ident)),
            },
            Expr::CompoundIdentifier(path) => scope.resolve(self, path),
            Expr::Nested(expr) => self.expr(expr, scope, ctes),
            Expr::Subquery(query) => self.scalar_subquery(query, scope, ctes),
            Expr::Exists { subquery, .. } => {
                resolve::query(self, subquery, Some(scope), ctes)?;
                Ok(self.boolean())
            }
            Expr::Value(ValueWithSpan {
                value: Value::Null, ..
            }) => Ok(ExprType::Null),
            Expr::Value(ValueWithSpan {
                value: Value::Placeholder(name),
                span,
            }) => {
                if let Some(locations) = &self.parameter_locations {
                    locations.borrow_mut().insert(span.start);
                }
                if let Some(hint) = self.options.parameter_types.get(name) {
                    let ty = self.dialect.parameter_hint(name, hint)?;
                    if self.dialect.infers_parameters() {
                        self.parameters
                            .borrow_mut()
                            .entry(name.clone())
                            .or_insert_with(|| Some(ty.clone()));
                    }
                    return Ok(ExprType::Known(ty));
                }
                if let Some(ty) = self.parameter(name) {
                    return Ok(ExprType::Known(ty));
                }
                if self.dialect.infers_parameters() {
                    self.parameters
                        .borrow_mut()
                        .entry(name.clone())
                        .or_default();
                }
                Ok(ExprType::Parameter(name.clone()))
            }
            _ => self.dialect.expression(self, expr, scope, ctes),
        }
    }

    fn scalar_subquery(
        &self,
        query: &Query,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<ExprType, QueryTypeError> {
        let columns = resolve::query(self, query, Some(scope), ctes)?;
        let [column]: [Projection; 1] = columns
            .try_into()
            .map_err(|_| type_mismatch("scalar subquery must return one column"))?;
        Ok(self.output_type(column.ty))
    }

    fn row_filter(
        &self,
        expr: &Expr,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<(), QueryTypeError> {
        #[cfg(any(feature = "postgres", feature = "postgres-offline"))]
        let scope = &scope.at(resolve::ExpressionSite::RowFilter);
        self.predicate(expr, scope, ctes)
    }

    fn predicate(
        &self,
        expr: &Expr,
        scope: &Scope<'_>,
        ctes: &Ctes<'_>,
    ) -> Result<(), QueryTypeError> {
        self.dialect
            .check_predicate(self, &self.expr(expr, scope, ctes)?)
    }

    fn boolean(&self) -> ExprType {
        ExprType::Known(self.dialect.boolean_type())
    }

    fn common_type(&self, types: &[ExprType]) -> Result<ExprType, QueryTypeError> {
        let ty = self.dialect.common_type(types)?;
        if self.dialect.infers_parameters()
            && let ExprType::Known(expected) = &ty
        {
            for input in types {
                self.constrain(input, expected)?;
            }
        }
        Ok(ty)
    }

    fn output_type(&self, ty: ExprType) -> ExprType {
        match ty {
            ExprType::Parameter(ref name) => self.parameter(name).map_or(ty, ExprType::Known),
            ty => self.dialect.output_type(ty),
        }
    }

    fn constrain(&self, ty: &ExprType, expected: &ColumnType) -> Result<(), QueryTypeError> {
        let ExprType::Parameter(name) = ty else {
            return Ok(());
        };
        if !self.dialect.infers_parameters() {
            return Ok(());
        }
        let expected = self.dialect.parameter_hint(name, expected)?;
        if let Some(existing) = self.parameter(name) {
            if self.dialect.parameter_hint(name, &existing)? != expected {
                return Err(type_mismatch(format!(
                    "inconsistent types for parameter {name}"
                )));
            }
        } else {
            self.parameters
                .borrow_mut()
                .insert(name.clone(), Some(expected));
        }
        Ok(())
    }

    fn parameter(&self, name: &str) -> Option<ColumnType> {
        self.options
            .parameter_types
            .get(name)
            .cloned()
            .or_else(|| self.parameters.borrow().get(name).cloned().flatten())
    }

    fn identifier(&self, name: &Ident) -> String {
        self.dialect.identifier(name)
    }

    fn same_identifier(&self, left: &str, right: &str) -> bool {
        self.dialect.same_identifier(left, right)
    }

    fn relation_path(
        &self,
        name: &ObjectName,
    ) -> Result<(Vec<String>, Vec<Projection>), QueryTypeError> {
        let names = name
            .0
            .iter()
            .map(|part| match part {
                ObjectNamePart::Identifier(ident) => Ok(self.identifier(ident)),
                _ => Err(error_unsupported(format!("relation {name}"))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.dialect
            .relation(&names, self.options)
            .ok_or_else(|| QueryTypeError::UnknownTable {
                name: name.to_string(),
            })
    }
}

fn query_span(expr: &impl Spanned) -> Option<QuerySpan> {
    let span = expr.span();
    (span.start.line != 0).then_some(QuerySpan {
        start_line: span.start.line,
        start_column: span.start.column,
        end_line: span.end.line,
        end_column: span.end.column,
    })
}

fn error_unsupported(feature: impl Into<String>) -> QueryTypeError {
    QueryTypeError::Unsupported {
        feature: feature.into(),
    }
}

fn type_mismatch(message: impl Into<String>) -> QueryTypeError {
    QueryTypeError::TypeMismatch {
        message: message.into(),
    }
}
