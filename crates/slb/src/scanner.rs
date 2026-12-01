//! String aware scanner for the semantic line breaks formatter.
//!
//! Walks a line character by character while tracking whether the cursor sits in code,
//! in a string, in a character literal, or in a block comment,
//! and carries that state to the next line so multi line strings and comments are followed.
//! Reports where a comment starts on a line, or that the line cannot be interpreted with certainty.

use std::collections::VecDeque;
use std::sync::LazyLock;

use regex::Regex;

pub use super::literal_syntax::Heredoc;
use super::regex_literals::{
    comment_starts_at, division_can_start, find_regex_end, regex_can_start, regex_end_overlaps_comment, uncertain_regex,
};
use super::string_syntax::StringSyntax;
use cli_tools_common::leading_whitespace;
use cli_tools_common::simd::ByteSet;

/// Bytes that can change the state inside a double quoted string.
const DOUBLE_QUOTED_SET: ByteSet = ByteSet::new(b"\"\\");

/// Bytes that can change the state inside a single quoted string.
const SINGLE_QUOTED_SET: ByteSet = ByteSet::new(b"'\\");

/// Bytes that can change the state inside a backtick quoted string.
const BACKTICK_QUOTED_SET: ByteSet = ByteSet::new(b"`\\");

/// Bytes that can change the state inside a Rust raw string or plain C# verbatim string.
const RAW_STRING_SET: ByteSet = ByteSet::new(b"\"");

/// Bytes that can change the state inside an interpolated C# verbatim string (`$@"..."` or `@$"..."`).
const VERBATIM_INTERPOLATED_SET: ByteSet = ByteSet::new(b"\"{");

/// Bytes that can change the state inside a JavaScript template literal.
const TEMPLATE_SET: ByteSet = ByteSet::new(b"\\`$");

/// Bytes that can change the state inside a Go raw string.
const BACKTICK_RAW_SET: ByteSet = ByteSet::new(b"`");

/// Matches a YAML block scalar header, including tag and anchor properties.
static RE_BLOCK_SCALAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|:|(?:^|:\s*)\s*-)\s*(?:(?:!<[^>]+>|[!&][^\s]+)\s+)*[|>](?:[-+]?[1-9]?|[1-9][-+]?)\s*$")
        .expect("Invalid block scalar regex")
});

/// Result of scanning one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResult {
    /// State after the line.
    pub state: ScanState,
    /// Byte offset of a line comment marker following code, when found with certainty.
    pub comment_start: Option<usize>,
    /// Whether the scanner gave up on the line.
    pub uncertain: bool,
}

/// Scanner position within a line.
#[derive(Debug, Default)]
pub(super) struct Cursor {
    /// Index into the character vector.
    pub(super) index: usize,
    /// Whether an ambiguous construct prevents safe comment relocation.
    pub(super) uncertain: bool,
    /// Heredocs to enter after this line.
    pub(super) pending_heredocs: VecDeque<Heredoc>,
}

/// How single quotes behave in a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SingleQuote {
    /// Single quotes delimit strings.
    String,
    /// Single quotes delimit character literals, or lifetimes when unclosed.
    CharLiteral,
}

/// How backticks behave in a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Backtick {
    /// Backticks have no string meaning.
    None,
    /// Backticks delimit raw strings that may span lines.
    RawString,
    /// Backticks delimit template literals that may span lines.
    Template,
}

/// Scanner state carried from one line to the next.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ScanState {
    /// Regular code.
    #[default]
    Normal,
    /// Inside a block comment with the given nesting depth.
    InBlockComment(usize),
    /// Inside a string that may span lines, delimited by the given quote.
    InString(char),
    /// Inside a single quoted string where backslash escapes quotes, such as the shell `$'...'`.
    InEscapedString,
    /// Inside a triple quoted string delimited by the given quote character.
    InTripleQuote(char),
    /// Inside a Rust raw string closed by a quote followed by the given number of hashes.
    InRawString(usize),
    /// Inside a C# verbatim string (`@"..."`, `$@"..."`, or `@$"..."`).
    InVerbatimString {
        /// Whether `{` opens an interpolation expression.
        interpolated: bool,
    },
    /// Inside a multi-line string closed by an exact delimiter (C++ raw strings, SQL dollar quotes, Lua/CMake brackets).
    InDelimitedString(String),
    /// Inside a JavaScript template literal.
    InTemplate,
    /// Inside nested JavaScript template text or interpolation frames.
    InTemplateFrames(Vec<TemplateFrame>),
    /// Inside a Ruby percent literal, with its delimiter and nesting depth.
    InRubyPercent(char, char, usize),
    /// Inside a Go raw string.
    InBacktickRaw,
    /// Inside one or more heredocs, in the order their delimiters appeared.
    InHeredoc(VecDeque<Heredoc>),
    /// Inside a YAML block scalar with lines indented more than the given width.
    InBlockScalar(usize),
    /// An ambiguous slash may hide a multiline construct, so the remaining source is protected.
    Uncertain,
}

