//! Comment extraction and trailing comment detection for the semantic line breaks formatter.
//!
//! Finds line comment blocks and block comments in source files
//! and hands their content to the Markdown splitter.
//! Python docstring parsing and quote placement live in [`super::docstrings`],
//! which this module calls when a triple quoted block opens.
//! Also produces the replacement lines that move a comment sharing a line with code above that code.
//! The scanning this needs lives in [`super::scanner`].

use super::docstrings::{Docstring, docstring_contents};
use super::file_kind::{CommentStyle, FileKind};
use super::literal_syntax::inside_make_definition;
use super::markdown;
use super::markdown::SkipNotice;
use super::options::FormatOptions;
use super::paragraph::Region;
use super::scanner::{JsxFrame, ScanState, scan_line_buffered};
use super::string_syntax::{StringSyntax, string_syntax};
use super::violation::{Violation, ViolationKind};
use cli_tools_common::{leading_whitespace, starts_with_ignore_case};

/// A comment found after code on the same line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrailingComment {
    /// Code part of the line with trailing whitespace removed.
    pub code: String,
    /// Full comment marker preserved from the source line (for example `//`, `///`, or `#`).
    pub marker: String,
    /// Comment text after the marker, trimmed.
    pub text: String,
    /// One based character column of the marker.
    pub column: usize,
}

/// What one pass of the scanner found about every line of a file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LineScan {
    /// Whether the line starts inside a multi line string, template, heredoc, block scalar,
    /// block comment, or uncertain region.
    inside_string: Vec<bool>,
    /// Whether the line starts inside an open block comment.
    inside_block_comment: Vec<bool>,
    /// Byte offset where a trailing comment starts, for the lines that have one.
    comment_start: Vec<Option<usize>>,
    /// Whether a Python line starts in an implicitly continued bracketed expression.
    inside_expression: Vec<bool>,
}

impl LineScan {
    /// Whether the given zero based line starts inside a multi line string or an uncertain region.
    #[must_use]
    pub(super) fn starts_inside_string(&self, index: usize) -> bool {
        self.inside_string.get(index).copied().unwrap_or(false)
    }

    /// Whether the given zero based line starts inside an open block comment.
    #[must_use]
    pub(super) fn starts_inside_block_comment(&self, index: usize) -> bool {
        self.inside_block_comment.get(index).copied().unwrap_or(false)
    }

    /// Whether the line begins in a Python bracketed expression.
    pub(super) fn starts_inside_expression(&self, index: usize) -> bool {
        self.inside_expression.get(index).copied().unwrap_or(false)
    }

    /// Byte offset of a trailing comment on the given zero based line, when present.
    #[must_use]
    pub(super) fn comment_start_at(&self, index: usize) -> Option<usize> {
        self.comment_start.get(index).copied().flatten()
    }
}

/// Scan every line once, recording what both the region split and the trailing comment fix need.
///
/// Both passes drive the same state machine over the same lines,
/// so running it once and keeping both answers halves the character level work for a file.
///
/// Ambiguous slashes can hide string or block comment boundaries,
/// so a line is reported as inside a string when those boundaries cannot be recovered safely.
#[must_use]
pub fn scan_lines(lines: &[&str], kind: FileKind) -> LineScan {
    let count = lines.len();
    let Some(syntax) = string_syntax(kind) else {
        let mut make_depth = 0;
        return LineScan {
            inside_string: lines
                .iter()
                .map(|line| kind == FileKind::Makefile && inside_make_definition(line, &mut make_depth))
                .collect(),
            inside_block_comment: vec![false; count],
            comment_start: vec![None; count],
            inside_expression: Vec::new(),
        };
    };
    let mut scan = LineScan {
        inside_string: Vec::with_capacity(count),
        inside_block_comment: Vec::with_capacity(count),
        comment_start: Vec::with_capacity(count),
        inside_expression: if syntax.python_expressions {
            Vec::with_capacity(count)
        } else {
            Vec::new()
        },
    };
    let mut state = ScanState::Normal;
    let mut characters = Vec::new();
    let mut expression_depth = 0;
    for (index, line) in lines.iter().enumerate() {
        if syntax.python_expressions {
            scan.inside_expression.push(expression_depth > 0);
        }
        let in_block_scalar = match state {
            ScanState::InBlockScalar(indent) => {
                line.trim().is_empty() || leading_whitespace(line).chars().count() > indent
            }
            _ => false,
        };
        let in_block_comment = matches!(state, ScanState::InBlockComment(_))
            || matches!(&state, ScanState::InJsx(frames) if matches!(frames.last(), Some(JsxFrame::BlockComment)));
        scan.inside_block_comment.push(in_block_comment);
        scan.inside_string.push(
            in_block_comment
                || in_block_scalar
                || matches!(
                    &state,
                    ScanState::InString(_)
                        | ScanState::InEscapedString
                        | ScanState::InTripleQuote(_)
                        | ScanState::InRawString(_)
                        | ScanState::InCSharpRawString(_)
                        | ScanState::InVerbatimString { .. }
                        | ScanState::InDelimitedString(_)
                        | ScanState::InTemplate
                        | ScanState::InTemplateFrames(_)
                        | ScanState::InRubyPercent(..)
                        | ScanState::InRubyData
                        | ScanState::InBacktickRaw
                        | ScanState::InHeredoc(_)
                        | ScanState::Uncertain
                )
                || matches!(
                    &state,
                    ScanState::InJsx(frames) if !matches!(frames.last(), Some(JsxFrame::Expression(_)))
                ),
        );
        // A shebang is a comment line of its own, so it holds neither code nor the start of a string.
        // In Rust a first line with "#![" is an inner attribute, which is code.
        let is_inner_attribute = kind == FileKind::Rust && line.starts_with("#![");
        if index == 0 && line.starts_with("#!") && !is_inner_attribute {
            scan.comment_start.push(None);
            continue;
        }
        let result = scan_line_buffered(
            line,
            std::mem::take(&mut state),
            &syntax,
            &mut characters,
            &mut expression_depth,
        );
        state = result.state;
        scan.comment_start.push(result.comment_start);
    }
    scan
}

/// Split source lines into verbatim regions and comment paragraphs.
#[must_use]
pub fn split_source_regions(lines: &[&str], kind: FileKind) -> Vec<Region> {
    split_source_regions_with_notices(lines, kind).0
}

/// Split source lines the same way [`split_source_regions`] does, and also return the skip notices.
#[must_use]
pub fn split_source_regions_with_notices(lines: &[&str], kind: FileKind) -> (Vec<Region>, Vec<SkipNotice>) {
    split_source_regions_scanned_with_notices(lines, kind, &scan_lines(lines, kind))
}

/// Split source lines into verbatim regions and comment paragraphs, reusing an existing scan.
#[must_use]
pub fn split_source_regions_scanned(lines: &[&str], kind: FileKind, scan: &LineScan) -> Vec<Region> {
    split_source_regions_scanned_with_notices(lines, kind, scan).0
}

