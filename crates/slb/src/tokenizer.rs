//! Tokenizing of a prose line for the semantic line breaks formatter.
//!
//! Splits a line into words and into unbreakable atoms
//! such as inline code spans, links, URLs, file names, version numbers, and identifiers,
//! and classifies every token so the boundary detection can read the line.
//! The token text is borrowed from the line, so tokenizing allocates only for a reworded token.

use std::borrow::Cow;
use std::sync::LazyLock;

use cli_tools_common::simd::{ByteBitmap, ByteSet};
use regex::Regex;

use super::options::FormatOptions;
use super::token::{Token, TokenKind, is_closer, is_opener};

/// The em dash, which the dash rewrite reads as a clause separator.
const EM_DASH: char = '\u{2014}';

/// ASCII whitespace and the lead bytes of every other whitespace character and of the em dash.
const CHUNK_END_CANDIDATES: ByteSet = ByteSet::new(b" \t\n\x0b\x0c\r\xc2\xe1\xe2\xe3");

/// The backtick that delimits a code span.
const BACKTICK: ByteSet = ByteSet::new(b"`");

/// Bytes that can begin a code span or an HTML character reference in the middle of a chunk.
const EMBEDDED_ATOM_STARTS: ByteSet = ByteSet::new(b"`&<");

/// Matches a URL such as `https://example.com/path` or `www.example.com`.
static RE_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z][a-z0-9+.-]*://\S+|www\.\S+)$").expect("Invalid URL regex"));

/// Matches an inline HTML code opener, respecting quoted attribute values.
static RE_HTML_CODE_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^<code(?:\s+(?:[^<>"']|"[^"]*"|'[^']*')*)?>"#).expect("Invalid HTML code opener")
});

/// Matches the closing tag of an inline HTML code element.
static RE_HTML_CODE_CLOSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</code\s*>").expect("Invalid HTML code closer"));

/// Matches the syntax of a named, decimal, or hexadecimal HTML character reference.
static RE_HTML_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^&(?:[A-Za-z][A-Za-z0-9]{1,31}|#[0-9]{1,7}|#[xX][0-9A-Fa-f]{1,6});")
        .expect("Invalid HTML character reference regex")
});

/// Matches a file name with an extension such as `lib.rs`.
static RE_FILE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w.-]+\.[A-Za-z0-9]{1,5}$").expect("Invalid file name regex"));

/// Matches a version number such as `1.2.3` or `v2.0-beta`.
static RE_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^v?\d+(?:\.\d+){1,3}(?:[-+][\w.]+)?$").expect("Invalid version regex"));

/// Matches a plain number such as `42`, `3.14`, or `50%`.
static RE_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[+-]?\d[\d_,]*(?:\.\d+)?%?$").expect("Invalid number regex"));

/// Matches identifiers: `snake_case`, `path::segments`, `camelCase`, `SCREAMING_CASE`,
/// and calls like `foo()`.
static RE_IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\w*_\w*|\w+(?:::\w+)+|[a-z]+[A-Z]\w*|[\w:.]+\(.*\))$").expect("Invalid identifier regex")
});

/// Matches dotted letter abbreviations such as `e.g` or `i.e` that would otherwise look like file names.
static RE_LETTER_ABBREVIATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[A-Za-z]\.)+[A-Za-z]$").expect("Invalid abbreviation regex"));

/// Matches a plain lowercase word that can safely be capitalized.
pub(super) static RE_LOWERCASE_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z']*(?:-[a-z][a-z']*)*$").expect("Invalid lowercase word regex"));

/// Matches a token that would start a Markdown list item or heading if placed at a line start.
static RE_MARKDOWN_STRUCTURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-+*>|]|#+|\d+[.)]|```.*|~~~.*)$").expect("Invalid Markdown structure regex"));

/// Start of an HTML block that can interrupt a Markdown paragraph (`CommonMark` HTML block types 1 to 6).
///
/// A continuation line starting with one of them would turn the rest of the paragraph into raw HTML.
static RE_HTML_BLOCK_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:<!|<\?|<(?:script|pre|style|textarea)(?:[\s>]|$)|</?(?:",
        "address|article|aside|base|basefont|blockquote|body|caption|center|col|colgroup|dd|details|dialog|dir|div|dl|dt|fieldset|figcaption|figure|footer|form|frame|frameset|h[1-6]|head|header|hr|html|iframe|legend|li|link|main|menu|menuitem|nav|noframes|ol|optgroup|option|p|param|search|section|summary|table|tbody|td|tfoot|th|thead|title|tr|track|ul",
        r")(?:[\s/>]|$))"
    ))
    .expect("Invalid HTML block start regex")
});

