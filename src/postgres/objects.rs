use sqlparser::{
    ast::{ArgMode, Ident, ObjectName, ObjectNamePart, Statement, TriggerExecBodyType},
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
}

#[derive(Debug)]
pub(crate) struct Routine {
    #[cfg(feature = "postgres")]
    pub keyword: &'static str,
    pub name: QualifiedName,
    pub arguments: String,
    #[cfg(feature = "postgres")]
    pub suffix: String,
}

#[derive(Debug)]
pub(crate) struct Trigger {
    pub table: QualifiedName,
    pub name: String,
    #[cfg(feature = "postgres")]
    pub create: String,
}

impl Objects {
    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
    pub fn is_empty(&self) -> bool {
        self.routines.is_empty() && self.triggers.is_empty()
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
            let mut definition = parser
                .parse_create_trigger(false, false, false, constraint)
                .map_err(invalid_sql)?;
            let table = table_name(definition.table_name)?;
            let name = match definition.name.0.as_slice() {
                [ObjectNamePart::Identifier(name)] => identifier(name.clone())?,
                _ => {
                    return Err(Error::InvalidSchema(
                        "expected an unqualified PostgreSQL trigger name".into(),
                    ));
                }
            };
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
            self.triggers.push(Trigger {
                table,
                name,
                #[cfg(feature = "postgres")]
                create: definition.to_string(),
            });
        }
        Ok(true)
    }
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
            .into_iter()
            .flatten()
            .filter(|arg| arg.mode != Some(ArgMode::Out))
            .map(|arg| {
                let raw = arg.data_type.to_string();
                canonical_type(&raw).unwrap_or(raw)
            })
            .collect::<Vec<_>>()
            .join(", ");
        consume_routine_body(parser)?;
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
