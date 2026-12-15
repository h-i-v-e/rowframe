use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use sqlparser::{
    ast::{FunctionArg, ObjectName, TableAlias, TableAliasColumnDef},
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Location, Span, Token, TokenWithSpan, Whitespace, Word},
};

use super::dialect::{extra_lock_keywords, parse_tokens};

const ROWS_FROM_MARKER: &str = "schema_conform rows from";
const ANONYMOUS_ALIAS: &str = "schema_conform anonymous record";
// ROWS FROM members are parsed separately, so sqlparser's default depth
// limit does not account for nesting across their token buffers.
const MAX_ROWS_FROM_NESTING: usize = 50;

#[derive(Debug, Default)]
pub(super) struct TableSyntax {
    pub(super) rows_from: BTreeMap<Location, Vec<RowsFromItem>>,
    pub(super) collated_columns: BTreeSet<Location>,
}

#[derive(Debug)]
pub(super) struct RowsFromItem {
    pub(super) name: ObjectName,
    pub(super) args: Vec<FunctionArg>,
    pub(super) definitions: Vec<TableAliasColumnDef>,
}

pub(super) fn rows_from_location(name: &ObjectName) -> Option<Location> {
    let [name] = name.0.as_slice() else {
        return None;
    };
    let name = name.as_ident()?;
    (name.quote_style == Some('"') && name.value == ROWS_FROM_MARKER).then_some(name.span.start)
}

pub(super) fn is_anonymous_alias(alias: &TableAlias) -> bool {
    let name = &alias.name;
    name.quote_style == Some('"')
        && name.value == ANONYMOUS_ALIAS
        && name.span.start == name.span.end
}

pub(super) fn adapt(
    dialect: &PostgreSqlDialect,
    tokens: &mut [TokenWithSpan],
) -> Result<TableSyntax, ParserError> {
    let extensions = extensions(tokens)?;
    for index in extensions.lock_modifiers {
        tokens[index].token = Token::Whitespace(Whitespace::Space);
    }

    let mut syntax = TableSyntax::default();
    for (group, open, close) in extensions.groups {
        match group {
            Group::RowsFrom { rows } => {
                let (items, collations) = parse_rows_from(dialect, &tokens[open + 1..=close])?;
                syntax.rows_from.insert(tokens[rows].span.start, items);
                syntax
                    .collated_columns
                    .extend(collations.into_iter().map(|clause| clause.column));
                // Parse the surrounding alias, joins and query normally. The
                // synthetic factor only binds to an item list at this location.
                tokens[rows].token = marker(ROWS_FROM_MARKER);
                skip_tokens(&mut tokens[rows + 1..open]);
                skip_tokens(&mut tokens[open + 1..close]);
            }
            Group::AnonymousAlias { as_token } => {
                adapt_alias(dialect, &mut tokens[open..=close], &mut syntax, true)?;
                let span = &mut tokens[as_token].span;
                *span = Span::new(span.start, span.start);
                tokens[as_token].token = marker(ANONYMOUS_ALIAS);
            }
            Group::NamedAlias => {
                adapt_alias(dialect, &mut tokens[open..=close], &mut syntax, false)?;
            }
        }
    }
    Ok(syntax)
}

fn adapt_alias(
    dialect: &PostgreSqlDialect,
    tokens: &mut [TokenWithSpan],
    syntax: &mut TableSyntax,
    anonymous: bool,
) -> Result<(), ParserError> {
    let mut parser = Parser::new(dialect).with_tokens_with_locations(tokens.to_vec());
    let mut collations = Vec::new();
    match parse_definitions(&mut parser, &mut collations) {
        Ok(_) => {}
        // In a JOIN condition, a parenthesized expression can have the same
        // surrounding tokens as a named alias. Leave it to the main parser.
        Err(ParserError::ParserError(_)) if !anonymous => return Ok(()),
        Err(error) => return Err(error),
    }
    for clause in collations {
        syntax.collated_columns.insert(clause.column);
        skip_tokens(&mut tokens[clause.tokens]);
    }
    Ok(())
}