/// Tokenize one content line into words and atoms.
///
/// When `normalize_dashes` is set, em dashes attached to words are separated into standalone dash tokens
/// so the em dash rewrite can handle them uniformly.
#[must_use]
pub fn tokenize_line(content: &str, origin_line: usize, normalize_dashes: bool) -> Vec<Token<'_>> {
    let candidates = ByteBitmap::new(content.as_bytes(), &CHUNK_END_CANDIDATES);
    // Every token ends at a candidate or at the end of the line, which bounds the token count.
    let mut tokens = Vec::with_capacity(candidates.count() + 1);
    let mut position = 0;
    while position < content.len() {
        let rest = content.get(position..).unwrap_or_default();
        let Some(character) = rest.chars().next() else {
            break;
        };
        if is_separator(character) {
            position += character.len_utf8();
            continue;
        }
        // An em dash stands on its own, so the dash rewrite sees it whatever it was written against.
        let end = if normalize_dashes && character == EM_DASH {
            position + EM_DASH.len_utf8()
        } else {
            chunk_end(content, &candidates, position, normalize_dashes)
        };
        let (token, next) = read_token(content, &candidates, position, end, origin_line, normalize_dashes);
        tokens.push(token);
        position = next.max(position + character.len_utf8());
    }
    demote_command_separators(&mut tokens);
    tokens
}

/// Whether the character may be peeled off the end of a chunk as closing punctuation.
pub(super) const fn is_trailing_closer(character: char) -> bool {
    is_closer(character) || matches!(character, '.' | ',' | ';' | ':' | '!' | '?' | '…' | '—' | '–')
}

/// Whether the word list contains the word, ignoring ASCII case.
pub(super) fn contains_word(words: &[&str], word: &str) -> bool {
    words.iter().any(|candidate| candidate.eq_ignore_ascii_case(word))
}

/// Whether the word is a configured abbreviation that never ends a sentence.
pub(super) fn is_abbreviation(core: &str, options: &FormatOptions) -> bool {
    if core.is_ascii() {
        return options.abbreviations.iter().any(|abbreviation| {
            abbreviation
                .strip_suffix('.')
                .is_some_and(|word| word.eq_ignore_ascii_case(core))
        });
    }
    let lowercase = format!("{}.", core.to_lowercase());
    options.abbreviations.contains(&lowercase)
}

/// Whether placing the token at a line start would change Markdown structure.
///
/// Most tokens start with a character no structure marker starts with,
/// so the full text is only built and matched for the few that can be a marker.
pub(super) fn starts_markdown_structure(token: &Token<'_>) -> bool {
    match token.characters().next() {
        Some('-' | '+' | '*' | '>' | '|' | '#' | '`' | '~' | '0'..='9') => {
            let text = token.text_cow();
            if RE_MARKDOWN_STRUCTURE.is_match(&text) || text.starts_with('#') {
                return true;
            }
        }
        Some('<') if RE_HTML_BLOCK_START.is_match(&token.text_cow()) => return true,
        _ => {}
    }
    token.characters().all(is_trailing_closer)
}

/// Whether a paragraph contains a backtick code span with delimiters on different lines.
pub(super) fn has_multiline_code_span(lines: &[&str]) -> bool {
    for (line_index, line) in lines.iter().enumerate() {
        let mut position = 0;
        while let Some(offset) = line.get(position..).and_then(|rest| rest.find('`')) {
            position += offset;
            if let Some(end) = backtick_span_end(line, position) {
                position = end;
                continue;
            }
            let opening_run = backtick_run(line.as_bytes(), position);
            if lines.iter().skip(line_index + 1).any(|later| {
                later
                    .split(|character| character != '`')
                    .any(|run| run.len() == opening_run)
            }) {
                return true;
            }
            position += opening_run;
        }
    }
    false
}

