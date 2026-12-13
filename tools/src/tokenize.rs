use std::cell::Cell;

use crate::languages::LanguageSpec;

#[derive(Clone, Debug, PartialEq)]
pub enum TokenKind {
    PlainText,
    Punctuation,
    Identifier(Option<String>),
    StringLiteral,
    Comment,
    RegularExpressionLiteral,
    TagName,
    TagAttrName,
    EndTagName,
    Newline,
}

#[derive(Debug)]
pub struct Token {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

fn is_whitespace(ch: char) -> bool {
    ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r'
}

pub fn tokenize_css(string: &str) -> Vec<Token> {
    fn tokenize_css_block(input: &mut cssparser::Parser, raw_input: &str, tokens: &mut Vec<Token>) {
        use cssparser::Token::*;
        let reserved = crate::languages::SYN_RESERVED_CLASS;
        let mut start = input.position().byte_index();
        while let Ok(token) = input.next_including_whitespace_and_comments().cloned() {
            let mut has_block = false;
            let kind = match token {
                Ident(name) => {
                    // Poor heuristic to try to find property names.
                    let state = input.state();
                    let is_custom_property = name.starts_with("--");
                    let colon_and_space_follows =
                        matches!(input.next_including_whitespace_and_comments(), Ok(&Colon))
                            && matches!(
                                input.next_including_whitespace_and_comments(),
                                Ok(&WhiteSpace(..))
                            );
                    input.reset(&state);
                    TokenKind::Identifier(if !is_custom_property && colon_and_space_follows {
                        Some(reserved.into())
                    } else {
                        None
                    })
                }
                AtKeyword(..) => TokenKind::Identifier(Some(reserved.into())),
                IDHash(..) | Hash(..) => TokenKind::Identifier(None),
                QuotedString(..) => TokenKind::StringLiteral,
                Colon | Semicolon | Comma | IncludeMatch | DashMatch | PrefixMatch
                | SuffixMatch | SubstringMatch | CloseParenthesis | CloseSquareBracket
                | CloseCurlyBracket | Delim(..) => TokenKind::Punctuation,
                BadUrl(..)
                | BadString(..)
                | UnquotedUrl(..)
                | Number { .. }
                | Percentage { .. }
                | Dimension { .. }
                | WhiteSpace(..) => TokenKind::PlainText,
                CDO | CDC | Comment(..) => TokenKind::Comment,
                Function(..) => {
                    has_block = true;
                    TokenKind::Identifier(None)
                }
                ParenthesisBlock | SquareBracketBlock | CurlyBracketBlock => {
                    has_block = true;
                    TokenKind::Punctuation
                }
            };

            fn push_tokens(
                raw_input: &str,
                start: usize,
                end: usize,
                kind: &TokenKind,
                tokens: &mut Vec<Token>,
            ) {
                if start == end {
                    return;
                }
                // tokens shouldn't span across lines
                let mut span_start = start;
                for span in raw_input[start..end].split('\n') {
                    let span_end = span_start + span.len();
                    if span_start != span_end {
                        tokens.push(Token {
                            start: span_start,
                            end: span_end,
                            kind: kind.clone(),
                        });
                    }
                    let newline_needed = span_start + span.len() != end;
                    span_start = span_end;
                    if newline_needed {
                        tokens.push(Token {
                            start: span_start,
                            end: span_start + 1,
                            kind: TokenKind::Newline,
                        });
                        span_start += 1;
                    }
                }
            }

            if has_block {
                let mut block_start = start;
                let mut block_end = start;
                let mut block_tokens = vec![];
                let _: Result<(), cssparser::ParseError<()>> = input.parse_nested_block(|input| {
                    block_start = input.position().byte_index();
                    tokenize_css_block(input, raw_input, &mut block_tokens);
                    block_end = input.position().byte_index();
                    Ok(())
                });
                push_tokens(raw_input, start, block_start, &kind, tokens);
                tokens.extend(block_tokens.into_iter());
                let end = input.position().byte_index();
                push_tokens(raw_input, block_end, end, &kind, tokens);
                start = end;
            } else {
                let end = input.position().byte_index();
                push_tokens(raw_input, start, end, &kind, tokens);
                start = end;
            }
        }
    }

    let mut input = cssparser::ParserInput::new(string);
    let mut input = cssparser::Parser::new(&mut input);
    let mut tokens = vec![];

    tokenize_css_block(&mut input, string, &mut tokens);

    tokens
}

pub fn tokenize_plain(string: &str) -> Vec<Token> {
    let lines = string.split('\n');
    let mut tokens = Vec::new();
    let mut start = 0;
    for line in lines {
        if !line.is_empty() {
            tokens.push(Token {
                start,
                end: start + line.len(),
                kind: TokenKind::PlainText,
            });
        }
        start += line.len();
        if start == string.len() {
            break;
        }
        tokens.push(Token {
            start,
            end: start + 1,
            kind: TokenKind::Newline,
        });
        start += 1;
    }
    tokens
}

// A subset of YAML specialized for StaticPrefs.yaml, but this would work
// for the most of in-tree yaml files.
pub fn tokenize_yaml(string: &str) -> Vec<Token> {
    let mut tokens = Vec::new();

    let chars: Vec<(usize, char)> = string.char_indices().collect();
    let cur_pos = Cell::new(0);

    let get_char = || {
        let p = cur_pos.get();
        if p == chars.len() {
            debug!("Attempted read past end");
            return (p, '\0');
        }
        cur_pos.set(p + 1);
        chars[p]
    };

    let consume_char = || {
        if cur_pos.get() != chars.len() {
            cur_pos.set(cur_pos.get() + 1);
        }
    };

    let end_pos = || {
        if cur_pos.get() == chars.len() {
            return string.len();
        }

        chars[cur_pos.get()].0
    };

    let peek_char = || {
        if cur_pos.get() == chars.len() {
            return '\0';
        }

        let (_, ch) = chars[cur_pos.get()];
        ch
    };

    let was_after_space = || {
        if cur_pos.get() <= 1 {
            return true;
        }

        match chars[cur_pos.get() - 2].1 {
            ' ' | '\t' | '\r' | '\n' => true,
            _ => false,
        }
    };

    while cur_pos.get() < chars.len() {
        let (start, mut ch) = get_char();

        match ch {
            '\n' => {
                tokens.push(Token {
                    start,
                    end: end_pos(),
                    kind: TokenKind::Newline,
                });
            }
            '"' => {
                loop {
                    ch = peek_char();
                    match ch {
                        '"' | '\0' => {
                            consume_char();
                            break;
                        }
                        '\r' | '\n' => {
                            break;
                        }
                        '\\' => {
                            consume_char();
                            match peek_char() {
                                '\r' | '\n' => {}
                                _ => consume_char(),
                            }
                        }
                        _ => {
                            consume_char();
                        }
                    }
                }

                tokens.push(Token {
                    start,
                    end: end_pos(),
                    kind: TokenKind::StringLiteral,
                });
            }
            '\'' => {
                loop {
                    ch = peek_char();
                    match ch {
                        '\'' | '\0' => {
                            consume_char();
                            break;
                        }
                        '\r' | '\n' => {
                            break;
                        }
                        '\\' => {
                            consume_char();
                            match peek_char() {
                                '\r' | '\n' => {}
                                _ => consume_char(),
                            }
                        }
                        _ => {
                            consume_char();
                        }
                    }
                }

                tokens.push(Token {
                    start,
                    end: end_pos(),
                    kind: TokenKind::StringLiteral,
                });
            }
            '#' if was_after_space() => {
                loop {
                    ch = peek_char();
                    match ch {
                        '\n' | '\0' => {
                            break;
                        }
                        _ => {
                            consume_char();
                        }
                    }
                }

                tokens.push(Token {
                    start,
                    end: end_pos(),
                    kind: TokenKind::Comment,
                });
            }
            'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '.' | '$' | '*' | '/' => {
                loop {
                    ch = peek_char();
                    match ch {
                        'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '.' | '$' | '*' | '/' | '-' => {
                            consume_char();
                        }
                        _ => {
                            break;
                        }
                    }
                }

                tokens.push(Token {
                    start,
                    end: end_pos(),
                    kind: TokenKind::Identifier(None),
                });
            }
            _ => {
                loop {
                    ch = peek_char();
                    match ch {
                        '\n' | '"' | '\'' | '#' | '\0' => {
                            break;
                        }
                        'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '.' | '$' | '*' | '/' => {
                            break;
                        }
                        _ => {
                            consume_char();
                        }
                    }
                }

                tokens.push(Token {
                    start,
                    end: end_pos(),
                    kind: TokenKind::PlainText,
                });
            }
        }
    }
    tokens
}

/// Tokenize Fluent (`.ftl`) with tree-sitter-fluent: messages', terms', and
/// attributes' identifiers and references are identifiers (for the analysis'
/// records), patterns' text is plain text, and comments are comments.  (Like
/// the other tokenizers, there's a token for every line break, and whitespace
/// is between tokens.)
pub fn tokenize_fluent(string: &str) -> Vec<Token> {
    let mut parser = tree_sitter::Parser::new();
    let language: tree_sitter::Language = tree_sitter_fluent::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return tokenize_plain(string);
    }
    let Some(tree) = parser.parse(string, None) else {
        return tokenize_plain(string);
    };

    let mut tokens = Vec::new();
    // Newline tokens for the line breaks in `start..end`, and pieces of the
    // other text of `kind` (if any) between them.
    let push_split =
        |tokens: &mut Vec<Token>, start: usize, end: usize, kind: Option<&TokenKind>| {
            let mut piece_start = start;
            for (i, byte) in string.as_bytes()[start..end].iter().enumerate() {
                if *byte == b'\n' {
                    let newline = start + i;
                    if let Some(kind) = kind
                        && newline > piece_start
                        && !string[piece_start..newline].trim().is_empty()
                    {
                        tokens.push(Token {
                            start: piece_start,
                            end: newline,
                            kind: kind.clone(),
                        });
                    }
                    tokens.push(Token {
                        start: newline,
                        end: newline + 1,
                        kind: TokenKind::Newline,
                    });
                    piece_start = newline + 1;
                }
            }
            if let Some(kind) = kind
                && end > piece_start
                && !string[piece_start..end].trim().is_empty()
            {
                tokens.push(Token {
                    start: piece_start,
                    end,
                    kind: kind.clone(),
                });
            }
        };

    let mut cursor = tree.walk();
    let mut pos = 0;
    let mut visited_children = false;
    loop {
        let node = cursor.node();
        if !visited_children && node.child_count() == 0 {
            let (start, end) = (node.start_byte(), node.end_byte());
            if start >= pos && end > start {
                push_split(&mut tokens, pos, start, None);
                let kind = match node.kind() {
                    "comment" | "group_comment" | "resource_comment" => TokenKind::Comment,
                    "identifier" | "term_identifier" => TokenKind::Identifier(None),
                    "string_literal" => TokenKind::StringLiteral,
                    _ if node.is_named() => TokenKind::PlainText,
                    _ => TokenKind::Punctuation,
                };
                push_split(&mut tokens, start, end, Some(&kind));
                pos = end;
            }
        }
        if !visited_children && cursor.goto_first_child() {
            continue;
        }
        if cursor.goto_next_sibling() {
            visited_children = false;
        } else if cursor.goto_parent() {
            visited_children = true;
        } else {
            break;
        }
    }
    push_split(&mut tokens, pos, string.len(), None);
    tokens
}

