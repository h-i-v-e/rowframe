use std::collections::BTreeMap;

use sqlparser::{keywords::Keyword, parser::Parser, tokenizer::Token};

use crate::mariadb::sql::{canonical_type, qualified, quote_identifier};
use crate::{Error, model::QualifiedName, postgres::objects::offset};

use super::{DatabaseScope, invalid_sql, parser_with_escapes};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Kind {
    Function,
    Procedure,
    Trigger,
}

#[derive(Debug, Eq, PartialEq)]
enum Definition {
    Routine {
        parameters: String,
        returns: Option<ReturnType>,
        characteristics: BTreeMap<&'static str, String>,
        body: String,
    },
    Trigger {
        table: String,
        timing: &'static str,
        event: &'static str,
        body: String,
    },
}

#[derive(Debug, Eq, PartialEq)]
struct ReturnType {
    data_type: String,
    charset: Option<String>,
    collation: Option<String>,
}

impl ReturnType {
    fn matches(&self, live: &Self) -> bool {
        self.data_type == live.data_type
            && self
                .charset
                .as_ref()
                .is_none_or(|charset| live.charset.as_ref() == Some(charset))
            && self
                .collation
                .as_ref()
                .is_none_or(|collation| live.collation.as_ref() == Some(collation))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Program {
    pub kind: Kind,
    pub name: String,
    definer: Option<String>,
    definition: Definition,
    suffix: String,
    pub position: Option<(bool, String)>,
}

impl Kind {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Function => "FUNCTION",
            Self::Procedure => "PROCEDURE",
            Self::Trigger => "TRIGGER",
        }
    }
}

impl Program {
    pub(super) fn parse(
        sql: &str,
        parser: &mut Parser<'_>,
        scope: &mut DatabaseScope<'_>,
    ) -> Result<Option<Self>, Error> {
        let replace = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
        let definer = parse_definer(parser)?;
        let kind = match parser.parse_one_of_keywords(&[
            Keyword::FUNCTION,
            Keyword::PROCEDURE,
            Keyword::TRIGGER,
        ]) {
            Some(Keyword::FUNCTION) => Kind::Function,
            Some(Keyword::PROCEDURE) => Kind::Procedure,
            Some(Keyword::TRIGGER) => Kind::Trigger,
            _ if replace || definer.is_some() => {
                return Err(invalid_program("expected FUNCTION, PROCEDURE, or TRIGGER"));
            }
            _ => return Ok(None),
        };
        let _ = parser.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
        let qualified_name =
            scope.table_name(parser.parse_object_name(false).map_err(invalid_sql)?)?;
        let name = qualified_name.name;
        let suffix_start = token_start(sql, parser);
        let (definition, position) = if kind == Kind::Trigger {
            let timing = match parser
                .expect_one_of_keywords(&[Keyword::BEFORE, Keyword::AFTER])
                .map_err(invalid_sql)?
            {
                Keyword::BEFORE => "BEFORE",
                _ => "AFTER",
            };
            let event = match parser
                .expect_one_of_keywords(&[Keyword::INSERT, Keyword::UPDATE, Keyword::DELETE])
                .map_err(invalid_sql)?
            {
                Keyword::INSERT => "INSERT",
                Keyword::UPDATE => "UPDATE",
                _ => "DELETE",
            };
            parser.expect_keyword_is(Keyword::ON).map_err(invalid_sql)?;
            let table = scope
                .table_name(parser.parse_object_name(false).map_err(invalid_sql)?)?
                .name;
            parser
                .expect_keywords(&[Keyword::FOR, Keyword::EACH, Keyword::ROW])
                .map_err(invalid_sql)?;
            let follows = if consume_word(parser, "FOLLOWS") {
                Some(true)
            } else if parser.parse_keyword(Keyword::PRECEDES) {
                Some(false)
            } else {
                None
            };
            let position = follows
                .map(|follows| {
                    let name = super::identifier(parser.parse_identifier().map_err(invalid_sql)?)?;
                    Ok::<_, Error>((follows, name))
                })
                .transpose()?;
            (
                Definition::Trigger {
                    table,
                    timing,
                    event,
                    body: body(sql, parser)?,
                },
                position,
            )
        } else {
            let definition = parse_routine(sql, parser, kind)?;
            (definition, None)
        };
        Ok(Some(Self {
            kind,
            name,
            definer,
            definition,
            suffix: sql[suffix_start..token_start(sql, parser)]
                .trim_end()
                .to_owned(),
            position,
        }))
    }

    pub(crate) fn from_catalog(
        sql: &str,
        database: &str,
        case_insensitive: bool,
        backslash_escapes: bool,
    ) -> Result<Self, Error> {
        let mut parser =
            parser_with_escapes(sql, &sqlparser::dialect::MySqlDialect {}, backslash_escapes)?;
        let mut scope = DatabaseScope::Selected {
            name: database,
            case_insensitive,
        };
        parser
            .expect_keyword_is(Keyword::CREATE)
            .map_err(invalid_sql)?;
        Self::parse(sql, &mut parser, &mut scope)?
            .ok_or_else(|| invalid_program("unrecognized live definition"))
    }

