use sqlparser::{
    ast::{
        ArgMode, CreateTrigger, Ident, ObjectName, ObjectNamePart, Statement, TriggerExecBodyType,
    },
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Location, Token},
};

use crate::{Error, model::QualifiedName};

use super::{
    parser::{identifier, invalid_sql, table_name},
    sql::canonical_type,
};

#[cfg(feature = "postgres")]
pub(super) mod apply;
#[cfg(feature = "postgres")]
mod normalize;
#[cfg(feature = "postgres")]
mod privileges;

#[derive(Debug, Default)]
pub(crate) struct Objects {
    pub routines: Vec<Routine>,
    pub triggers: Vec<Trigger>,
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(super) composites: Vec<super::query_routines::DeclaredComposite>,
}

#[derive(Debug)]
pub(crate) struct Routine {
    #[cfg(feature = "postgres")]
    pub keyword: &'static str,
    pub name: QualifiedName,
    pub arguments: String,
    #[cfg(feature = "postgres")]
    pub suffix: String,
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(super) query: Option<super::query_routines::DeclaredRoutine>,
}

#[derive(Debug)]
pub(crate) struct Trigger {
    pub table: QualifiedName,
    pub name: String,
    #[cfg(feature = "postgres")]
    pub create: String,
}

struct ParsedTrigger<'a> {
    table: QualifiedName,
    name: String,
    definition: CreateTrigger,
    arguments: Vec<&'a str>,
}

impl Objects {
    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
    pub fn is_empty(&self) -> bool {
        self.routines.is_empty() && self.triggers.is_empty()
    }

    #[cfg(feature = "postgres")]
    pub(super) fn deferred_migration_objects(&self) -> Vec<super::DeferredPostgresObject> {
        use super::DeferredPostgresObject;

        self.routines
            .iter()
            .map(|routine| {
                let signature = routine.identity();
                if routine.keyword == "FUNCTION" {
                    DeferredPostgresObject::Function { signature }
                } else {
                    DeferredPostgresObject::Procedure { signature }
                }
            })
            .chain(
                self.triggers
                    .iter()
                    .map(|trigger| DeferredPostgresObject::Trigger {
                        schema: trigger.table.schema.clone(),
                        table: trigger.table.name.clone(),
                        name: trigger.name.clone(),
                    }),
            )
            .collect()
    }

    pub(super) fn parse(&mut self, sql: &str, parser: &mut Parser<'_>) -> Result<bool, Error> {
        let replace = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
        if let Some(keyword) =
            parser.parse_one_of_keywords(&[Keyword::FUNCTION, Keyword::PROCEDURE])
        {
            let kind = if keyword == Keyword::FUNCTION {
                "FUNCTION"
            } else {
                "PROCEDURE"
            };
            let routine = Routine::parse(sql, parser, kind)?;
            if self.routines.iter().any(|existing| {
                existing.name == routine.name && existing.arguments == routine.arguments
            }) {
                return Err(Error::InvalidSchema(format!(
                    "duplicate routine {}({})",
                    qualified(&routine.name),
                    routine.arguments
                )));
            }
            self.routines.push(routine);
        } else {
            let constraint = parser.parse_keyword(Keyword::CONSTRAINT);
            if !parser.parse_keyword(Keyword::TRIGGER) {
                if replace || constraint {
                    return Err(Error::Unsupported("PostgreSQL CREATE modifier".into()));
                }
                return Ok(false);
            }
            let ParsedTrigger {
                table,
                name,
                definition,
                arguments,
            } = ParsedTrigger::parse(sql, parser, constraint)?;
            if self
                .triggers
                .iter()
                .any(|trigger| trigger.table == table && trigger.name == name)
            {
                return Err(Error::InvalidSchema(format!(
                    "duplicate trigger {name:?} on {}",
                    qualified(&table)
                )));
            }
            self.triggers.push(Trigger {
                table,
                name,
                #[cfg(feature = "postgres")]
                create: trigger_sql(&definition, &arguments),
            });
            #[cfg(not(feature = "postgres"))]
            let _ = (definition, arguments);
        }
        Ok(true)
    }
}

