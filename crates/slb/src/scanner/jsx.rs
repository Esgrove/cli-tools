//! JSX and TSX element and expression scanner for the semantic line breaks formatter.
//!
//! Tracks JSX opening tags, rendered JSX child text, fragments, and embedded `{ ... }`
//! JavaScript expressions across lines so literal `//`
//! and `/*` sequences inside rendered JSX text are never mistaken for comments
//! while real comments inside `{ ... }` expressions continue to be checked and formatted.

use super::line_chars::{Cursor, LineChars, NormalStep, char_at, rest_starts_with};
use super::literals::scan_slash;
use super::{ScanState, StringSyntax};

/// Keywords that can immediately precede a JSX expression.
const EXPRESSION_KEYWORDS: &[&str] = &[
    "return", "yield", "await", "throw", "case", "default", "else", "do", "typeof", "void", "delete", "in", "of", "new",
];

/// A JSX or TSX element, opening tag, or embedded JavaScript expression frame that can span lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsxFrame {
    /// Inside an opening JSX tag (`<Tag attr={...}>` or `<Tag />`).
    OpeningTag {
        /// Element tag name when opened with `<Tag ...`.
        tag_name: Option<String>,
        /// Active single or double quote inside a JSX string attribute.
        quote: Option<char>,
    },
    /// Inside rendered JSX children text (`<Tag> ... </Tag>` or `<> ... </>`).
    Children(Option<String>),
    /// Inside a `{ ... }` JavaScript expression embedded in JSX children or attributes,
    /// tracking the number of unmatched `{` braces.
    Expression(usize),
    /// Inside a block comment inside an embedded JSX JavaScript expression.
    BlockComment,
    /// Inside a quoted string literal inside an embedded JSX JavaScript expression.
    Quote(char),
    /// Inside a template literal inside an embedded JSX JavaScript expression.
    Template,
}

/// Result of attempting to parse a JSX opening tag or fragment at `cursor`.
pub(super) enum JsxOpen {
    /// Not a JSX opening tag (for example a `<` comparison or TypeScript generic).
    NotJsx,
    /// A self-closing tag like `<br/>` was consumed completely without opening a new frame.
    SelfClosing,
    /// A new JSX frame was opened and must be pushed onto the active stack.
    Opened(JsxFrame),
}

/// Attempt to parse a JSX fragment (`<>`) or element opening tag (`<Tag...`) starting at `cursor`.
///
/// When `require_expression_position` is true, inspects the preceding code on `line`
/// so binary `<` comparisons and TypeScript generic type arguments (`Array<T>`) are not mistaken for JSX.
pub(super) fn try_open_jsx(
    line: &str,
    chars: LineChars<'_>,
    cursor: &mut Cursor,
    require_expression_position: bool,
) -> JsxOpen {
    let index = cursor.index;
    let Some((byte, '<')) = chars.get(index) else {
        return JsxOpen::NotJsx;
    };
    if require_expression_position && !can_start_jsx_expression(line, byte) {
        return JsxOpen::NotJsx;
    }

    // Fragment opening `<>`.
    if char_at(chars, index + 1) == Some('>') {
        cursor.index = index + 2;
        return JsxOpen::Opened(JsxFrame::Children(None));
    }

    // Element tag name must immediately follow `<` with no whitespace.
    let Some(first) = char_at(chars, index + 1) else {
        return JsxOpen::NotJsx;
    };
    if !is_jsx_name_start(first) {
        return JsxOpen::NotJsx;
    }

    let mut end = index + 2;
    while let Some(character) = char_at(chars, end) {
        if is_jsx_name_continue(character) {
            end += 1;
        } else {
            break;
        }
    }
    let name_start = chars.get(index + 1).map_or(line.len(), |(offset, _)| offset);
    let name_end = chars.get(end).map_or(line.len(), |(offset, _)| offset);
    let tag_name = line.get(name_start..name_end).unwrap_or_default();
    if tag_name.is_empty() || tag_name.ends_with(['.', ':']) {
        return JsxOpen::NotJsx;
    }

    match char_at(chars, end) {
        Some('>') => {
            cursor.index = end + 1;
            JsxOpen::Opened(JsxFrame::Children(Some(tag_name.to_string())))
        }
        Some('/') if char_at(chars, end + 1) == Some('>') => {
            cursor.index = end + 2;
            JsxOpen::SelfClosing
        }
        None => {
            cursor.index = end;
            JsxOpen::Opened(JsxFrame::OpeningTag {
                tag_name: Some(tag_name.to_string()),
                quote: None,
            })
        }
        Some(next) if next.is_whitespace() => {
            let remainder = line.get(name_end..).unwrap_or_default().trim_start();
            if starts_with_keyword(remainder, "extends") {
                return JsxOpen::NotJsx;
            }
            cursor.index = end;
            JsxOpen::Opened(JsxFrame::OpeningTag {
                tag_name: Some(tag_name.to_string()),
                quote: None,
            })
        }
        _ => JsxOpen::NotJsx,
    }
}