/// Turn a double hyphen that precedes a command line flag into a plain word.
///
/// A line such as `pnpm run migrate -- --env dev` uses the double hyphen to separate arguments,
/// so rewriting it as a dash would corrupt the command.
fn demote_command_separators(tokens: &mut [Token<'_>]) {
    for index in 0..tokens.len() {
        // A bare double hyphen is a dash of its own rather than a flag,
        // so a dash in front of it stays a dash whether the two share a line or not.
        let next_is_flag = tokens.get(index + 1).is_some_and(|next| {
            next.kind != TokenKind::Dash && (next.core.starts_with('-') || next.leading.starts_with('-'))
        });
        if !next_is_flag {
            continue;
        }
        if let Some(token) = tokens.get_mut(index)
            && token.kind == TokenKind::Dash
        {
            token.kind = TokenKind::Word;
        }
    }
}

/// Whether the character separates two tokens, which is any whitespace but the no-break spaces.
///
/// A no-break space keeps the words around it on one line, so it is part of a token.
const fn is_separator(character: char) -> bool {
    character.is_whitespace() && !matches!(character, '\u{a0}' | '\u{2007}' | '\u{202f}')
}

/// Byte index one past the last character of the chunk starting at `start`.
///
/// An em dash ends the chunk when the dash rewrite is on,
/// so a dash written against a word becomes a token of its own.
///
/// `candidates` is the bitmap of [`CHUNK_END_CANDIDATES`] over the whole text,
/// so the search walks bits and only decodes a character at a candidate that is not ASCII.
fn chunk_end(text: &str, candidates: &ByteBitmap, start: usize, split_dashes: bool) -> usize {
    let mut from = start;
    while let Some(position) = candidates.next_from(from) {
        // Candidates are ASCII or lead bytes, so the position is always a character boundary.
        let ends_chunk = match text.as_bytes().get(position) {
            Some(byte) if byte.is_ascii() => true,
            _ => text
                .get(position..)
                .and_then(|tail| tail.chars().next())
                .is_some_and(|character| is_separator(character) || split_dashes && character == EM_DASH),
        };
        if ends_chunk {
            return position;
        }
        from = position + 1;
    }
    text.len()
}

/// Read one token starting at `start`, returning the token and the byte index where it ends.
fn read_token<'a>(
    text: &'a str,
    candidates: &ByteBitmap,
    start: usize,
    word_end: usize,
    origin_line: usize,
    normalize_dashes: bool,
) -> (Token<'a>, usize) {
    let mut leading_end = start;
    while leading_end < word_end {
        let chunk = text.get(leading_end..word_end).unwrap_or_default();
        let Some(character) = chunk.chars().next() else {
            break;
        };
        // A marker opens emphasis only when the same one appears again in the chunk.
        let is_emphasis = matches!(character, '*' | '_')
            && chunk
                .get(character.len_utf8()..)
                .is_some_and(|tail| tail.contains(character));
        if atom_at(text, leading_end).is_some() {
            break;
        }
        if is_opener(character) || is_emphasis {
            leading_end += character.len_utf8();
        } else {
            break;
        }
    }
    if leading_end >= word_end {
        leading_end = start;
    }
    let leading = text.get(start..leading_end).unwrap_or_default();

    let initial_atom = atom_at(text, leading_end).or_else(|| {
        let prefix = text.get(leading_end..word_end)?;
        if !normalize_dashes
            || !(prefix.contains("://") || prefix.get(..4).is_some_and(|head| head.eq_ignore_ascii_case("www.")))
        {
            return None;
        }
        let end = chunk_end(text, candidates, leading_end, false);
        let chunk = text.get(leading_end..end)?;
        let core_end = trailing_punctuation_start_with(chunk, 0, |character| {
            character != EM_DASH && is_trailing_closer(character)
        });
        RE_URL
            .is_match(chunk.get(..core_end)?)
            .then_some((leading_end + core_end, TokenKind::Url))
    });
    let (search_from, word_end, initial_kind) = initial_atom.map_or((leading_end, word_end, None), |(end, kind)| {
        (end, chunk_end(text, candidates, end, normalize_dashes), Some(kind))
    });
    let (word_end, protected_end, embedded_kind) =
        embedded_atoms(text, candidates, search_from, word_end, normalize_dashes);
    let protected_kind = initial_kind.or(embedded_kind);
    let chunk = text.get(leading_end..word_end).unwrap_or_default();
    let keep = (protected_end - leading_end).max(chunk.chars().next().map_or(0, char::len_utf8));
    let core_end = trailing_punctuation_start(chunk, keep);
    let core = chunk.get(..core_end).unwrap_or_default();
    let trailing = chunk.get(core_end..).unwrap_or_default();
    let kind = protected_kind.unwrap_or_else(|| classify_core(core, leading.is_empty() && trailing.is_empty()));
    let token = Token::new(
        Cow::Borrowed(leading),
        Cow::Borrowed(core),
        Cow::Borrowed(trailing),
        kind,
        origin_line,
    );
    (token, word_end)
}

