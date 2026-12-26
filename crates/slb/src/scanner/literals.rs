//! Language-specific literal, template, verbatim, Ruby percent, and format-string scanners.

use super::line_chars::{
    Cursor, LineChars, NormalStep, SingleQuote, char_at, ends_with_unescaped_backslash, is_triple, quote_run_len,
    rest_starts_with,
};
use super::{ScanState, TemplateFrame};
use crate::regex_literals::{
    comment_starts_at, division_can_start, find_regex_end, regex_can_start, regex_end_overlaps_comment, uncertain_regex,
};
use crate::string_syntax::StringSyntax;

/// Deepest nesting of strings inside the interpolated expressions of other strings that is followed.
const MAX_NESTED_STRING_DEPTH: usize = 16;

/// Advance a C# raw string literal (`"""..."""`, `""""...""""`, etc.).
///
/// Backslashes are literal and only a run of at least `quotes` consecutive double quotes closes the literal.
pub(super) fn continue_csharp_raw_string(chars: LineChars<'_>, index: &mut usize, quotes: usize) -> ScanState {
    let run_len = quote_run_len(chars, *index, '"');
    if run_len >= quotes {
        *index += run_len;
        ScanState::Normal
    } else {
        *index += run_len.max(1);
        ScanState::InCSharpRawString(quotes)
    }
}

/// Advance a C# verbatim string (`@"..."`, `$@"..."`, or `@$"..."`).
///
/// Doubled quotes escape a literal quote, backslashes are literal,
/// and an unescaped `{` inside an interpolated verbatim string conservatively yields `ScanState::Uncertain`.
pub(super) fn continue_verbatim_string(chars: LineChars<'_>, index: &mut usize, interpolated: bool) -> ScanState {
    let Some(character) = char_at(chars, *index) else {
        return ScanState::InVerbatimString { interpolated };
    };
    if character == '"' {
        if char_at(chars, *index + 1) == Some('"') {
            *index += 2;
            ScanState::InVerbatimString { interpolated }
        } else {
            *index += 1;
            ScanState::Normal
        }
    } else if interpolated && character == '{' {
        if char_at(chars, *index + 1) == Some('{') {
            *index += 2;
            ScanState::InVerbatimString { interpolated }
        } else {
            *index = chars.len();
            ScanState::Uncertain
        }
    } else {
        *index += 1;
        ScanState::InVerbatimString { interpolated }
    }
}

/// Advance a Ruby percent literal, retaining its nesting depth and escaped delimiters.
pub(super) const fn continue_ruby_percent(
    character: char,
    index: &mut usize,
    open: char,
    close: char,
    depth: usize,
) -> ScanState {
    if character == '\\' {
        *index += 2;
        return ScanState::InRubyPercent(open, close, depth);
    }
    *index += 1;
    if character == close && depth == 1 {
        ScanState::Normal
    } else if character == close {
        ScanState::InRubyPercent(open, close, depth - 1)
    } else if character == open {
        ScanState::InRubyPercent(open, close, depth + 1)
    } else {
        ScanState::InRubyPercent(open, close, depth)
    }
}

/// Advance a nested JavaScript template, carrying unfinished interpolations across lines.
pub(super) fn continue_template(
    mut frames: Vec<TemplateFrame>,
    line: &str,
    chars: LineChars<'_>,
    cursor: &mut Cursor,
    syntax: &StringSyntax,
) -> ScanState {
    let index = cursor.index;
    let Some(character) = char_at(chars, index) else {
        return ScanState::InTemplateFrames(frames);
    };
    cursor.index += 1;
    match frames.last_mut() {
        Some(TemplateFrame::Text) => match character {
            '\\' => cursor.index += 1,
            '`' => {
                frames.pop();
            }
            '$' if char_at(chars, cursor.index) == Some('{') => {
                cursor.index += 1;
                frames.push(TemplateFrame::Expression(1));
            }
            _ => {}
        },
        Some(TemplateFrame::Expression(depth)) => match character {
            '{' => *depth += 1,
            '}' if *depth > 1 => *depth -= 1,
            '}' => {
                frames.pop();
            }
            '`' => frames.push(TemplateFrame::Text),
            '\'' | '"' => frames.push(TemplateFrame::Quote(character)),
            '/' if rest_starts_with(chars, index, "//") => cursor.index = chars.len(),
            '/' if rest_starts_with(chars, index, "/*") => {
                cursor.index += 1;
                frames.push(TemplateFrame::BlockComment);
            }
            '/' => {
                cursor.index = index;
                let step = scan_slash(line, chars, cursor, syntax);
                if cursor.uncertain || step != NormalStep::Continue(ScanState::Normal) {
                    cursor.index = chars.len();
                    return ScanState::Uncertain;
                }
            }
            _ => {}
        },
        Some(TemplateFrame::BlockComment) => {
            if rest_starts_with(chars, index, "*/") {
                cursor.index += 1;
                frames.pop();
            }
        }
        Some(TemplateFrame::Quote(quote)) => {
            if character == '\\' {
                cursor.index += 1;
            } else if character == *quote {
                frames.pop();
            }
        }
        None => return ScanState::Normal,
    }
    if frames.as_slice() == [TemplateFrame::Text] {
        ScanState::InTemplate
    } else {
        ScanState::InTemplateFrames(frames)
    }
}