/// Advance the JSX scanner by one step inside `frames`.
pub(super) fn continue_jsx(
    mut frames: Vec<JsxFrame>,
    line: &str,
    chars: LineChars<'_>,
    cursor: &mut Cursor,
    syntax: &StringSyntax,
) -> ScanState {
    let index = cursor.index;
    let Some(character) = char_at(chars, index) else {
        return frames_to_state(frames);
    };

    match frames.last_mut() {
        Some(JsxFrame::OpeningTag { .. }) => step_opening_tag(&mut frames, chars, cursor, character),
        Some(JsxFrame::Children(expected_tag)) => match character {
            '{' => {
                cursor.index += 1;
                frames.push(JsxFrame::Expression(1));
            }
            '<' if char_at(chars, index + 1) == Some('/') => {
                if let Some(next_index) = match_closing_tag(line, chars, index, expected_tag.as_deref()) {
                    cursor.index = next_index;
                    frames.pop();
                } else {
                    cursor.index = chars.len();
                    return ScanState::Uncertain;
                }
            }
            '<' => match try_open_jsx(line, chars, cursor, false) {
                JsxOpen::Opened(frame) => frames.push(frame),
                JsxOpen::SelfClosing => {}
                JsxOpen::NotJsx => cursor.index += 1,
            },
            _ => cursor.index += 1,
        },
        Some(JsxFrame::Expression(_)) => {
            if !step_expression(&mut frames, line, chars, cursor, syntax, character) {
                return ScanState::Uncertain;
            }
        }
        Some(JsxFrame::BlockComment) => {
            if rest_starts_with(chars, index, "*/") {
                cursor.index += 2;
                frames.pop();
            } else {
                cursor.index += 1;
            }
        }
        Some(JsxFrame::Quote(quote)) => {
            if character == '\\' {
                cursor.index += 2;
            } else {
                cursor.index += 1;
                if character == *quote {
                    frames.pop();
                }
            }
        }
        Some(JsxFrame::Template) => match character {
            '\\' => cursor.index += 2,
            '`' => {
                cursor.index += 1;
                frames.pop();
            }
            '$' if char_at(chars, index + 1) == Some('{') => {
                cursor.index += 2;
                frames.push(JsxFrame::Expression(1));
            }
            _ => cursor.index += 1,
        },
        None => return ScanState::Normal,
    }

    frames_to_state(frames)
}

/// Advance one character inside a [`JsxFrame::OpeningTag`] frame.
fn step_opening_tag(frames: &mut Vec<JsxFrame>, chars: LineChars<'_>, cursor: &mut Cursor, character: char) {
    let index = cursor.index;
    let Some(JsxFrame::OpeningTag { tag_name, quote }) = frames.last_mut() else {
        return;
    };
    if let Some(active_quote) = *quote {
        cursor.index += 1;
        if character == active_quote {
            *quote = None;
        }
        return;
    }
    match character {
        '"' | '\'' => {
            *quote = Some(character);
            cursor.index += 1;
        }
        '{' => {
            cursor.index += 1;
            frames.push(JsxFrame::Expression(1));
        }
        '/' if char_at(chars, index + 1) == Some('>') => {
            cursor.index += 2;
            frames.pop();
        }
        '>' => {
            let name = tag_name.take();
            cursor.index += 1;
            frames.pop();
            frames.push(JsxFrame::Children(name));
        }
        ',' => {
            // A bare comma at attribute level indicates a TypeScript generic list `<T, U>`, not JSX.
            cursor.index += 1;
            frames.pop();
        }
        _ => cursor.index += 1,
    }
}