impl<'a> ParsedTrigger<'a> {
    fn parse(sql: &'a str, parser: &mut Parser<'_>, constraint: bool) -> Result<Self, Error> {
        let start = token_start(sql, parser);
        read_trigger_header(parser)?;
        let arguments_start = token_start(sql, parser);
        parser.expect_token(&Token::LParen).map_err(invalid_sql)?;
        let arguments = trigger_arguments(sql, parser)?;
        if !matches!(parser.peek_token_ref().token, Token::SemiColon | Token::EOF) {
            return Err(Error::InvalidSchema(
                "unexpected clause after PostgreSQL trigger arguments".into(),
            ));
        }

        // sqlparser interprets trigger arguments as function parameter declarations.
        // Parse the grammar with an empty list and keep the original literal tokens for PostgreSQL.
        let header = format!("{}()", &sql[start..arguments_start]);
        let mut parser = Parser::new(&PostgreSqlDialect {})
            .try_with_sql(&header)
            .map_err(invalid_sql)?;
        let mut definition = parser
            .parse_create_trigger(false, false, false, constraint)
            .map_err(invalid_sql)?;
        if parser.peek_token_ref().token != Token::EOF {
            return Err(Error::InvalidSchema(
                "unexpected clause in PostgreSQL trigger declaration".into(),
            ));
        }
        let table = table_name(definition.table_name)?;
        let mut name_parts = definition.name.0.into_iter();
        let name = match (name_parts.next(), name_parts.next()) {
            (Some(ObjectNamePart::Identifier(name)), None) => identifier(name)?,
            _ => {
                return Err(Error::InvalidSchema(
                    "expected an unqualified PostgreSQL trigger name".into(),
                ));
            }
        };
        definition.name = ObjectName::from(vec![Ident::with_quote('"', &name)]);
        definition.table_name = object_name(&table);
        if let Some(referenced) = definition.referenced_table_name.take() {
            definition.referenced_table_name = Some(object_name(&table_name(referenced)?));
        }
        let execution = definition.exec_body.as_mut().ok_or_else(|| {
            Error::InvalidSchema("expected EXECUTE FUNCTION in PostgreSQL trigger".into())
        })?;
        execution.exec_type = TriggerExecBodyType::Function;
        execution.func_desc.name = object_name(&table_name(ObjectName(std::mem::take(
            &mut execution.func_desc.name.0,
        )))?);
        Ok(Self {
            table,
            name,
            definition,
            arguments,
        })
    }
}

fn read_trigger_header(parser: &mut Parser<'_>) -> Result<(), Error> {
    let mut depth = 0usize;
    loop {
        parser.advance_token();
        match &parser.get_current_token().token {
            Token::LParen => depth += 1,
            Token::RParen if depth > 0 => depth -= 1,
            Token::Word(word)
                if depth == 0
                    && word.keyword == Keyword::EXECUTE
                    && matches!(&parser.peek_token_ref().token, Token::Word(next)
                        if matches!(next.keyword, Keyword::FUNCTION | Keyword::PROCEDURE)) =>
            {
                parser.advance_token();
                parser.parse_object_name(false).map_err(invalid_sql)?;
                return Ok(());
            }
            Token::EOF | Token::SemiColon => {
                return Err(Error::InvalidSchema(
                    "expected EXECUTE FUNCTION in PostgreSQL trigger".into(),
                ));
            }
            _ => {}
        }
    }
}

fn trigger_arguments<'a>(sql: &'a str, parser: &mut Parser<'_>) -> Result<Vec<&'a str>, Error> {
    let mut arguments = Vec::new();
    if parser.consume_token(&Token::RParen) {
        return Ok(arguments);
    }
    loop {
        parser.advance_token();
        let token = parser.get_current_token();
        if !matches!(
            token.token,
            Token::SingleQuotedString(_)
                | Token::EscapedStringLiteral(_)
                | Token::UnicodeStringLiteral(_)
                | Token::DollarQuotedString(_)
                | Token::Word(_)
                | Token::Number(_, false)
        ) {
            return Err(Error::Unsupported(
                "PostgreSQL trigger arguments must be literal values or bare names".into(),
            ));
        }
        let start = offset(sql, token.span.start);
        let end = offset(sql, token.span.end);
        arguments.push(&sql[start..end]);
        if parser.consume_token(&Token::RParen) {
            return Ok(arguments);
        }
        parser.expect_token(&Token::Comma).map_err(invalid_sql)?;
    }
}

#[cfg(feature = "postgres")]
fn trigger_sql(definition: &CreateTrigger, arguments: &[&str]) -> String {
    let empty = definition.to_string();
    if arguments.is_empty() {
        return empty;
    }
    let prefix = empty
        .strip_suffix("()")
        .expect("parsed trigger function has an empty argument list");
    format!("{prefix}({})", arguments.join(", "))
}