/// Skip regex literals without mistaking division operators or ordinary paths for their contents.
pub(super) fn scan_slash(line: &str, chars: LineChars<'_>, cursor: &mut Cursor, syntax: &StringSyntax) -> NormalStep {
    let Some((byte, _)) = chars.get(cursor.index) else {
        return NormalStep::Continue(ScanState::Normal);
    };
    let prefix = line.get(..byte).unwrap_or_default();
    if division_can_start(prefix) {
        cursor.index += 1;
        if chars
            .get(cursor.index)
            .is_some_and(|(_, character)| character == '=' || character == '/' && syntax.line_marker != "//")
        {
            cursor.index += 1;
        }
        return NormalStep::Continue(ScanState::Normal);
    }
    let rest = line.get(byte..).unwrap_or_default();
    if let Some(end) = find_regex_end(chars, cursor.index + 1) {
        let end_byte = chars.get(end).map_or(line.len(), |(offset, _)| offset);
        let candidate = line.get(byte..end_byte).unwrap_or_default();
        if syntax.heredoc && candidate.contains("<<") {
            return uncertain_regex(rest, chars.len(), cursor, syntax);
        }
        if regex_can_start(prefix) {
            if prefix.trim_end().ends_with(char::is_alphanumeric)
                && regex_end_overlaps_comment(chars, end, candidate, syntax)
            {
                if comment_starts_at(chars, end, syntax) {
                    return uncertain_regex(rest, chars.len(), cursor, syntax);
                }
                cursor.index += 1;
                return NormalStep::Continue(ScanState::Normal);
            }
            cursor.index = end;
            return NormalStep::Continue(ScanState::Normal);
        }
        if candidate.contains(syntax.line_marker)
            || candidate.contains(['\\', '\'', '"', '`'])
            || syntax.block_comment.is_some_and(|(open, _)| candidate.contains(open))
        {
            return uncertain_regex(rest, chars.len(), cursor, syntax);
        }
    } else if rest.contains(['\\', '[', '\'', '"', '`'])
        || syntax.block_comment.is_some_and(|(open, _)| rest.contains(open))
    {
        return uncertain_regex(rest, chars.len(), cursor, syntax);
    }
    cursor.index += 1;
    NormalStep::Continue(ScanState::Normal)
}

/// Scan a string or character literal starting at the cursor.
pub(super) fn scan_quote(chars: LineChars<'_>, cursor: &mut Cursor, syntax: &StringSyntax, quote: char) -> NormalStep {
    let index = cursor.index;
    if syntax.dart_strings {
        return scan_dart_string(chars, cursor, quote);
    }
    if quote == '\'' && syntax.single_quote == SingleQuote::CharLiteral {
        cursor.index = skip_char_literal(chars, index);
        return NormalStep::Continue(ScanState::Normal);
    }
    if syntax.csharp_raw_strings && quote == '"' {
        let run_len = quote_run_len(chars, index, '"');
        if run_len >= 3 {
            cursor.index += run_len;
            return NormalStep::Continue(ScanState::InCSharpRawString(run_len));
        }
    }
    if syntax.triple_quotes && is_triple(chars, index, quote) {
        cursor.index += 3;
        return NormalStep::Continue(ScanState::InTripleQuote(quote));
    }
    if syntax.python_expressions
        && has_format_string_prefix(chars, index)
        && let Some(end) = find_format_string_end(chars, index + 1, quote, 0)
    {
        cursor.index = end;
        return NormalStep::Continue(ScanState::Normal);
    }
    let escapes = if quote == '"' {
        syntax.backslash_escapes
    } else {
        syntax.single_quote_escapes
    };
    match find_string_end(chars, index + 1, quote, escapes, syntax.doubled_quote_escape) {
        Some(end) => {
            cursor.index = end;
            NormalStep::Continue(ScanState::Normal)
        }
        None if syntax.multiline_strings && (quote == '"' || syntax.single_quote == SingleQuote::String) => {
            cursor.index = chars.len();
            NormalStep::Continue(ScanState::InString(quote))
        }
        None if escapes && ends_with_unescaped_backslash(chars) => {
            cursor.index = chars.len();
            NormalStep::Continue(ScanState::InString(quote))
        }
        None => NormalStep::Uncertain,
    }
}

