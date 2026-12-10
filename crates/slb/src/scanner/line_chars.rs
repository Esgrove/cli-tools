//! Character indexing, cursor state, and quote lookahead primitives for the string-aware scanner.

use std::collections::VecDeque;

use super::{Heredoc, ScanState};

/// Scanner position within a line.
#[derive(Debug, Default)]
pub struct Cursor {
    /// Index into the character vector.
    pub index: usize,
    /// Whether an ambiguous construct prevents safe comment relocation.
    pub uncertain: bool,
    /// Heredocs to enter after this line.
    pub pending_heredocs: VecDeque<Heredoc>,
}

/// How single quotes behave in a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleQuote {
    /// Single quotes delimit strings.
    String,
    /// Single quotes delimit character literals, or lifetimes when unclosed.
    CharLiteral,
}

/// How backticks behave in a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backtick {
    /// Backticks have no string meaning.
    None,
    /// Backticks delimit raw strings that may span lines.
    RawString,
    /// Backticks delimit template literals that may span lines.
    Template,
}

/// Outcome of scanning one character in the normal state.
#[derive(Debug, PartialEq, Eq)]
pub enum NormalStep {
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
pub enum LineChars<'a> {
    /// A line of ASCII bytes, where the character index is the byte offset.
    Ascii(&'a [u8]),
    /// The byte offset and character of every character of a line with multibyte characters.
    Decoded(&'a [(usize, char)]),
}

impl<'a> LineChars<'a> {
    /// View the line, decoding it into the buffer only when it has multibyte characters.
    pub fn new(line: &'a str, buffer: &'a mut Vec<(usize, char)>) -> Self {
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
    pub fn get(self, index: usize) -> Option<(usize, char)> {
        match self {
            Self::Ascii(bytes) => bytes.get(index).map(|&byte| (index, char::from(byte))),
            Self::Decoded(chars) => chars.get(index).copied(),
        }
    }

    /// Number of characters in the line.
    #[inline]
    pub const fn len(self) -> usize {
        match self {
            Self::Ascii(bytes) => bytes.len(),
            Self::Decoded(chars) => chars.len(),
        }
    }

    /// Index of the first character at or after `from` that starts at or after the byte offset.
    pub(super) fn index_at_byte(self, from: usize, byte_offset: usize) -> usize {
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

/// Whether the remaining line at the character index starts with `needle`.
pub fn rest_starts_with(chars: LineChars<'_>, index: usize, needle: &str) -> bool {
    needle
        .chars()
        .enumerate()
        .all(|(offset, expected)| char_at(chars, index + offset) == Some(expected))
}

/// The character at the byte-indexed position, if any.
pub(super) fn char_at(chars: LineChars<'_>, position: usize) -> Option<char> {
    chars.get(position).map(|(_, character)| character)
}

/// Whether three consecutive `quote` characters start at `index`.
pub(super) fn is_triple(chars: LineChars<'_>, index: usize, quote: char) -> bool {
    (0..3).all(|offset| {
        chars
            .get(index + offset)
            .is_some_and(|(_, character)| character == quote)
    })
}

/// Number of consecutive `quote` characters starting at `index`.
pub(super) fn quote_run_len(chars: LineChars<'_>, index: usize, quote: char) -> usize {
    let mut length = 0;
    while char_at(chars, index + length) == Some(quote) {
        length += 1;
    }
    length
}

/// Return whether the line ends with an odd number of backslashes (line continuation).
pub(super) fn ends_with_unescaped_backslash(chars: LineChars<'_>) -> bool {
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