impl Routine {
    fn parse(sql: &str, parser: &mut Parser<'_>, keyword: &'static str) -> Result<Self, Error> {
        let signature_start = token_start(sql, parser);
        let name = table_name(parser.parse_object_name(false).map_err(invalid_sql)?)?;
        #[cfg(feature = "postgres")]
        let parameters_start = token_start(sql, parser);
        parser.expect_token(&Token::LParen).map_err(invalid_sql)?;
        let mut paren_depth = 1;
        let signature_end = loop {
            let token = parser.next_token();
            match token.token {
                Token::LParen => paren_depth += 1,
                Token::RParen => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        break offset(sql, token.span.end);
                    }
                }
                Token::EOF | Token::SemiColon => {
                    return Err(Error::InvalidSchema(
                        "unterminated PostgreSQL routine signature".into(),
                    ));
                }
                _ => {}
            }
        };
        let mut signature = Parser::new(&PostgreSqlDialect {})
            .try_with_sql(&sql[signature_start..signature_end])
            .map_err(invalid_sql)?;
        let Statement::CreateFunction(definition) = signature
            .parse_create_function(false, false, false)
            .map_err(invalid_sql)?
        else {
            unreachable!("PostgreSQL routine parser returns a function declaration");
        };
        let arguments = definition
            .args
            .iter()
            .flatten()
            .filter(|arg| arg.mode != Some(ArgMode::Out))
            .map(|arg| {
                let raw = arg.data_type.to_string();
                canonical_type(&raw).unwrap_or(raw)
            })
            .collect::<Vec<_>>()
            .join(", ");
        consume_routine_body(parser)?;
        #[cfg(all(
            feature = "query-analysis",
            any(feature = "postgres", feature = "postgres-offline")
        ))]
        let query = (keyword == "FUNCTION")
            .then(|| {
                super::query_routines::DeclaredRoutine::parse(
                    definition.args.unwrap_or_default(),
                    &sql[signature_end..token_start(sql, parser)],
                )
            })
            .transpose()
            .ok()
            .flatten();
        #[cfg(not(feature = "postgres"))]
        let _ = keyword;
        Ok(Self {
            #[cfg(feature = "postgres")]
            keyword,
            name,
            arguments,
            #[cfg(feature = "postgres")]
            suffix: sql[parameters_start..token_start(sql, parser)]
                .trim_end()
                .to_owned(),
            #[cfg(all(
                feature = "query-analysis",
                any(feature = "postgres", feature = "postgres-offline")
            ))]
            query,
        })
    }

    #[cfg(feature = "postgres")]
    fn identity(&self) -> String {
        format!("{}({})", qualified(&self.name), self.arguments)
    }

    #[cfg(feature = "postgres")]
    fn create(&self, replace: bool) -> String {
        let modifier = if replace { " OR REPLACE" } else { "" };
        format!(
            "CREATE{modifier} {} {}{}",
            self.keyword,
            qualified(&self.name),
            self.suffix
        )
    }
}

fn consume_routine_body(parser: &mut Parser<'_>) -> Result<(), Error> {
    let mut atomic_depth = 0;
    let mut has_body = false;
    loop {
        match parser.peek_token_ref().token {
            Token::EOF | Token::SemiColon if atomic_depth == 0 => break,
            Token::EOF => {
                return Err(Error::InvalidSchema(
                    "unterminated PostgreSQL BEGIN ATOMIC body".into(),
                ));
            }
            _ => {}
        }
        if parser.parse_keywords(&[Keyword::BEGIN, Keyword::ATOMIC]) {
            atomic_depth += 1;
            has_body = true;
        } else if atomic_depth > 0 && parser.parse_keyword(Keyword::CASE) {
            atomic_depth += 1;
        } else if atomic_depth > 0 && parser.parse_keyword(Keyword::END) {
            atomic_depth -= 1;
        } else if parser.parse_keyword(Keyword::AS) || parser.parse_keyword(Keyword::RETURN) {
            has_body = true;
        } else {
            parser.next_token();
        }
    }
    if !has_body {
        return Err(Error::InvalidSchema(
            "missing PostgreSQL routine body".into(),
        ));
    }
    Ok(())
}

fn token_start(sql: &str, parser: &Parser<'_>) -> usize {
    let token = parser.peek_token_ref();
    if token.token == Token::EOF {
        sql.len()
    } else {
        offset(sql, token.span.start)
    }
}

fn object_name(name: &QualifiedName) -> ObjectName {
    ObjectName::from(vec![
        Ident::with_quote('"', &name.schema),
        Ident::with_quote('"', &name.name),
    ])
}

fn qualified(name: &QualifiedName) -> String {
    object_name(name).to_string()
}

pub(crate) fn offset(sql: &str, location: Location) -> usize {
    let line = sql
        .split_inclusive('\n')
        .nth((location.line as usize).saturating_sub(1))
        .unwrap_or(&sql[sql.len()..]);
    let byte = line
        .char_indices()
        .nth((location.column as usize).saturating_sub(1))
        .map_or(line.len(), |(byte, _)| byte);
    line.as_ptr().addr() - sql.as_ptr().addr() + byte
}