/// Whether the YAML quote at byte offset `byte` opens a quoted scalar.
///
/// A quote inside a plain value, such as the apostrophe in `title: Don't panic`, is ordinary text.
/// A comma separates values only in a flow collection.
/// One that was opened on an earlier line is not known here,
/// so without an open bracket on the line the quote also has to close on it.
pub(super) fn yaml_quote_opens_scalar(line: &str, byte: usize, quote: char) -> bool {
    let before = line.get(..byte).unwrap_or_default();
    let closes_on_line = line.get(byte + 1..).is_some_and(|rest| rest.contains(quote));
    yaml_scalar_can_start(before, closes_on_line)
}

/// Whether the single quote at `index` follows a prefix that makes backslash escape quotes in the string.
///
/// A letter prefix such as the SQL `E` only counts at the start of a word, so `name'...'` stays a plain string.
pub(super) fn opens_escaped_single_quote(chars: LineChars<'_>, index: usize, syntax: &StringSyntax) -> bool {
    let Some(prefix_index) = index.checked_sub(1) else {
        return false;
    };
    let Some(prefix) = char_at(chars, prefix_index) else {
        return false;
    };
    if !syntax.escaped_single_quote_prefixes.contains(&prefix) {
        return false;
    }
    !prefix.is_alphabetic()
        || prefix_index
            .checked_sub(1)
            .and_then(|before| char_at(chars, before))
            .is_none_or(|before| !(before.is_alphanumeric() || before == '_'))
}

/// Scan a single quoted string where backslash escapes quotes, starting at the opening quote.
pub(super) fn scan_escaped_single_quote(chars: LineChars<'_>, cursor: &mut Cursor) -> NormalStep {
    if let Some(end) = find_string_end(chars, cursor.index + 1, '\'', true, false) {
        cursor.index = end;
        return NormalStep::Continue(ScanState::Normal);
    }
    cursor.index = chars.len();
    NormalStep::Continue(ScanState::InEscapedString)
}

/// Try to open a language-specific multiline string literal at `cursor.index`.
pub(super) fn try_open_special_string(
    chars: LineChars<'_>,
    cursor: &mut Cursor,
    syntax: &StringSyntax,
    character: char,
) -> Option<ScanState> {
    let index = cursor.index;
    if syntax.cpp_raw_strings
        && character == 'R'
        && let Some((after_open, closing)) = match_cpp_raw_string_start(chars, index)
    {
        cursor.index = after_open;
        return Some(ScanState::InDelimitedString(closing));
    }
    if syntax.csharp_verbatim_strings
        && let Some((after_open, interpolated)) = match_csharp_verbatim_start(chars, index)
    {
        cursor.index = after_open;
        return Some(ScanState::InVerbatimString { interpolated });
    }
    if syntax.dollar_quotes
        && character == '$'
        && let Some((after_open, closing)) = match_dollar_quote_start(chars, index)
    {
        cursor.index = after_open;
        return Some(ScanState::InDelimitedString(closing));
    }
    if syntax.bracket_strings
        && character == '['
        && let Some((after_open, closing)) = match_bracket_string_start(chars, index)
    {
        cursor.index = after_open;
        return Some(ScanState::InDelimitedString(closing));
    }
    if syntax.ruby_literals && character == '%' {
        return open_ruby_percent(chars, cursor);
    }
    None
}

/// Whether the `r` at `index` starts a Rust raw string such as `r"` or `br#"`.
pub(super) fn is_raw_string_start(chars: LineChars<'_>, index: usize) -> bool {
    let mut offset = 1;
    while char_at(chars, index + offset) == Some('#') {
        offset += 1;
    }
    if char_at(chars, index + offset) != Some('"') {
        return false;
    }
    let is_identifier_char = |character: char| character.is_alphanumeric() || character == '_';
    match index.checked_sub(1).and_then(|position| char_at(chars, position)) {
        None => true,
        Some('b' | 'c') => index
            .checked_sub(2)
            .and_then(|position| char_at(chars, position))
            .is_none_or(|before| !is_identifier_char(before)),
        Some(previous) => !is_identifier_char(previous),
    }
}

/// Whether a YAML scalar can start after the text `before` it on the same line.
fn yaml_scalar_can_start(before: &str, closes_on_line: bool) -> bool {
    let trimmed = before.trim_end();
    let is_separated = trimmed.len() < before.len();
    let mut characters = trimmed.chars();
    let Some(last) = characters.next_back() else {
        return true;
    };
    let rest = characters.as_str();
    match last {
        '[' | '{' => yaml_scalar_can_start(rest, closes_on_line),
        ',' => closes_on_line || rest.contains(['[', '{']),
        // The colon after a quoted key in a flow collection needs no space.
        ':' => is_separated || rest.ends_with(['"', '\'']),
        '-' | '?'
            if rest
                .chars()
                .all(|character| character.is_whitespace() || "-?".contains(character)) =>
        {
            is_separated
        }
        _ => {
            // A tag or an anchor stands between the start of the value and its text.
            let property_start = trimmed.rfind(char::is_whitespace).map_or(0, |position| position + 1);
            let (value_start, property) = trimmed.split_at_checked(property_start).unwrap_or(("", trimmed));
            is_separated && property.starts_with(['!', '&']) && yaml_scalar_can_start(value_start, closes_on_line)
        }
    }
}