/// Split source lines the same way [`split_source_regions_scanned`] does, and also return the skip notices.
#[must_use]
pub fn split_source_regions_scanned_with_notices(
    lines: &[&str],
    kind: FileKind,
    scan: &LineScan,
) -> (Vec<Region>, Vec<SkipNotice>) {
    let style = kind.comment_style();
    let count = lines.len();
    let inside_string = &scan.inside_string;
    let mut regions = Vec::new();
    let mut notices = Vec::new();
    let mut index = 0;
    while index < count {
        let Some(line) = lines.get(index) else {
            break;
        };
        if inside_string.get(index).copied().unwrap_or(false) {
            regions.push(Region::Verbatim {
                start: index,
                end: index + 1,
            });
            index += 1;
            continue;
        }
        let trimmed = line.trim_start();

        if style.docstrings
            && let Some(end) = docstring_regions(lines, index, scan, &mut regions, &mut notices)
        {
            index = end;
            continue;
        }

        if let Some(block) = style.block
            && trimmed.starts_with(block.open)
        {
            let nested = string_syntax(kind).is_some_and(|syntax| syntax.nested_block_comments);
            let end = block_comment_regions(
                lines,
                index,
                block.open,
                block.close,
                block.continuation,
                nested,
                &mut regions,
                &mut notices,
            );
            index = end;
            continue;
        }

        if let Some(marker) = line_marker(trimmed, style.line_markers) {
            let indent = leading_whitespace(line);
            let end = lines
                .iter()
                .enumerate()
                .skip(index)
                .find(|(_, candidate)| {
                    leading_whitespace(candidate) != indent
                        || line_marker(candidate.trim_start(), style.line_markers) != Some(marker)
                })
                .map_or(count, |(position, _)| position);
            let contents: Vec<&str> = lines
                .get(index..end)
                .unwrap_or_default()
                .iter()
                .map(|comment| comment_content(comment.trim_start(), marker))
                .collect();
            let prefix = format!("{indent}{marker} ");
            let (paragraph_regions, paragraph_notices) =
                markdown::split_paragraphs_with_notices(&contents, &prefix, index, false);
            regions.extend(paragraph_regions);
            notices.extend(paragraph_notices);
            index = end;
            continue;
        }

        regions.push(Region::Verbatim {
            start: index,
            end: index + 1,
        });
        index += 1;
    }
    (regions, notices)
}

/// Find trailing comments and build replacement line pairs for each affected line.
///
/// Returns one entry per input line, `Some((comment_line, code_line))` for lines to split,
/// and the violations found.
#[must_use]
pub fn fix_trailing_comments(
    lines: &[&str],
    kind: FileKind,
    options: &FormatOptions,
) -> (Vec<Option<(String, String)>>, Vec<Violation>) {
    fix_trailing_comments_scanned(lines, kind, options, &scan_lines(lines, kind))
}

/// Find the trailing comments and build the replacement lines, reusing an existing scan.
#[must_use]
pub fn fix_trailing_comments_scanned(
    lines: &[&str],
    kind: FileKind,
    options: &FormatOptions,
    scan: &LineScan,
) -> (Vec<Option<(String, String)>>, Vec<Violation>) {
    let mut replacements = vec![None; lines.len()];
    let mut violations = Vec::new();
    let Some(syntax) = string_syntax(kind).filter(|syntax| syntax.supports_trailing_comments) else {
        return (replacements, violations);
    };
    let style = kind.comment_style();
    for (index, line) in lines.iter().enumerate() {
        // This pass works line by line, so an unselected line can be passed over exactly
        // rather than by the paragraph the prose pass has to take or leave as a whole.
        if !options.line_ranges.contains_line(index + 1) {
            continue;
        }
        let Some(comment_start) = scan.comment_start.get(index).copied().flatten() else {
            continue;
        };
        let Some(trailing) = trailing_comment(line, comment_start, &syntax, &style) else {
            continue;
        };
        if is_directive(&trailing.text, options) {
            continue;
        }
        // A line that continues the one above, or continues onto the next line with a backslash,
        // has no safe way to move its trailing comment above the code without changing line splicing.
        if continues_previous_line(lines, index) || continues_onto_next_line(line) {
            violations.push(Violation {
                line: index + 1,
                column: Some(trailing.column),
                kind: ViolationKind::TrailingComment,
                message: "comment shares a line with code inside a line continuation".into(),
                fixable: false,
            });
            continue;
        }
        if scan.starts_inside_string(index) && !scan.starts_inside_block_comment(index) {
            violations.push(Violation {
                line: index + 1,
                column: Some(trailing.column),
                kind: ViolationKind::TrailingComment,
                message: "comment shares a line with code that closes a multiline literal".into(),
                fixable: false,
            });
            continue;
        }
        if scan.starts_inside_block_comment(index)
            && style.block.is_some_and(|block| trailing.text.contains(block.close))
        {
            violations.push(Violation {
                line: index + 1,
                column: Some(trailing.column),
                kind: ViolationKind::TrailingComment,
                message: "comment shares a line with code ending a block comment and contains its closing marker"
                    .into(),
                fixable: false,
            });
            continue;
        }
        // A comment moved above a line that already has a comment above it joins that comment block,
        // and the reflow then merges two separate notes into one sentence.
        // The move is reported so the line can be fixed by hand, but it is not made automatically.
        if has_comment_line_above(lines, index, &style, scan) {
            violations.push(Violation {
                line: index + 1,
                column: Some(trailing.column),
                kind: ViolationKind::TrailingComment,
                message: "comment shares a line with code, a comment already sits above it".into(),
                fixable: false,
            });
            continue;
        }
        let indent = leading_whitespace(line);
        let comment_line = format!("{indent}{} {}", trailing.marker, trailing.text);
        violations.push(Violation {
            line: index + 1,
            column: Some(trailing.column),
            kind: ViolationKind::TrailingComment,
            message: "comment shares a line with code, move it to its own line above".into(),
            fixable: true,
        });
        if let Some(slot) = replacements.get_mut(index) {
            *slot = Some((comment_line, trailing.code));
        }
    }
    (replacements, violations)
}

/// The line comment marker the trimmed line starts with, when followed by whitespace or the end of the line.
pub(super) fn line_marker<'a>(trimmed: &str, markers: &[&'a str]) -> Option<&'a str> {
    markers.iter().copied().find(|marker| {
        trimmed
            .strip_prefix(marker)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    })
}

/// Whether the line at `index` continues the line above it, which ends in a backslash.
fn continues_previous_line(lines: &[&str], index: usize) -> bool {
    index
        .checked_sub(1)
        .and_then(|previous| lines.get(previous))
        .is_some_and(|line| continues_onto_next_line(line))
}

/// Whether `line` ends with a trailing backslash line continuation.
fn continues_onto_next_line(line: &str) -> bool {
    line.trim_end().ends_with('\\')
}

/// Whether a line comment already sits directly above the given line.
///
/// A comment moved above such a line would be reflowed together with the comment above it,
/// which merges two separate notes into one sentence, so those lines are reported but not fixed.
fn has_comment_line_above(lines: &[&str], index: usize, style: &CommentStyle, scan: &LineScan) -> bool {
    let Some(previous) = index.checked_sub(1) else {
        return false;
    };
    if scan.starts_inside_string(previous) && !scan.starts_inside_block_comment(previous) {
        return false;
    }
    lines
        .get(previous)
        .is_some_and(|line| line_marker(line.trim_start(), style.line_markers).is_some())
}

/// Split a line at a comment marker byte offset into code, preserved marker, and comment text.
///
/// Doxygen post-member doc comments (`///<` and `//!<`) document the preceding member on the same line,
/// so moving them above would change what they document.
/// They return `None`.
fn trailing_comment(
    line: &str,
    comment_start: usize,
    syntax: &StringSyntax,
    style: &CommentStyle,
) -> Option<TrailingComment> {
    let code = line.get(..comment_start)?.trim_end();
    if code.is_empty() {
        return None;
    }
    let rest = line.get(comment_start..)?;
    if rest.starts_with("///<") || rest.starts_with("//!<") {
        return None;
    }
    let marker = line_marker(rest, style.line_markers).unwrap_or(syntax.line_marker);
    let text = rest.get(marker.len()..)?.trim();
    if text.is_empty() {
        return None;
    }
    let column = line.get(..comment_start)?.chars().count() + 1;
    Some(TrailingComment {
        code: code.to_string(),
        marker: marker.to_string(),
        text: text.to_string(),
        column,
    })
}

/// Whether the comment text is a directive for another tool.
fn is_directive(text: &str, options: &FormatOptions) -> bool {
    let normalized = text.trim_start_matches(['!', '/', '#', '-', ' ']);
    options
        .directive_prefixes
        .iter()
        .any(|prefix| starts_with_ignore_case(normalized, prefix))
}

/// Comment content after the marker and a single space.
fn comment_content<'a>(trimmed: &'a str, marker: &str) -> &'a str {
    let rest = trimmed.strip_prefix(marker).unwrap_or(trimmed);
    rest.strip_prefix(' ').unwrap_or(rest)
}