/// A JavaScript template text or interpolation frame that can span lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateFrame {
    /// Literal template text.
    Text,
    /// Interpolation code with the number of unmatched braces.
    Expression(usize),
    /// A block comment inside interpolation code.
    BlockComment,
    /// A line-continued quoted string inside interpolation code.
    Quote(char),
}

/// Outcome of scanning one character in the normal state.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NormalStep {
    /// Continue scanning in the given state.
    Continue(ScanState),
    /// A line comment marker following code was found at the byte offset.
    Comment(usize),
    /// The line cannot be interpreted safely.
    Uncertain,
}

/// The characters of one line, indexed by character position.
///
/// An ASCII line is its own index, since every character is one byte.
/// Only a line with multibyte characters is decoded into a table of byte offsets and characters.
#[derive(Debug, Clone, Copy)]
pub(super) enum LineChars<'a> {
    /// A line of ASCII bytes, where the character index is the byte offset.
    Ascii(&'a [u8]),
    /// The byte offset and character of every character of a line with multibyte characters.
    Decoded(&'a [(usize, char)]),
}

impl<'a> LineChars<'a> {
    /// View the line, decoding it into the buffer only when it has multibyte characters.
    pub(super) fn new(line: &'a str, buffer: &'a mut Vec<(usize, char)>) -> Self {
        if line.is_ascii() {
            Self::Ascii(line.as_bytes())
        } else {
            buffer.clear();
            buffer.extend(line.char_indices());
            Self::Decoded(buffer.as_slice())
        }
    }

    /// The byte offset and character at the character index.
    #[inline]
    pub(super) fn get(self, index: usize) -> Option<(usize, char)> {
        match self {
            Self::Ascii(bytes) => bytes.get(index).map(|&byte| (index, char::from(byte))),
            Self::Decoded(chars) => chars.get(index).copied(),
        }
    }

    /// Number of characters in the line.
    #[inline]
    pub(super) const fn len(self) -> usize {
        match self {
            Self::Ascii(bytes) => bytes.len(),
            Self::Decoded(chars) => chars.len(),
        }
    }

    /// Index of the first character at or after `from` that starts at or after the byte offset.
    fn index_at_byte(self, from: usize, byte_offset: usize) -> usize {
        match self {
            Self::Ascii(_) => byte_offset.max(from),
            Self::Decoded(chars) => {
                from + chars
                    .get(from..)
                    .unwrap_or_default()
                    .partition_point(|&(byte, _)| byte < byte_offset)
            }
        }
    }
}

/// Scan one line of code for a comment marker that follows code.
#[must_use]
pub fn scan_line(line: &str, state: ScanState, syntax: &StringSyntax) -> ScanResult {
    let mut characters = Vec::new();
    scan_line_buffered(line, state, syntax, &mut characters, &mut 0)
}

/// Scan one line, reusing the given character buffer.
///
/// The buffer holds the character indices of the line.
/// Reusing it across the lines of a file avoids one allocation per line.
pub(super) fn scan_line_buffered(
    line: &str,
    state: ScanState,
    syntax: &StringSyntax,
    characters: &mut Vec<(usize, char)>,
    expression_depth: &mut usize,
) -> ScanResult {
    let mut state = state;
    if let Some(result) = line_level_state(line, &mut state) {
        return result;
    }
    if state == ScanState::Normal && !cli_tools_common::simd::contains_byte_in(line.as_bytes(), &syntax.trigger_set) {
        return ScanResult {
            state: normal_line_end_state(line, syntax),
            comment_start: None,
            uncertain: false,
        };
    }
    scan_characters(line, state, syntax, characters, true, expression_depth)
}

/// Whether the text ends in a YAML block scalar header that `RE_BLOCK_SCALAR` matches.
///
/// Every header ends in `|` or `>` with an optional indentation and chomping indicator,
/// so text ending in any other character is ruled out without running the regex.
pub(super) fn opens_block_scalar(text: &str) -> bool {
    text.trim_end()
        .ends_with(|character: char| matches!(character, '|' | '>' | '-' | '+' | '1'..='9'))
        && RE_BLOCK_SCALAR.is_match(text)
}

/// Whether the remaining line at the character index starts with `needle`.
pub(super) fn rest_starts_with(chars: LineChars<'_>, index: usize, needle: &str) -> bool {
    needle
        .chars()
        .enumerate()
        .all(|(offset, expected)| char_at(chars, index + offset) == Some(expected))
}

/// Scan the line character by character, starting in a state the line level checks left in place.
///
/// With `skip_ahead`, the cursor jumps over characters that cannot change the state,
/// found with a SIMD search for the bytes that can.
fn scan_characters(
    line: &str,
    mut state: ScanState,
    syntax: &StringSyntax,
    characters: &mut Vec<(usize, char)>,
    skip_ahead: bool,
    expression_depth: &mut usize,
) -> ScanResult {
    let chars = LineChars::new(line, characters);
    let mut cursor = Cursor::default();
    while cursor.index < chars.len() {
        if skip_ahead {
            cursor.index = next_significant_index(line, chars, cursor.index, &state, syntax);
            if cursor.index >= chars.len() {
                break;
            }
        }
        match state {
            ScanState::Normal => match scan_normal(line, chars, &mut cursor, syntax, expression_depth) {
                NormalStep::Continue(next_state) => state = next_state,
                NormalStep::Comment(byte) => {
                    let next_state = if cursor.pending_heredocs.is_empty() {
                        normal_line_end_state(line.get(..byte).unwrap_or_default(), syntax)
                    } else {
                        ScanState::InHeredoc(cursor.pending_heredocs)
                    };
                    return ScanResult {
                        state: next_state,
                        comment_start: (!cursor.uncertain).then_some(byte),
                        uncertain: cursor.uncertain,
                    };
                }
                NormalStep::Uncertain => return uncertain_result(),
            },
            ScanState::InHeredoc(_) | ScanState::InBlockScalar(_) | ScanState::Uncertain => break,
            ScanState::InTemplateFrames(frames) => {
                state = continue_template(frames, line, chars, &mut cursor, syntax);
            }
            other => state = continue_state(other, chars, &mut cursor.index, syntax),
        }
    }
    if state == ScanState::Normal {
        state = if cursor.pending_heredocs.is_empty() {
            normal_line_end_state(line, syntax)
        } else {
            ScanState::InHeredoc(cursor.pending_heredocs)
        };
    }
    ScanResult {
        state,
        comment_start: None,
        uncertain: cursor.uncertain,
    }
}

/// State after a line that ends in code, which opens a YAML block scalar when the line introduces one.
fn normal_line_end_state(line: &str, syntax: &StringSyntax) -> ScanState {
    if syntax.block_scalars && opens_block_scalar(line) {
        ScanState::InBlockScalar(leading_whitespace(line).chars().count())
    } else {
        ScanState::Normal
    }
}

/// Index of the first character at or after `index` that can change the state or needs a closer look.
///
/// Every character before it only advances the cursor by one in the given state.
/// Returns `chars.len()` when no such character remains.
fn next_significant_index(
    line: &str,
    chars: LineChars<'_>,
    index: usize,
    state: &ScanState,
    syntax: &StringSyntax,
) -> usize {
    let Some(set) = significant_set(state, syntax) else {
        return index;
    };
    let Some((start, _)) = chars.get(index) else {
        return index;
    };
    let rest = line.as_bytes().get(start..).unwrap_or_default();
    // The significant bytes are ASCII, so a match sits on a character boundary.
    cli_tools_common::simd::find_byte_in(rest, set)
        .map_or(chars.len(), |offset| chars.index_at_byte(index, start + offset))
}

/// Bytes that can change the given state, or `None` when every character needs a look.
const fn significant_set<'a>(state: &ScanState, syntax: &'a StringSyntax) -> Option<&'a ByteSet> {
    match state {
        ScanState::Normal => Some(&syntax.normal_set),
        ScanState::InBlockComment(_) => syntax.block_comment_set.as_ref(),
        ScanState::InString(quote) | ScanState::InTripleQuote(quote) => match quote {
            '"' => Some(&DOUBLE_QUOTED_SET),
            '\'' => Some(&SINGLE_QUOTED_SET),
            '`' => Some(&BACKTICK_QUOTED_SET),
            _ => None,
        },
        ScanState::InEscapedString => Some(&SINGLE_QUOTED_SET),
        ScanState::InRawString(_) | ScanState::InVerbatimString { interpolated: false } => Some(&RAW_STRING_SET),
        ScanState::InVerbatimString { interpolated: true } => Some(&VERBATIM_INTERPOLATED_SET),
        ScanState::InTemplate => Some(&TEMPLATE_SET),
        ScanState::InBacktickRaw => Some(&BACKTICK_RAW_SET),
        ScanState::InTemplateFrames(_)
        | ScanState::InRubyPercent(..)
        | ScanState::InDelimitedString(_)
        | ScanState::InHeredoc(_)
        | ScanState::InBlockScalar(_)
        | ScanState::Uncertain => None,
    }
}