/// If a PHP heredoc or nowdoc (`<<<LABEL`, `<<<"LABEL"`, `<<<'LABEL'`, to a
/// line starting with `LABEL`, perhaps indented) starts at `start`, the
/// offset of its closing label's end (or the text's, if it has none).
fn php_heredoc_end(string: &str, start: usize) -> Option<usize> {
    let rest = string[start..].strip_prefix("<<<")?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let (quote, rest) = match rest.chars().next()? {
        quote @ ('"' | '\'') => (Some(quote), &rest[1..]),
        _ => (None, rest),
    };
    let label_len = rest
        .find(|ch: char| !(ch == '_' || ch.is_alphanumeric()))
        .unwrap_or(rest.len());
    let label = &rest[..label_len];
    if label.is_empty() || label.starts_with(|ch: char| ch.is_ascii_digit()) {
        return None;
    }
    let mut rest = &rest[label_len..];
    if let Some(quote) = quote {
        rest = rest.strip_prefix(quote)?;
    }
    let rest = rest.strip_prefix('\r').unwrap_or(rest);
    let body = rest.strip_prefix('\n')?;
    let mut line_start = string.len() - body.len();
    for line in body.split_inclusive('\n') {
        let indented = line.trim_start_matches([' ', '\t']);
        if let Some(after) = indented.strip_prefix(label)
            && !after.starts_with(|ch: char| ch == '_' || ch.is_alphanumeric())
        {
            return Some(line_start + (line.len() - indented.len()) + label.len());
        }
        line_start += line.len();
    }
    Some(string.len())
}

/// If a shell heredoc's `<<LABEL` (`<<-LABEL`, `<< 'LABEL'`, `<<"LABEL"`,
/// `<<\\LABEL`; not a here-string's `<<<`) starts at `start`: its end, its
/// label, and whether its terminator can be indented by tabs (`<<-`).
fn shell_heredoc_header(string: &str, start: usize) -> Option<(usize, String, bool)> {
    let rest = string[start..].strip_prefix("<<")?;
    if rest.starts_with('<') {
        return None;
    }
    let (rest, strip_tabs) = match rest.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let (quote, body) = match rest.chars().next()? {
        quote @ ('\'' | '"') => (Some(quote), &rest[1..]),
        '\\' => (None, &rest[1..]),
        _ => (None, rest),
    };
    let len = body
        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .unwrap_or(body.len());
    let label = &body[..len];
    // (Not a shift's `<< 2`.)
    if label.is_empty() || (quote.is_none() && label.starts_with(|c: char| c.is_ascii_digit())) {
        return None;
    }
    let mut after = &body[len..];
    if let Some(quote) = quote {
        after = after.strip_prefix(quote)?;
    }
    Some((string.len() - after.len(), label.to_string(), strip_tabs))
}