fn skip_tokens(tokens: &mut [TokenWithSpan]) {
    for token in tokens {
        token.token = Token::Whitespace(Whitespace::Space);
    }
}

fn marker(value: &str) -> Token {
    Token::Word(Word {
        value: value.into(),
        quote_style: Some('"'),
        keyword: Keyword::NoKeyword,
    })
}

fn parse_rows_from(
    dialect: &PostgreSqlDialect,
    tokens: &[TokenWithSpan],
) -> Result<(Vec<RowsFromItem>, Vec<CollationClause>), ParserError> {
    parse_tokens(dialect, tokens.to_vec(), |parser| {
        let mut collations = Vec::new();
        let items = parser.parse_comma_separated(|parser| {
            let name = parser.parse_object_name(false)?;
            parser.expect_token(&Token::LParen)?;
            let args = parser.parse_optional_args()?;
            let definitions = if parser.parse_keyword(Keyword::AS) {
                parse_definitions(parser, &mut collations)?
            } else {
                vec![]
            };
            Ok(RowsFromItem {
                name,
                args,
                definitions,
            })
        })?;
        parser.expect_token(&Token::RParen)?;
        Ok((items, collations))
    })
}

struct CollationClause {
    column: Location,
    tokens: Range<usize>,
}

fn parse_definitions(
    parser: &mut Parser<'_>,
    collations: &mut Vec<CollationClause>,
) -> Result<Vec<TableAliasColumnDef>, ParserError> {
    parser.expect_token(&Token::LParen)?;
    let definitions = parser.parse_comma_separated(|parser| {
        let name = parser.parse_identifier()?;
        let data_type = Some(parser.parse_data_type()?);
        let start = parser.index();
        if parser.parse_keyword(Keyword::COLLATE) {
            let collation = parser.parse_object_name(false)?;
            if collation.0.len() > 3
                || collation.0.iter().any(|part| {
                    part.as_ident()
                        .is_none_or(|name| name.quote_style == Some('\''))
                })
            {
                return Err(ParserError::ParserError(format!(
                    "invalid PostgreSQL collation name {collation}"
                )));
            }
            collations.push(CollationClause {
                column: name.span.start,
                tokens: start..parser.index(),
            });
        }
        Ok(TableAliasColumnDef { name, data_type })
    })?;
    parser.expect_token(&Token::RParen)?;
    Ok(definitions)
}

#[derive(Clone, Copy)]
enum Group {
    RowsFrom { rows: usize },
    AnonymousAlias { as_token: usize },
    NamedAlias,
}

#[derive(Default)]
struct Frame {
    query: bool,
    select: bool,
    delete_target: bool,
    from: bool,
    expects_factor: bool,
    rows_from_depth: usize,
    opening: Option<(Group, usize)>,
    has_collation: bool,
}

#[derive(Default)]
struct Extensions {
    groups: Vec<(Group, usize, usize)>,
    lock_modifiers: Vec<usize>,
}