/// Handle states that apply to whole lines, returning the result when the line needs no scanning.
fn line_level_state(line: &str, state: &mut ScanState) -> Option<ScanResult> {
    match state {
        ScanState::Uncertain => Some(ScanResult {
            state: ScanState::Uncertain,
            comment_start: None,
            uncertain: true,
        }),
        ScanState::InHeredoc(delimiters) => {
            if delimiters.front().is_some_and(|delimiter| delimiter.closes(line)) {
                delimiters.pop_front();
            }
            if delimiters.is_empty() {
                *state = ScanState::Normal;
            }
            Some(ScanResult {
                state: std::mem::take(state),
                comment_start: None,
                uncertain: false,
            })
        }
        ScanState::InBlockScalar(indent) => {
            if line.trim().is_empty() || leading_whitespace(line).chars().count() > *indent {
                return Some(ScanResult {
                    state: state.clone(),
                    comment_start: None,
                    uncertain: false,
                });
            }
            *state = ScanState::Normal;
            None
        }
        _ => None,
    }
}

/// Advance through a string or block comment that started earlier, returning the new state.
fn continue_state(state: ScanState, chars: LineChars<'_>, index: &mut usize, syntax: &StringSyntax) -> ScanState {
    let Some(character) = char_at(chars, *index) else {
        return state;
    };
    match state {
        ScanState::InBlockComment(depth) => {
            let Some((open, close)) = syntax.block_comment else {
                return ScanState::Normal;
            };
            if rest_starts_with(chars, *index, close) {
                *index += close.chars().count();
                if depth <= 1 {
                    ScanState::Normal
                } else {
                    ScanState::InBlockComment(depth - 1)
                }
            } else if syntax.nested_block_comments && rest_starts_with(chars, *index, open) {
                *index += open.chars().count();
                ScanState::InBlockComment(depth + 1)
            } else {
                *index += 1;
                state
            }
        }
        ScanState::InString(quote) => {
            let escapes = if quote == '"' {
                syntax.backslash_escapes
            } else {
                syntax.single_quote_escapes
            };
            let is_escape = (character == '\\' && escapes)
                || (character == quote && syntax.doubled_quote_escape && char_at(chars, *index + 1) == Some(quote));
            if is_escape {
                *index += 2;
                state
            } else {
                *index += 1;
                if character == quote { ScanState::Normal } else { state }
            }
        }
        ScanState::InEscapedString => {
            *index += if character == '\\' { 2 } else { 1 };
            if character == '\'' { ScanState::Normal } else { state }
        }
        ScanState::InTripleQuote(quote) => {
            let escapes = if quote == '"' {
                syntax.backslash_escapes
            } else {
                syntax.single_quote_escapes
            };
            let run_len = quote_run_len(chars, *index, quote);
            if run_len >= 3 {
                *index += run_len.min(5);
                ScanState::Normal
            } else {
                *index += if character == '\\' && escapes { 2 } else { 1 };
                state
            }
        }
        ScanState::InRawString(hashes) => {
            if character == '"' && (1..=hashes).all(|offset| char_at(chars, *index + offset) == Some('#')) {
                *index += 1 + hashes;
                ScanState::Normal
            } else {
                *index += 1;
                state
            }
        }
        ScanState::InVerbatimString { interpolated } => continue_verbatim_string(chars, index, interpolated),
        ScanState::InDelimitedString(ref closing) => {
            if rest_starts_with(chars, *index, closing) {
                *index += closing.chars().count();
                ScanState::Normal
            } else {
                *index += 1;
                state
            }
        }
        ScanState::InTemplate => {
            if character == '\\' {
                *index += 2;
                state
            } else if character == '$' && char_at(chars, *index + 1) == Some('{') {
                *index += 2;
                ScanState::InTemplateFrames(vec![TemplateFrame::Text, TemplateFrame::Expression(1)])
            } else {
                *index += 1;
                if character == '`' { ScanState::Normal } else { state }
            }
        }
        ScanState::InBacktickRaw => {
            *index += 1;
            if character == '`' { ScanState::Normal } else { state }
        }
        ScanState::InRubyPercent(open, close, depth) => continue_ruby_percent(character, index, open, close, depth),
        ScanState::Normal
        | ScanState::InTemplateFrames(_)
        | ScanState::InHeredoc(_)
        | ScanState::InBlockScalar(_)
        | ScanState::Uncertain => state,
    }
}