    pub(super) fn same_object(&self, other: &Self) -> bool {
        self.kind == other.kind
            && if self.kind == Kind::Trigger {
                self.name == other.name
            } else {
                self.name.eq_ignore_ascii_case(&other.name)
            }
    }

    pub(crate) fn uses_current_definer(&self) -> bool {
        self.definer.as_deref() == Some("CURRENT_USER")
    }

    pub(crate) fn matches(&self, live: &Self, current_user: Option<&str>) -> bool {
        let matches_definer = match self.definer.as_deref() {
            None => true,
            Some("CURRENT_USER") => live.definer.as_deref() == current_user,
            explicit => live.definer.as_deref() == explicit,
        };
        matches_definer
            && match (&self.definition, &live.definition) {
                (
                    Definition::Routine {
                        parameters,
                        returns,
                        characteristics,
                        body,
                    },
                    Definition::Routine {
                        parameters: live_parameters,
                        returns: live_returns,
                        characteristics: live_characteristics,
                        body: live_body,
                    },
                ) => {
                    parameters == live_parameters
                        && characteristics == live_characteristics
                        && body == live_body
                        && match (returns, live_returns) {
                            (Some(wanted), Some(live)) => wanted.matches(live),
                            (None, None) => true,
                            _ => false,
                        }
                }
                _ => self.definition == live.definition,
            }
    }

    pub(crate) fn trigger(&self) -> Option<(&str, &str, &str)> {
        if let Definition::Trigger {
            table,
            timing,
            event,
            ..
        } = &self.definition
        {
            Some((table, timing, event))
        } else {
            None
        }
    }

    pub(crate) fn qualified(&self, database: &str) -> String {
        render_name(database, &self.name)
    }

    pub(crate) fn create(
        &self,
        database: &str,
        live: Option<&Self>,
        position: Option<(bool, &str)>,
    ) -> String {
        let modifier = if live.is_some() { " OR REPLACE" } else { "" };
        let mut statement = format!("CREATE{modifier} ");
        if let Some(definer) = self
            .definer
            .as_ref()
            .or_else(|| live.and_then(|live| live.definer.as_ref()))
        {
            statement.push_str("DEFINER=");
            statement.push_str(definer);
            statement.push(' ');
        }
        statement.push_str(self.kind.keyword());
        statement.push(' ');
        statement.push_str(&self.qualified(database));
        match &self.definition {
            Definition::Routine { .. } => statement.push_str(&self.suffix),
            Definition::Trigger {
                table,
                timing,
                event,
                body,
            } => {
                use std::fmt::Write;
                let table = render_name(database, table);
                write!(statement, " {timing} {event} ON {table} FOR EACH ROW ")
                    .expect("writing into a string cannot fail");
                if let Some((follows, target)) = position {
                    let placement = if follows { "FOLLOWS" } else { "PRECEDES" };
                    write!(statement, "{placement} {} ", quote_identifier(target))
                        .expect("writing into a string cannot fail");
                }
                statement.push_str(body);
            }
        }
        statement
    }
}

fn parse_definer(parser: &mut Parser<'_>) -> Result<Option<String>, Error> {
    if !parser.parse_keyword(Keyword::DEFINER) {
        return Ok(None);
    }
    parser.expect_token(&Token::Eq).map_err(invalid_sql)?;
    if parser.parse_keyword(Keyword::CURRENT_USER) {
        if parser.consume_token(&Token::LParen) {
            parser.expect_token(&Token::RParen).map_err(invalid_sql)?;
        }
        return Ok(Some("CURRENT_USER".into()));
    }
    let account = account_part(parser.next_token().token)?;
    let host = if parser.consume_token(&Token::AtSign) {
        account_part(parser.next_token().token)?
    } else {
        "%".to_owned()
    };
    Ok(Some(format!(
        "{}@{}",
        quote_identifier(&account),
        quote_identifier(&host)
    )))
}

fn account_part(token: Token) -> Result<String, Error> {
    match token {
        Token::Word(word) => Ok(word.value),
        Token::SingleQuotedString(value) => Ok(value),
        _ => Err(invalid_program("expected a DEFINER account or host")),
    }
}