fn extensions(tokens: &[TokenWithSpan]) -> Result<Extensions, ParserError> {
    let mut extensions = Extensions::default();
    let mut stack = vec![Frame::default()];
    let mut cursor = tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| !matches!(token.token, Token::Whitespace(_)))
        .peekable();
    let mut previous = None;
    let mut opening = None;
    while let Some((index, token)) = cursor.next() {
        let nested = stack.len() > 1;
        let frame = stack.last_mut().expect("the root frame is always present");
        let word = keyword(&token.token);
        match token.token {
            Token::LParen | Token::LBracket => {
                let nested_join = frame.expects_factor && token.token == Token::LParen;
                frame.expects_factor = false;
                let rows_from_depth = frame.rows_from_depth
                    + usize::from(matches!(opening, Some(Group::RowsFrom { .. })));
                if rows_from_depth > MAX_ROWS_FROM_NESTING {
                    return Err(ParserError::RecursionLimitExceeded);
                }
                let opening = opening.take().or_else(|| {
                    (frame.from
                        && token.token == Token::LParen
                        && follows_named_alias(&tokens[..index]))
                    .then_some(Group::NamedAlias)
                });
                stack.push(Frame {
                    from: nested_join,
                    expects_factor: nested_join,
                    rows_from_depth,
                    opening: opening.map(|group| (group, index)),
                    ..Frame::default()
                });
            }
            Token::RParen | Token::RBracket if nested => {
                if let Some((group, open)) = stack.pop().and_then(|frame| {
                    frame.opening.filter(|(group, _)| {
                        !matches!(group, Group::NamedAlias) || frame.has_collation
                    })
                }) {
                    extensions.groups.push((group, open, index));
                }
            }
            Token::Comma if frame.from => frame.expects_factor = true,
            Token::SemiColon => *frame = Frame::default(),
            _ => match word {
                Keyword::SELECT | Keyword::UPDATE | Keyword::DELETE => {
                    frame.query = true;
                    frame.select |= word == Keyword::SELECT;
                    frame.delete_target = word == Keyword::DELETE;
                    frame.from = false;
                    frame.expects_factor = false;
                }
                Keyword::FROM if frame.query && previous != Some(Keyword::DISTINCT) => {
                    frame.from = true;
                    frame.expects_factor = true;
                }
                Keyword::USING if frame.delete_target => {
                    frame.delete_target = false;
                    frame.from = true;
                    frame.expects_factor = true;
                }
                Keyword::JOIN if frame.from => frame.expects_factor = true,
                Keyword::WHERE
                | Keyword::GROUP
                | Keyword::HAVING
                | Keyword::ORDER
                | Keyword::WINDOW
                | Keyword::LIMIT
                | Keyword::OFFSET
                | Keyword::FETCH
                | Keyword::RETURNING
                | Keyword::UNION
                | Keyword::INTERSECT
                | Keyword::EXCEPT => {
                    frame.from = false;
                    frame.expects_factor = false;
                }
                Keyword::FOR => {
                    // A derived-table parse can backtrack and hide the inner
                    // lock error. Normalize modifiers at this query depth.
                    let next = index + 1;
                    if frame.select
                        && let Some((first, second)) = extra_lock_keywords(&tokens[next..])
                    {
                        extensions.lock_modifiers.push(next + first);
                        extensions
                            .lock_modifiers
                            .extend(second.map(|index| next + index));
                    }
                    frame.from = false;
                    frame.expects_factor = false;
                }
                Keyword::LATERAL if frame.expects_factor => {}
                Keyword::ROWS if frame.expects_factor => {
                    let mut next = cursor.clone();
                    if let Some((_, from)) = next.next()
                        && keyword(&from.token) == Keyword::FROM
                        && next
                            .next()
                            .is_some_and(|(_, token)| token.token == Token::LParen)
                    {
                        cursor.next();
                        opening = Some(Group::RowsFrom { rows: index });
                    }
                    frame.expects_factor = false;
                }
                Keyword::AS if frame.from => {
                    if cursor
                        .peek()
                        .is_some_and(|(_, token)| token.token == Token::LParen)
                    {
                        opening = Some(Group::AnonymousAlias { as_token: index });
                    }
                    frame.expects_factor = false;
                }
                Keyword::COLLATE => {
                    frame.has_collation = true;
                    frame.expects_factor = false;
                }
                _ => frame.expects_factor = false,
            },
        }
        previous = Some(word);
    }
    Ok(extensions)
}

fn follows_named_alias(tokens: &[TokenWithSpan]) -> bool {
    let mut preceding = tokens
        .iter()
        .rev()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)));
    if !matches!(
        preceding.next().map(|token| &token.token),
        Some(Token::Word(_))
    ) {
        return false;
    }
    let before_alias = preceding.next();
    let before_alias = if before_alias.is_some_and(|token| keyword(&token.token) == Keyword::AS) {
        preceding.next()
    } else {
        before_alias
    };
    before_alias.is_some_and(|token| {
        token.token == Token::RParen || keyword(&token.token) == Keyword::ORDINALITY
    })
}

fn keyword(token: &Token) -> Keyword {
    match token {
        Token::Word(word) => word.keyword,
        _ => Keyword::NoKeyword,
    }
}