/// Advance a C# verbatim string (`@"..."`, `$@"..."`, or `@$"..."`).
///
/// Doubled quotes escape a literal quote, backslashes are literal,
/// and an unescaped `{` inside an interpolated verbatim string conservatively yields `ScanState::Uncertain`.
fn continue_verbatim_string(chars: LineChars<'_>, index: &mut usize, interpolated: bool) -> ScanState {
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
const fn continue_ruby_percent(character: char, index: &mut usize, open: char, close: char, depth: usize) -> ScanState {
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

/// Scan one character in the normal state.
fn scan_normal(
    line: &str,
    chars: LineChars<'_>,
    cursor: &mut Cursor,
    syntax: &StringSyntax,
    expression_depth: &mut usize,
) -> NormalStep {
    let index = cursor.index;
    let Some((byte, character)) = chars.get(index) else {
        return NormalStep::Continue(ScanState::Normal);
    };

    if let Some((open, _)) = syntax.block_comment
        && rest_starts_with(chars, index, open)
    {
        cursor.index += open.chars().count();
        return NormalStep::Continue(ScanState::InBlockComment(1));
    }
    if rest_starts_with(chars, index, syntax.line_marker) {
        let previous = index.checked_sub(1).and_then(|position| char_at(chars, position));
        let is_url = syntax.line_marker == "//" && previous == Some(':');
        let needs_space = syntax.marker_needs_leading_space
            && previous.is_some_and(|previous| !(previous.is_whitespace() || (syntax.heredoc && previous == ';')));
        if !is_url && !needs_space {
            return NormalStep::Comment(byte);
        }
        cursor.index += syntax.line_marker.chars().count();
        return NormalStep::Continue(ScanState::Normal);
    }
    if let Some(state) = try_open_special_string(chars, cursor, syntax, character) {
        return NormalStep::Continue(state);
    }
    if character == '\'' && opens_escaped_single_quote(chars, index, syntax) {
        return scan_escaped_single_quote(chars, cursor);
    }
    if character == '"' && syntax.double_quote || character == '\'' {
        return scan_quote(chars, cursor, syntax, character);
    }
    if character == '`' && syntax.backtick != Backtick::None {
        cursor.index += 1;
        let state = if syntax.backtick == Backtick::Template {
            ScanState::InTemplate
        } else {
            ScanState::InBacktickRaw
        };
        return NormalStep::Continue(state);
    }
    if syntax.rust_raw_strings && character == 'r' && is_raw_string_start(chars, index) {
        let mut hashes = 0;
        while char_at(chars, index + 1 + hashes) == Some('#') {
            hashes += 1;
        }
        cursor.index += 2 + hashes;
        return NormalStep::Continue(ScanState::InRawString(hashes));
    }
    if syntax.heredoc && character == '<' && char_at(chars, index + 1) == Some('<') {
        if char_at(chars, index + 2) == Some('<') {
            cursor.index += 3;
            return NormalStep::Continue(ScanState::Normal);
        }
        if let Some(delimiter) = line
            .get(byte..)
            .and_then(|rest| Heredoc::parse(rest, syntax.ruby_literals))
        {
            cursor.pending_heredocs.push_back(delimiter);
        } else if !syntax.ruby_literals {
            cursor.index = chars.len();
            return NormalStep::Continue(ScanState::Uncertain);
        }
        cursor.index += 2;
        return NormalStep::Continue(ScanState::Normal);
    }
    if character == '/' {
        return scan_slash(line, chars, cursor, syntax);
    }
    if syntax.python_expressions {
        match character {
            '(' | '[' | '{' => *expression_depth += 1,
            ')' | ']' | '}' => *expression_depth = expression_depth.saturating_sub(1),
            _ => {}
        }
    }
    cursor.index += 1;
    NormalStep::Continue(ScanState::Normal)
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

/// Skip regex literals without mistaking division operators or ordinary paths for their contents.
fn scan_slash(line: &str, chars: LineChars<'_>, cursor: &mut Cursor, syntax: &StringSyntax) -> NormalStep {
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
fn scan_quote(chars: LineChars<'_>, cursor: &mut Cursor, syntax: &StringSyntax, quote: char) -> NormalStep {
    let index = cursor.index;
    if quote == '\'' && syntax.single_quote == SingleQuote::CharLiteral {
        cursor.index = skip_char_literal(chars, index);
        return NormalStep::Continue(ScanState::Normal);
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
    /// Deepest nesting of format strings inside replacement fields that is followed.
    const MAX_FORMAT_STRING_DEPTH: usize = 16;

    if depth >= MAX_FORMAT_STRING_DEPTH {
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

/// Whether the single quote at `index` follows a prefix that makes backslash escape quotes in the string.
///
/// A letter prefix such as the SQL `E` only counts at the start of a word, so `name'...'` stays a plain string.
fn opens_escaped_single_quote(chars: LineChars<'_>, index: usize, syntax: &StringSyntax) -> bool {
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
fn scan_escaped_single_quote(chars: LineChars<'_>, cursor: &mut Cursor) -> NormalStep {
    if let Some(end) = find_string_end(chars, cursor.index + 1, '\'', true, false) {
        cursor.index = end;
        return NormalStep::Continue(ScanState::Normal);
    }
    cursor.index = chars.len();
    NormalStep::Continue(ScanState::InEscapedString)
}

/// Return whether the line ends with an odd number of backslashes (line continuation).
fn ends_with_unescaped_backslash(chars: LineChars<'_>) -> bool {
    let mut backslashes = 0;
    let mut pos = chars.len();
    while let Some(prev) = pos.checked_sub(1) {
        if char_at(chars, prev) == Some('\\') {
            backslashes += 1;
            pos = prev;
        } else {
            break;
        }
    }
    backslashes % 2 == 1
}

/// Advance a nested JavaScript template, carrying unfinished interpolations across lines.
fn continue_template(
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

/// Try to open a language-specific multiline string literal at `cursor.index`.
fn try_open_special_string(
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

/// The character at the byte-indexed position, if any.
fn char_at(chars: LineChars<'_>, position: usize) -> Option<char> {
    chars.get(position).map(|(_, character)| character)
}

/// Whether three consecutive `quote` characters start at `index`.
fn is_triple(chars: LineChars<'_>, index: usize, quote: char) -> bool {
    (0..3).all(|offset| {
        chars
            .get(index + offset)
            .is_some_and(|(_, character)| character == quote)
    })
}

/// Number of consecutive `quote` characters starting at `index`.
fn quote_run_len(chars: LineChars<'_>, index: usize, quote: char) -> usize {
    let mut length = 0;
    while char_at(chars, index + length) == Some(quote) {
        length += 1;
    }
    length
}

/// Scanner result for a line the scanner cannot interpret.
const fn uncertain_result() -> ScanResult {
    ScanResult {
        state: ScanState::Normal,
        comment_start: None,
        uncertain: true,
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

/// Whether the `r` at `index` starts a Rust raw string such as `r"` or `br#"`.
fn is_raw_string_start(chars: LineChars<'_>, index: usize) -> bool {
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

#[cfg(test)]
mod test_scanner_edges {
    use crate::comments::test_helpers::*;

    use super::super::comments::split_source_regions;
    use super::super::file_kind::FileKind;
    use super::super::paragraph::Region;

    #[test]
    fn a_long_lifetime_is_not_a_character_literal() {
        assert_eq!(
            replacement("fn read<'a_very_long_lifetime>() {} // note", FileKind::Rust),
            Some(pair("// note", "fn read<'a_very_long_lifetime>() {}"))
        );
    }

    #[test]
    fn an_unterminated_character_escape_does_not_swallow_the_comment() {
        assert_eq!(
            replacement(r"let bad = '\not_a_real_escape; // note", FileKind::Rust),
            Some(pair("// note", r"let bad = '\not_a_real_escape;"))
        );
    }

    #[test]
    fn a_raw_string_at_the_start_of_a_line_hides_a_marker() {
        assert_eq!(
            replacement(r#"r"a // b".to_string(); // note"#, FileKind::Rust),
            Some(pair("// note", r#"r"a // b".to_string();"#))
        );
        assert_eq!(
            replacement(r#"br"a // b".to_vec(); // note"#, FileKind::Rust),
            Some(pair("// note", r#"br"a // b".to_vec();"#))
        );
    }

    #[test]
    fn a_block_comment_that_opens_on_the_last_line_is_verbatim() {
        let regions = split_source_regions(&["let x = 1;", "/* unterminated"], FileKind::Rust);
        assert_tiles(&regions, 2);
        assert!(regions.iter().all(|region| matches!(region, Region::Verbatim { .. })));
    }

    #[test]
    fn code_after_the_closing_quotes_leaves_a_docstring_verbatim() {
        let lines = [
            "def f():",
            "    \"\"\"Summary line that is long enough to matter.",
            "    \"\"\" + tail",
            "    return 1",
        ];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_tiles(&regions, 4);
        assert!(regions.iter().all(|region| matches!(region, Region::Verbatim { .. })));
    }
}

#[cfg(test)]
mod test_trigger_prefilter {
    use std::path::Path;

    use super::super::file_kind::FileKind;
    use super::super::string_syntax::string_syntax;
    use super::*;

    /// Scan one line without skipping lines that hold no trigger byte, stepping over every character.
    fn scan_line_unfiltered(
        line: &str,
        state: ScanState,
        syntax: &StringSyntax,
        characters: &mut Vec<(usize, char)>,
    ) -> ScanResult {
        let mut state = state;
        if let Some(result) = line_level_state(line, &mut state) {
            return result;
        }
        scan_characters(line, state, syntax, characters, false, &mut 0)
    }

    /// Assert that both scans agree on every line of the text, carrying the state between lines.
    fn assert_same_scan(text: &str, kind: FileKind, label: &str) {
        let Some(syntax) = string_syntax(kind) else {
            return;
        };
        let mut characters = Vec::new();
        let mut filtered_state = ScanState::Normal;
        let mut unfiltered_state = ScanState::Normal;
        for (index, line) in text.lines().enumerate() {
            let filtered = scan_line_buffered(line, filtered_state, &syntax, &mut characters, &mut 0);
            let unfiltered = scan_line_unfiltered(line, unfiltered_state, &syntax, &mut characters);
            assert_eq!(filtered, unfiltered, "{label}:{} {line:?}", index + 1);
            filtered_state = filtered.state;
            unfiltered_state = unfiltered.state;
        }
    }

    #[test]
    fn skipping_lines_without_trigger_bytes_changes_no_repository_scan() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut scanned = 0;
        for directory in ["crates", ".github", "."] {
            let depth = if directory == "." { 1 } else { usize::MAX };
            for entry in walkdir::WalkDir::new(root.join(directory))
                .max_depth(depth)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_file())
            {
                let path = entry.path();
                let Some(kind) = FileKind::from_path(path) else {
                    continue;
                };
                let Ok(text) = std::fs::read_to_string(path) else {
                    continue;
                };
                assert_same_scan(&text, kind, &path.display().to_string());
                scanned += 1;
            }
        }
        assert!(scanned > 100, "only {scanned} files were scanned");
    }

    #[test]
    fn skipped_lines_still_open_block_scalars() {
        let text = "key: |\n  let value = 1\n  # not a comment\nnext: value # comment\n";
        assert_same_scan(text, FileKind::Yaml, "block scalar");
        let syntax = string_syntax(FileKind::Yaml).expect("YAML should have a string syntax");
        let result = scan_line("key: >-", ScanState::Normal, &syntax);
        assert_eq!(result.state, ScanState::InBlockScalar(0));
    }

    #[test]
    fn lines_with_only_plain_code_agree_for_every_kind() {
        let text = "let value = compute(input) + 1;\nvalue := other * 2 <- here\ncat <<EOF\nplain text\nEOF\n\
                    x = `echo` # tail\nfn run<'a>(value: &'a str) {} // note\n/* open\nstill open\n*/ done\n";
        for kind in [
            FileKind::Rust,
            FileKind::CLike,
            FileKind::JavaScript,
            FileKind::Go,
            FileKind::Python,
            FileKind::Shell,
            FileKind::Toml,
            FileKind::Yaml,
        ] {
            assert_same_scan(text, kind, &format!("{kind:?}"));
        }
    }
}

#[cfg(test)]
mod test_line_chars {
    use super::*;

    /// The decoded table of a line, the form every line used before the ASCII shortcut.
    fn decoded(line: &str) -> Vec<(usize, char)> {
        line.char_indices().collect()
    }

    #[test]
    fn ascii_view_matches_the_decoded_table() {
        for line in [
            "",
            "x",
            "let value = \"text\"; // note",
            "a/b/c  /* block */ r#\"raw\"#",
        ] {
            let table = decoded(line);
            let ascii = LineChars::Ascii(line.as_bytes());
            let full = LineChars::Decoded(&table);
            assert_eq!(ascii.len(), full.len(), "{line:?}");
            for index in 0..=line.len() + 1 {
                assert_eq!(ascii.get(index), full.get(index), "{line:?} {index}");
                for byte_offset in 0..=line.len() + 1 {
                    assert_eq!(
                        ascii.index_at_byte(index.min(line.len()), byte_offset).min(line.len()),
                        full.index_at_byte(index.min(line.len()), byte_offset),
                        "{line:?} {index} {byte_offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn decodes_only_lines_with_multibyte_characters() {
        let mut buffer = Vec::new();
        assert!(matches!(
            LineChars::new("plain ascii", &mut buffer),
            LineChars::Ascii(_)
        ));
        assert_eq!(buffer, [] as [(usize, char); 0]);
        let view = LineChars::new("café — ok", &mut buffer);
        assert!(matches!(view, LineChars::Decoded(_)));
        assert_eq!(view.len(), "café — ok".chars().count());
        assert_eq!(view.get(3), Some((3, 'é')));
        assert_eq!(view.get(4), Some((5, ' ')));
        assert_eq!(view.index_at_byte(0, 6), 5);
    }
}

#[cfg(test)]
mod test_block_scalar_openers {
    use super::super::file_kind::FileKind;
    use super::super::string_syntax::string_syntax;
    use super::*;

    /// Lines that open a YAML block scalar, with the indent the scalar is measured from.
    const OPENERS: [(&str, usize); 16] = [
        ("key: |", 0),
        ("key: >", 0),
        ("|-", 0),
        ("|", 0),
        (">2+", 0),
        ("|+1", 0),
        ("|+1   ", 0),
        ("|+1\t", 0),
        ("|+1 \t ", 0),
        ("key: |9-", 0),
        ("  nested: >-", 2),
        ("    - |", 4),
        ("- >", 0),
        ("key: !tag |", 0),
        ("key: &anchor >+", 0),
        ("key:|\u{a0}", 0),
    ];

    /// Lines that look close to a block scalar opener without being one.
    const NEAR_MISSES: [&str; 14] = [
        "key: value",
        "key: |x",
        "key: | text",
        "key: |0",
        "key: |10",
        "key: |++",
        "a | b |c",
        "value || other",
        "key: >>",
        "plain text -",
        "key: -1",
        "key: 'quoted |'",
        "",
        "   ",
    ];

    fn end_state(line: &str) -> ScanState {
        let syntax = string_syntax(FileKind::Yaml).expect("YAML should have a string syntax");
        normal_line_end_state(line, &syntax)
    }

    #[test]
    fn block_scalar_openers_open_a_block_scalar() {
        for (line, indent) in OPENERS {
            assert_eq!(end_state(line), ScanState::InBlockScalar(indent), "{line:?}");
        }
    }

    #[test]
    fn near_misses_stay_normal() {
        for line in NEAR_MISSES {
            assert_eq!(end_state(line), ScanState::Normal, "{line:?}");
        }
    }

    #[test]
    fn the_prefilter_agrees_with_the_regex() {
        for line in OPENERS.iter().map(|(line, _)| *line).chain(NEAR_MISSES) {
            assert_eq!(opens_block_scalar(line), RE_BLOCK_SCALAR.is_match(line), "{line:?}");
        }
        let alphabet = [':', '|', '>', '-', '+', '1', '0', ' ', '\t', 'a', '!', '\u{a0}'];
        let mut lines = vec![String::new()];
        for _ in 0..4 {
            let longer: Vec<String> = lines
                .iter()
                .flat_map(|line| alphabet.iter().map(move |character| format!("{line}{character}")))
                .collect();
            for line in &longer {
                assert_eq!(opens_block_scalar(line), RE_BLOCK_SCALAR.is_match(line), "{line:?}");
            }
            lines = longer;
        }
    }

    #[test]
    fn languages_without_block_scalars_stay_normal() {
        let syntax = string_syntax(FileKind::Python).expect("Python should have a string syntax");
        for (line, _) in OPENERS {
            assert_eq!(normal_line_end_state(line, &syntax), ScanState::Normal, "{line:?}");
        }
    }
}

#[cfg(test)]
mod test_triple_quote_closers {
    use crate::comments::test_helpers::{pair, replacement};
    use crate::{FormatOptions, RuleSet, Violation, check, format};

    use super::super::file_kind::FileKind;
    use super::super::string_syntax::string_syntax;
    use super::*;

    #[test]
    fn four_and_five_quote_closers_end_toml_strings_before_trailing_comments() {
        for (code, expected_code) in [
            (
                r#"value = """hello "world"""" # note"#,
                r#"value = """hello "world"""""#,
            ),
            (
                r#"value = """hello ""world""""" # note"#,
                r#"value = """hello ""world""""""#,
            ),
            ("value = '''hello 'world'''' # note", "value = '''hello 'world''''"),
            ("value = '''hello ''world''''' # note", "value = '''hello ''world'''''"),
            (r#"value = """""" # note"#, r#"value = """""""#),
            ("value = '''''' # note", "value = ''''''"),
        ] {
            assert_eq!(
                replacement(code, FileKind::Toml),
                Some(pair("# note", expected_code)),
                "{code}"
            );
        }
    }

    #[test]
    fn toml_multiline_four_and_five_quote_closers_do_not_swallow_following_comments() {
        let source = concat!(
            "title = \"\"\"\n",
            "Say \"hello\"\n",
            "\"\"\"\"\n",
            "next = 1 # Explain next.\n",
            "# First sentence that is already quite long. Second sentence on the same line.\n",
        );
        let options = FormatOptions {
            rules: RuleSet::ALL,
            ..FormatOptions::with_width(60)
        };
        let result = format(source, FileKind::Toml, &options);
        let fixed = result.fixed_text.expect("trailing and prose comments should be fixed");
        assert!(fixed.contains("# Explain next.\nnext = 1\n"), "{fixed}");
        assert!(
            fixed.contains("# First sentence that is already quite long.\n# Second sentence on the same line.\n"),
            "{fixed}"
        );
        assert_eq!(check(&fixed, FileKind::Toml, &options).violations, [] as [Violation; 0]);
    }

    #[test]
    fn groovy_multiline_four_and_five_quote_closers_return_to_normal_code() {
        let syntax = string_syntax(FileKind::Groovy).expect("Groovy syntax");
        for closer in [r#""""""#, r#"""""""#, "''''", "'''''"] {
            let open_quote = closer.chars().next().expect("quote");
            let result = scan_line(
                &format!("{closer} // trailing"),
                ScanState::InTripleQuote(open_quote),
                &syntax,
            );
            assert_eq!(result.state, ScanState::Normal, "{closer}");
            assert!(!result.uncertain, "{closer}");
            assert_eq!(result.comment_start, Some(closer.len() + 1), "{closer}");
        }

        let groovy_source = concat!(
            "def query = \"\"\"\n",
            "    SELECT \"id\"\n",
            "\"\"\"\" + \"\"\" FROM items\"\"\"\n",
            "def count = 1 // Move this comment above.\n",
            "// First sentence that is already quite long. Second sentence on the same line.\n",
        );
        let options = FormatOptions {
            rules: RuleSet::ALL,
            ..FormatOptions::with_width(60)
        };
        let fixed = format(groovy_source, FileKind::Groovy, &options)
            .fixed_text
            .expect("Groovy comments after 4-quote closer should be formatted");
        assert!(
            fixed.contains("// Move this comment above.\ndef count = 1\n"),
            "{fixed}"
        );
        assert!(
            fixed.contains("// First sentence that is already quite long.\n// Second sentence on the same line.\n"),
            "{fixed}"
        );
    }
}

#[cfg(test)]
mod test_scanner_mutation_gaps {
    use super::super::file_kind::FileKind;
    use super::super::string_syntax::string_syntax;
    use super::*;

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