/// Extend a chunk through any embedded atoms, including their original whitespace and punctuation.
fn embedded_atoms(
    text: &str,
    candidates: &ByteBitmap,
    mut position: usize,
    mut word_end: usize,
    normalize_dashes: bool,
) -> (usize, usize, Option<TokenKind>) {
    let mut protected_end = position;
    let mut kind = None;
    while let Some(offset) = text
        .as_bytes()
        .get(position..word_end)
        .and_then(|chunk| cli_tools_common::simd::find_byte_in(chunk, &EMBEDDED_ATOM_STARTS))
    {
        position += offset;
        let rest = text.get(position..).unwrap_or_default();
        let matched = match rest.as_bytes().first() {
            Some(b'`') => backtick_span_end(text, position).map(|end| (end, TokenKind::Code)),
            Some(b'<') => html_code_end(rest).map(|end| (position + end, TokenKind::Code)),
            _ => RE_HTML_REFERENCE
                .find(rest)
                .map(|reference| (position + reference.end(), TokenKind::Html)),
        };
        if let Some((end, atom_kind)) = matched {
            protected_end = end;
            kind = Some(atom_kind);
            position = end;
            if word_end < end {
                word_end = chunk_end(text, candidates, end, normalize_dashes);
            }
        } else {
            position += backtick_run(text.as_bytes(), position).max(1);
        }
    }
    (word_end, protected_end, kind)
}

/// Byte offset where the closing punctuation at the end of the chunk starts.
///
/// At least `keep` bytes are left in front of it, so a token is never all punctuation,
/// and a closing bracket that belongs to an unclosed one inside the chunk stays in the core.
fn trailing_punctuation_start(chunk: &str, keep: usize) -> usize {
    trailing_punctuation_start_with(chunk, keep, is_trailing_closer)
}

/// Peel punctuation according to the supplied predicate, without peeling below `keep`.
fn trailing_punctuation_start_with(chunk: &str, keep: usize, can_peel: impl Fn(char) -> bool) -> usize {
    let mut end = chunk.len();
    while end > keep {
        let Some((offset, character)) = chunk.get(..end).and_then(|head| head.char_indices().next_back()) else {
            break;
        };
        if !can_peel(character) {
            break;
        }
        if matches!(character, ')' | ']') && has_unclosed_bracket(chunk.get(..offset).unwrap_or_default()) {
            break;
        }
        end = offset;
    }
    end
}

/// Whether the text holds more opening than closing brackets.
fn has_unclosed_bracket(text: &str) -> bool {
    let depth = text.bytes().fold(0i64, |depth, byte| match byte {
        b'(' | b'[' => depth + 1,
        b')' | b']' => depth - 1,
        _ => depth,
    });
    depth > 0
}

