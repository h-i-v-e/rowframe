use sqlparser::{
    ast::{
        ArgMode, CreateFunctionBody, DataType, Expr, FunctionBehavior, FunctionCalledOnNull,
        FunctionParallel, FunctionReturnType, FunctionSecurity, Ident, Statement, TriggerObject,
        TriggerObjectKind, Value,
    },
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::Token,
};

use super::{ParsedTrigger, object_name, table_name};
use crate::postgres::sql::canonical_type;

pub(super) fn same_routine(left: &str, right: &str) -> bool {
    left.trim() == right.trim()
        || routine(left)
            .zip(routine(right))
            .is_some_and(|(left, right)| left == right)
}

pub(super) fn same_trigger(left: &str, right: &str) -> bool {
    left.trim() == right.trim()
        || trigger(left)
            .zip(trigger(right))
            .is_some_and(|(left, right)| left == right)
}

fn routine(sql: &str) -> Option<Statement> {
    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect).try_with_sql(sql).ok()?;
    parser.expect_keyword_is(Keyword::CREATE).ok()?;
    let _ = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
    parser.parse_one_of_keywords(&[Keyword::FUNCTION, Keyword::PROCEDURE])?;
    let Statement::CreateFunction(mut function) =
        parser.parse_create_function(false, false, false).ok()?
    else {
        return None;
    };
    if !ended(&mut parser) {
        return None;
    }
    function.name = object_name(&table_name(function.name).ok()?);
    for argument in function.args.iter_mut().flatten() {
        if argument.mode == Some(ArgMode::In) {
            argument.mode = None;
        }
        if let Some(name) = &mut argument.name {
            normalize_ident(name);
        }
        normalize_type(&mut argument.data_type);
    }
    if let Some(FunctionReturnType::DataType(ty) | FunctionReturnType::SetOf(ty)) =
        &mut function.return_type
    {
        normalize_type(ty);
    }
    if let Some(language) = &mut function.language {
        normalize_ident(language);
    }
    function.behavior = function
        .behavior
        .filter(|value| *value != FunctionBehavior::Volatile);
    function.parallel = function
        .parallel
        .filter(|value| *value != FunctionParallel::Unsafe);
    function.security = function
        .security
        .filter(|value| *value != FunctionSecurity::Invoker);
    function.called_on_null = function.called_on_null.and_then(|value| match value {
        FunctionCalledOnNull::CalledOnNullInput => None,
        _ => Some(FunctionCalledOnNull::Strict),
    });
    if let Some(CreateFunctionBody::AsBeforeOptions {
        body: Expr::Value(body),
        ..
    }) = &mut function.function_body
        && let Value::DollarQuotedString(value) = &mut body.value
    {
        body.value = Value::SingleQuotedString(std::mem::take(&mut value.value));
    }
    Some(Statement::CreateFunction(function))
}

fn trigger(sql: &str) -> Option<(Statement, Vec<&str>)> {
    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect).try_with_sql(sql).ok()?;
    parser.expect_keyword_is(Keyword::CREATE).ok()?;
    let _ = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
    let constraint = parser.parse_keyword(Keyword::CONSTRAINT);
    parser.expect_keyword_is(Keyword::TRIGGER).ok()?;
    let ParsedTrigger {
        mut definition,
        arguments,
        ..
    } = ParsedTrigger::parse(sql, &mut parser, constraint).ok()?;
    if !ended(&mut parser) {
        return None;
    }
    definition.events.sort();
    let level = match definition.trigger_object {
        Some(TriggerObjectKind::ForEach(level) | TriggerObjectKind::For(level)) => level,
        None => TriggerObject::Statement,
    };
    definition.trigger_object = Some(TriggerObjectKind::ForEach(level));
    Some((Statement::CreateTrigger(definition), arguments))
}

fn normalize_type(ty: &mut DataType) {
    let Some(canonical) = canonical_type(&ty.to_string()) else {
        return;
    };
    if let Ok(mut parser) = Parser::new(&PostgreSqlDialect {}).try_with_sql(&canonical)
        && let Ok(normalized) = parser.parse_data_type()
    {
        *ty = normalized;
    }
}

fn normalize_ident(ident: &mut Ident) {
    if ident.quote_style.is_none() {
        ident.value.make_ascii_lowercase();
    }
    ident.quote_style = Some('"');
}

fn ended(parser: &mut Parser<'_>) -> bool {
    let _ = parser.consume_token(&Token::SemiColon);
    parser.peek_token_ref().token == Token::EOF
}

#[cfg(test)]
mod tests {
    use super::{same_trigger, trigger};

    #[test]
    fn normalizes_trigger_headers_and_keeps_literal_arguments_in_order() {
        let sql = |arguments: &str| {
            format!(
                "CREATE TRIGGER observe BEFORE INSERT ON public.items \
                 FOR EACH ROW EXECUTE FUNCTION public.capture({arguments})"
            )
        };
        let legacy = r#"CREATE OR REPLACE TRIGGER "observe" BEFORE INSERT ON "public"."items"
            FOR ROW EXECUTE PROCEDURE "public"."capture" ( 'a''b' , 'c\d' );"#;
        assert!(same_trigger(&sql(r"'a''b','c\d'"), legacy));
        assert!(!same_trigger(&sql(r"'c\d','a''b'"), legacy));
        assert!(!same_trigger(&sql(""), &sql("''")));
        assert!(!same_trigger(&sql(r"'a''b','c\D'"), legacy));
        for arguments in [
            "lower('a')",
            "1 + 1",
            "'a'::text",
            "'a',",
            "'a') SELECT 1; --",
        ] {
            assert!(trigger(&sql(arguments)).is_none(), "{arguments}");
        }
    }
}