/// Whether a block comment line starts with the continuation marker as a marker of its own.
///
/// The marker has to stand alone, followed by whitespace or the end of the line,
/// since a line such as "*emphasis* text" starts with Markdown emphasis rather than a marker.
fn starts_with_continuation_marker(line: &str, continuation: &str) -> bool {
    line.trim_start()
        .strip_prefix(continuation)
        .is_some_and(|rest| rest.chars().next().is_none_or(char::is_whitespace))
}

/// Add regions for a block comment starting at `index` and return the index after it.
#[expect(
    clippy::too_many_arguments,
    reason = "scanning needs the lines and the comment syntax"
)]
fn block_comment_regions(
    lines: &[&str],
    index: usize,
    open: &str,
    close: &str,
    continuation: &str,
    nested: bool,
    regions: &mut Vec<Region>,
    notices: &mut Vec<SkipNotice>,
) -> usize {
    let Some(first) = lines.get(index) else {
        return index + 1;
    };
    let after_open = first.trim_start().get(open.len()..).unwrap_or_default();
    let depth_after_first = advance_block_comment_depth(after_open, 1, open, close, nested);
    if depth_after_first == 0 || after_open.contains(close) {
        // Either closed on the opening line, or closed and reopened mid-line.
        // Leave the opening line verbatim and let the line scanner protect any reopened block.
        regions.push(Region::Verbatim {
            start: index,
            end: index + 1,
        });
        return index + 1;
    }
    regions.push(Region::Verbatim {
        start: index,
        end: index + 1,
    });
    let mut depth = depth_after_first;
    let mut close_index = lines.len();
    for (position, candidate) in lines.iter().enumerate().skip(index + 1) {
        depth = advance_block_comment_depth(candidate, depth, open, close, nested);
        if depth == 0 {
            close_index = position;
            break;
        }
    }

    let mut inner = index + 1;
    while inner < close_index {
        let Some(line) = lines.get(inner) else {
            break;
        };
        let indent = leading_whitespace(line);
        let has_marker = starts_with_continuation_marker(line, continuation);
        let group_end = lines
            .iter()
            .enumerate()
            .skip(inner)
            .take_while(|(position, candidate)| {
                *position < close_index
                    && leading_whitespace(candidate) == indent
                    && starts_with_continuation_marker(candidate, continuation) == has_marker
            })
            .last()
            .map_or(inner + 1, |(position, _)| position + 1);
        let contents: Vec<&str> = lines
            .get(inner..group_end)
            .unwrap_or_default()
            .iter()
            .map(|line| {
                let trimmed = line.trim_start();
                if has_marker {
                    comment_content(trimmed, continuation)
                } else {
                    trimmed
                }
            })
            .collect();
        let prefix = if has_marker {
            format!("{indent}{continuation} ")
        } else {
            indent.to_string()
        };
        let (paragraph_regions, paragraph_notices) =
            markdown::split_paragraphs_with_notices(&contents, &prefix, inner, false);
        regions.extend(paragraph_regions);
        notices.extend(paragraph_notices);
        inner = group_end;
    }
    if close_index < lines.len() {
        regions.push(Region::Verbatim {
            start: close_index,
            end: close_index + 1,
        });
    }
    (close_index + 1).min(lines.len().max(index + 1))
}

/// Update block comment nesting depth across a slice of text.
fn advance_block_comment_depth(text: &str, mut depth: usize, open: &str, close: &str, nested: bool) -> usize {
    let mut offset = 0;
    while offset < text.len() && depth > 0 {
        let rest = text.get(offset..).unwrap_or_default();
        if rest.starts_with(close) {
            depth -= 1;
            offset += close.len();
        } else if nested && rest.starts_with(open) {
            depth += 1;
            offset += open.len();
        } else if let Some(character) = rest.chars().next() {
            offset += character.len_utf8();
        } else {
            break;
        }
    }
    depth
}

/// Add regions for a Python docstring starting at `index`, returning the index after it when one was found.
fn docstring_regions(
    lines: &[&str],
    index: usize,
    scan: &LineScan,
    regions: &mut Vec<Region>,
    notices: &mut Vec<SkipNotice>,
) -> Option<usize> {
    let docstring = Docstring::at_scanned(lines, index, scan)?;
    let indent = docstring.indent;
    let quote = docstring.quote;
    let close_index = docstring.close_line;
    let closing_has_content = docstring.closing_shares_line();

    let contents = docstring_contents(lines, &docstring);
    let content_start = if docstring.opening_shares_line() {
        index
    } else {
        regions.push(Region::Verbatim {
            start: index,
            end: index + 1,
        });
        index + 1
    };

    let (mut inner, inner_notices) = markdown::split_paragraphs_with_notices(&contents, indent, content_start, false);
    for region in &mut inner {
        if let Region::Paragraph(paragraph) = region {
            if paragraph.start_line == index && docstring.opening_shares_line() {
                let extra_prefix = paragraph
                    .first_prefix
                    .strip_prefix(indent)
                    .unwrap_or(&paragraph.first_prefix);
                paragraph.first_prefix = format!("{indent}{}{quote}{extra_prefix}", docstring.string_prefix);
            }
            if closing_has_content && paragraph.end_line == close_index + 1 {
                paragraph.last_suffix = quote.to_string();
            }
        }
    }
    regions.extend(inner);
    notices.extend(inner_notices);
    if !closing_has_content {
        regions.push(Region::Verbatim {
            start: close_index,
            end: close_index + 1,
        });
    }
    Some(close_index + 1)
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::{FileKind, FormatOptions, Region, Violation, fix_trailing_comments};
    use crate::paragraph::Paragraph;

    /// Build a verbatim region for the given half open range.
    pub const fn verbatim_region(start: usize, end: usize) -> Region {
        Region::Verbatim { start, end }
    }

    /// The paragraph inside a region, panicking when the region is verbatim.
    pub fn paragraph(region: &Region) -> &Paragraph {
        match region {
            Region::Paragraph(paragraph) => paragraph,
            Region::Verbatim { start, end } => panic!("expected a paragraph, got verbatim {start}..{end}"),
        }
    }

    /// Half open line range covered by a region.
    pub const fn range(region: &Region) -> (usize, usize) {
        match region {
            Region::Verbatim { start, end } => (*start, *end),
            Region::Paragraph(paragraph) => (paragraph.start_line, paragraph.end_line),
        }
    }

    /// Assert that the regions cover `0..count` exactly once and in order.
    pub fn assert_tiles(regions: &[Region], count: usize) {
        let mut expected_start = 0;
        for region in regions {
            let (start, end) = range(region);
            assert_eq!(
                start, expected_start,
                "region {region:?} does not start where the previous one ended"
            );
            assert!(end > start, "region {region:?} is empty");
            expected_start = end;
        }
        assert_eq!(expected_start, count, "regions do not reach the end of the input");
    }

    /// Whether each line starts inside a multi line string.
    pub fn lines_inside_strings(lines: &[&str], kind: FileKind) -> Vec<bool> {
        super::scan_lines(lines, kind).inside_string
    }

    /// Run the trailing comment scanner with default options.
    pub fn fix(lines: &[&str], kind: FileKind) -> (Vec<Option<(String, String)>>, Vec<Violation>) {
        fix_trailing_comments(lines, kind, &FormatOptions::default())
    }

    /// The replacement for a single line, when one was produced.
    pub fn replacement(line: &str, kind: FileKind) -> Option<(String, String)> {
        let (replacements, _) = fix(&[line], kind);
        replacements.into_iter().next().flatten()
    }

    /// A replacement pair built from string literals.
    pub fn pair(comment: &str, code: &str) -> (String, String) {
        (comment.to_string(), code.to_string())
    }

    /// Indices of the lines that received a replacement.
    pub fn replaced_indices(lines: &[&str], kind: FileKind) -> Vec<usize> {
        let (replacements, _) = fix(lines, kind);
        replacements
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.as_ref().map(|_| index))
            .collect()
    }
}