/// Detect an unbreakable atom starting at `start`, returning its end byte index and kind.
fn atom_at(text: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = text.get(start..)?;
    let bytes = rest.as_bytes();
    match *bytes.first()? {
        b'`' => backtick_span_end(text, start).map(|end| (end, TokenKind::Code)),
        b'[' => link_end(text, start).map(|end| (end, TokenKind::Link)),
        b'!' if bytes.get(1) == Some(&b'[') => link_end(text, start + 1).map(|end| (end, TokenKind::Link)),
        b'<' => {
            if let Some(end) = html_code_end(rest) {
                return Some((start + end, TokenKind::Code));
            }
            let next = *bytes.get(1)?;
            if next.is_ascii_alphabetic() || matches!(next, b'/' | b'!') {
                let end = rest.find('>').map(|offset| start + offset + 1)?;
                Some((end, TokenKind::Html))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Byte index after a complete inline HTML code element beginning at the start of `text`.
fn html_code_end(text: &str) -> Option<usize> {
    let open = RE_HTML_CODE_OPEN.find(text)?;
    let content = text.get(open.end()..)?;
    let close = RE_HTML_CODE_CLOSE.find(content)?;
    Some(open.end() + close.end())
}

/// End byte index of a backtick code span starting at `start`, matching runs of equal length.
fn backtick_span_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let run = backtick_run(bytes, start);
    let mut index = start + run;
    while index < bytes.len() {
        let rest = bytes.get(index..)?;
        let offset = cli_tools_common::simd::find_byte_in(rest, &BACKTICK)?;
        index += offset;
        let closing = backtick_run(bytes, index);
        if closing == run {
            return Some(index + closing);
        }
        index += closing;
    }
    None
}

/// Number of backticks in a row at `start`.
fn backtick_run(bytes: &[u8], start: usize) -> usize {
    let mut run = 0;
    while bytes.get(start + run) == Some(&b'`') {
        run += 1;
    }
    run
}

/// End byte index of a Markdown link or image starting at the `[` at `start`.
fn link_end(text: &str, start: usize) -> Option<usize> {
    let close_bracket = matching_close(text, start, b'[', b']')?;
    match text.as_bytes().get(close_bracket + 1) {
        Some(b'(') => matching_close(text, close_bracket + 1, b'(', b')').map(|end| end + 1),
        Some(b'[') => matching_close(text, close_bracket + 1, b'[', b']').map(|end| end + 1),
        _ => None,
    }
}

/// Byte index of the bracket closing the one at `start`, counting nesting.
fn matching_close(text: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    for index in start..bytes.len() {
        let byte = *bytes.get(index)?;
        if byte == open {
            depth += 1;
        } else if byte == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// Classify the core text of a chunk that is not a delimited atom.
fn classify_core(core: &str, bare: bool) -> TokenKind {
    if bare && matches!(core, "—" | "–" | "--") {
        return TokenKind::Dash;
    }
    let has_dot = core.contains('.');
    let has_colon = core.contains(':');
    let starts_with_number =
        core.starts_with(|character: char| character.is_ascii_digit() || character == '+' || character == '-');
    if has_dot && RE_LETTER_ABBREVIATION.is_match(core) {
        return TokenKind::Word;
    }
    if (has_colon || has_dot) && RE_URL.is_match(core) {
        return TokenKind::Url;
    }
    if starts_with_number && RE_NUMBER.is_match(core) {
        return TokenKind::Number;
    }
    if has_dot && (starts_with_number || core.starts_with('v')) && RE_VERSION.is_match(core) {
        return TokenKind::Version;
    }
    if core.contains('/') && !core.contains("//") || has_dot && RE_FILE_NAME.is_match(core) {
        return TokenKind::Path;
    }
    if (core.contains('_') || has_colon || core.contains('(') || core.as_bytes().iter().any(u8::is_ascii_uppercase))
        && RE_IDENTIFIER.is_match(core)
    {
        return TokenKind::Identifier;
    }
    TokenKind::Word
}

#[cfg(test)]
mod test_tokenizer {
    use super::super::reflow::{join_tokens, prefix_width, tokens_width};
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn an_unterminated_code_span_is_not_an_atom() {
        assert_eq!(
            kinds("run `unterminated code here"),
            vec![TokenKind::Word, TokenKind::Word, TokenKind::Word, TokenKind::Word,]
        );
    }

    #[test]
    fn a_reference_style_link_is_one_atom() {
        assert_eq!(
            kinds("see [the docs][docs] now"),
            vec![TokenKind::Word, TokenKind::Link, TokenKind::Word]
        );
    }

    #[test]
    fn an_unbalanced_bracket_is_not_a_link() {
        assert_eq!(
            kinds("see [the docs now"),
            vec![TokenKind::Word, TokenKind::Word, TokenKind::Word, TokenKind::Word,]
        );
    }

    #[test]
    fn the_width_of_no_tokens_is_zero() {
        assert_eq!(tokens_width(&[]), 0);
        assert_eq!(join_tokens(&[]), "");
    }

    #[test]
    fn a_code_span_with_spaces_stays_one_atom() {
        let tokens = tokens("run `a; b.c() and more` now");
        assert_eq!(
            kinds("run `a; b.c() and more` now"),
            vec![TokenKind::Word, TokenKind::Code, TokenKind::Word]
        );
        assert_eq!(tokens.get(1).map(Token::text), Some("`a; b.c() and more`".to_string()));
    }

    #[test]
    fn keeps_code_span_as_one_atom() {
        let tokens = tokens("call `a; b.c()` now");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[1].kind, TokenKind::Code);
        assert_eq!(tokens[1].core, "`a; b.c()`");
    }

    #[test]
    fn keeps_double_backtick_span_with_inner_backtick() {
        let tokens = tokens("x ``a ` b`` y");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[1].kind, TokenKind::Code);
        assert_eq!(tokens[1].core, "``a ` b``");
    }

    #[test]
    fn code_span_keeps_following_punctuation_in_trailing() {
        let tokens = tokens("(`num_cpus * 2`).");
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].leading, "(");
        assert_eq!(tokens[0].core, "`num_cpus * 2`");
        assert_eq!(tokens[0].trailing, ").");
        assert_eq!(tokens[0].text(), "(`num_cpus * 2`).");
    }

    #[test]
    fn url_keeps_inner_dots_and_peels_final_period() {
        let tokens = tokens("See https://a.b/c.");
        assert_eq!(tokens[1].kind, TokenKind::Url);
        assert_eq!(tokens[1].core, "https://a.b/c");
        assert_eq!(tokens[1].trailing, ".");
    }

    #[test]
    fn classifies_paths_versions_numbers_and_identifiers() {
        assert_eq!(
            kinds("Edit src/lib.rs and bump 1.2.3."),
            vec![
                TokenKind::Word,
                TokenKind::Path,
                TokenKind::Word,
                TokenKind::Word,
                TokenKind::Version
            ]
        );
        assert_eq!(kinds("main.c"), vec![TokenKind::Path]);
        assert_eq!(kinds("42 3.14 50%"), vec![TokenKind::Number; 3]);
        assert_eq!(
            kinds("snake_case std::fs camelCase foo()"),
            vec![TokenKind::Identifier; 4]
        );
        assert_eq!(kinds("e.g. i.e."), vec![TokenKind::Word, TokenKind::Word]);
    }

    #[test]
    fn markdown_link_with_nested_parens_is_one_atom() {
        let tokens = tokens("see [x](https://a/b_(c)) now");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[1].kind, TokenKind::Link);
        assert_eq!(tokens[1].core, "[x](https://a/b_(c))");
    }

    #[test]
    fn peels_leading_and_trailing_punctuation() {
        let tokens = tokens("(the \"value\").");
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].leading, "(");
        assert_eq!(tokens[0].core, "the");
        assert_eq!(tokens[1].leading, "\"");
        assert_eq!(tokens[1].core, "value");
        assert_eq!(tokens[1].trailing, "\").");
    }

    #[test]
    fn recognizes_dash_tokens() {
        assert_eq!(kinds("a — b"), vec![TokenKind::Word, TokenKind::Dash, TokenKind::Word]);
        assert_eq!(kinds("a—b"), vec![TokenKind::Word, TokenKind::Dash, TokenKind::Word]);
        assert_eq!(kinds("a -- b"), vec![TokenKind::Word, TokenKind::Dash, TokenKind::Word]);
        assert_eq!(kinds("--flag"), vec![TokenKind::Word]);
        assert_eq!(kinds("pages 1–5"), vec![TokenKind::Word, TokenKind::Word]);
    }

    #[test]
    fn a_dash_before_another_dash_stays_a_dash() {
        assert_eq!(
            kinds("a — -- b"),
            vec![TokenKind::Word, TokenKind::Dash, TokenKind::Dash, TokenKind::Word]
        );
        assert_eq!(
            kinds("pnpm run migrate -- --env dev"),
            vec![
                TokenKind::Word,
                TokenKind::Word,
                TokenKind::Word,
                TokenKind::Word,
                TokenKind::Word,
                TokenKind::Word
            ]
        );
    }

    #[test]
    fn emphasis_markers_are_peeled_only_when_paired() {
        let tokens = tokens("*strong* _x");
        assert_eq!(tokens[0].leading, "*");
        assert_eq!(tokens[0].core, "strong");
        assert_eq!(tokens[0].trailing, "*");
        assert_eq!(tokens[1].leading, "");
        assert_eq!(tokens[1].core, "_x");
    }

    #[test]
    fn width_counts_characters_not_bytes() {
        let umlauts = tokens("ääää");
        assert_eq!(umlauts[0].width(), 4);
        assert_eq!(tokens_width(&umlauts), 4);
        assert_eq!(tokens_width(&tokens("ab cd")), 5);
        assert_eq!(prefix_width("\t// ", 4), 7);
    }
}