/// Advance one character inside a [`JsxFrame::Expression`] frame, returning `false` on uncertain slash state.
fn step_expression(
    frames: &mut Vec<JsxFrame>,
    line: &str,
    chars: LineChars<'_>,
    cursor: &mut Cursor,
    syntax: &StringSyntax,
    character: char,
) -> bool {
    let index = cursor.index;
    let Some(JsxFrame::Expression(depth)) = frames.last_mut() else {
        return true;
    };
    match character {
        '{' => {
            *depth += 1;
            cursor.index += 1;
        }
        '}' => {
            cursor.index += 1;
            if *depth > 1 {
                *depth -= 1;
            } else {
                frames.pop();
            }
        }
        '`' => {
            cursor.index += 1;
            frames.push(JsxFrame::Template);
        }
        '\'' | '"' => {
            cursor.index += 1;
            frames.push(JsxFrame::Quote(character));
        }
        '/' if rest_starts_with(chars, index, "//") => {
            cursor.index = chars.len();
        }
        '/' if rest_starts_with(chars, index, "/*") => {
            cursor.index += 2;
            frames.push(JsxFrame::BlockComment);
        }
        '/' => {
            let step = scan_slash(line, chars, cursor, syntax);
            if cursor.uncertain || step != NormalStep::Continue(ScanState::Normal) {
                cursor.index = chars.len();
                return false;
            }
        }
        '<' => match try_open_jsx(line, chars, cursor, true) {
            JsxOpen::Opened(frame) => frames.push(frame),
            JsxOpen::SelfClosing => {}
            JsxOpen::NotJsx => cursor.index += 1,
        },
        _ => cursor.index += 1,
    }
    true
}

/// Convert a possibly empty JSX frame stack back into a [`ScanState`].
fn frames_to_state(frames: Vec<JsxFrame>) -> ScanState {
    if frames.is_empty() {
        ScanState::Normal
    } else {
        ScanState::InJsx(frames)
    }
}

/// Match a closing JSX tag (`</Tag>` or `</>`) against `expected_tag`, returning the index after `>`.
fn match_closing_tag(line: &str, chars: LineChars<'_>, index: usize, expected_tag: Option<&str>) -> Option<usize> {
    if char_at(chars, index + 2) == Some('>') {
        return expected_tag.is_none().then_some(index + 3);
    }
    let expected = expected_tag?;
    let mut cursor = index + 2;
    while char_at(chars, cursor).is_some_and(char::is_whitespace) {
        cursor += 1;
    }
    let start = cursor;
    while char_at(chars, cursor).is_some_and(is_jsx_name_continue) {
        cursor += 1;
    }
    let start_byte = chars.get(start).map_or(line.len(), |(offset, _)| offset);
    let end_byte = chars.get(cursor).map_or(line.len(), |(offset, _)| offset);
    if line.get(start_byte..end_byte) != Some(expected) {
        return None;
    }
    while char_at(chars, cursor).is_some_and(char::is_whitespace) {
        cursor += 1;
    }
    (char_at(chars, cursor) == Some('>')).then_some(cursor + 1)
}

/// Return whether the code before `byte` on `line` is in a position where a JSX element may begin.
fn can_start_jsx_expression(line: &str, byte: usize) -> bool {
    let prefix = line.get(..byte).unwrap_or_default().trim_end();
    let Some(last) = prefix.chars().next_back() else {
        return true;
    };
    if prefix.ends_with("=>") {
        return true;
    }
    if matches!(
        last,
        '(' | '[' | '{' | ',' | ';' | ':' | '?' | '=' | '!' | '&' | '|' | '^' | '+' | '-' | '*' | '%' | '~'
    ) {
        return true;
    }
    if last.is_ascii_alphanumeric() || last == '_' || last == '$' {
        let word_start = prefix
            .rfind(|character: char| !(character.is_ascii_alphanumeric() || character == '_' || character == '$'))
            .map_or(0, |position| position + 1);
        let word = prefix.get(word_start..).unwrap_or_default();
        return EXPRESSION_KEYWORDS.contains(&word);
    }
    false
}

/// Whether `character` can start a JSX tag name.
const fn is_jsx_name_start(character: char) -> bool {
    character.is_ascii_alphabetic() || matches!(character, '_' | '$')
}

/// Whether `character` can continue a JSX tag name (including dotted member and namespace separators).
const fn is_jsx_name_continue(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '$' | '-' | '.' | ':')
}

/// Whether `text` begins with `keyword` followed by a non-identifier boundary.
fn starts_with_keyword(text: &str, keyword: &str) -> bool {
    text.strip_prefix(keyword).is_some_and(|rest| {
        rest.chars()
            .next()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'))
    })
}