fn parse_routine(sql: &str, parser: &mut Parser<'_>, kind: Kind) -> Result<Definition, Error> {
    let start = token_start(sql, parser);
    parser.expect_token(&Token::LParen).map_err(invalid_sql)?;
    let mut depth = 1;
    while depth != 0 {
        match parser.next_token().token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::EOF | Token::SemiColon => {
                return Err(invalid_program("unterminated parameter list"));
            }
            _ => {}
        }
    }
    let parameters = sql[start..token_start(sql, parser)].trim_end().to_owned();
    let returns = if kind == Kind::Function {
        parser
            .expect_keyword_is(Keyword::RETURNS)
            .map_err(invalid_sql)?;
        let data_type = parser.parse_data_type().map_err(invalid_sql)?.to_string();
        let data_type = canonical_type(&data_type).unwrap_or(data_type);
        let charset = if parser.parse_keywords(&[Keyword::CHARACTER, Keyword::SET])
            || parser.parse_keyword(Keyword::CHARSET)
        {
            Some(
                parser
                    .parse_identifier()
                    .map_err(invalid_sql)?
                    .value
                    .to_ascii_lowercase(),
            )
        } else {
            None
        };
        let collation = if parser.parse_keyword(Keyword::COLLATE) {
            Some(
                parser
                    .parse_identifier()
                    .map_err(invalid_sql)?
                    .value
                    .to_ascii_lowercase(),
            )
        } else {
            None
        };
        Some(ReturnType {
            data_type,
            charset,
            collation,
        })
    } else {
        None
    };
    let mut characteristics = BTreeMap::new();
    while let Some((name, value)) = characteristic(parser)? {
        if let Some(value) = value {
            characteristics.insert(name, value);
        }
    }
    Ok(Definition::Routine {
        parameters,
        returns,
        characteristics,
        body: body(sql, parser)?,
    })
}

type Characteristic = (&'static str, Option<String>);

fn characteristic(parser: &mut Parser<'_>) -> Result<Option<Characteristic>, Error> {
    let field = if parser.parse_keywords(&[Keyword::LANGUAGE, Keyword::SQL]) {
        ("language", None)
    } else if parser.parse_keyword(Keyword::DETERMINISTIC) {
        ("determinism", Some("DETERMINISTIC".into()))
    } else if parser.parse_keywords(&[Keyword::NOT, Keyword::DETERMINISTIC]) {
        ("determinism", None)
    } else if parser.parse_keywords(&[Keyword::CONTAINS, Keyword::SQL]) {
        ("access", None)
    } else if parser.parse_keywords(&[Keyword::NO, Keyword::SQL]) {
        ("access", Some("NO SQL".into()))
    } else if parser.parse_keywords(&[Keyword::READS, Keyword::SQL, Keyword::DATA]) {
        ("access", Some("READS SQL DATA".into()))
    } else if parser.parse_keywords(&[Keyword::MODIFIES, Keyword::SQL, Keyword::DATA]) {
        ("access", Some("MODIFIES SQL DATA".into()))
    } else if parser.parse_keywords(&[Keyword::SQL, Keyword::SECURITY]) {
        let security = parser
            .expect_one_of_keywords(&[Keyword::DEFINER, Keyword::INVOKER])
            .map_err(invalid_sql)?;
        (
            "security",
            (security == Keyword::INVOKER).then(|| "INVOKER".into()),
        )
    } else if parser.parse_keyword(Keyword::COMMENT) {
        (
            "comment",
            Some(parser.parse_literal_string().map_err(invalid_sql)?),
        )
    } else {
        return Ok(None);
    };
    Ok(Some(field))
}

fn body(sql: &str, parser: &mut Parser<'_>) -> Result<String, Error> {
    let start = token_start(sql, parser);
    let mut depth = 0;
    loop {
        match parser.peek_token_ref().token {
            Token::EOF if depth != 0 => return Err(invalid_program("unterminated compound body")),
            Token::EOF | Token::SemiColon if depth == 0 => break,
            _ => {}
        }
        if parser.parse_keyword(Keyword::BEGIN) || parser.parse_keyword(Keyword::CASE) {
            depth += 1;
        } else if parser.parse_keyword(Keyword::END) {
            let ending = parser.parse_one_of_keywords(&[
                Keyword::IF,
                Keyword::CASE,
                Keyword::WHILE,
                Keyword::FOR,
            ]);
            let loop_end = ending.is_none()
                && (consume_word(parser, "LOOP") || consume_word(parser, "REPEAT"));
            if !loop_end && (ending.is_none() || ending == Some(Keyword::CASE)) && depth > 0 {
                depth -= 1;
            }
        } else {
            parser.next_token();
        }
    }
    let body = sql[start..token_start(sql, parser)].trim_end();
    if body.is_empty() {
        return Err(invalid_program("missing routine or trigger body"));
    }
    Ok(body.to_owned())
}

fn consume_word(parser: &mut Parser<'_>, value: &str) -> bool {
    if matches!(&parser.peek_token_ref().token, Token::Word(word)
        if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(value))
    {
        parser.next_token();
        true
    } else {
        false
    }
}

fn token_start(sql: &str, parser: &Parser<'_>) -> usize {
    let token = parser.peek_token_ref();
    if token.token == Token::EOF {
        sql.len()
    } else {
        offset(sql, token.span.start)
    }
}

fn render_name(database: &str, name: &str) -> String {
    qualified(&QualifiedName {
        schema: database.to_owned(),
        name: name.to_owned(),
    })
}

fn invalid_program(message: &str) -> Error {
    Error::InvalidSchema(format!("MariaDB program: {message}"))
}