#[cfg(test)]
mod test_chunk_end {
    use super::*;

    /// The character by character scan `chunk_end` must agree with.
    fn chunk_end_by_characters(text: &str, start: usize, split_dashes: bool) -> usize {
        let rest = text.get(start..).unwrap_or_default();
        rest.char_indices()
            .find(|(_, character)| is_separator(*character) || split_dashes && *character == EM_DASH)
            .map_or(text.len(), |(offset, _)| start + offset)
    }

    #[test]
    fn agrees_with_the_character_scan_on_every_start() {
        let lines = [
            "plain words separated by spaces",
            "tabs\tand\u{a0}no-break\u{2009}thin\u{3000}ideographic\u{1680}ogham\u{85}next line",
            "dash—joined words – en dash “quoted” ’apostrophe’ … ellipsis €uro ‘single’",
            "a_very_long_identifier_without_any_whitespace_that_runs_past_one_vector_of_bytes_and_more",
            "",
            "trailing space ",
        ];
        for line in lines {
            for (start, _) in line.char_indices() {
                for split_dashes in [false, true] {
                    assert_eq!(
                        chunk_end(
                            line,
                            &ByteBitmap::new(line.as_bytes(), &CHUNK_END_CANDIDATES),
                            start,
                            split_dashes
                        ),
                        chunk_end_by_characters(line, start, split_dashes),
                        "{line:?} from {start} split {split_dashes}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod test_starts_markdown_structure {
    use super::*;

    fn starts_structure(leading: &str, core: &str, trailing: &str) -> bool {
        let token = Token::new(
            Cow::Borrowed(leading),
            Cow::Borrowed(core),
            Cow::Borrowed(trailing),
            TokenKind::Word,
            0,
        );
        starts_markdown_structure(&token)
    }

    #[test]
    fn bare_markers_are_structure() {
        for marker in ["-", "+", "*", ">", "|", "#", "##", "3.", "12)", "```rust", "~~~"] {
            assert!(starts_structure("", marker, ""), "{marker:?}");
        }
    }

    #[test]
    fn markers_split_into_core_and_trailing_are_structure() {
        assert!(starts_structure("", "3", "."));
        assert!(starts_structure("", "3", ")"));
        assert!(starts_structure("", "#", ":"));
        assert!(starts_structure("", "#", ""));
        assert!(starts_structure("", "#heading", ","));
    }

    #[test]
    fn punctuation_only_tokens_are_structure() {
        assert!(starts_structure("", ":", ""));
        assert!(starts_structure("", "", ")."));
        assert!(starts_structure("", "**", ""));
        assert!(starts_structure("", "", ""));
    }

    #[test]
    fn markers_behind_leading_punctuation_are_not_structure() {
        assert!(!starts_structure("(", "-", ")"));
        assert!(!starts_structure("\"", "#", "\""));
        assert!(!starts_structure("(", "3", ")."));
        assert!(!starts_structure("(", ":", ""));
    }

    #[test]
    fn near_misses_are_not_structure() {
        assert!(!starts_structure("", "-", ","));
        assert!(!starts_structure("", "--flag", ""));
        assert!(!starts_structure("", "3", ""));
        assert!(!starts_structure("", "3", ":"));
        assert!(!starts_structure("", "3rd", "."));
        assert!(!starts_structure("", "<span>", ""));
        assert!(!starts_structure("", "<divider>", ""));
        assert!(!starts_structure("", "word", ":"));
        assert!(!starts_structure("", "> quote", ""));
    }

    #[test]
    fn html_block_tags_are_structure() {
        assert!(starts_structure("", "<div>", ""));
        assert!(starts_structure("", "<div>", ":"));
        assert!(starts_structure("", "</p>", ""));
        assert!(starts_structure("", "<!--", ""));
        assert!(starts_structure("", "<PRE", ""));
    }

    #[test]
    fn html_block_tags_behind_leading_punctuation_are_not_structure() {
        assert!(!starts_structure("(", "<div>", ")"));
    }
}

#[cfg(test)]
mod test_fixture_coverage {
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn every_trailing_punctuation_character_appears_in_a_fixture() {
        let punctuation = ['.', ',', ';', ':', '!', '?', '…', '—', '–'];
        assert!(punctuation.iter().all(|character| is_trailing_closer(*character)));
        assert_fixtures_contain_characters(&punctuation, "trailing punctuation");
    }
}

#[cfg(test)]
mod test_tokenizer_mutation_gaps {
    use super::*;

    #[test]
    fn multiline_code_span_detects_matching_and_unclosed_backtick_runs() {
        assert!(has_multiline_code_span(&["Start ``code", "end`` here."]));
        assert!(has_multiline_code_span(&["Closed `a` then ``open", "close``."]));
        assert!(!has_multiline_code_span(&["Closed ``code`` on one line."]));
        assert!(!has_multiline_code_span(&["Only `one` and ``two`` spans."]));
        assert!(!has_multiline_code_span(&["A ```span with `` inside``` done."]));
    }

    #[test]
    fn embedded_atoms_and_atom_at_cover_html_code_images_tags_and_links() {
        // Embedded `<code>...</code>` and HTML entity `&amp;` inside a word.
        let embedded = tokenize_line("prefix<code>a b</code>suffix and word&amp;tail", 0, false);
        assert_eq!(embedded[0].kind, TokenKind::Code);
        assert_eq!(embedded[0].core, "prefix<code>a b</code>suffix");
        assert_eq!(embedded[2].kind, TokenKind::Html);

        // Standalone atoms: backtick code, image link `![alt](url)`, reference link `[a][b]`, HTML code, HTML tag.
        assert_eq!(atom_at("`code`", 0), Some((6, TokenKind::Code)));
        assert_eq!(atom_at("![alt](img.png)", 0), Some((15, TokenKind::Link)));
        assert_eq!(atom_at("!plain", 0), None);
        assert_eq!(atom_at("[ref][id]", 0), Some((9, TokenKind::Link)));
        assert_eq!(atom_at("<code>x y</code>", 0), Some((16, TokenKind::Code)));
        assert_eq!(atom_at("<span>", 0), Some((6, TokenKind::Html)));
        assert_eq!(atom_at("</span>", 0), Some((7, TokenKind::Html)));
        assert_eq!(atom_at("<!--x-->", 0), Some((8, TokenKind::Html)));
        assert_eq!(atom_at("<123>", 0), None);

        // `html_code_end` with multi-character open tag attributes.
        assert_eq!(html_code_end("<code class=\"rs\">a</code> rest"), Some(25));
    }

    #[test]
    fn has_unclosed_bracket_tracks_balanced_and_unbalanced_pairs() {
        assert!(!has_unclosed_bracket("plain"));
        assert!(!has_unclosed_bracket("(closed)"));
        assert!(!has_unclosed_bracket("[closed]"));
        assert!(has_unclosed_bracket("(open"));
        assert!(has_unclosed_bracket("(a) (b"));
    }

    #[test]
    fn classify_core_covers_signed_numbers_urls_versions_and_paths() {
        assert_eq!(classify_core("+42", true), TokenKind::Number);
        assert_eq!(classify_core("-3.14", true), TokenKind::Number);
        assert_eq!(classify_core("https://example.com", true), TokenKind::Url);
        assert_eq!(classify_core("v1.2.3", true), TokenKind::Version);
        assert_eq!(classify_core("1.2.3", true), TokenKind::Version);
        assert_eq!(classify_core("src/main.rs", true), TokenKind::Path);
        assert_eq!(classify_core("Cargo.toml", true), TokenKind::Path);
    }
}