#[cfg(test)]
mod test_comment_blocks {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn doc_comment_block_forms_one_paragraph() {
        let regions = split_source_regions(&["/// foo", "/// bar", "/// baz"], FileKind::Rust);
        assert_eq!(regions.len(), 1);
        let block = paragraph(&regions[0]);
        assert_eq!(block.first_prefix, "/// ");
        assert_eq!(block.rest_prefix, "/// ");
        assert_eq!(block.lines, vec!["foo", "bar", "baz"]);
        assert_eq!((block.start_line, block.end_line), (0, 3));
    }

    #[test]
    fn blank_doc_comment_line_splits_paragraphs() {
        let regions = split_source_regions(&["/// foo", "///", "/// bar"], FileKind::Rust);
        assert_eq!(regions.len(), 3);
        assert_eq!(paragraph(&regions[0]).lines, vec!["foo"]);
        assert_eq!(regions[1], verbatim_region(1, 2));
        assert_eq!(paragraph(&regions[2]).lines, vec!["bar"]);
    }

    #[test]
    fn line_comment_block_ends_at_code() {
        let regions = split_source_regions(&["// a", "// b", "let x = 1;", "// c"], FileKind::Rust);
        assert_eq!(regions.len(), 3);
        let first = paragraph(&regions[0]);
        assert_eq!(first.first_prefix, "// ");
        assert_eq!(first.lines, vec!["a", "b"]);
        assert_eq!(regions[1], verbatim_region(2, 3));
        assert_eq!(paragraph(&regions[2]).lines, vec!["c"]);
    }

    #[test]
    fn indented_comment_block_keeps_indentation_in_prefix() {
        let lines = ["fn main() {", "    // a", "    // b", "    let x = 1;", "}"];
        let regions = split_source_regions(&lines, FileKind::Rust);
        assert_eq!(regions[0], verbatim_region(0, 1));
        let block = paragraph(&regions[1]);
        assert_eq!(block.first_prefix, "    // ");
        assert_eq!(block.lines, vec!["a", "b"]);
        assert_eq!(regions[2], verbatim_region(3, 4));
        assert_eq!(regions[3], verbatim_region(4, 5));
    }

    #[test]
    fn comment_block_splits_when_indentation_changes() {
        let regions = split_source_regions(&["// a", "    // b"], FileKind::Rust);
        assert_eq!(regions.len(), 2);
        assert_eq!(paragraph(&regions[0]).first_prefix, "// ");
        assert_eq!(paragraph(&regions[1]).first_prefix, "    // ");
    }

    #[test]
    fn marker_without_space_is_verbatim() {
        assert_eq!(
            split_source_regions(&["///Foo"], FileKind::Rust),
            vec![verbatim_region(0, 1)]
        );
        assert_eq!(
            split_source_regions(&["//Foo"], FileKind::Rust),
            vec![verbatim_region(0, 1)]
        );
    }

    #[test]
    fn inner_and_outer_doc_comments_are_separate_paragraphs() {
        let regions = split_source_regions(&["//! crate docs", "/// item docs"], FileKind::Rust);
        assert_eq!(regions.len(), 2);
        assert_eq!(paragraph(&regions[0]).first_prefix, "//! ");
        assert_eq!(paragraph(&regions[0]).lines, vec!["crate docs"]);
        assert_eq!(paragraph(&regions[1]).first_prefix, "/// ");
        assert_eq!(paragraph(&regions[1]).lines, vec!["item docs"]);
    }

    #[test]
    fn heading_inside_doc_comment_is_verbatim() {
        let lines = ["/// Does a thing.", "///", "/// # Errors", "///", "/// Fails when x."];
        let regions = split_source_regions(&lines, FileKind::Rust);
        assert_eq!(regions.len(), 5);
        assert_eq!(paragraph(&regions[0]).lines, vec!["Does a thing."]);
        assert_eq!(regions[1], verbatim_region(1, 2));
        assert_eq!(regions[2], verbatim_region(2, 3));
        assert_eq!(regions[3], verbatim_region(3, 4));
        assert_eq!(paragraph(&regions[4]).lines, vec!["Fails when x."]);
    }

    #[test]
    fn fenced_code_inside_doc_comment_is_verbatim() {
        let lines = ["/// Example:", "/// ```", "/// let x = 1;", "/// ```", "/// Done."];
        let regions = split_source_regions(&lines, FileKind::Rust);
        assert_eq!(regions.len(), 3);
        assert_eq!(paragraph(&regions[0]).lines, vec!["Example:"]);
        assert_eq!(regions[1], verbatim_region(1, 4));
        assert_eq!(paragraph(&regions[2]).lines, vec!["Done."]);
    }

    #[test]
    fn block_comment_has_verbatim_delimiters_and_star_prefixed_paragraph() {
        let regions = split_source_regions(&["/*", " * text here", " * and more", " */"], FileKind::Rust);
        assert_eq!(regions.len(), 3);
        assert_eq!(regions[0], verbatim_region(0, 1));
        let body = paragraph(&regions[1]);
        assert_eq!(body.first_prefix, " * ");
        assert_eq!(body.rest_prefix, " * ");
        assert_eq!(body.lines, vec!["text here", "and more"]);
        assert_eq!((body.start_line, body.end_line), (1, 3));
        assert_eq!(regions[2], verbatim_region(3, 4));
    }

    #[test]
    fn block_comment_without_continuation_markers_uses_indent_prefix() {
        let regions = split_source_regions(&["/*", "   plain text", "*/"], FileKind::CLike);
        let body = paragraph(&regions[1]);
        assert_eq!(body.first_prefix, "   ");
        assert_eq!(body.lines, vec!["plain text"]);
        assert_eq!(regions[2], verbatim_region(2, 3));
    }

    #[test]
    fn emphasis_at_the_start_of_a_block_comment_line_is_not_a_continuation_marker() {
        let regions = split_source_regions(&["/*", "    *emphasis* text", "*/"], FileKind::Rust);
        let body = paragraph(&regions[1]);
        assert_eq!(body.first_prefix, "    ");
        assert_eq!(body.lines, vec!["*emphasis* text"]);
    }

    #[test]
    fn bare_continuation_marker_line_keeps_its_marker() {
        let regions = split_source_regions(&["/*", " * text", " *", " * more", " */"], FileKind::Rust);
        let body = paragraph(&regions[1]);
        assert_eq!(body.first_prefix, " * ");
        assert_eq!(body.lines, vec!["text"]);
    }

    #[test]
    fn one_line_block_comment_is_verbatim() {
        let regions = split_source_regions(&["/* x */", "let y = 1;"], FileKind::Rust);
        assert_eq!(regions, vec![verbatim_region(0, 1), verbatim_region(1, 2)]);
    }

    #[test]
    fn regions_tile_a_mixed_rust_file() {
        let lines = [
            "//! Module docs.",
            "",
            "use std::fs;",
            "",
            "/// Does a thing.",
            "///",
            "/// # Errors",
            "///",
            "/// Fails when x.",
            "pub fn thing() {",
            "    // Local comment",
            "    // continues here.",
            "    let x = 1;",
            "    /*",
            "     * Block text.",
            "     */",
            "}",
        ];
        let regions = split_source_regions(&lines, FileKind::Rust);
        assert_tiles(&regions, lines.len());
        let paragraph_count = regions
            .iter()
            .filter(|region| matches!(region, Region::Paragraph(_)))
            .count();
        assert_eq!(paragraph_count, 5);
    }
}

#[cfg(test)]
mod test_docstrings {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn docstring_with_summary_on_opening_line() {
        let lines = ["def f():", "    \"\"\"Summary line.", "    More body.", "    \"\"\""];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_eq!(regions.len(), 3);
        assert_eq!(regions[0], verbatim_region(0, 1));
        let body = paragraph(&regions[1]);
        assert_eq!(body.first_prefix, "    \"\"\"");
        assert_eq!(body.rest_prefix, "    ");
        assert_eq!(body.last_suffix, "");
        assert_eq!(body.lines, vec!["Summary line.", "More body."]);
        assert_eq!((body.start_line, body.end_line), (1, 3));
        assert_eq!(regions[2], verbatim_region(3, 4));
    }