/// Recognize a Ruby percent literal and its matching delimiter.
///
/// The typed forms such as `%q`, `%Q`, `%w`, `%i`, `%x`, and `%r` are always literals.
/// A bare `%(...)` is a literal only where a value is expected,
/// since after a value it is the modulo operator, as in `total %(count)`.
fn open_ruby_percent(chars: LineChars<'_>, cursor: &mut Cursor) -> Option<ScanState> {
    /// Letters that select a percent literal type.
    const TYPE_LETTERS: [char; 9] = ['q', 'Q', 'w', 'W', 'i', 'I', 'x', 's', 'r'];

    let index = cursor.index;
    let next = char_at(chars, index + 1)?;
    let (open_index, open) = if TYPE_LETTERS.contains(&next) {
        (index + 2, char_at(chars, index + 2)?)
    } else if ruby_value_expected_before(chars, index) {
        (index + 1, next)
    } else {
        return None;
    };
    if !open.is_ascii_punctuation() {
        return None;
    }
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        _ => open,
    };
    cursor.index = open_index + 1;
    Some(ScanState::InRubyPercent(open, close, 1))
}

/// Whether the code before `index` ends where Ruby expects a value, so a bare `%` starts a literal.
fn ruby_value_expected_before(chars: LineChars<'_>, index: usize) -> bool {
    let mut position = index;
    while let Some(previous) = position.checked_sub(1) {
        match char_at(chars, previous) {
            Some(character) if character.is_whitespace() => position = previous,
            Some(character) => return "=([{,;:!&|?+-*/<>~".contains(character),
            None => return true,
        }
    }
    true
}

/// Scan a Dart string starting at its opening quote.
///
/// A raw string has no escapes and no interpolation, and a triple quoted string may span lines.
fn scan_dart_string(chars: LineChars<'_>, cursor: &mut Cursor, quote: char) -> NormalStep {
    let index = cursor.index;
    let is_raw = has_dart_raw_prefix(chars, index);
    if is_triple(chars, index, quote) {
        cursor.index += 3;
        return NormalStep::Continue(if is_raw {
            ScanState::InDelimitedString(String::from_iter([quote; 3]))
        } else {
            ScanState::InTripleQuote(quote)
        });
    }
    let end = if is_raw {
        find_string_end(chars, index + 1, quote, false, false)
    } else {
        find_dart_string_end(chars, index + 1, quote, 0)
    };
    end.map_or(NormalStep::Uncertain, |end| {
        cursor.index = end;
        NormalStep::Continue(ScanState::Normal)
    })
}

/// Whether the quote at `index` follows the `r` of a Dart raw string, which has to be a word of its own.
fn has_dart_raw_prefix(chars: LineChars<'_>, index: usize) -> bool {
    let before = |offset: usize| index.checked_sub(offset).and_then(|position| char_at(chars, position));
    before(1) == Some('r')
        && before(2).is_none_or(|character| !(character.is_alphanumeric() || character == '_' || character == '$'))
}