pub fn tokenize_c_like(string: &str, spec: &LanguageSpec) -> Vec<Token> {
    let is_ident = |ch: char| -> bool {
        (ch == '_')
            || ch.is_alphabetic()
            || ch.is_ascii_digit()
            || (ch == '#' && spec.hash_identifier)
            || (ch == '$' && spec.dollar_identifiers)
    };
    let is_jsx_name = |ch: char| -> bool { is_ident(ch) || ch == '-' || ch == '.' || ch == ':' };

    // What to resume once the braces of a `${...}` or JSX `{...}` are closed.
    #[derive(Clone, Copy)]
    enum StateBeforeInterpolation {
        Backtick,
        // Number of open JSX elements, and whether we were inside an opening
        // tag (as opposed to element children).
        Jsx { depth: u32, in_tag: bool },
    }

    let mut tokens = Vec::new();

    let chars: Vec<(usize, char)> = string.char_indices().collect();
    let mut interpolations: Vec<(StateBeforeInterpolation, Cell<u32>)> = Vec::new();
    let cur_pos = Cell::new(0);

    // Whether the next token can start an expression, as opposed to continuing
    // one. This disambiguates between `/` as division and as the start of a
    // regexp literal, and between `<` as less-than and as the start of a JSX
    // element.
    let mut next_token_maybe_expression = true;

    // Shell scripts' heredocs whose bodies begin on the next line: their
    // labels, and whether their terminators can be indented by tabs (`<<-`).
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();

    let get_char = || {
        let p = cur_pos.get();
        // Defense in depth bailing if we would otherwise throw on chars[p]
        // below.
        if p == chars.len() {
            // We return '!' in peek cases past the end for reasons that aren't
            // immediately clear.  I've gone with a nul here because this seems
            // less likely to result in the state machine advancing into a
            // state that doesn't correspond with reality, but wouldn't be
            // surprised if this turns out to have its own problems.
            debug!("Attempted read past end");
            return (p, '\0');
        }
        cur_pos.set(p + 1);
        chars[p]
    };

    let peek_char = || {
        if cur_pos.get() == chars.len() {
            return '!';
        }

        let (_, ch) = chars[cur_pos.get()];
        ch
    };

    let peek_char2 = || {
        if cur_pos.get() + 1 >= chars.len() {
            return '!';
        }

        let (_, ch) = chars[cur_pos.get() + 1];
        ch
    };

    let peek_isnot = |c| {
        if cur_pos.get() == chars.len() {
            return false;
        }

        let (_, ch) = chars[cur_pos.get()];
        ch != c
    };

    let peek_pos = || {
        if cur_pos.get() == chars.len() {
            return string.len();
        }

        let (i, _) = chars[cur_pos.get()];
        i
    };

    // Breaks the current token across a newline to keep line numbering
    // correct. Returns the new value for `start` on the new line.
    let push_newline = |start: usize, tokens: &mut Vec<_>, cur_tok_kind: TokenKind| -> usize {
        let nl = peek_pos() - 1;
        if start != nl {
            tokens.push(Token {
                start,
                end: nl,
                kind: cur_tok_kind,
            });
        }
        tokens.push(Token {
            start: nl,
            end: peek_pos(),
            kind: TokenKind::Newline,
        });
        nl + 1
    };

    'token_loop: while cur_pos.get() < chars.len() {
        let (start, mut ch) = get_char();
        let mut resume_after_interpolation = None;
        if let Some((saved_state, braces)) = interpolations.last() {
            match ch {
                '{' => {
                    braces.set(braces.get() + 1);
                }
                '}' => {
                    braces.set(braces.get() - 1);
                    if braces.get() == 0 {
                        resume_after_interpolation = Some(*saved_state);
                    }
                }
                _ => {}
            }
        }

        // The braces of interpolations.last() are all closed, so pop it off the
        // stack before continuing.
        if resume_after_interpolation.is_some() {
            interpolations.pop();
        }

        // Pre-process rust byte strings here. To do so, scan ahead a little:
        // - If the next character is not a quote or an r, this is an
        //   identifier. No action is taken.
        // - If the next character is a quote, we have a byte string.
        // - If the next character is an r, check the following character:
        //   - If that character is a # or a quote, then this is a raw byte
        //     string literal.
        // In the cases where we don't have a byte string, we do nothing.
        // Otherwise, consume the 'b', but leave `start` alone. This way, 'ch'
        // will point to the proper character to consume this token (either
        // the 'r' for a raw string literal or a quote for a byte string).
        if spec.rust_tweaks && ch == 'b' {
            match (peek_char(), peek_char2()) {
                ('\'', _) | ('"', _) | ('r', '"') | ('r', '#') => {
                    let (_, next) = get_char();
                    ch = next;
                }
                _ => {}
            }
        }

        if spec.php_tweaks
            && ch == '<'
            && let Some(end) = php_heredoc_end(string, start)
        {
            // PHP's heredocs and nowdocs are strings to their closing
            // label's line, a token per line.  (Heredocs' interpolations
            // are highlighted as strings too.)
            let mut start = start;
            while peek_pos() < end {
                let (_, next) = get_char();
                if next == '\n' {
                    start = push_newline(start, &mut tokens, TokenKind::StringLiteral);
                }
            }
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
            next_token_maybe_expression = false;
        } else if spec.shell_tweaks
            && ch == '$'
            && matches!(
                peek_char(),
                '#' | '?' | '$' | '@' | '*' | '!' | '-' | '0'..='9'
            )
        {
            // A shell script's special parameter (ex: `$#`, `$?`, `$1`).
            get_char();
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::Identifier(None),
            });
            next_token_maybe_expression = false;
        } else if spec.shell_tweaks
            && ch == '<'
            && let Some((end, label, strip_tabs)) = shell_heredoc_header(string, start)
        {
            // A shell script's heredoc's `<<EOF`, a string, whose body is
            // the lines after this one's (see the newlines').
            while peek_pos() < end {
                get_char();
            }
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
            pending_heredocs.push((label, strip_tabs));
            next_token_maybe_expression = false;
        } else if spec.nix_tweaks && ch == '\'' && peek_char() == '\'' {
            // Nix's indented strings, to their closing `''` (but its
            // escapes, `''$`, `'''` and `''\`), a token per line.
            get_char();
            let mut start = start;
            loop {
                if peek_pos() == string.len() {
                    break;
                }
                let (_, next) = get_char();
                if next == '\n' {
                    start = push_newline(start, &mut tokens, TokenKind::StringLiteral);
                } else if next == '\'' && peek_char() == '\'' {
                    get_char();
                    if matches!(peek_char(), '$' | '\'' | '\\') {
                        get_char();
                        continue;
                    }
                    break;
                }
            }
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
            next_token_maybe_expression = false;
        } else if spec.rust_tweaks && ch == 'r' && (peek_char() == '#' || peek_char() == '"') {
            // Rust raw string literals.
            // Consume 0 or more #s.
            let mut nhashes = 0;
            loop {
                let (_, ch) = get_char();
                if ch == '"' {
                    break;
                } else if ch != '#' || peek_pos() == string.len() {
                    // Not actually a (valid) Rust raw string literal. We can
                    // run into this in macro inputs or rust files that are
                    // intentionally syntactically invalid (as can happen in the
                    // rust tree).
                    //
                    // Just treat it as plain text and move on, which is
                    // better than crashing
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::PlainText,
                    });
                    continue 'token_loop;
                }
                nhashes += 1;
            }

            let mut start = start;
            'rust_raw_string: loop {
                if peek_pos() == string.len() {
                    debug!("Unterminated raw string");
                    return tokens;
                }

                let (_, next) = get_char();
                if next == '\n' {
                    // Tokens shouldn't span across lines.
                    start = push_newline(start, &mut tokens, TokenKind::StringLiteral);
                }
                if next != '"' {
                    continue;
                }

                // Consume nhashes #s.
                for _ in 0..nhashes {
                    if peek_char() != '#' {
                        continue 'rust_raw_string;
                    }
                    get_char();
                }

                break;
            }
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
        } else if ch == 'R' && peek_char() == '"' {
            // Handle raw literals per
            // <http://en.cppreference.com/w/cpp/language/string_literal>.
            get_char();

            // Read the delimiter.
            let paren;
            loop {
                let (idx, c) = get_char();
                if c == '(' {
                    paren = idx;
                    break;
                }

                if peek_pos() == string.len() {
                    debug!("Expecting '(' after raw string literal");
                    return tokens;
                }
            }

            let delimiter = &string[start + 2..paren];

            let mut start = start;
            'raw_string: loop {
                if peek_pos() == string.len() {
                    debug!("Unterminated raw string");
                    return tokens;
                }

                let (_, next) = get_char();
                if next == '\n' {
                    // Tokens shouldn't span across lines.
                    start = push_newline(start, &mut tokens, TokenKind::StringLiteral);
                }
                if next != ')' {
                    continue;
                }

                // Find the delimiter.
                for c in delimiter.chars() {
                    if c != peek_char() {
                        continue 'raw_string;
                    }
                    get_char();
                }

                // Is this the end quote?
                if peek_char() != '"' {
                    continue;
                }
                get_char();

                // Done!
                break;
            }

            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
            next_token_maybe_expression = false;
        } else if is_ident(ch) {
            let cxx14_number = spec.cxx14_digit_separators && ch.is_ascii_digit();
            // (Nix's identifiers can have `-` and `'` after their first
            // character, ex: `mkDerivation'`, `foo-bar`.)
            while is_ident(peek_char())
                || (cxx14_number && peek_char() == '\'')
                || (spec.nix_tweaks && matches!(peek_char(), '-' | '\''))
            {
                get_char();
            }

            let word = string[start..peek_pos()].to_string();
            let class = spec.reserved_words.get(&word).cloned();

            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::Identifier(class),
            });
            // NOTE: yield and await can also be followed by RegExp, but
            //       only in generator or async context.
            next_token_maybe_expression = word == "return";
        } else if ch == '\n' {
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::Newline,
            });
            // The bodies of the shell heredocs which began on this line: a
            // string per line, to their terminators' lines.
            for (label, strip_tabs) in std::mem::take(&mut pending_heredocs) {
                while peek_pos() < string.len() {
                    let line_start = peek_pos();
                    let line_end = string[line_start..]
                        .find('\n')
                        .map_or(string.len(), |at| line_start + at);
                    let line = &string[line_start..line_end];
                    let line = if strip_tabs {
                        line.trim_start_matches('\t')
                    } else {
                        line
                    };
                    let done = line == label;
                    while peek_pos() < line_end {
                        get_char();
                    }
                    if line_end > line_start {
                        tokens.push(Token {
                            start: line_start,
                            end: line_end,
                            kind: TokenKind::StringLiteral,
                        });
                    }
                    if peek_pos() < string.len() {
                        get_char();
                        tokens.push(Token {
                            start: line_end,
                            end: line_end + 1,
                            kind: TokenKind::Newline,
                        });
                    }
                    if done {
                        break;
                    }
                }
            }
        } else if ch == ' ' || ch == '\t' || ch == '\r' {
            // Skip it.
        } else if ch == '#'
            && spec.hash_comment
            && (!spec.shell_tweaks
                || start == 0
                || string[..start].ends_with(|c: char| {
                    c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')')
                }))
        {
            // (A shell script's `#` begins a comment only at a word's start:
            // not `$#` or `${#array[@]}`.)
            loop {
                if peek_pos() == string.len() {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Comment,
                    });
                    return tokens;
                }

                let (_, next) = get_char();
                if next == '\n' {
                    break;
                }
            }
            let nl = peek_pos() - 1;
            tokens.push(Token {
                start,
                end: nl,
                kind: TokenKind::Comment,
            });
            tokens.push(Token {
                start: nl,
                end: peek_pos(),
                kind: TokenKind::Newline,
            });
        } else if ch == '#' && spec.c_preprocessor {
            while peek_char() == ' ' || peek_char() == '\t' {
                get_char();
            }

            let id_start = peek_pos();
            while is_ident(peek_char()) {
                get_char();
            }

            let word = "#".to_owned() + &string[id_start..peek_pos()];
            let class = spec.reserved_words.get(&word).cloned();

            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::Identifier(class),
            });
            next_token_maybe_expression = false;
        } else if ch == '<'
            && spec.c_preprocessor
            && let Some(previous_token) = tokens.last()
            && let previous_token = &string[previous_token.start..previous_token.end]
            && previous_token.starts_with('#')
            && previous_token.ends_with("include")
        {
            let start = start;
            loop {
                if peek_pos() == string.len() {
                    debug!("Unterminated include");
                    return tokens;
                }

                let (_, next) = get_char();
                if next == '\n' {
                    debug!("Unterminated include");
                    return tokens;
                }
                if next == '>' {
                    break;
                }
            }
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
        } else if ch == '/' && (spec.c_style_comments || (spec.nix_tweaks && peek_char() == '*')) {
            let ch = peek_char();
            if ch == '*' {
                let mut nesting = 1;
                let mut start = start;
                get_char();
                loop {
                    if peek_pos() == string.len() {
                        debug!("Unterminated /* comment");
                        return tokens;
                    }

                    let (_, next) = get_char();
                    if next == '*' && peek_char() == '/' {
                        if nesting == 1 {
                            break;
                        }
                        get_char();
                        nesting -= 1;
                    } else if next == '\n' {
                        // Tokens shouldn't span across lines.
                        start = push_newline(start, &mut tokens, TokenKind::Comment);
                    } else if spec.rust_tweaks && next == '/' && peek_char() == '*' {
                        get_char();
                        nesting += 1;
                    }
                }
                get_char();
                tokens.push(Token {
                    start,
                    end: peek_pos(),
                    kind: TokenKind::Comment,
                });
            } else if ch == '/' {
                get_char();
                loop {
                    if peek_pos() == string.len() {
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: TokenKind::Comment,
                        });
                        return tokens;
                    }

                    let (_, next) = get_char();
                    if next == '\n' {
                        break;
                    }
                }
                let nl = peek_pos() - 1;
                tokens.push(Token {
                    start,
                    end: nl,
                    kind: TokenKind::Comment,
                });
                tokens.push(Token {
                    start: nl,
                    end: peek_pos(),
                    kind: TokenKind::Newline,
                });
            } else if next_token_maybe_expression && spec.regexp_literals {
                loop {
                    if cur_pos.get() == chars.len() {
                        debug!("Invalid regexp literal");
                        return tokenize_plain(string);
                    }
                    let (_, next) = get_char();
                    if next == '/' {
                        break;
                    } else if next == '[' {
                        while peek_isnot(']') {
                            get_char();
                        }
                    } else if next == '\\' && peek_isnot('\n') {
                        get_char();
                    } else if next == '\n' {
                        debug!("Invalid regexp literal");
                        return tokenize_plain(string);
                    }
                }
                tokens.push(Token {
                    start,
                    end: peek_pos(),
                    kind: TokenKind::RegularExpressionLiteral,
                });
                next_token_maybe_expression = true;
            } else {
                tokens.push(Token {
                    start,
                    end: peek_pos(),
                    kind: TokenKind::Punctuation,
                });
                next_token_maybe_expression = true;
            }
        } else if matches!(
            resume_after_interpolation,
            Some(StateBeforeInterpolation::Jsx { .. })
        ) || (spec.jsx && ch == '<' && next_token_maybe_expression)
        {
            let push_punctuation = |start: usize, tokens: &mut Vec<Token>| {
                tokens.push(Token {
                    start,
                    end: peek_pos(),
                    kind: TokenKind::Punctuation,
                });
            };
            let push_tag_name = |tokens: &mut Vec<Token>, kind: TokenKind| {
                let start = peek_pos();
                while is_jsx_name(peek_char()) {
                    get_char();
                }
                if peek_pos() != start {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind,
                    });
                }
            };
            let skip_spaces = || {
                while matches!(peek_char(), ' ' | '\t' | '\r') {
                    get_char();
                }
            };

            let (mut depth, mut in_tag) = match resume_after_interpolation {
                Some(StateBeforeInterpolation::Jsx { depth, in_tag }) => {
                    push_punctuation(start, &mut tokens);
                    (depth, in_tag)
                }
                _ => {
                    // Let the loop below handle the '<'.
                    cur_pos.set(cur_pos.get() - 1);
                    (0, false)
                }
            };
            loop {
                if peek_pos() == string.len() {
                    debug!("Unterminated JSX element");
                    return tokens;
                }

                let (start, c) = get_char();
                if c == '\n' {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                    continue;
                }

                if in_tag {
                    match c {
                        ' ' | '\t' | '\r' => {}
                        '>' => {
                            push_punctuation(start, &mut tokens);
                            in_tag = false;
                        }
                        '/' if peek_char() == '>' => {
                            get_char();
                            push_punctuation(start, &mut tokens);
                            in_tag = false;
                            depth -= 1;
                        }
                        '"' | '\'' => {
                            let mut start = start;
                            loop {
                                if peek_pos() == string.len() {
                                    debug!("Unterminated JSX attribute");
                                    return tokens;
                                }
                                let (_, next) = get_char();
                                if next == c {
                                    break;
                                } else if next == '\n' {
                                    start =
                                        push_newline(start, &mut tokens, TokenKind::StringLiteral);
                                }
                            }
                            tokens.push(Token {
                                start,
                                end: peek_pos(),
                                kind: TokenKind::StringLiteral,
                            });
                        }
                        '{' => {
                            push_punctuation(start, &mut tokens);
                            interpolations.push((
                                StateBeforeInterpolation::Jsx { depth, in_tag },
                                Cell::new(1),
                            ));
                            next_token_maybe_expression = true;
                            break;
                        }
                        c if is_jsx_name(c) => {
                            cur_pos.set(cur_pos.get() - 1);
                            push_tag_name(&mut tokens, TokenKind::TagAttrName);
                        }
                        _ => push_punctuation(start, &mut tokens),
                    }
                } else {
                    match c {
                        '<' if peek_char() == '/' => {
                            get_char();
                            push_punctuation(start, &mut tokens);
                            skip_spaces();
                            push_tag_name(&mut tokens, TokenKind::EndTagName);
                            skip_spaces();
                            if peek_char() == '>' {
                                let (start, _) = get_char();
                                push_punctuation(start, &mut tokens);
                            }
                            depth = depth.saturating_sub(1);
                        }
                        '<' => {
                            push_punctuation(start, &mut tokens);
                            skip_spaces();
                            push_tag_name(&mut tokens, TokenKind::TagName);
                            in_tag = true;
                            depth += 1;
                        }
                        '{' => {
                            push_punctuation(start, &mut tokens);
                            interpolations.push((
                                StateBeforeInterpolation::Jsx { depth, in_tag },
                                Cell::new(1),
                            ));
                            next_token_maybe_expression = true;
                            break;
                        }
                        _ => {
                            while peek_pos() != string.len()
                                && !matches!(peek_char(), '<' | '{' | '\n')
                            {
                                get_char();
                            }
                            tokens.push(Token {
                                start,
                                end: peek_pos(),
                                kind: TokenKind::PlainText,
                            });
                        }
                    }
                }

                if depth == 0 {
                    next_token_maybe_expression = false;
                    break;
                }
            }
        } else if matches!(
            resume_after_interpolation,
            Some(StateBeforeInterpolation::Backtick)
        ) || (ch == '`' && spec.backtick_strings)
        {
            let mut start = start;
            loop {
                if peek_pos() == string.len() {
                    debug!("Unterminated backtick string");
                    return tokens;
                }

                let (_, next) = get_char();
                if next == '`' {
                    break;
                } else if next == '\n' {
                    // Tokens shouldn't span across lines.
                    start = push_newline(start, &mut tokens, TokenKind::StringLiteral);
                } else if next == '\\' && peek_isnot('\n') {
                    get_char();
                } else if next == '$' && peek_char() == '{' {
                    // A template! Note that we're in a template and start
                    // counting unconsumed { and } tokens. When we find the
                    // last close brace that isn't part of a string or regexp,
                    // we'll come back in here to finish this template string.
                    get_char(); // Skip '{'.
                    interpolations.push((StateBeforeInterpolation::Backtick, Cell::new(1)));
                    break;
                }
            }
            if peek_pos() != start {
                tokens.push(Token {
                    start,
                    end: peek_pos(),
                    kind: TokenKind::StringLiteral,
                });
            }
            next_token_maybe_expression = true;
        } else if ch == '\'' || ch == '"' {
            let need_triple = spec.triple_quote_literals && peek_char() == ch && peek_char2() == ch;
            if need_triple {
                get_char();
                get_char();
            }

            // In Rust, ' could be the start of a byte literal *or* a
            // Lisp-like atom. Check for that here (but be careful for
            // something like '\n').
            if spec.rust_tweaks && ch == '\'' && peek_char() != '\\' && peek_char2() != '\'' {
                // Push the lonely quote.
                tokens.push(Token {
                    start,
                    end: start + 1,
                    kind: TokenKind::Punctuation,
                });
                loop {
                    if peek_pos() == string.len() {
                        break;
                    }

                    if !is_ident(peek_char()) {
                        break;
                    }
                    get_char();
                }

                // Push the rest of the label.
                tokens.push(Token {
                    start: start + 1,
                    end: peek_pos(),
                    kind: TokenKind::Identifier(None),
                });
                continue;
            }

            let mut start = start;
            loop {
                if peek_pos() == string.len() {
                    debug!("Unterminated quote");
                    return tokens;
                }

                let (_, next) = get_char();
                if next == ch && (!need_triple || (peek_char() == ch && peek_char2() == ch)) {
                    if need_triple {
                        get_char();
                        get_char();
                    }
                    break;
                } else if next == '\n' {
                    // Tokens shouldn't span across lines.
                    start = push_newline(start, &mut tokens, TokenKind::StringLiteral);
                } else if next == '\\' && peek_isnot('\n') && !(spec.shell_tweaks && ch == '\'') {
                    // (A shell script's single-quoted strings have no
                    // escapes.)
                    get_char();
                }
            }
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::StringLiteral,
            });
            next_token_maybe_expression = false;
        } else {
            tokens.push(Token {
                start,
                end: peek_pos(),
                kind: TokenKind::Punctuation,
            });

            // Horrible hack to treat '/' in (1+2)/3 as division and not regexp literal.
            //
            // NOTE: This doesn't cover the following differences:
            //
            //   ++ vs +
            //   -- vs -
            //     a++ /foo/g;                    // This should be Div
            //     a + /(x*)/.exec(s)[1].length;  // This should be RegExp
            //
            //   } for block vs object
            //     {}/foo/g;                      // This should be RegExp
            //     x = {}/foo/g;                  // This should be Div
            //
            // See test_regexp_js and test_not_regexp_js for examples.
            let s = string[start..peek_pos()].to_string();
            next_token_maybe_expression = s == "="
                || s == "("
                || s == "["
                || s == "{"
                || s == "}"
                || s == ":"
                || s == ";"
                || s == "&"
                || s == "|"
                || s == "!"
                || s == ","
                || s == "?"
                || s == ">"
                || s == "<";
        }
    }

    tokens
}