    #[test]
    fn docstring_with_quotes_on_their_own_lines() {
        let lines = ["    \"\"\"", "    Body text.", "    \"\"\""];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_eq!(regions.len(), 3);
        assert_eq!(regions[0], verbatim_region(0, 1));
        let body = paragraph(&regions[1]);
        assert_eq!(body.first_prefix, "    ");
        assert_eq!(body.lines, vec!["Body text."]);
        assert_eq!(regions[2], verbatim_region(2, 3));
    }

    #[test]
    fn closing_quotes_on_content_line_become_suffix() {
        let lines = ["    \"\"\"Summary line.", "    more text.\"\"\""];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_eq!(regions.len(), 1);
        let body = paragraph(&regions[0]);
        assert_eq!(body.first_prefix, "    \"\"\"");
        assert_eq!(body.last_suffix, "\"\"\"");
        assert_eq!(body.lines, vec!["Summary line.", "more text."]);
        assert_eq!((body.start_line, body.end_line), (0, 2));
    }

    #[test]
    fn one_line_docstring_is_verbatim() {
        let regions = split_source_regions(&["    \"\"\"Just this.\"\"\""], FileKind::Python);
        assert_eq!(regions, vec![verbatim_region(0, 1)]);
    }

    #[test]
    fn raw_docstring_prefix_is_kept_in_first_prefix() {
        let lines = ["    r\"\"\"Summary.", "    \"\"\""];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_eq!(paragraph(&regions[0]).first_prefix, "    r\"\"\"");
    }

    #[test]
    fn single_quoted_docstring_is_recognized() {
        let lines = ["'''Summary.", "More.", "'''"];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_eq!(paragraph(&regions[0]).first_prefix, "'''");
        assert_eq!(paragraph(&regions[0]).lines, vec!["Summary.", "More."]);
        assert_eq!(regions[1], verbatim_region(2, 3));
    }

    #[test]
    fn deeper_indented_body_lines_after_blank_are_verbatim() {
        let lines = [
            "    \"\"\"Summary.",
            "",
            "    Args:",
            "",
            "        x: The value.",
            "    \"\"\"",
        ];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_tiles(&regions, lines.len());
        assert_eq!(paragraph(&regions[0]).lines, vec!["Summary."]);
        assert_eq!(regions[1], verbatim_region(1, 2));
        assert_eq!(paragraph(&regions[2]).lines, vec!["Args:"]);
        assert_eq!(regions[3], verbatim_region(3, 4));
        assert_eq!(regions[4], verbatim_region(4, 5));
        assert_eq!(regions[5], verbatim_region(5, 6));
    }

    #[test]
    fn deeper_indented_body_lines_directly_after_section_header_are_verbatim() {
        let lines = [
            "    \"\"\"Summary.",
            "",
            "    Args:",
            "        x: The value.",
            "    \"\"\"",
        ];
        let regions = split_source_regions(&lines, FileKind::Python);
        assert_tiles(&regions, lines.len());
        assert_eq!(paragraph(&regions[2]).lines, vec!["Args:"]);
        assert_eq!(regions[3], verbatim_region(3, 4));
    }

    #[test]
    fn python_comment_block_is_a_paragraph() {
        let regions = split_source_regions(&["# a", "# b", "x = 1"], FileKind::Python);
        assert_eq!(paragraph(&regions[0]).first_prefix, "# ");
        assert_eq!(paragraph(&regions[0]).lines, vec!["a", "b"]);
        assert_eq!(regions[1], verbatim_region(2, 3));
    }
}

#[cfg(test)]
mod test_comment_above_code {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn a_comment_directly_above_the_code_blocks_the_move() {
        let lines = [
            "// Various dotted prefixes all below threshold of 15",
            "let x = 1; // 6 chars",
        ];
        let (replacements, violations) = fix(&lines, FileKind::Rust);
        assert!(replacements.iter().all(Option::is_none));
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].kind, ViolationKind::TrailingComment);
        assert_eq!(violations[0].line, 2);
        assert!(!violations[0].fixable);
        assert!(violations[0].message.contains("a comment already sits above it"));
    }

    #[test]
    fn a_doc_comment_above_the_code_also_blocks_the_move() {
        let lines = ["/// documented", "let x = 1; // note"];
        let (replacements, violations) = fix(&lines, FileKind::Rust);
        assert!(replacements.iter().all(Option::is_none));
        assert!(!violations[0].fixable);
    }

    #[test]
    fn a_blank_line_above_the_code_still_allows_the_move() {
        let lines = ["// a note", "", "let x = 1; // 6 chars"];
        let (replacements, violations) = fix(&lines, FileKind::Rust);
        assert_eq!(replacements[2], Some(pair("// 6 chars", "let x = 1;")));
        assert!(violations[0].fixable);
    }

    #[test]
    fn code_above_the_code_still_allows_the_move() {
        let lines = ["let y = 2;", "let x = 1; // 6 chars"];
        let (replacements, _) = fix(&lines, FileKind::Rust);
        assert_eq!(replacements[1], Some(pair("// 6 chars", "let x = 1;")));
    }

    #[test]
    fn the_first_line_of_a_file_still_allows_the_move() {
        assert_eq!(
            replacement("let x = 1; // one", FileKind::Rust),
            Some(pair("// one", "let x = 1;"))
        );
    }

    #[test]
    fn a_hash_comment_above_the_code_blocks_the_move() {
        let lines = ["# a note", "value = 1  # 6 chars"];
        let (replacements, violations) = fix(&lines, FileKind::Python);
        assert!(replacements.iter().all(Option::is_none));
        assert!(!violations[0].fixable);
    }

    #[test]
    fn a_comment_inside_a_string_above_the_code_does_not_block_the_move() {
        let lines = ["let text = \"", "// not a comment", "\";", "let x = 1; // note"];
        let (replacements, _) = fix(&lines, FileKind::Rust);
        assert_eq!(replacements[3], Some(pair("// note", "let x = 1;")));
    }
}

#[cfg(test)]
mod test_trailing_rust {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn trailing_comments_stay_on_the_line_that_closes_a_literal() {
        for (name, kind, source) in [
            ("Rust string", FileKind::Rust, "let text = \"first\nsecond\"; // note\n"),
            (
                "Rust raw string",
                FileKind::Rust,
                "let text = r#\"first\nsecond\"#; // note\n",
            ),
            ("Go raw string", FileKind::Go, "const text = `first\nsecond` // note\n"),
            (
                "JS template",
                FileKind::JavaScript,
                "const text = `first\nsecond`; // note\n",
            ),
        ] {
            let mut options = FormatOptions::default();
            options.rules.trailing_comment = true;
            let formatted = crate::format(source, kind, &options);
            assert_eq!(formatted.fixed_text.as_deref().unwrap_or(source), source, "{name}");
            assert_eq!(formatted.violations.len(), 1, "{name}");
            assert!(!formatted.violations[0].fixable, "{name}");
        }
    }

