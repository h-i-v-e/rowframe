use sqlparser::{
    ast::Ident,
    keywords::Keyword,
    tokenizer::{Span, Token, TokenWithSpan},
};

const POSITIONAL_ARGUMENT: &str = "schema_conform variadic argument";

// sqlparser has no VARIADIC call syntax. Encode it in the argument's name
// span, so both scalar and table-function parsers retain the marker.
pub(super) fn adapt(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut adapted = Vec::with_capacity(tokens.len());
    let mut argument_start = false;
    let mut remaining = tokens.into_iter().peekable();
    while let Some(mut token) = remaining.next() {
        if argument_start && is_variadic(&token.token) {
            while let Some(space) = remaining.next_if(is_whitespace) {
                adapted.push(space);
            }
            if let Some(mut word) = remaining.next_if(|next| matches!(next.token, Token::Word(_))) {
                while let Some(space) = remaining.next_if(is_whitespace) {
                    adapted.push(space);
                }
                if remaining
                    .peek()
                    .is_some_and(|next| matches!(next.token, Token::RArrow | Token::Assignment))
                {
                    word.span = Span::new(word.span.start, word.span.start);
                    adapted.push(word);
                    argument_start = false;
                    continue;
                }
                positional_marker(&mut adapted, &token);
                token = word;
            } else {
                positional_marker(&mut adapted, &token);
                argument_start = false;
                continue;
            }
        }
        if !is_whitespace(&token) {
            argument_start = matches!(token.token, Token::LParen | Token::Comma);
        }
        adapted.push(token);
    }
    adapted
}

fn positional_marker(adapted: &mut Vec<TokenWithSpan>, token: &TokenWithSpan) {
    let span = Span::new(token.span.start, token.span.start);
    adapted.push(TokenWithSpan::new(
        Token::make_word(POSITIONAL_ARGUMENT, Some('"')),
        Span::empty(),
    ));
    adapted.push(TokenWithSpan::new(Token::RArrow, span));
}

fn is_variadic(token: &Token) -> bool {
    matches!(token, Token::Word(word) if word.keyword == Keyword::VARIADIC)
}

fn is_whitespace(token: &TokenWithSpan) -> bool {
    matches!(token.token, Token::Whitespace(_))
}

pub(super) fn is_explicit(name: &Ident) -> bool {
    name.span.start == name.span.end
}

pub(super) fn is_positional(name: &Ident) -> bool {
    name.span == Span::empty() && name.quote_style == Some('"') && name.value == POSITIONAL_ARGUMENT
}