pub fn tokenize_xpidl(string: &str, spec: &LanguageSpec, cdata_spec: &LanguageSpec) -> Vec<Token> {
    let mut result = vec![];
    let mut idl_start = 0;

    loop {
        let (idl_end, cdata_start) = match string[idl_start..].find("%{C++\n") {
            Some(pos) => (idl_start + pos, idl_start + pos + 6),
            None => (string.len(), string.len()),
        };

        let idl_toks = tokenize_c_like(&string[idl_start..idl_end], spec);
        let idl_toks = idl_toks.into_iter().map(|t| Token {
            start: t.start + idl_start,
            end: t.end + idl_start,
            kind: t.kind,
        });
        result.extend(idl_toks);

        if cdata_start == string.len() {
            break;
        }

        result.push(Token {
            start: idl_end,
            end: cdata_start - 1,
            kind: TokenKind::Comment,
        });
        result.push(Token {
            start: cdata_start - 1,
            end: cdata_start,
            kind: TokenKind::Newline,
        });

        let (cdata_end, tmp) = match string[cdata_start..].find("%}\n") {
            Some(pos) => (cdata_start + pos, cdata_start + pos + 3),
            None => (string.len(), string.len()),
        };
        idl_start = tmp;

        let cdata_toks = tokenize_c_like(&string[cdata_start..cdata_end], cdata_spec);
        let cdata_toks = cdata_toks.into_iter().map(|t| Token {
            start: t.start + cdata_start,
            end: t.end + cdata_start,
            kind: t.kind,
        });
        result.extend(cdata_toks);

        if idl_start == string.len() {
            break;
        }

        result.push(Token {
            start: cdata_end,
            end: idl_start - 1,
            kind: TokenKind::Comment,
        });
        result.push(Token {
            start: idl_start - 1,
            end: idl_start,
            kind: TokenKind::Newline,
        });
    }

    result
}