    #[test]
    fn simple_trailing_comment_is_split_and_reported() {
        let (replacements, violations) = fix(&["let x = 1; // one"], FileKind::Rust);
        assert_eq!(replacements, vec![Some(pair("// one", "let x = 1;"))]);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].line, 1);
        assert_eq!(violations[0].column, Some(12));
        assert_eq!(violations[0].kind, ViolationKind::TrailingComment);
        assert!(violations[0].fixable);
    }

    #[test]
    fn indentation_is_preserved_in_both_lines() {
        assert_eq!(
            replacement("    let x = 1; // one", FileKind::Rust),
            Some(pair("    // one", "    let x = 1;"))
        );
    }

    #[test]
    fn comment_after_string_containing_url_is_detected() {
        assert_eq!(
            replacement("let s = \"http://x\"; // c", FileKind::Rust),
            Some(pair("// c", "let s = \"http://x\";"))
        );
    }

    #[test]
    fn markers_inside_strings_are_ignored() {
        assert_eq!(replacement("let s = \"a // b\";", FileKind::Rust), None);
        assert_eq!(replacement("foo(\"a://b\")", FileKind::Rust), None);
        assert_eq!(replacement("let s = \"a \\\" // b\";", FileKind::Rust), None);
    }

    #[test]
    fn url_in_code_is_not_a_comment() {
        assert_eq!(replacement("let u = http://x;", FileKind::Rust), None);
    }

    #[test]
    fn raw_string_across_lines_hides_markers_until_closed() {
        let lines = ["let s = r#\"first // no", "second // no", "\"#; // c"];
        assert_eq!(replaced_indices(&lines, FileKind::Rust), [] as [usize; 0]);
        let (replacements, violations) = fix(&lines, FileKind::Rust);
        assert_eq!(replacements[2], None);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].line, 3);
    }

    #[test]
    fn plain_string_across_lines_hides_markers() {
        let lines = ["let s = \"first // no", "second\"; // c"];
        assert_eq!(replaced_indices(&lines, FileKind::Rust), [] as [usize; 0]);
    }

    #[test]
    fn char_literal_and_lifetime_do_not_confuse_scanner() {
        assert_eq!(
            replacement("if c == '/' { } // x", FileKind::Rust),
            Some(pair("// x", "if c == '/' { }"))
        );
        assert_eq!(
            replacement("fn f<'a>(x: &'a str) {} // x", FileKind::Rust),
            Some(pair("// x", "fn f<'a>(x: &'a str) {}"))
        );
        assert_eq!(
            replacement("let q = '\\''; // x", FileKind::Rust),
            Some(pair("// x", "let q = '\\'';"))
        );
    }

    #[test]
    fn directives_are_left_alone() {
        assert_eq!(replacement("x(); // clippy::foo", FileKind::Rust), None);
        assert_eq!(replacement("x(); // SAFETY: fine", FileKind::Rust), None);
        assert_eq!(replacement("x(); // noqa", FileKind::Rust), None);
        assert_eq!(replacement("x(); // rustfmt::skip", FileKind::Rust), None);
        let (_, violations) = fix(&["x(); // clippy::foo"], FileKind::Rust);
        assert_eq!(violations, [] as [Violation; 0]);
    }

    #[test]
    fn pure_comment_lines_produce_no_replacement() {
        assert_eq!(replacement("// only a comment", FileKind::Rust), None);
        assert_eq!(replacement("    /// doc comment", FileKind::Rust), None);
        assert_eq!(replacement("let x = 1; //", FileKind::Rust), None);
    }

    #[test]
    fn closing_brace_with_comment_is_detected() {
        assert_eq!(replacement("} // end", FileKind::Rust), Some(pair("// end", "}")));
    }

    #[test]
    fn block_comment_before_line_comment_is_skipped() {
        assert_eq!(
            replacement("let x = 1; /* a */ // c", FileKind::Rust),
            Some(pair("// c", "let x = 1; /* a */"))
        );
        assert_eq!(replacement("let x = 1; /* // not */", FileKind::Rust), None);
    }

    #[test]
    fn nested_block_comment_across_lines_hides_markers() {
        let lines = ["/* outer /* inner", "*/ still // no", "*/ let x = 1; // c"];
        assert_eq!(replaced_indices(&lines, FileKind::Rust), vec![2]);
    }

    #[test]
    fn one_entry_per_input_line() {
        let lines = ["let a = 1; // a", "let b = 2;", "let c = 3; // c"];
        let (replacements, violations) = fix(&lines, FileKind::Rust);
        assert_eq!(replacements.len(), 3);
        assert!(replacements[0].is_some());
        assert!(replacements[1].is_none());
        assert!(replacements[2].is_some());
        assert_eq!(
            violations.iter().map(|violation| violation.line).collect::<Vec<_>>(),
            vec![1, 3]
        );
    }
}

#[cfg(test)]
mod test_trailing_python {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn hash_inside_string_is_ignored_and_comment_after_it_detected() {
        assert_eq!(
            replacement("s = \"#nope\"  # yes", FileKind::Python),
            Some(pair("# yes", "s = \"#nope\""))
        );
        assert_eq!(
            replacement("s = '#nope'  # yes", FileKind::Python),
            Some(pair("# yes", "s = '#nope'"))
        );
        assert_eq!(replacement("s = \"#nope\"", FileKind::Python), None);
    }

    #[test]
    fn triple_quoted_string_across_lines_hides_hashes() {
        let lines = ["x = \"\"\"", "# not a comment", "\"\"\"", "y = 1  # c"];
        assert_eq!(replaced_indices(&lines, FileKind::Python), vec![3]);
        let single = ["x = '''", "# not a comment", "'''", "y = 1  # c"];
        assert_eq!(replaced_indices(&single, FileKind::Python), vec![3]);
    }

