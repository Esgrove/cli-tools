//! String aware scanner for the semantic line breaks formatter.
//!
//! Walks a line character by character while tracking whether the cursor sits in code,
//! in a string, in a character literal, or in a block comment,
//! and carries that state to the next line so multi line strings and comments are followed.
//! Reports where a comment starts on a line, or that the line cannot be interpreted with certainty.

mod jsx;
mod line_chars;
mod literals;

use std::collections::VecDeque;
use std::sync::LazyLock;

use cli_tools_common::leading_whitespace;
use cli_tools_common::simd::ByteSet;
use regex::Regex;

pub use self::jsx::JsxFrame;
use self::jsx::{JsxOpen, continue_jsx, try_open_jsx};
pub(super) use self::line_chars::{Backtick, Cursor, LineChars, NormalStep, SingleQuote, rest_starts_with};
use self::line_chars::{char_at, quote_run_len};
use self::literals::{
    continue_csharp_raw_string, continue_ruby_percent, continue_template, continue_verbatim_string,
    is_raw_string_start, opens_escaped_single_quote, scan_escaped_single_quote, scan_quote, scan_slash,
    try_open_special_string, yaml_quote_opens_scalar,
};
pub use super::literal_syntax::Heredoc;
use super::literal_syntax::inside_shell_arithmetic;
use super::string_syntax::StringSyntax;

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
    /// Inside a C# raw string literal closed by at least the given number of double quotes.
    InCSharpRawString(usize),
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
    /// Inside nested JSX or TSX elements, opening tags, or embedded JavaScript expressions.
    InJsx(Vec<JsxFrame>),
    /// Inside a Ruby percent literal, with its delimiter and nesting depth.
    InRubyPercent(char, char, usize),
    /// Inside the opaque Ruby `DATA` section after a column-one `__END__` line.
    InRubyData,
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
    if let Some(result) = line_level_state(line, &mut state, syntax) {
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
            ScanState::InHeredoc(_) | ScanState::InBlockScalar(_) | ScanState::InRubyData | ScanState::Uncertain => {
                break;
            }
            ScanState::InTemplateFrames(frames) => {
                state = continue_template(frames, line, chars, &mut cursor, syntax);
            }
            ScanState::InJsx(frames) => {
                state = continue_jsx(frames, line, chars, &mut cursor, syntax);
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
        ScanState::InRawString(_)
        | ScanState::InCSharpRawString(_)
        | ScanState::InVerbatimString { interpolated: false } => Some(&RAW_STRING_SET),
        ScanState::InVerbatimString { interpolated: true } => Some(&VERBATIM_INTERPOLATED_SET),
        ScanState::InTemplate => Some(&TEMPLATE_SET),
        ScanState::InBacktickRaw => Some(&BACKTICK_RAW_SET),
        ScanState::InTemplateFrames(_)
        | ScanState::InJsx(_)
        | ScanState::InRubyPercent(..)
        | ScanState::InDelimitedString(_)
        | ScanState::InHeredoc(_)
        | ScanState::InBlockScalar(_)
        | ScanState::InRubyData
        | ScanState::Uncertain => None,
    }
}

/// Handle states that apply to whole lines, returning the result when the line needs no scanning.
fn line_level_state(line: &str, state: &mut ScanState, syntax: &StringSyntax) -> Option<ScanResult> {
    match state {
        ScanState::Uncertain => Some(ScanResult {
            state: ScanState::Uncertain,
            comment_start: None,
            uncertain: true,
        }),
        ScanState::InRubyData => Some(ScanResult {
            state: ScanState::InRubyData,
            comment_start: None,
            uncertain: false,
        }),
        ScanState::Normal if syntax.ruby_literals && line == "__END__" => Some(ScanResult {
            state: ScanState::InRubyData,
            comment_start: None,
            uncertain: false,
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
        ScanState::InCSharpRawString(quotes) => continue_csharp_raw_string(chars, index, quotes),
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
        _ => state,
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

    if character == '\\' && syntax.backslash_escapes_in_code {
        let is_escaped_space = char_at(chars, index + 1).is_some_and(char::is_whitespace);
        cursor.index += 2;
        // An escaped space is part of a word, so a marker after it does not start a comment.
        if is_escaped_space && rest_starts_with(chars, cursor.index, syntax.line_marker) {
            cursor.index += syntax.line_marker.chars().count();
        }
        return NormalStep::Continue(ScanState::Normal);
    }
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
    if syntax.block_scalars && matches!(character, '"' | '\'') && !yaml_quote_opens_scalar(line, byte, character) {
        cursor.index += 1;
        return NormalStep::Continue(ScanState::Normal);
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
        if !syntax.ruby_literals && inside_shell_arithmetic(line.get(..byte).unwrap_or_default()) {
            cursor.index += 2;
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
    if syntax.jsx && character == '<' {
        match try_open_jsx(line, chars, cursor, true) {
            JsxOpen::Opened(frame) => return NormalStep::Continue(ScanState::InJsx(vec![frame])),
            JsxOpen::SelfClosing => return NormalStep::Continue(ScanState::Normal),
            JsxOpen::NotJsx => {}
        }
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

/// Scanner result for a line the scanner cannot interpret.
const fn uncertain_result() -> ScanResult {
    ScanResult {
        state: ScanState::Normal,
        comment_start: None,
        uncertain: true,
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
        if let Some(result) = line_level_state(line, &mut state, syntax) {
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