/// Index one past the closing quote of a single line Dart string whose text starts at `start`.
///
/// An interpolation may hold strings with any quote, including the closing one.
/// Returns `None` when the string does not close on the line or nests too deeply.
fn find_dart_string_end(chars: LineChars<'_>, start: usize, quote: char, depth: usize) -> Option<usize> {
    let mut index = start;
    while let Some(character) = char_at(chars, index) {
        match character {
            '\\' => index += 2,
            '$' if char_at(chars, index + 1) == Some('{') => {
                index = find_dart_interpolation_end(chars, index + 2, depth)?;
            }
            _ if character == quote => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// Index one past the brace that closes a Dart interpolation whose code starts at `start`.
fn find_dart_interpolation_end(chars: LineChars<'_>, start: usize, depth: usize) -> Option<usize> {
    if depth >= MAX_NESTED_STRING_DEPTH {
        return None;
    }
    let mut index = start;
    let mut open_braces: usize = 0;
    while let Some(character) = char_at(chars, index) {
        match character {
            '"' | '\'' if has_dart_raw_prefix(chars, index) => {
                index = find_string_end(chars, index + 1, character, false, false)?;
            }
            '"' | '\'' => index = find_dart_string_end(chars, index + 1, character, depth + 1)?,
            '}' if open_braces == 0 => return Some(index + 1),
            _ => {
                match character {
                    '{' => open_braces += 1,
                    '}' => open_braces -= 1,
                    _ => {}
                }
                index += 1;
            }
        }
    }
    None
}

/// Whether the quote at `index` opens a Python format string, an f-string or a template string.
///
/// The prefix is up to two letters such as `f`, `rf`, or `Fr` right before the quote,
/// and has to start a word, so a name like `elf` before a quote is not a prefix.
fn has_format_string_prefix(chars: LineChars<'_>, index: usize) -> bool {
    let mut start = index;
    while index - start < 2
        && let Some(previous) = start.checked_sub(1)
        && char_at(chars, previous).is_some_and(|character| "fFrRbBuUtT".contains(character))
    {
        start = previous;
    }
    let prefix_has_format =
        (start..index).any(|position| char_at(chars, position).is_some_and(|character| "fFtT".contains(character)));
    let starts_word = start
        .checked_sub(1)
        .and_then(|before| char_at(chars, before))
        .is_none_or(|before| !(before.is_alphanumeric() || before == '_'));
    prefix_has_format && starts_word
}

/// Index one past the closing quote of a single line format string whose text starts at `start`.
///
/// Replacement fields in braces may hold strings with any quote, including the closing one since Python 3.12,
/// and doubled braces are literal text.
/// Returns `None` when the string does not close on the line or nests too deeply.
fn find_format_string_end(chars: LineChars<'_>, start: usize, quote: char, depth: usize) -> Option<usize> {
    let mut index = start;
    while let Some((_, character)) = chars.get(index) {
        match character {
            '\\' => index += 2,
            '{' if char_at(chars, index + 1) == Some('{') => index += 2,
            '{' => index = find_replacement_field_end(chars, index + 1, depth)?,
            _ if character == quote => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// Index one past the brace that closes a format string replacement field whose code starts at `start`.
fn find_replacement_field_end(chars: LineChars<'_>, start: usize, depth: usize) -> Option<usize> {
    if depth >= MAX_NESTED_STRING_DEPTH {
        return None;
    }
    let mut index = start;
    let mut open_brackets: usize = 0;
    while let Some((_, character)) = chars.get(index) {
        match character {
            '"' | '\'' => {
                index = if has_format_string_prefix(chars, index) {
                    find_format_string_end(chars, index + 1, character, depth + 1)?
                } else {
                    find_string_end(chars, index + 1, character, true, false)?
                };
            }
            '{' | '(' | '[' => {
                open_brackets += 1;
                index += 1;
            }
            '}' if open_brackets == 0 => return Some(index + 1),
            '}' | ')' | ']' => {
                open_brackets = open_brackets.saturating_sub(1);
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// Match a C# verbatim string opener (`@"`, `$@"`, or `@$"`) at `index`,
/// returning `(index_after_quote, interpolated)`.
fn match_csharp_verbatim_start(chars: LineChars<'_>, index: usize) -> Option<(usize, bool)> {
    let first = char_at(chars, index)?;
    let second = char_at(chars, index + 1)?;
    match (first, second) {
        ('@', '"') => Some((index + 2, false)),
        ('$', '@') | ('@', '$') if char_at(chars, index + 2) == Some('"') => Some((index + 3, true)),
        _ => None,
    }
}

/// Match a C++11 raw string opener `R"delim(` at `index` and return `(index_after_open, ")delim\"")`.
fn match_cpp_raw_string_start(chars: LineChars<'_>, index: usize) -> Option<(usize, String)> {
    if char_at(chars, index) != Some('R') || char_at(chars, index + 1) != Some('"') {
        return None;
    }
    let prefix_start = match index.checked_sub(1).and_then(|previous| char_at(chars, previous)) {
        Some('8') if index >= 2 && char_at(chars, index - 2) == Some('u') => index - 2,
        Some('u' | 'U' | 'L') => index - 1,
        _ => index,
    };
    if let Some(previous) = prefix_start
        .checked_sub(1)
        .and_then(|position| char_at(chars, position))
        && (previous.is_alphanumeric() || previous == '_')
    {
        return None;
    }
    let mut delimiter = String::new();
    let mut pos = index + 2;
    while pos < chars.len() && delimiter.len() <= 16 {
        let character = char_at(chars, pos)?;
        if character == '(' {
            return Some((pos + 1, format!("){delimiter}\"")));
        }
        if character.is_whitespace() || character == ')' || character == '\\' {
            return None;
        }
        delimiter.push(character);
        pos += 1;
    }
    None
}

/// Match a SQL dollar-quoted string opener `$$` or `$tag$` at `index`.
fn match_dollar_quote_start(chars: LineChars<'_>, index: usize) -> Option<(usize, String)> {
    if char_at(chars, index) != Some('$') {
        return None;
    }
    let mut tag = String::from("$");
    let mut pos = index + 1;
    while pos < chars.len() {
        let character = char_at(chars, pos)?;
        if character == '$' {
            tag.push('$');
            return Some((pos + 1, tag));
        }
        if pos == index + 1 {
            if !character.is_alphabetic() && character != '_' {
                return None;
            }
        } else if !character.is_alphanumeric() && character != '_' {
            return None;
        }
        tag.push(character);
        pos += 1;
    }
    None
}

/// Match a Lua/CMake long bracket opener `[[`, `[=[`, `[==[`, etc. at `index`.
fn match_bracket_string_start(chars: LineChars<'_>, index: usize) -> Option<(usize, String)> {
    if char_at(chars, index) != Some('[') {
        return None;
    }
    let mut equals = 0usize;
    let mut pos = index + 1;
    while char_at(chars, pos) == Some('=') {
        equals += 1;
        pos += 1;
    }
    if char_at(chars, pos) == Some('[') {
        let closing = format!("]{}]", "=".repeat(equals));
        Some((pos + 1, closing))
    } else {
        None
    }
}

/// Index one past the closing quote of a string starting after `start`, or `None` when unterminated.
fn find_string_end(
    chars: LineChars<'_>,
    start: usize,
    quote: char,
    backslash_escapes: bool,
    doubled_quote_escape: bool,
) -> Option<usize> {
    let mut index = start;
    while let Some((_, character)) = chars.get(index) {
        if character == '\\' && backslash_escapes {
            index += 2;
            continue;
        }
        if character == quote {
            if doubled_quote_escape && chars.get(index + 1).is_some_and(|(_, next)| next == quote) {
                index += 2;
                continue;
            }
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

/// Index after a character literal starting at `start`, or `start + 1` for a lifetime.
fn skip_char_literal(chars: LineChars<'_>, start: usize) -> usize {
    if char_at(chars, start + 1) == Some('\\') {
        let mut index = start + 3;
        while index < chars.len() && index < start + 12 {
            if char_at(chars, index) == Some('\'') {
                return index + 1;
            }
            index += 1;
        }
        return start + 1;
    }
    if char_at(chars, start + 2) == Some('\'') {
        return start + 3;
    }
    start + 1
}

#[cfg(test)]
mod test_scanner_mutation_gaps {
    use super::super::scan_line;
    use super::*;
    use crate::file_kind::FileKind;
    use crate::string_syntax::string_syntax;

    #[test]
    fn dart_strings_end_at_their_own_quote() {
        let syntax = string_syntax(FileKind::Dart).unwrap();
        for code in [
            "var a = '''x''';",
            "var a = '$name { // text';",
            r"var a = '\' // text';",
            r"var a = r'\';",
            r"var a = b_r'\' // text';",
            "var a = '${join('}')} // text';",
            r"var a = '${join(r'\')} // text';",
            r"var a = '${join('\'}')} // text';",
            "var a = '${{1: {2: 3}}.length} // text';",
            "var a = '${{'k': 1}['// text']}';",
        ] {
            let line = format!("{code} // comment");
            let scan = scan_line(&line, ScanState::Normal, &syntax);
            assert_eq!(scan.state, ScanState::Normal, "{code}");
            assert_eq!(scan.comment_start, line.rfind("//"), "{code}");
        }

        // Interpolations nested deeper than the limit are not followed, so the rest of the line stays unread.
        let finds_comment = |depth: usize| {
            let line = format!("var a = {}{}; // comment", "'${".repeat(depth), "}'".repeat(depth));
            scan_line(&line, ScanState::Normal, &syntax).comment_start.is_some()
        };
        assert!(finds_comment(MAX_NESTED_STRING_DEPTH));
        assert!(!finds_comment(MAX_NESTED_STRING_DEPTH + 1));
    }

    #[test]
    fn csharp_verbatim_strings_handle_doubled_quotes_and_interpolation() {
        let syntax = string_syntax(FileKind::CSharp).unwrap();
        // Multiline verbatim string with doubled quote and comment-like text inside.
        let line1 = scan_line(
            "var text = @\"hello \"\"world\"\" // not comment",
            ScanState::Normal,
            &syntax,
        );
        assert_eq!(line1.state, ScanState::InVerbatimString { interpolated: false });
        assert_eq!(line1.comment_start, None);
        let line2 = scan_line("still \"\"quoted\"\" here\"; // real comment", line1.state, &syntax);
        assert_eq!(line2.state, ScanState::Normal);
        assert!(line2.comment_start.is_some());

        // Interpolated verbatim string handles escaped `{{` and marks single `{` as uncertain.
        let interp_open = scan_line(
            "var s = $@\"literal {{braces}} // still text",
            ScanState::Normal,
            &syntax,
        );
        assert_eq!(interp_open.state, ScanState::InVerbatimString { interpolated: true });
        let interp_cont = scan_line("more {{escaped}} text\"; // comment", interp_open.state, &syntax);
        assert_eq!(interp_cont.state, ScanState::Normal);
        assert!(interp_cont.comment_start.is_some());

        let interp_uncertain = scan_line("var u = @$\"value {name}\"; // comment", ScanState::Normal, &syntax);
        assert_eq!(interp_uncertain.state, ScanState::Uncertain);

        // Non-quote after `$@` does not open a verbatim string.
        let mut buffer = Vec::new();
        let chars = LineChars::new("var x = $@foo; // comment", &mut buffer);
        assert_eq!(match_csharp_verbatim_start(chars, 8), None);
    }

    #[test]
    fn ruby_percent_literals_distinguish_delimiters_and_modulo() {
        let syntax = string_syntax(FileKind::Ruby).unwrap();
        for (source, expected_comment) in [
            ("text = %q(hello \\) # not comment) # real", true),
            ("items = %w[one [two] # not] # real", true),
            ("html = %Q<tag <inner> # not> # real", true),
            ("bare = %(hello # not) # real", true),
            ("value = total %(count) # real", true),
        ] {
            let result = scan_line(source, ScanState::Normal, &syntax);
            assert_eq!(result.state, ScanState::Normal, "{source}");
            assert_eq!(result.comment_start.is_some(), expected_comment, "{source}");
        }

        // Bare `%(...)` after an identifier is modulo, not a percent literal.
        let modulo = scan_line("total %(count) # comment", ScanState::Normal, &syntax);
        assert_eq!(modulo.state, ScanState::Normal);
        assert!(modulo.comment_start.is_some());
        let modulo_unclosed = scan_line("total %(count # comment", ScanState::Normal, &syntax);
        assert_eq!(modulo_unclosed.state, ScanState::Normal);
        assert!(modulo_unclosed.comment_start.is_some());
    }

    #[test]
    fn line_continuation_backslash_and_escaped_single_quote_strings() {
        let mut buffer = Vec::new();
        assert!(!ends_with_unescaped_backslash(LineChars::new("plain", &mut buffer)));
        assert!(ends_with_unescaped_backslash(LineChars::new("line\\", &mut buffer)));
        assert!(!ends_with_unescaped_backslash(LineChars::new("line\\\\", &mut buffer)));
        assert!(ends_with_unescaped_backslash(LineChars::new("line\\\\\\", &mut buffer)));

        // C line-continuation string continues into InString('"') when ending with unescaped backslash.
        let c_syntax = string_syntax(FileKind::CLike).unwrap();
        let continued = scan_line("const char *s = \"hello \\", ScanState::Normal, &c_syntax);
        assert_eq!(continued.state, ScanState::InString('"'));
        let closed = scan_line("world\"; // comment", continued.state, &c_syntax);
        assert_eq!(closed.state, ScanState::Normal);
        assert!(closed.comment_start.is_some());

        // Without trailing backslash, an unclosed C string is uncertain instead of InString.
        let unclosed = scan_line("const char *s = \"hello", ScanState::Normal, &c_syntax);
        assert!(unclosed.uncertain);

        // Shell `$'...'` multiline escaped single-quote string.
        let sh_syntax = string_syntax(FileKind::Shell).unwrap();
        let sh_open = scan_line("msg=$'hello \\'world # not comment", ScanState::Normal, &sh_syntax);
        assert_eq!(sh_open.state, ScanState::InEscapedString);
        let sh_close = scan_line("still \\'inside\\' end' # real", sh_open.state, &sh_syntax);
        assert_eq!(sh_close.state, ScanState::Normal);
        assert!(sh_close.comment_start.is_some());

        // Shell `<<<` herestring does not open a heredoc.
        let herestring = scan_line("cat <<< \"word\" # real comment", ScanState::Normal, &sh_syntax);
        assert_eq!(herestring.state, ScanState::Normal);
        assert!(herestring.comment_start.is_some());
    }

    #[test]
    fn python_format_strings_handle_escapes_braces_brackets_and_nested_quotes() {
        let py_syntax = string_syntax(FileKind::Python).unwrap();
        for source in [
            r#"x = f"escaped \" quote {{literal}} # not" # real"#,
            r#"x = f"nested {data['#key']} and {(1 + 2)} and {[3]}" # real"#,
            r#"x = rf"inner {f'deep # {value}'} tail" # real"#,
            r#"x = f"dict {{'a': 1}} {items[0]} # not" # real"#,
            r#"x = f"brace in quote {'}\" # not'} and dict {{1: 2}} and { {'k': 1} } \" # not" # real"#,
        ] {
            let result = scan_line(source, ScanState::Normal, &py_syntax);
            assert_eq!(result.state, ScanState::Normal, "{source}");
            assert!(result.comment_start.is_some(), "{source}");
            assert!(
                source
                    .get(result.comment_start.unwrap()..)
                    .is_some_and(|rest| rest.starts_with("# real")),
                "{source} -> {:?}",
                result.comment_start
            );
        }

        // Prefix checks reject identifiers ending in `f` and accept `rf` / `Fr`.
        let mut buffer = Vec::new();
        assert!(!has_format_string_prefix(LineChars::new("elf\"x\"", &mut buffer), 3));
        assert!(!has_format_string_prefix(LineChars::new("b\"x\"", &mut buffer), 1));
        assert!(has_format_string_prefix(LineChars::new("rf\"x\"", &mut buffer), 2));
        assert!(has_format_string_prefix(LineChars::new("x = Fr\"x\"", &mut buffer), 6));
    }

    #[test]
    fn javascript_template_frames_handle_nested_braces_comments_quotes_and_regex() {
        let js_syntax = string_syntax(FileKind::JavaScript).unwrap();
        // Multiline template with escaped backtick, nested expression braces, quotes, and block comment.
        let open = scan_line(
            "const s = `escaped \\` ${foo({ a: \"}\", b: '\\'' /* } */",
            ScanState::Normal,
            &js_syntax,
        );
        assert!(matches!(open.state, ScanState::InTemplateFrames(_)));
        let mid = scan_line(
            "still in block */ + /}/g.source // } line comment",
            open.state,
            &js_syntax,
        );
        assert!(matches!(mid.state, ScanState::InTemplateFrames(_)));
        let close = scan_line("})} end`; // real comment", mid.state, &js_syntax);
        assert_eq!(close.state, ScanState::Normal);
        assert!(close.comment_start.is_some());

        // Single-line template with nested template inside interpolation.
        let nested = scan_line(
            "const t = `a ${`inner \\` ${1}`} b`; // real",
            ScanState::Normal,
            &js_syntax,
        );
        assert_eq!(nested.state, ScanState::Normal);
        assert!(nested.comment_start.is_some());
    }

    #[test]
    fn cpp_raw_sql_dollar_lua_bracket_and_rust_raw_literal_openers() {
        let mut buffer = Vec::new();

        // C++ raw string openers with encoding prefixes and delimiter validation.
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("u8R\"tag(body)tag\"", &mut buffer), 2),
            Some((8, ")tag\"".to_string()))
        );
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("LR\"(body)\"", &mut buffer), 1),
            Some((4, ")\"".to_string()))
        );
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("fooR\"(body)\"", &mut buffer), 3),
            None
        );
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("R\"bad space(x)\"", &mut buffer), 0),
            None
        );
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("R\"bad)paren(x)\"", &mut buffer), 0),
            None
        );
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("R\"bad\\slash(x)\"", &mut buffer), 0),
            None
        );
        assert_eq!(
            match_cpp_raw_string_start(LineChars::new("R\"seventeen_chars_x(x)\"", &mut buffer), 0),
            None
        );

        // SQL dollar-quoted strings.
        assert_eq!(
            match_dollar_quote_start(LineChars::new("SELECT $$body$$", &mut buffer), 7),
            Some((9, "$$".to_string()))
        );
        assert_eq!(
            match_dollar_quote_start(LineChars::new("SELECT $tag_1$body$tag_1$", &mut buffer), 7),
            Some((14, "$tag_1$".to_string()))
        );
        assert_eq!(
            match_dollar_quote_start(LineChars::new("SELECT $1bad$", &mut buffer), 7),
            None
        );
        assert_eq!(
            match_dollar_quote_start(LineChars::new("SELECT $bad-tag$", &mut buffer), 7),
            None
        );

        // Lua long bracket strings.
        assert_eq!(
            match_bracket_string_start(LineChars::new("x = [[hello]]", &mut buffer), 4),
            Some((6, "]]".to_string()))
        );
        assert_eq!(
            match_bracket_string_start(LineChars::new("x = [==[hello]==]", &mut buffer), 4),
            Some((8, "]==]".to_string()))
        );
        assert_eq!(
            match_bracket_string_start(LineChars::new("x = [==x", &mut buffer), 4),
            None
        );

        // Rust char literals and raw string openers.
        assert_eq!(skip_char_literal(LineChars::new("'a'", &mut buffer), 0), 3);
        assert_eq!(skip_char_literal(LineChars::new(r"'\''", &mut buffer), 0), 4);
        assert_eq!(skip_char_literal(LineChars::new(r"'\u{1F600}'", &mut buffer), 0), 11);
        assert_eq!(skip_char_literal(LineChars::new("'lifetime", &mut buffer), 0), 1);

        assert!(is_raw_string_start(LineChars::new("r\"a\"", &mut buffer), 0));
        assert!(is_raw_string_start(LineChars::new("r##\"a\"##", &mut buffer), 0));
        assert!(is_raw_string_start(LineChars::new("br#\"a\"#", &mut buffer), 1));
        assert!(is_raw_string_start(LineChars::new("cr#\"a\"#", &mut buffer), 1));
        assert!(!is_raw_string_start(LineChars::new("foo_r#\"a\"#", &mut buffer), 4));
        assert!(!is_raw_string_start(LineChars::new("bar#\"a\"#", &mut buffer), 2));
        assert!(!is_raw_string_start(LineChars::new("r#x", &mut buffer), 0));
    }
}