    #[test]
    fn nested_f_string_quotes_do_not_end_the_outer_string() {
        assert_eq!(
            replacement(r#"q1 = f"{b or "c # d"}" # c1"#, FileKind::Python),
            Some(pair("# c1", r#"q1 = f"{b or "c # d"}""#))
        );
        assert_eq!(
            replacement(r##"q2 = rf'{x["#"]}' + F"{y:{width}}" # c2"##, FileKind::Python),
            Some(pair("# c2", r##"q2 = rf'{x["#"]}' + F"{y:{width}}""##))
        );
        assert_eq!(
            replacement(r#"q3 = f"{{literal # braces}}" # c3"#, FileKind::Python),
            Some(pair("# c3", r#"q3 = f"{{literal # braces}}""#))
        );
        assert_eq!(
            replacement(r##"q4 = elf"#" # c4"##, FileKind::Python),
            Some(pair("# c4", r##"q4 = elf"#""##))
        );
    }

    #[test]
    fn type_ignore_directive_is_skipped() {
        assert_eq!(replacement("x = 1  # type: ignore", FileKind::Python), None);
        assert_eq!(replacement("x = 1  # noqa: E501", FileKind::Python), None);
        assert_eq!(replacement("x = 1  # pragma: no cover", FileKind::Python), None);
    }

    #[test]
    fn shebang_first_line_is_skipped() {
        let lines = ["#!/usr/bin/env python3", "x = 1  # c"];
        assert_eq!(replaced_indices(&lines, FileKind::Python), vec![1]);
    }

    #[test]
    fn violation_column_counts_characters() {
        let (_, violations) = fix(&["ä = 1  # c"], FileKind::Python);
        assert_eq!(violations[0].column, Some(8));
    }
}

#[cfg(test)]
mod test_trailing_other_languages {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn shell_hash_needs_leading_space() {
        assert_eq!(
            replacement("echo $# # count", FileKind::Shell),
            Some(pair("# count", "echo $#"))
        );
        assert_eq!(replacement("echo $#", FileKind::Shell), None);
        assert_eq!(replacement("echo ${#arr[@]}", FileKind::Shell), None);
        assert_eq!(replacement("x=1 # c", FileKind::Shell), Some(pair("# c", "x=1")));
    }

    #[test]
    fn shell_heredoc_hides_hashes_until_terminator() {
        let lines = ["cat <<EOF", "# not a comment", "EOF", "x=1 # c"];
        assert_eq!(replaced_indices(&lines, FileKind::Shell), vec![3]);
        let quoted = ["cat <<'END'", "# not a comment", "END", "x=1 # c"];
        assert_eq!(replaced_indices(&quoted, FileKind::Shell), vec![3]);
    }

    #[test]
    fn shell_shebang_is_skipped() {
        let lines = ["#!/bin/bash", "x=1 # c"];
        let (replacements, violations) = fix(&lines, FileKind::Shell);
        assert_eq!(replacements[0], None);
        assert_eq!(replacements[1], Some(pair("# c", "x=1")));
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].line, 2);
    }

    #[test]
    fn shell_backtick_substitution_hides_hashes() {
        assert_eq!(
            replacement("echo `date # in backticks` # after", FileKind::Shell),
            Some(pair("# after", "echo `date # in backticks`"))
        );
        let lines = ["x=`printf '%s'", "# inside the substitution`", "y=1 # c"];
        assert_eq!(replaced_indices(&lines, FileKind::Shell), vec![2]);
    }

    #[test]
    fn shell_single_quotes_have_no_escapes() {
        assert_eq!(
            replacement("echo 'a\\' # c", FileKind::Shell),
            Some(pair("# c", "echo 'a\\'"))
        );
    }

    #[test]
    fn yaml_fragment_in_url_is_not_a_comment() {
        assert_eq!(replacement("url: http://x#frag", FileKind::Yaml), None);
        assert_eq!(replacement("value: foo;#bar", FileKind::Yaml), None);
        assert_eq!(
            replacement("cmd;# comment", FileKind::Shell),
            Some(pair("# comment", "cmd;"))
        );
        assert_eq!(
            replacement("key: value # c", FileKind::Yaml),
            Some(pair("# c", "key: value"))
        );
    }

    #[test]
    fn trailing_doc_markers_are_preserved_and_doxygen_post_comments_stay_in_place() {
        assert_eq!(replacement("int x = 1; ///< member doc", FileKind::CLike), None);
        assert_eq!(replacement("int x = 1; //!< member doc", FileKind::CLike), None);
        assert_eq!(
            replacement("let x = 1; /// doc note", FileKind::Rust),
            Some(pair("/// doc note", "let x = 1;"))
        );
    }

    #[test]
    fn yaml_block_scalar_hides_hashes_in_indented_lines() {
        let lines = ["key: |", "  # inside", "  more # inside", "other: 1 # c"];
        assert_eq!(replaced_indices(&lines, FileKind::Yaml), vec![3]);
        let folded = ["key: >-", "  # inside", "", "  still # inside", "other: 1 # c"];
        assert_eq!(replaced_indices(&folded, FileKind::Yaml), vec![4]);
    }

    #[test]
    fn yaml_doubled_quote_escape_is_understood() {
        assert_eq!(
            replacement("key: 'it''s # not' # c", FileKind::Yaml),
            Some(pair("# c", "key: 'it''s # not'"))
        );
    }

    #[test]
    fn an_apostrophe_in_a_plain_yaml_value_leaves_the_trailing_comment() {
        assert_eq!(
            replacement("title: Don't panic # c", FileKind::Yaml),
            Some(pair("# c", "title: Don't panic"))
        );
        assert_eq!(
            replacement("items: ['a # not', 'b # not'] # c", FileKind::Yaml),
            Some(pair("# c", "items: ['a # not', 'b # not']"))
        );
    }

    #[test]
    fn an_escaped_shell_character_is_not_a_marker_or_a_quote() {
        assert_eq!(
            replacement(r"echo \# it\'s # c", FileKind::Shell),
            Some(pair("# c", r"echo \# it\'s"))
        );
        assert_eq!(replacement(r"echo a\ #b", FileKind::Shell), None);
        assert_eq!(
            replacement(r"echo \\ # c", FileKind::Shell),
            Some(pair("# c", r"echo \\"))
        );
    }

    #[test]
    fn dart_strings_hide_slashes() {
        let dart = FileKind::from_extension("dart").unwrap();
        for code in [
            "var a = 'see // here';",
            r#"var a = "it's // here";"#,
            r"var a = 'it\'s // here';",
            r"var path = r'C:\';",
            "var a = '${map['b // c']} // d';",
            "var a = '${items.map((item) => '{${item[\"//\"]}}')}';",
            "var a = '';",
            r"var a = '\${';",
        ] {
            assert_eq!(replacement(code, dart), None, "{code}");
            assert_eq!(replacement(&format!("{code} // e"), dart), Some(pair("// e", code)));
        }
        let regions = split_source_regions(&["/* outer /* inner */", "// still inside */", "int x;"], dart);
        assert!(regions.iter().all(|region| matches!(region, Region::Verbatim { .. })));
    }

    #[test]
    fn toml_literal_string_keeps_backslash_and_hash() {
        let (replacements, violations) = fix(&["p = 'C:\\#x' # c"], FileKind::Toml);
        assert_eq!(replacements, vec![Some(pair("# c", "p = 'C:\\#x'"))]);
        assert_eq!(violations[0].column, Some(13));
    }

    #[test]
    fn toml_multi_line_string_hides_hashes() {
        let lines = ["s = \"\"\"", "# inside", "\"\"\"", "t = 1 # c"];
        assert_eq!(replaced_indices(&lines, FileKind::Toml), vec![3]);
    }

    #[test]
    fn javascript_template_literal_hides_slashes() {
        assert_eq!(
            replacement("const t = `a ${a} // not`; // c", FileKind::JavaScript),
            Some(pair("// c", "const t = `a ${a} // not`;"))
        );
        let lines = ["const t = `line", "${a} // not a comment", "end`; // c"];
        assert_eq!(replaced_indices(&lines, FileKind::JavaScript), [] as [usize; 0]);
    }

    #[test]
    fn javascript_single_quoted_strings_are_strings() {
        assert_eq!(
            replacement("const s = 'a // b'; // c", FileKind::JavaScript),
            Some(pair("// c", "const s = 'a // b';"))
        );
    }

    #[test]
    fn regex_escapes_do_not_hide_real_comments() {
        assert_eq!(
            replacement("const r = /a\\/b/; // c", FileKind::JavaScript),
            Some(pair("// c", "const r = /a\\/b/;"))
        );
        assert_eq!(
            replacement("const d = a / b; // c", FileKind::JavaScript),
            Some(pair("// c", "const d = a / b;"))
        );
        assert_eq!(
            replacement("const r = /a\\/\\/b/; // c", FileKind::JavaScript),
            Some(pair("// c", "const r = /a\\/\\/b/;"))
        );
    }

    #[test]
    fn go_backtick_raw_string_across_lines_hides_markers() {
        let lines = ["const s = `start", "// inside", "end` // c"];
        assert_eq!(replaced_indices(&lines, FileKind::Go), [] as [usize; 0]);
        let (_, violations) = fix(&lines, FileKind::Go);
        assert_eq!(violations.len(), 1);
        assert!(!violations[0].fixable);
    }

    #[test]
    fn c_like_detects_trailing_comment() {
        assert_eq!(
            replacement("int x = 1; // c", FileKind::CLike),
            Some(pair("// c", "int x = 1;"))
        );
        assert_eq!(
            replacement("char c = '/'; // c", FileKind::CLike),
            Some(pair("// c", "char c = '/';"))
        );
    }

    #[test]
    fn groovy_single_quoted_strings_are_strings_rather_than_characters() {
        assert_eq!(
            replacement("sh 'curl -s http://example.com // not'  // c", FileKind::Groovy),
            Some(pair("// c", "sh 'curl -s http://example.com // not'"))
        );
        assert_eq!(
            replacement("echo \"Build ${env.BUILD_ID} // not\" // c", FileKind::Groovy),
            Some(pair("// c", "echo \"Build ${env.BUILD_ID} // not\""))
        );
    }

    #[test]
    fn groovy_triple_quoted_strings_hide_markers_across_lines() {
        for quote in ["'''", "\"\"\""] {
            let first = format!("sh {quote}");
            let last = format!("{quote} // c");
            let lines = [
                first.as_str(),
                "  // not a comment",
                "  curl http://x # nor this",
                last.as_str(),
            ];
            assert_eq!(replaced_indices(&lines, FileKind::Groovy), [] as [usize; 0], "{quote}");
        }
    }

    #[test]
    fn groovy_slashy_regex_hides_slashes() {
        assert_eq!(
            replacement("if (branch ==~ /release\\/.*/) { // c", FileKind::Groovy),
            Some(pair("// c", "if (branch ==~ /release\\/.*/) {"))
        );
    }

    #[test]
    fn unsupported_kinds_produce_no_replacements() {
        for kind in [
            FileKind::Dockerfile,
            FileKind::Makefile,
            FileKind::CMake,
            FileKind::Ruby,
            FileKind::Markdown,
        ] {
            let (replacements, violations) = fix(&["RUN echo hi # c", "x = 1 # c"], kind);
            assert_eq!(replacements, vec![None, None], "{kind:?}");
            assert!(violations.is_empty(), "{kind:?}");
        }
    }
}

#[cfg(test)]
mod test_strings_are_not_comments {
    use super::*;
    use crate::paragraph::Paragraph;

    /// Check that the formatter preserves literal data while still rewording a subsequent real comment.
    fn assert_literal_is_verbatim(source: &str, kind: FileKind) {
        let marker = kind.comment_style().line_markers.last().unwrap();
        let comment = "This is a comment; format this prose.";
        let source = format!("{source}{marker} {comment}\n");
        let expected = source.replace(comment, &format!("This is a comment.\n{marker} Format this prose."));
        let formatted = crate::format(&source, kind, &FormatOptions::default());
        assert_eq!(formatted.fixed_text.as_deref().unwrap_or(&source), expected);
    }

    #[test]
    fn literal_guard_shell_quoted_delimiter_with_punctuation() {
        for opening in ["cat <<'END-TEXT'", "cat <<\"END-TEXT\"", "cat <<END-TEXT"] {
            let source = format!("{opening}\n# Keep this; it is data.\nEND-TEXT\n");
            assert_literal_is_verbatim(&source, FileKind::Shell);
        }
    }

    #[test]
    fn literal_guard_shell_false_terminators() {
        assert_literal_is_verbatim(
            "cat <<END\n  END\nEND \n# Keep this; it is data.\nEND\n",
            FileKind::Shell,
        );
        assert_literal_is_verbatim("cat <<-END\n\t END\n# Keep this; it is data.\n\tEND\n", FileKind::Shell);
    }

    #[test]
    fn literal_guard_javascript_nested_templates() {
        assert_literal_is_verbatim(
            "const text = `outer ${\n  `inner ${'value'}`\n} tail\n// Keep this; it is data.\n`;\n",
            FileKind::JavaScript,
        );
        assert_literal_is_verbatim(
            "const text = `outer ${`inner } text`} tail\n// Keep this; it is data.\n`;\n",
            FileKind::JavaScript,
        );
    }

    #[test]
    fn literal_guard_cpp_raw_string_prefixes() {
        for prefix in ["u8", "u", "U", "L"] {
            let source =
                format!("auto text = {prefix}R\"END(ordinary \"quotes\"\n// Keep this; it is data.\n)END\";\n");
            assert_literal_is_verbatim(&source, FileKind::CLike);
        }
    }

    #[test]
    fn literal_guard_yaml_tagged_block_scalar() {
        assert_literal_is_verbatim(
            "message: &text !!str |-\n  # Keep this; it is data.\nother: true\n",
            FileKind::Yaml,
        );
        assert_literal_is_verbatim(
            "- !<tag:yaml.org,2002:str> >-\n  # Keep this; it is data.\n",
            FileKind::Yaml,
        );
    }

    #[test]
    fn literal_guard_ruby_percent_quotes() {
        assert_literal_is_verbatim(
            "text = %q{Outer {\n# Keep this; it is data.\n} still open.\n# Keep this; it is also data.\n}\n",
            FileKind::Ruby,
        );
        assert_literal_is_verbatim("text = %q!Escaped \\!\n# Keep this; it is data.\n!\n", FileKind::Ruby);
    }

    #[test]
    fn literal_guard_make_define_blocks() {
        assert_literal_is_verbatim(
            "override define message\n# Keep this; it is data.\ndefine nested\n# Keep this; it is data.\nendef\n\tendef\n# Still data; leave it alone.\nendef\n",
            FileKind::Makefile,
        );
    }

    #[test]
    fn comment_like_lines_inside_raw_string_are_verbatim() {
        let lines = [
            "const SOURCE: &str = r\"//! Module docs that were hard wrapped",
            "//! at eighty columns by an editor",
            "//! for no good reason.",
            "\";",
            "/// real doc that was wrapped",
            "/// mid clause.",
            "fn f() {}",
        ];
        let regions = split_source_regions(&lines, FileKind::Rust);
        let paragraphs: Vec<&Paragraph> = regions
            .iter()
            .filter_map(|region| match region {
                Region::Paragraph(paragraph) => Some(paragraph),
                Region::Verbatim { .. } => None,
            })
            .collect();
        assert_eq!(paragraphs.len(), 1);
        assert_eq!(paragraphs[0].start_line, 4);
        assert_eq!(paragraphs[0].end_line, 6);
    }

    #[test]
    fn hash_lines_inside_python_triple_quoted_string_are_verbatim() {
        let lines = [
            "query = \"\"\"",
            "# not a comment",
            "# still not",
            "\"\"\"",
            "# real comment",
        ];
        let regions = split_source_regions(&lines, FileKind::Python);
        let paragraph_starts: Vec<usize> = regions
            .iter()
            .filter_map(|region| match region {
                Region::Paragraph(paragraph) => Some(paragraph.start_line),
                Region::Verbatim { .. } => None,
            })
            .collect();
        assert_eq!(paragraph_starts, vec![4]);
    }

    #[test]
    fn comment_lines_inside_a_jenkins_shell_step_are_verbatim() {
        let lines = [
            "#!/usr/bin/env groovy",
            "// Build the image.",
            "sh '''",
            "  // not a comment",
            "  # a shell comment, still part of the string",
            "'''",
            "// Deploy after the build.",
        ];
        let regions = split_source_regions(&lines, FileKind::Groovy);
        let paragraph_starts: Vec<usize> = regions
            .iter()
            .filter_map(|region| match region {
                Region::Paragraph(paragraph) => Some(paragraph.start_line),
                Region::Verbatim { .. } => None,
            })
            .collect();
        assert_eq!(paragraph_starts, vec![1, 6]);
    }
}

#[cfg(test)]
mod test_comments_mutation_gaps {
    use super::*;
    use crate::RuleSet;

    #[test]
    fn scanned_helpers_cover_comment_start_markdown_and_nested_block_comments() {
        let rust_lines = ["let value = 1; // note", "let clean = 2;"];
        let scan = scan_lines(&rust_lines, FileKind::Rust);
        assert_eq!(scan.comment_start_at(0), Some(15));
        assert_eq!(scan.comment_start_at(1), None);

        let markdown_scan = scan_lines(&["# Heading", "Body text."], FileKind::Markdown);
        assert_eq!(markdown_scan.comment_start_at(0), None);
        assert_eq!(markdown_scan.inside_string, vec![false, false]);

        // Direct check of split_source_regions_scanned and nested block comment depth.
        let nested_lines = [
            "/*",
            " * Still inside the outer block comment.",
            " * Second line of the same paragraph.",
            " */",
        ];
        let nested_scan = scan_lines(&nested_lines, FileKind::Rust);
        let regions = split_source_regions_scanned(&nested_lines, FileKind::Rust, &nested_scan);
        assert!(regions.iter().any(|region| matches!(region, Region::Paragraph(_))));
        assert_eq!(advance_block_comment_depth("/* inner */", 1, "/*", "*/", true), 1);
        assert_eq!(advance_block_comment_depth("*/", 1, "/*", "*/", true), 0);
    }

    #[test]
    fn trailing_comment_reports_exact_line_for_continuation_and_block_comment_closer() {
        let options = FormatOptions {
            rules: RuleSet::ALL,
            ..FormatOptions::with_width(80)
        };
        let continuation = ["let first = 1;", "let a = 1 + \\", "    2; // trailing on line 3"];
        let cont_scan = scan_lines(&continuation, FileKind::CLike);
        let (_, cont_violations) = fix_trailing_comments_scanned(&continuation, FileKind::CLike, &options, &cont_scan);
        assert_eq!(cont_violations.len(), 1);
        assert_eq!(cont_violations[0].line, 3);
        assert!(!cont_violations[0].fixable);

        let block_closer = ["let before = 1;", "/* start", "end */ let x = 1; // contains */ marker"];
        let block_scan = scan_lines(&block_closer, FileKind::Rust);
        let (_, block_violations) = fix_trailing_comments_scanned(&block_closer, FileKind::Rust, &options, &block_scan);
        assert_eq!(block_violations.len(), 1);
        assert_eq!(block_violations[0].line, 3);
        assert!(!block_violations[0].fixable);
    }
}