pub fn tokenize_tag_like(string: &str, script_spec: &LanguageSpec) -> Vec<Token> {
    fn is_ident(ch: char) -> bool {
        ch == '.'
            || ch == '_'
            || ch == '-'
            || ch == ':'
            || ch.is_alphabetic()
            || ch.is_ascii_digit()
    }

    let mut tokens = Vec::new();

    let chars: Vec<(usize, char)> = string.char_indices().collect();
    let cur_pos = Cell::new(0);

    fn punctuation_kind(ch: char) -> TokenKind {
        if ch == '\n' {
            TokenKind::Newline
        } else {
            TokenKind::Punctuation
        }
    }

    let get_char = || {
        let p = cur_pos.get();
        cur_pos.set(p + 1);
        chars[p]
    };

    let peek_ahead = |s: &str| {
        let p = cur_pos.get();
        if p + s.len() > chars.len() {
            return false;
        }
        let sub = &chars[p..p + s.len()];
        let sub = sub.iter().map(|&(_, ch)| ch).collect::<String>();
        sub == s
    };

    let peek_pos = || {
        if cur_pos.get() == chars.len() {
            return string.len();
        }

        let (i, _) = chars[cur_pos.get()];
        i
    };

    #[derive(Debug)]
    enum TagState {
        TagNone(usize),
        TagStart(usize),
        TagId(usize),
        TagAfterId,
        TagAttrName(usize),
        TagBeforeEq,
        TagAttrEq,
        TagAttrValue(char, usize),
        TagAttrBareValue(usize),
        EndTagId(usize),
        EndStartTag(usize),
        EndTagDone,
        TagCDATA(usize),
        TagComment(usize),
        TagPI(usize),
        Doctype(bool),
    }

    let mut tag_state = TagState::TagNone(0);

    let mut in_script_tag = false;
    let mut in_style_tag = false;
    let mut cur_line = 1;
    while cur_pos.get() < chars.len() {
        let (start, ch) = get_char();

        //println!("t {} {:?}", ch, tag_state);

        if ch == '\n' {
            cur_line += 1;
        }

        match tag_state {
            TagState::TagNone(plain_start) => {
                let skip = (in_script_tag && !peek_ahead("/script"))
                    || (in_style_tag && !peek_ahead("/style"));
                if ch == '<' && !skip {
                    if plain_start < start {
                        tokens.push(Token {
                            start: plain_start,
                            end: start,
                            kind: TokenKind::PlainText,
                        });
                    }

                    if peek_ahead("!--") {
                        tag_state = TagState::TagComment(start);
                    } else if peek_ahead("![CDATA[") {
                        let _ = get_char(); // !
                        let _ = get_char(); // [
                        let _ = get_char(); // C
                        let _ = get_char(); // D
                        let _ = get_char(); // A
                        let _ = get_char(); // T
                        let _ = get_char(); // A
                        let _ = get_char(); // [
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: TokenKind::Punctuation,
                        });
                        tag_state = TagState::TagCDATA(peek_pos());
                    } else if peek_ahead("!DOCTYPE") || peek_ahead("!doctype") {
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: TokenKind::Punctuation,
                        });
                        tag_state = TagState::Doctype(false);
                    } else if peek_ahead("?") {
                        tag_state = TagState::TagPI(start);
                    } else {
                        tag_state = TagState::TagStart(start);
                    }
                } else if ch == '\n' {
                    if plain_start < start {
                        tokens.push(Token {
                            start: plain_start,
                            end: start,
                            kind: TokenKind::PlainText,
                        });
                    }
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                    tag_state = TagState::TagNone(peek_pos());
                }
            }
            TagState::TagStart(open) => {
                if is_ident(ch) {
                    tokens.push(Token {
                        start: open,
                        end: start,
                        kind: TokenKind::Punctuation,
                    });
                    tag_state = TagState::TagId(start);
                } else if ch == '/' {
                    tokens.push(Token {
                        start: open,
                        end: peek_pos(),
                        kind: TokenKind::Punctuation,
                    });
                    tag_state = TagState::EndTagId(peek_pos());
                } else {
                    debug!("Error type 1 (line {})", cur_line);
                    return tokenize_plain(string);
                }
            }
            TagState::TagId(id_start) => {
                if !is_ident(ch) {
                    tokens.push(Token {
                        start: id_start,
                        end: start,
                        kind: TokenKind::TagName,
                    });

                    let word = string[id_start..start].to_string();
                    in_script_tag = word == "script";
                    in_style_tag = word == "style";

                    if ch == '/' {
                        tag_state = TagState::EndStartTag(start);
                    } else {
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: punctuation_kind(ch),
                        });
                        if ch == '>' {
                            tag_state = TagState::TagNone(peek_pos());
                        } else if is_whitespace(ch) {
                            tag_state = TagState::TagAfterId;
                        } else {
                            debug!("Error type 2 (line {})", cur_line);
                            return tokenize_plain(string);
                        }
                    }
                }
            }
            TagState::TagAfterId => {
                if is_ident(ch) {
                    tag_state = TagState::TagAttrName(start);
                } else if ch == '>' {
                    tag_state = TagState::TagNone(peek_pos());
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                } else if ch == '/' {
                    tag_state = TagState::EndStartTag(start);
                } else if is_whitespace(ch) {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                }
            }
            TagState::TagAttrName(id_start) => {
                if !is_ident(ch) {
                    tokens.push(Token {
                        start: id_start,
                        end: start,
                        kind: TokenKind::TagAttrName,
                    });
                    if ch == '/' {
                        tag_state = TagState::EndStartTag(start);
                    } else {
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: punctuation_kind(ch),
                        });
                        if ch == '>' {
                            tag_state = TagState::TagNone(peek_pos());
                        } else if ch == '=' {
                            tag_state = TagState::TagAttrEq;
                        } else if is_whitespace(ch) {
                            tag_state = TagState::TagBeforeEq;
                        } else {
                            debug!("Error type 3 (line {})", cur_line);
                            return tokenize_plain(string);
                        }
                    }
                }
            }
            TagState::TagBeforeEq => {
                if ch == '=' {
                    tag_state = TagState::TagAttrEq;
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                } else if ch == '>' {
                    tag_state = TagState::TagNone(peek_pos());
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                } else if ch == '/' {
                    tag_state = TagState::EndStartTag(start);
                } else if is_whitespace(ch) {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                }
            }
            TagState::TagAttrEq => {
                if ch == '"' || ch == '\'' {
                    tag_state = TagState::TagAttrValue(ch, peek_pos());
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Punctuation,
                    });
                } else if is_whitespace(ch) {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                } else {
                    tag_state = TagState::TagAttrBareValue(start);
                }
            }
            TagState::TagAttrValue(end_ch, attr_start) => {
                if ch == end_ch {
                    tag_state = TagState::TagAfterId;
                    tokens.push(Token {
                        start: attr_start,
                        end: start,
                        kind: TokenKind::StringLiteral,
                    });
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Punctuation,
                    });
                } else if ch == '\n' {
                    tokens.push(Token {
                        start: attr_start,
                        end: start,
                        kind: TokenKind::StringLiteral,
                    });
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                    tag_state = TagState::TagAttrValue(end_ch, peek_pos());
                }
            }
            TagState::TagAttrBareValue(attr_start) => {
                if is_whitespace(ch) || ch == '>' || (ch == '/' && peek_ahead(">")) {
                    tokens.push(Token {
                        start: attr_start,
                        end: start,
                        kind: TokenKind::StringLiteral,
                    });
                    if ch == '>' {
                        tag_state = TagState::TagNone(peek_pos());
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: punctuation_kind(ch),
                        });
                    } else if ch == '/' {
                        tag_state = TagState::EndStartTag(start);
                    } else if is_whitespace(ch) {
                        tag_state = TagState::TagAfterId;
                        tokens.push(Token {
                            start,
                            end: peek_pos(),
                            kind: punctuation_kind(ch),
                        });
                    }
                }
            }
            TagState::EndTagId(id_start) => {
                if !is_ident(ch) {
                    in_script_tag = false;
                    in_style_tag = false;
                    tokens.push(Token {
                        start: id_start,
                        end: start,
                        kind: TokenKind::EndTagName,
                    });
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                    if ch == '>' {
                        tag_state = TagState::TagNone(peek_pos());
                    } else if is_whitespace(ch) {
                        tag_state = TagState::EndTagDone;
                    } else {
                        debug!("Error type 4 (line {})", cur_line);
                        return tokenize_plain(string);
                    }
                }
            }
            TagState::EndTagDone => {
                if ch == '>' {
                    tag_state = TagState::TagNone(peek_pos());
                } else if !is_whitespace(ch) {
                    debug!("Error type 5 (line {})", cur_line);
                    return tokenize_plain(string);
                }
                tokens.push(Token {
                    start,
                    end: peek_pos(),
                    kind: punctuation_kind(ch),
                });
            }
            TagState::EndStartTag(slash) => {
                if ch == '>' {
                    in_script_tag = false;
                    in_style_tag = false;
                    tag_state = TagState::TagNone(peek_pos());
                    tokens.push(Token {
                        start: slash,
                        end: peek_pos(),
                        kind: punctuation_kind(ch),
                    });
                }
            }
            TagState::TagCDATA(cdata_start) => {
                if ch == ']' && peek_ahead("]>") {
                    let _ = get_char();
                    let _ = get_char();

                    if cdata_start < peek_pos() {
                        tokens.push(Token {
                            start: cdata_start,
                            end: peek_pos(),
                            kind: TokenKind::PlainText,
                        });
                    }
                    tag_state = TagState::TagNone(peek_pos());
                } else if ch == '\n' {
                    if cdata_start < start {
                        tokens.push(Token {
                            start: cdata_start,
                            end: start,
                            kind: TokenKind::PlainText,
                        });
                    }
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                    tag_state = TagState::TagCDATA(peek_pos());
                }
            }
            TagState::TagComment(comment_start) => {
                if ch == '-' && peek_ahead("->") {
                    let _ = get_char();
                    let _ = get_char();
                    tokens.push(Token {
                        start: comment_start,
                        end: peek_pos(),
                        kind: TokenKind::Comment,
                    });
                    tag_state = TagState::TagNone(peek_pos());
                } else if ch == '\n' {
                    tokens.push(Token {
                        start: comment_start,
                        end: start,
                        kind: TokenKind::Comment,
                    });
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                    tag_state = TagState::TagComment(peek_pos());
                }
            }
            TagState::TagPI(comment_start) => {
                if ch == '>' {
                    tokens.push(Token {
                        start: comment_start,
                        end: peek_pos(),
                        kind: TokenKind::Comment,
                    });
                    tag_state = TagState::TagNone(peek_pos());
                } else if ch == '\n' {
                    tokens.push(Token {
                        start: comment_start,
                        end: start,
                        kind: TokenKind::Comment,
                    });
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                    tag_state = TagState::TagPI(peek_pos());
                }
            }
            TagState::Doctype(in_bracket) => {
                if ch == '[' && !in_bracket {
                    tag_state = TagState::Doctype(true);
                } else if ch == ']' && in_bracket {
                    tag_state = TagState::Doctype(false);
                } else if ch == '>' && !in_bracket {
                    tag_state = TagState::TagNone(start);
                } else if ch == '<' {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Punctuation,
                    });
                } else if ch == '\n' {
                    tokens.push(Token {
                        start,
                        end: peek_pos(),
                        kind: TokenKind::Newline,
                    });
                }
            }
        }
    }

    if let TagState::TagNone(plain_start) = tag_state {
        tokens.push(Token {
            start: plain_start,
            end: string.len(),
            kind: TokenKind::PlainText,
        });
    }

    fn peek(tag_stack: &[&str], index: usize, check: &str) -> bool {
        if tag_stack.len() <= index {
            return false;
        }
        tag_stack.get(tag_stack.len() - index - 1) == Some(&check)
    }

    let mut result = Vec::new();
    let mut script = String::new();
    let mut style = String::new();
    let mut tag_stack = Vec::new();
    let mut has_src_attr = false;
    let mut in_script = false;
    let mut script_has_src = false;
    let mut script_start = 0;
    let mut in_style = false;
    let mut style_start = 0;
    let mut literal_is_id = false;
    let mut literal_is_js = false;
    let mut literal_is_css = false;
    for token in tokens {
        match token.kind {
            TokenKind::TagName | TokenKind::EndTagName => {
                has_src_attr = false;
                let tag_name = &string[token.start..token.end];
                if token.kind == TokenKind::TagName {
                    tag_stack.push(tag_name);
                } else {
                    tag_stack.pop();
                }
                result.push(token);
            }
            TokenKind::TagAttrName => {
                let attr_name = &string[token.start..token.end];
                if (peek(&tag_stack, 0, "field")
                    || peek(&tag_stack, 0, "property")
                    || peek(&tag_stack, 0, "method")
                    || peek(&tag_stack, 0, "parameter"))
                    && attr_name == "name"
                {
                    literal_is_id = true;
                }

                if attr_name.starts_with("on") {
                    literal_is_js = true;
                }
                if attr_name == "style" {
                    literal_is_css = true;
                }

                if attr_name == "src" {
                    has_src_attr = true;
                }

                result.push(token);
            }
            TokenKind::PlainText | TokenKind::Newline | TokenKind::Comment => {
                let text = &string[token.start..token.end];
                if in_script {
                    script.push_str(text);
                } else if in_style {
                    style.push_str(text);
                } else {
                    result.push(token);
                }
            }
            TokenKind::StringLiteral => {
                if literal_is_id {
                    literal_is_id = false;
                    result.push(Token {
                        start: token.start,
                        end: token.end,
                        kind: TokenKind::Identifier(None),
                    });
                } else if literal_is_js {
                    literal_is_js = false;

                    let script_start = token.start;
                    let script = &string[token.start..token.end];
                    let script_toks = tokenize_c_like(script, script_spec);
                    let script_toks = script_toks.into_iter().map(|t| Token {
                        start: t.start + script_start,
                        end: t.end + script_start,
                        kind: t.kind,
                    });
                    result.extend(script_toks);
                } else if literal_is_css {
                    literal_is_css = false;

                    let css_start = token.start;
                    let css = &string[token.start..token.end];
                    let css_toks = tokenize_css(css);
                    let css_toks = css_toks.into_iter().map(|t| Token {
                        start: t.start + css_start,
                        end: t.end + css_start,
                        kind: t.kind,
                    });
                    result.extend(css_toks);
                } else {
                    result.push(token);
                }
            }
            TokenKind::Punctuation => {
                let punc = &string[token.start..token.end];

                if punc == "/>" {
                    tag_stack.pop();
                }

                let starting_script = peek(&tag_stack, 0, "script")
                    || peek(&tag_stack, 0, "constructor")
                    || peek(&tag_stack, 0, "destructor")
                    || peek(&tag_stack, 0, "handler")
                    || peek(&tag_stack, 0, "field")
                    || (peek(&tag_stack, 1, "method") && peek(&tag_stack, 0, "body"))
                    || (peek(&tag_stack, 1, "property") && peek(&tag_stack, 0, "getter"))
                    || (peek(&tag_stack, 1, "property") && peek(&tag_stack, 0, "setter"))
                    || false;

                let starting_style = peek(&tag_stack, 0, "style");

                if starting_script && punc == ">" {
                    in_script = true;
                    script_has_src = has_src_attr;
                    script_start = token.end;
                    result.push(token);
                } else if in_script && punc == "</" {
                    if script_has_src {
                        script_has_src = false;
                        script = String::new();
                    } else {
                        let script_toks = tokenize_c_like(&script, script_spec);
                        let script_toks = script_toks.into_iter().map(|t| Token {
                            start: t.start + script_start,
                            end: t.end + script_start,
                            kind: t.kind,
                        });
                        result.extend(script_toks);

                        script = String::new();
                    }

                    in_script = false;
                    result.push(token);
                } else if in_script {
                    script.push_str(punc);
                } else if starting_style && punc == ">" {
                    in_style = true;
                    style_start = token.end;
                    result.push(token);
                } else if in_style && punc == "</" {
                    let style_toks = tokenize_css(&style);
                    let style_toks = style_toks.into_iter().map(|t| Token {
                        start: t.start + style_start,
                        end: t.end + style_start,
                        kind: t.kind,
                    });
                    result.extend(style_toks);

                    style = String::new();

                    in_style = false;
                    result.push(token);
                } else if in_style {
                    style.push_str(punc);
                } else {
                    result.push(token);
                }
            }
            _ => {
                assert!(!in_script);
                assert!(!in_style);
                result.push(token);
            }
        }
    }

    if in_script && script_has_src {
        let script_toks = tokenize_c_like(&script, script_spec);
        let script_toks = script_toks.into_iter().map(|t| Token {
            start: t.start + script_start,
            end: t.end + script_start,
            kind: t.kind,
        });
        result.extend(script_toks);
    }
    if in_style {
        let style_toks = tokenize_css(&style);
        let style_toks = style_toks.into_iter().map(|t| Token {
            start: t.start + style_start,
            end: t.end + style_start,
            kind: t.kind,
        });
        result.extend(style_toks);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::*;

    #[test]
    fn test_tokenize_fluent() {
        let source =
            "# Comment\nhello = Hi { $name }, from { -brand }\n    .title = { msg.attr }\n";
        let tokens = tokenize_fluent(source);
        // Tokens are in order and don't overlap, every line break is one, and
        // only whitespace is between them.
        let mut pos = 0;
        for token in &tokens {
            assert!(token.start >= pos && token.end > token.start, "{:?}", token);
            assert!(source[pos..token.start].trim().is_empty());
            assert_eq!(
                token.kind == TokenKind::Newline,
                &source[token.start..token.end] == "\n"
            );
            pos = token.end;
        }
        assert!(source[pos..].trim().is_empty());
        let of = |kind: TokenKind| -> Vec<&str> {
            tokens
                .iter()
                .filter(|t| t.kind == kind)
                .map(|t| &source[t.start..t.end])
                .collect()
        };
        assert_eq!(
            of(TokenKind::Identifier(None)),
            vec!["hello", "name", "-brand", "title", "msg", "attr"]
        );
        assert_eq!(of(TokenKind::Comment), vec!["# Comment"]);
        assert_eq!(of(TokenKind::PlainText), vec!["Hi ", ", from "]);
        assert_eq!(of(TokenKind::Newline).len(), 3);
    }

    fn token_matches(start: usize, end: usize, kind: TokenKind, rhs: &Token) {
        assert_eq!(start, rhs.start, "start matches");
        assert_eq!(end, rhs.end, "end matches");
        assert_eq!(kind, rhs.kind, "kind matches");
    }

    fn check_tokens(s: &str, expected: &[(&str, TokenKind)], spec: &LanguageSpec) {
        let toks = tokenize_c_like(s, spec);
        check_tokens_match(s, &toks, expected);
    }

    fn check_tokens_match(s: &str, toks: &[Token], expected: &[(&str, TokenKind)]) {
        assert_eq!(
            toks.len(),
            expected.len(),
            "should have the same number of tokens"
        );

        for (a, b) in toks.iter().zip(expected.iter()) {
            assert_eq!(&s[a.start..a.end], b.0, "token strings should match");
            assert_eq!(a.kind, b.1, "token types should match");
        }
    }

    fn check_css_tokens(s: &str, expected: &[(&str, TokenKind)]) {
        let toks = tokenize_css(s);
        println!("{:#?}", toks);
        check_tokens_match(s, &toks, expected);
    }

    #[test]
    fn test_raw_strings_cpp() {
        let spec = match select_formatting("test.cpp") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };

        // NB: Expects `R"...";` (note the trailing semicolon to ensure we don't
        // simply grab the whole string as a single token.
        let check_simple = |s: &str| {
            let simple_raw = String::from(s);
            token_matches(
                0,
                simple_raw.len() - 1,
                TokenKind::StringLiteral,
                tokenize_c_like(&simple_raw, spec).first().unwrap(),
            );
        };

        check_simple(r##"R"(hello)";"##);
        check_simple(r##"R"foo(hel"lo)foo";"##);
        check_simple(r##"R"foo(hello)fooo)foo";"##);
        check_simple(r##"R"124.foo(hello)fooo)124.foo";"##);
        check_simple(r##"R"1234567890123456(just long enough)1234567890123456";"##);

        let check_empty = |s: &str| {
            let simple_raw = String::from(s);
            assert!(tokenize_c_like(&simple_raw, spec).is_empty());
        };

        check_empty(r##"R"foo(unterminated string literal)""##);
        check_empty(r##"R"foo"##); // unterminated sentinel
    }

    #[test]
    fn test_php() {
        let spec = match select_formatting("test.php") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };
        let source = "<?php\n$x = <<<EOT\n  it's $name\n  EOT;\n# done\nreturn $this->x;\n";
        let tokens: Vec<(&str, String)> = tokenize_c_like(source, spec)
            .iter()
            .filter(|token| token.kind != TokenKind::Newline)
            .map(|token| {
                let kind = match &token.kind {
                    TokenKind::Identifier(Some(_)) => "reserved".to_string(),
                    kind => format!("{:?}", kind),
                };
                (&source[token.start..token.end], kind)
            })
            .collect();
        let expected: Vec<(&str, &str)> = vec![
            ("<", "Punctuation"),
            ("?", "Punctuation"),
            ("php", "Identifier(None)"),
            ("$x", "Identifier(None)"),
            ("=", "Punctuation"),
            ("<<<EOT", "StringLiteral"),
            ("  it's $name", "StringLiteral"),
            ("  EOT", "StringLiteral"),
            (";", "Punctuation"),
            ("# done", "Comment"),
            ("return", "reserved"),
            ("$this", "reserved"),
            ("-", "Punctuation"),
            (">", "Punctuation"),
            ("x", "Identifier(None)"),
            (";", "Punctuation"),
        ];
        assert_eq!(
            tokens,
            expected
                .into_iter()
                .map(|(text, kind)| (text, kind.to_string()))
                .collect::<Vec<_>>()
        );
        // (`<<<` without a label isn't a heredoc.)
        assert!(php_heredoc_end("<<< 1", 0).is_none());
        assert_eq!(php_heredoc_end("<<<'N'\nraw\nN;", 0), Some(12));
    }

    /// Each token's text and kind, but newlines (and reserved words'
    /// classes as "reserved").
    fn token_kinds<'a>(source: &'a str, spec: &LanguageSpec) -> Vec<(&'a str, String)> {
        tokenize_c_like(source, spec)
            .iter()
            .filter(|token| token.kind != TokenKind::Newline)
            .map(|token| {
                let kind = match &token.kind {
                    TokenKind::Identifier(Some(_)) => "reserved".to_string(),
                    kind => format!("{:?}", kind),
                };
                (&source[token.start..token.end], kind)
            })
            .collect()
    }

    fn expect(tokens: Vec<(&str, String)>, expected: &[(&str, &str)]) {
        assert_eq!(
            tokens,
            expected
                .iter()
                .map(|(text, kind)| (*text, kind.to_string()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_shell() {
        let spec = match select_formatting("build.sh") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };
        let source = "#!/bin/sh\nif [ $# -lt 2 ]; then echo 'a\\' \"$HOME\" # done\nfi\ncat <<-EOF | sort\n\tit's $x\n\tEOF\nexit $?\n";
        expect(
            token_kinds(source, spec),
            &[
                ("#!/bin/sh", "Comment"),
                ("if", "reserved"),
                ("[", "Punctuation"),
                ("$#", "Identifier(None)"),
                ("-", "Punctuation"),
                ("lt", "Identifier(None)"),
                ("2", "Identifier(None)"),
                ("]", "Punctuation"),
                (";", "Punctuation"),
                ("then", "reserved"),
                ("echo", "Identifier(None)"),
                ("'a\\'", "StringLiteral"),
                ("\"$HOME\"", "StringLiteral"),
                ("# done", "Comment"),
                ("fi", "reserved"),
                ("cat", "Identifier(None)"),
                ("<<-EOF", "StringLiteral"),
                ("|", "Punctuation"),
                ("sort", "Identifier(None)"),
                ("\tit's $x", "StringLiteral"),
                ("\tEOF", "StringLiteral"),
                ("exit", "reserved"),
                ("$?", "Identifier(None)"),
            ],
        );
        // (`<<<` is a here-string, and `<< 2` a shift.)
        assert!(shell_heredoc_header("<<< x", 0).is_none());
        assert!(shell_heredoc_header("<< 2", 0).is_none());
        assert_eq!(
            shell_heredoc_header("<< 'END' x", 0),
            Some((8, "END".to_string(), false))
        );
    }

    #[test]
    fn test_nix() {
        let spec = match select_formatting("flake.nix") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };
        // (In an indented string, `''` ends it but in its escapes, `''$`,
        // `'''` and `''\`.)
        let source = "# Hi\n{ pkgs, ... }: let\n  x-y' = a // b; /* c */\n  s = ''\n    it's ''${x} '''\n  '';\nin x-y'\n";
        expect(
            token_kinds(source, spec),
            &[
                ("# Hi", "Comment"),
                ("{", "Punctuation"),
                ("pkgs", "Identifier(None)"),
                (",", "Punctuation"),
                (".", "Punctuation"),
                (".", "Punctuation"),
                (".", "Punctuation"),
                ("}", "Punctuation"),
                (":", "Punctuation"),
                ("let", "reserved"),
                ("x-y'", "Identifier(None)"),
                ("=", "Punctuation"),
                ("a", "Identifier(None)"),
                ("/", "Punctuation"),
                ("/", "Punctuation"),
                ("b", "Identifier(None)"),
                (";", "Punctuation"),
                ("/* c */", "Comment"),
                ("s", "Identifier(None)"),
                ("=", "Punctuation"),
                ("''", "StringLiteral"),
                ("    it's ''${x} '''", "StringLiteral"),
                ("  ''", "StringLiteral"),
                (";", "Punctuation"),
                ("in", "reserved"),
                ("x-y'", "Identifier(None)"),
            ],
        );
    }

    #[test]
    fn test_shebangs() {
        let slug = |path: &str, text: &str| match select_formatting_with_text(path, text) {
            FormatAs::FormatCLike(spec) => spec.markdown_slug,
            FormatAs::Plain => "plain",
            _ => "other",
        };
        assert_eq!(slug("setup", "#!/usr/bin/env bash\nset -eu\n"), "sh");
        assert_eq!(slug("run", "#!/bin/sh\n"), "sh");
        assert_eq!(slug("mach", "#!/usr/bin/env -S python3 -u\n"), "py");
        assert_eq!(slug("README", "Hello\n"), "plain");
        // (A file's name says first.)
        assert_eq!(slug("a.js", "#!/bin/sh\n"), "js");
    }

    #[test]
    fn test_template_strings_js() {
        let spec = match select_formatting("test.js") {
            FormatAs::FormatCLike(spec) => spec,
            _ => {
                panic!("wrong spec");
            }
        };

        let check = |s: &str, expected: &[(&str, TokenKind)]| {
            check_tokens(s, expected, spec);
        };

        check(
            r##"`Hello, world`"##,
            &[("`Hello, world`", TokenKind::StringLiteral)],
        );
        check(
            r##"`Hello ${'w' + 'orld'}`"##,
            &[
                ("`Hello ${", TokenKind::StringLiteral),
                ("'w'", TokenKind::StringLiteral),
                ("+", TokenKind::Punctuation),
                ("'orld'", TokenKind::StringLiteral),
                ("}`", TokenKind::StringLiteral),
            ],
        );
        check(
            r##"`Hello ${`${w}` + 'orld'}`"##,
            &vec![
                ("`Hello ${", TokenKind::StringLiteral),
                ("`${", TokenKind::StringLiteral),
                ("w", TokenKind::Identifier(None)),
                ("}`", TokenKind::StringLiteral),
                ("+", TokenKind::Punctuation),
                ("'orld'", TokenKind::StringLiteral),
                ("}`", TokenKind::StringLiteral),
            ],
        );
        check(
            r##"`${() => { 'no}op' } + 'oop'}`"##,
            &vec![
                ("`${", TokenKind::StringLiteral),
                ("(", TokenKind::Punctuation),
                (")", TokenKind::Punctuation),
                ("=", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                ("{", TokenKind::Punctuation),
                ("'no}op'", TokenKind::StringLiteral),
                ("}", TokenKind::Punctuation),
                ("+", TokenKind::Punctuation),
                ("'oop'", TokenKind::StringLiteral),
                ("}`", TokenKind::StringLiteral),
            ],
        );
    }

    #[test]
    fn test_jsx() {
        let spec = match select_formatting("test.jsx") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };

        let check = |s: &str, expected: &[(&str, TokenKind)]| {
            check_tokens(s, expected, spec);
        };

        check(
            r##"x = <a href="u" b={c}>Don't</a>;"##,
            &[
                ("x", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("<", TokenKind::Punctuation),
                ("a", TokenKind::TagName),
                ("href", TokenKind::TagAttrName),
                ("=", TokenKind::Punctuation),
                ("\"u\"", TokenKind::StringLiteral),
                ("b", TokenKind::TagAttrName),
                ("=", TokenKind::Punctuation),
                ("{", TokenKind::Punctuation),
                ("c", TokenKind::Identifier(None)),
                ("}", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                ("Don't", TokenKind::PlainText),
                ("</", TokenKind::Punctuation),
                ("a", TokenKind::EndTagName),
                (">", TokenKind::Punctuation),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "return (<>\n{l.map(i => <li>{i}</li>)}\n<Foo.Bar />\n</>) / 2",
            &[
                (
                    "return",
                    TokenKind::Identifier(Some(SYN_RESERVED_CLASS.into())),
                ),
                ("(", TokenKind::Punctuation),
                ("<", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                ("\n", TokenKind::Newline),
                ("{", TokenKind::Punctuation),
                ("l", TokenKind::Identifier(None)),
                (".", TokenKind::Punctuation),
                ("map", TokenKind::Identifier(None)),
                ("(", TokenKind::Punctuation),
                ("i", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                ("<", TokenKind::Punctuation),
                ("li", TokenKind::TagName),
                (">", TokenKind::Punctuation),
                ("{", TokenKind::Punctuation),
                ("i", TokenKind::Identifier(None)),
                ("}", TokenKind::Punctuation),
                ("</", TokenKind::Punctuation),
                ("li", TokenKind::EndTagName),
                (">", TokenKind::Punctuation),
                (")", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
                ("\n", TokenKind::Newline),
                ("<", TokenKind::Punctuation),
                ("Foo.Bar", TokenKind::TagName),
                ("/>", TokenKind::Punctuation),
                ("\n", TokenKind::Newline),
                ("</", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                (")", TokenKind::Punctuation),
                ("/", TokenKind::Punctuation),
                ("2", TokenKind::Identifier(None)),
            ],
        );
        check(
            "f(< a />)",
            &[
                ("f", TokenKind::Identifier(None)),
                ("(", TokenKind::Punctuation),
                ("<", TokenKind::Punctuation),
                ("a", TokenKind::TagName),
                ("/>", TokenKind::Punctuation),
                (")", TokenKind::Punctuation),
            ],
        );
        check(
            "if (a < b) {}",
            &[
                ("if", TokenKind::Identifier(Some(SYN_RESERVED_CLASS.into()))),
                ("(", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("<", TokenKind::Punctuation),
                ("b", TokenKind::Identifier(None)),
                (")", TokenKind::Punctuation),
                ("{", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
            ],
        );

        let js_spec = match select_formatting("test.js") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };
        assert!(!js_spec.jsx);
    }

    #[test]
    fn test_regexp_js() {
        let spec = match select_formatting("test.js") {
            FormatAs::FormatCLike(spec) => spec,
            _ => {
                panic!("wrong spec");
            }
        };

        let check = |s: &str, expected: &[(&str, TokenKind)]| {
            check_tokens(s, expected, spec);
        };

        check("/foo/", &[("/foo/", TokenKind::RegularExpressionLiteral)]);
        check(
            "v = /foo/;",
            &[
                ("v", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "(/foo/);",
            &[
                ("(", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (")", TokenKind::Punctuation),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "[/foo/];",
            &[
                ("[", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                ("]", TokenKind::Punctuation),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "{/foo/;}",
            &[
                ("{", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
            ],
        );
        check(
            "({ p: /foo/ });",
            &vec![
                ("(", TokenKind::Punctuation),
                ("{", TokenKind::Punctuation),
                ("p", TokenKind::Identifier(None)),
                (":", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                ("}", TokenKind::Punctuation),
                (")", TokenKind::Punctuation),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "v = a && /foo/;",
            &vec![
                ("v", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("&", TokenKind::Punctuation),
                ("&", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "v = a || /foo/;",
            &vec![
                ("v", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("|", TokenKind::Punctuation),
                ("|", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "!/foo/.test(x);",
            &vec![
                ("!", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (".", TokenKind::Punctuation),
                ("test", TokenKind::Identifier(None)),
                ("(", TokenKind::Punctuation),
                ("x", TokenKind::Identifier(None)),
                (")", TokenKind::Punctuation),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "[a, /foo/];",
            &vec![
                ("[", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                (",", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                ("]", TokenKind::Punctuation),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "v = a ? /foo/ : b;",
            &vec![
                ("v", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("?", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (":", TokenKind::Punctuation),
                ("b", TokenKind::Identifier(None)),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "v = a ? b : /foo/;",
            &vec![
                ("v", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("?", TokenKind::Punctuation),
                ("b", TokenKind::Identifier(None)),
                (":", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "v = a ?? /foo/;",
            &vec![
                ("v", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("?", TokenKind::Punctuation),
                ("?", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "a => /foo/;",
            &[
                ("a", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "a < /foo/.exec(s).length;",
            &vec![
                ("a", TokenKind::Identifier(None)),
                ("<", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (".", TokenKind::Punctuation),
                ("exec", TokenKind::Identifier(None)),
                ("(", TokenKind::Punctuation),
                ("s", TokenKind::Identifier(None)),
                (")", TokenKind::Punctuation),
                (".", TokenKind::Punctuation),
                ("length", TokenKind::Identifier(None)),
                (";", TokenKind::Punctuation),
            ],
        );
        check(
            "{}/foo/",
            &[
                ("{", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
            ],
        );
        check(
            "{}\n/foo/",
            &[
                ("{", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
                ("\n", TokenKind::Newline),
                ("/foo/", TokenKind::RegularExpressionLiteral),
            ],
        );
        check(
            ";/foo/",
            &[
                (";", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
            ],
        );
        check(
            "x / /foo/.source.length",
            &vec![
                ("x", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (".", TokenKind::Punctuation),
                ("source", TokenKind::Identifier(None)),
                (".", TokenKind::Punctuation),
                ("length", TokenKind::Identifier(None)),
            ],
        );
        check(
            "x => { return /foo/; }",
            &vec![
                ("x", TokenKind::Identifier(None)),
                ("=", TokenKind::Punctuation),
                (">", TokenKind::Punctuation),
                ("{", TokenKind::Punctuation),
                (
                    "return",
                    TokenKind::Identifier(Some("class=\"syn_reserved\" ".to_string())),
                ),
                ("/foo/", TokenKind::RegularExpressionLiteral),
                (";", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
            ],
        );
    }

    #[test]
    fn test_not_regexp_js() {
        let spec = match select_formatting("test.js") {
            FormatAs::FormatCLike(spec) => spec,
            _ => {
                panic!("wrong spec");
            }
        };

        let check = |s: &str, expected: &[(&str, TokenKind)]| {
            check_tokens(s, expected, spec);
        };
        check(
            "a/foo/g",
            &[
                ("a", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
        check(
            "a++/foo/g",
            &vec![
                ("a", TokenKind::Identifier(None)),
                ("+", TokenKind::Punctuation),
                ("+", TokenKind::Punctuation),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
        check(
            "1./foo/g",
            &vec![
                ("1", TokenKind::Identifier(None)),
                (".", TokenKind::Punctuation),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
        check(
            "'1'/foo/g",
            &[
                ("'1'", TokenKind::StringLiteral),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
        check(
            "\"1\"/foo/g",
            &[
                ("\"1\"", TokenKind::StringLiteral),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
        check(
            "(a + b)/foo/g",
            &vec![
                ("(", TokenKind::Punctuation),
                ("a", TokenKind::Identifier(None)),
                ("+", TokenKind::Punctuation),
                ("b", TokenKind::Identifier(None)),
                (")", TokenKind::Punctuation),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
        check(
            "[1]/foo/g",
            &vec![
                ("[", TokenKind::Punctuation),
                ("1", TokenKind::Identifier(None)),
                ("]", TokenKind::Punctuation),
                ("/", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                ("/", TokenKind::Punctuation),
                ("g", TokenKind::Identifier(None)),
            ],
        );
    }

    #[test]
    fn check_newlines() {
        let js_spec = match select_formatting("test.js") {
            FormatAs::FormatCLike(spec) => spec,
            _ => {
                panic!("wrong spec");
            }
        };
        let cpp_spec = match select_formatting("test.cpp") {
            FormatAs::FormatCLike(spec) => spec,
            _ => {
                panic!("wrong spec");
            }
        };

        // C++ raw literal with a newline:
        check_tokens(
            "R\"(foo\nbar)\"",
            &[
                ("R\"(foo", TokenKind::StringLiteral),
                ("\n", TokenKind::Newline),
                ("bar)\"", TokenKind::StringLiteral),
            ],
            cpp_spec,
        );
        check_tokens(
            "/* one /* line\nanother line */",
            &[
                ("/* one /* line", TokenKind::Comment),
                ("\n", TokenKind::Newline),
                ("another line */", TokenKind::Comment),
            ],
            cpp_spec,
        );
        check_tokens(
            "`Hello ${world\n}\nanother line`",
            &vec![
                ("`Hello ${", TokenKind::StringLiteral),
                ("world", TokenKind::Identifier(None)),
                ("\n", TokenKind::Newline),
                ("}", TokenKind::StringLiteral),
                ("\n", TokenKind::Newline),
                ("another line`", TokenKind::StringLiteral),
            ],
            js_spec,
        );
    }

    #[test]
    fn check_rust_stuff() {
        let rust_spec = match select_formatting("test.rs") {
            FormatAs::FormatCLike(spec) => spec,
            _ => {
                panic!("wrong spec");
            }
        };

        // Rust byte strings
        check_tokens(
            r##"b'a' b"bbb""##,
            &[
                ("b'a'", TokenKind::StringLiteral),
                (r#"b"bbb""#, TokenKind::StringLiteral),
            ],
            rust_spec,
        );

        // Rust labels
        check_tokens(
            "&'static",
            &[
                ("&", TokenKind::Punctuation),
                ("'", TokenKind::Punctuation),
                ("static", TokenKind::Identifier(None)),
            ],
            rust_spec,
        );
        check_tokens(
            "&'static ",
            &[
                ("&", TokenKind::Punctuation),
                ("'", TokenKind::Punctuation),
                ("static", TokenKind::Identifier(None)),
            ],
            rust_spec,
        );
        check_tokens(
            "'label: while",
            &[
                ("'", TokenKind::Punctuation),
                ("label", TokenKind::Identifier(None)),
                (":", TokenKind::Punctuation),
                (
                    "while",
                    TokenKind::Identifier(Some(String::from("class=\"syn_reserved\" "))),
                ),
            ],
            rust_spec,
        );
        check_tokens(
            "'\\n' while",
            &[
                ("'\\n'", TokenKind::StringLiteral),
                (
                    "while",
                    TokenKind::Identifier(Some(String::from("class=\"syn_reserved\" "))),
                ),
            ],
            rust_spec,
        );
        check_tokens(
            "'b' while",
            &[
                ("'b'", TokenKind::StringLiteral),
                (
                    "while",
                    TokenKind::Identifier(Some(String::from("class=\"syn_reserved\" "))),
                ),
            ],
            rust_spec,
        );

        // Rust raw strings
        check_tokens(
            r##"r#"hello"world"#"##,
            &[(r##"r#"hello"world"#"##, TokenKind::StringLiteral)],
            rust_spec,
        );
        check_tokens(
            r#"r"hello world""#,
            &[(r#"r"hello world""#, TokenKind::StringLiteral)],
            rust_spec,
        );
        check_tokens(
            r###"r##"hello world"# there"##"###,
            &[(
                r###"r##"hello world"# there"##"###,
                TokenKind::StringLiteral,
            )],
            rust_spec,
        );
        check_tokens(
            "br\"hello world\"",
            &[("br\"hello world\"", TokenKind::StringLiteral)],
            rust_spec,
        );
        check_tokens(
            "br#\"hello world \" there\"#",
            &[("br#\"hello world \" there\"#", TokenKind::StringLiteral)],
            rust_spec,
        );

        // Rust nested comments
        check_tokens(
            "/* hello world */",
            &[("/* hello world */", TokenKind::Comment)],
            rust_spec,
        );
        check_tokens(
            "/* hello /* world */ there */",
            &[("/* hello /* world */ there */", TokenKind::Comment)],
            rust_spec,
        );
        check_tokens("/*/**/*/", &[("/*/**/*/", TokenKind::Comment)], rust_spec);

        // Rust numbers
        // NB: This result is a little unexpected, but it's fine since we
        // don't actually need to generate code. The resulting output should
        // look the same as though we actually parsed `1.5`.
        check_tokens(
            "1.5",
            &[
                ("1", TokenKind::Identifier(None)),
                (".", TokenKind::Punctuation),
                ("5", TokenKind::Identifier(None)),
            ],
            rust_spec,
        );
    }

    #[test]
    fn test_preproc_cpp() {
        let cpp_spec = match select_formatting("test.cpp") {
            FormatAs::FormatCLike(spec) => spec,
            _ => panic!("wrong spec"),
        };

        check_tokens(
            "#define",
            &[(
                "#define",
                TokenKind::Identifier(Some("class=\"syn_reserved\" ".to_string())),
            )],
            cpp_spec,
        );

        check_tokens(
            "#  \t  \t  define",
            &[(
                "#  \t  \t  define",
                TokenKind::Identifier(Some("class=\"syn_reserved\" ".to_string())),
            )],
            cpp_spec,
        );

        check_tokens(
            r#"#include "test.h""#,
            &[
                (
                    "#include",
                    TokenKind::Identifier(Some("class=\"syn_reserved\" ".to_string())),
                ),
                (r#""test.h""#, TokenKind::StringLiteral),
            ],
            cpp_spec,
        );

        check_tokens(
            "#include <test.h>",
            &[
                (
                    "#include",
                    TokenKind::Identifier(Some("class=\"syn_reserved\" ".to_string())),
                ),
                ("<test.h>", TokenKind::StringLiteral),
            ],
            cpp_spec,
        );
    }

    #[test]
    fn test_css() {
        check_css_tokens(
            ".foo { bar: baz}\n#bar{}",
            &[
                (".", TokenKind::Punctuation),
                ("foo", TokenKind::Identifier(None)),
                (" ", TokenKind::PlainText),
                ("{", TokenKind::Punctuation),
                (" ", TokenKind::PlainText),
                (
                    "bar",
                    TokenKind::Identifier(Some(crate::languages::SYN_RESERVED_CLASS.into())),
                ),
                (":", TokenKind::Punctuation),
                (" ", TokenKind::PlainText),
                ("baz", TokenKind::Identifier(None)),
                ("}", TokenKind::Punctuation),
                ("\n", TokenKind::Newline),
                ("#bar", TokenKind::Identifier(None)),
                ("{", TokenKind::Punctuation),
                ("}", TokenKind::Punctuation),
            ],
        );
    }
}
