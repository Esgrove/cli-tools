//! Source text access: parsing with `syn`, byte offsets of spans, and checked slicing.
//!
//! `syn` reports token positions as line and character column pairs,
//! and `LineIndex` turns them into byte offsets of the original text.
//! `with_parsed` parses one source text and releases the span data of `proc-macro2` afterwards,
//! so checking many files does not grow the thread's span table without bound.

use std::ops::Range;

use anyhow::{Context, Result, anyhow, bail};
use proc_macro2::{LineColumn, Span};

/// Byte offsets where each line of a source text starts.
pub struct LineIndex<'source> {
    text: &'source str,
    line_starts: Vec<usize>,
}

impl<'source> LineIndex<'source> {
    /// Index the line starts of `text`.
    pub(crate) fn new(text: &'source str) -> Self {
        let mut line_starts = Vec::with_capacity(text.len() / 40 + 1);
        line_starts.push(0);
        line_starts.extend(text.match_indices('\n').map(|(index, _)| index + 1));
        Self { text, line_starts }
    }

    /// Return the byte range a span covers.
    pub(crate) fn range(&self, span: Span) -> Range<usize> {
        self.offset(span.start())..self.offset(span.end())
    }

    /// Return the byte range from the start of `start_span` to the end of `end_span`.
    pub(crate) fn endpoints(&self, start_span: Span, end_span: Span) -> Range<usize> {
        self.offset(start_span.start())..self.offset(end_span.end())
    }

    /// Return the 1-based line number of a byte offset.
    pub(crate) fn line_number(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|&start| start <= offset)
    }

    /// Return `offset`, moved back before a carriage return that it directly follows.
    ///
    /// The span of a line comment such as `//!` includes the carriage return of a CRLF line break,
    /// and a region that started after it would split the line break in two.
    pub fn before_carriage_return(&self, offset: usize) -> usize {
        if self.text.get(..offset).is_some_and(|before| before.ends_with('\r')) {
            offset - 1
        } else {
            offset
        }
    }

    /// Return the length of the indexed text in bytes.
    pub(crate) const fn len(&self) -> usize {
        self.text.len()
    }

    /// Return the byte offset of a 1-based line and 0-based character column.
    fn offset(&self, position: LineColumn) -> usize {
        let Some(&line_start) = self.line_starts.get(position.line.saturating_sub(1)) else {
            return self.text.len();
        };
        if let Some(prefix) = self.text.get(line_start..line_start.saturating_add(position.column))
            && prefix.is_ascii()
        {
            return line_start + position.column;
        }
        let line = self.text.get(line_start..).unwrap_or_default();
        line_start
            + line
                .char_indices()
                .nth(position.column)
                .map_or(line.len(), |(index, _)| index)
    }
}

/// Parse `text` as a Rust file, run `operation` on the syntax tree, and release the span data afterwards.
///
/// Files that start with a byte order mark or a shebang line are rejected,
/// since `syn` strips those before parsing and its positions would no longer match the text.
///
/// # Errors
/// Returns an error if `text` starts with a byte order mark or shebang, fails to parse as Rust,
/// or if `operation` returns an error.
pub fn with_parsed<T>(text: &str, operation: impl FnOnce(&syn::File, &LineIndex<'_>) -> Result<T>) -> Result<T> {
    if text.starts_with('\u{feff}') {
        bail!("files that start with a byte order mark are not supported");
    }
    if text.starts_with("#!") && !text.starts_with("#![") {
        bail!("files that start with a shebang line are not supported");
    }
    let result = match syn::parse_file(text) {
        Ok(file) => operation(&file, &LineIndex::new(text)),
        Err(error) => {
            let start = error.span().start();
            Err(anyhow!(
                "parse error at line {} column {}: {error}",
                start.line,
                start.column + 1
            ))
        }
    };
    proc_macro2::extra::invalidate_current_thread_spans();
    result
}

/// Return the part of `text` in `range`, or an error when the range is not on character boundaries.
///
/// # Errors
/// Returns an error if `range` is out of bounds or does not lie on UTF-8 character boundaries.
pub fn slice(text: &str, range: Range<usize>) -> Result<&str> {
    text.get(range.clone())
        .with_context(|| format!("invalid source range {range:?}"))
}

#[cfg(test)]
mod test_line_index {
    use super::*;

    #[test]
    fn offsets_count_characters_not_bytes() {
        let text = "ä = 1;\nlet b = 2;\n";
        let index = LineIndex::new(text);
        assert_eq!(index.offset(LineColumn { line: 1, column: 1 }), 2);
        assert_eq!(index.offset(LineColumn { line: 2, column: 4 }), 12);
    }

    #[test]
    fn positions_past_the_end_clamp_to_the_text_length() {
        let text = "fn main() {}";
        let index = LineIndex::new(text);
        assert_eq!(index.offset(LineColumn { line: 1, column: 50 }), text.len());
        assert_eq!(index.offset(LineColumn { line: 9, column: 0 }), text.len());
    }

    #[test]
    fn line_numbers_are_one_based() {
        let index = LineIndex::new("a\nb\nc");
        assert_eq!(index.line_number(0), 1);
        assert_eq!(index.line_number(2), 2);
        assert_eq!(index.line_number(4), 3);
    }
}

#[cfg(test)]
mod test_with_parsed {
    use super::*;

    #[test]
    fn reports_parse_errors_with_their_position() {
        let error = with_parsed("fn main( {}\n", |_, _| Ok(())).unwrap_err();
        assert!(error.to_string().starts_with("parse error at line 1"), "{error}");
    }

    #[test]
    fn rejects_byte_order_marks_and_shebang_lines() {
        assert!(with_parsed("\u{feff}fn main() {}\n", |_, _| Ok(())).is_err());
        assert!(with_parsed("#!/usr/bin/env run-cargo-script\nfn main() {}\n", |_, _| Ok(())).is_err());
    }

    #[test]
    fn accepts_inner_attributes_at_the_start() {
        assert!(with_parsed("#![allow(dead_code)]\nfn main() {}\n", |_, _| Ok(())).is_ok());
    }

    #[test]
    fn slice_rejects_ranges_inside_a_character() {
        assert!(slice("ä", 0..1).is_err());
        assert_eq!(slice("ab", 0..1).unwrap(), "a");
    }

    #[test]
    fn before_carriage_return_steps_back_before_crlf_ending() {
        let text = "//! doc\r\nfn main() {}\r\n";
        let index = LineIndex::new(text);
        assert_eq!(index.before_carriage_return(8), 7);
        assert_eq!(index.before_carriage_return(7), 7);
    }
}
