//! Formatting pipeline for the semantic line breaks formatter.
//!
//! Splits a text buffer into lines while preserving line endings,
//! runs the trailing comment pass and the prose pass,
//! and reassembles the result byte for byte where nothing changed.

use std::borrow::Cow;

use super::comments;
use super::docstrings;
use super::file_kind::FileKind;
use super::line_ranges::LineRanges;
use super::markdown;
use super::markdown::SkipNotice;
use super::options::{FormatOptions, FormatResult};
use super::paragraph::Region;
use super::reflow;
use super::violation::Violation;

/// Unicode byte order mark some editors write at the start of a UTF-8 file.
const BYTE_ORDER_MARK: char = '\u{feff}';

/// One line of the input with its original line ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceLine<'a> {
    /// Line text without the line ending.
    text: &'a str,
    /// The line ending, empty for the last line of a file without a final newline.
    eol: &'a str,
}

/// One line of the working buffer, produced by the trailing comment pass, with its line ending.
struct WorkingLine<'a> {
    /// Line text, owned when the trailing comment pass rewrote it.
    text: Cow<'a, str>,
    /// The line ending carried over from the source line it came from.
    eol: &'a str,
}

/// Lines a prose pass produced, with the selected ones marked.
///
/// A reflowed paragraph rarely needs as many lines as it came from,
/// so the selection is carried per output line rather than mapped through the line count changes afterwards.
#[derive(Debug, Default)]
struct ProseOutput<'a> {
    /// The output lines.
    lines: Vec<Cow<'a, str>>,
    /// Index of the working line each output line came from, which decides its line ending.
    origins: Vec<usize>,
    /// Whether each output line belongs to the selection, empty when the whole text is selected.
    selected: Vec<bool>,
    /// Whether the selection is worth tracking, false when every line is selected anyway.
    track_selection: bool,
}

impl<'a> ProseOutput<'a> {
    /// Output with room for the given number of lines, tracking the selection only when there is one.
    fn new(capacity: usize, track_selection: bool) -> Self {
        Self {
            lines: Vec::with_capacity(capacity),
            origins: Vec::with_capacity(capacity),
            selected: Vec::with_capacity(if track_selection { capacity } else { 0 }),
            track_selection,
        }
    }

    /// Add one line that belongs to the selection and came from the working line at `origin`.
    fn push_selected(&mut self, line: Cow<'a, str>, origin: usize) {
        self.lines.push(line);
        self.origins.push(origin);
        if self.track_selection {
            self.selected.push(true);
        }
    }

    /// Copy the lines in `from..to` unchanged, keeping the selection each of them had.
    fn copy(&mut self, lines: &[&'a str], from: usize, to: usize, ranges: &LineRanges) {
        if from >= to {
            return;
        }
        let copied = lines.get(from..to).unwrap_or_default();
        self.lines.extend(copied.iter().copied().map(Cow::Borrowed));
        self.origins.extend(from..from + copied.len());
        if self.track_selection {
            self.selected
                .extend((from..from + copied.len()).map(|index| ranges.contains_line(index + 1)));
        }
    }

    /// The selected lines as ranges over the output, empty when the whole text was selected.
    fn ranges(&self) -> LineRanges {
        LineRanges::from_flags(&self.selected)
    }
}

/// Check a text buffer and return the violations and skip notices without producing fixed text.
#[must_use]
pub fn check(text: &str, kind: FileKind, options: &FormatOptions) -> FormatResult {
    run(text, kind, options, false)
}

/// Check and fix a text buffer.
#[must_use]
pub fn format(text: &str, kind: FileKind, options: &FormatOptions) -> FormatResult {
    run(text, kind, options, true)
}

/// Run the pipeline over a text buffer, keeping a leading byte order mark out of the way.
///
/// A byte order mark in front of the first line would hide a fence or a comment marker there,
/// so it is taken off before the lines are read and put back on the fixed text.
fn run(text: &str, kind: FileKind, options: &FormatOptions, produce_fix: bool) -> FormatResult {
    let Some(body) = text.strip_prefix(BYTE_ORDER_MARK) else {
        return run_lines(text, kind, options, produce_fix);
    };
    let mut result = run_lines(body, kind, options, produce_fix);
    if let Some(fixed) = &mut result.fixed_text {
        fixed.insert(0, BYTE_ORDER_MARK);
    }
    result
}

/// Run the pipeline over a text buffer, building the fixed text only when `produce_fix` is set.
///
/// Violations always describe the original text.
/// Moving a trailing comment to its own line shifts every line number after it,
/// so the fixed text needs a second prose pass over the rewritten lines,
/// which is skipped when the caller only asked for the violations.
fn run_lines(text: &str, kind: FileKind, options: &FormatOptions, produce_fix: bool) -> FormatResult {
    let source = split_lines(text);
    let texts: Vec<&str> = source.iter().map(|line| line.text).collect();
    if markdown::has_ignore_file_marker(&texts) {
        return FormatResult::default();
    }

    let mut violations = Vec::new();
    // The line splitting passes turn one line into two, so every line below the split moves down.
    let mut replacements: Vec<Option<(String, String)>> = vec![None; source.len()];
    // The trailing comment pass, the docstring quote pass,
    // and the region split all need the same scan of the same lines,
    // so it is taken once here and handed to each of them.
    let scan = (kind != FileKind::Markdown).then(|| comments::scan_lines(&texts, kind));
    if let Some(scan) = &scan {
        if kind.supports_trailing_comment_check() && options.rules.trailing_comment {
            let (trailing_replacements, trailing_violations) =
                comments::fix_trailing_comments_scanned(&texts, kind, options, scan);
            violations.extend(trailing_violations);
            merge_replacements(&mut replacements, trailing_replacements);
        }
        if options.rules.docstring_quotes {
            let (quote_replacements, quote_violations) = docstrings::fix_docstring_quotes(&texts, kind, options, scan);
            violations.extend(quote_violations);
            merge_replacements(&mut replacements, quote_replacements);
        }
    }
    let lines_changed = replacements.iter().any(Option::is_some);
    // The selection is given in the original line numbers,
    // so it has to follow the lines the splitting passes added before the prose pass can use it.
    let working_ranges = if lines_changed {
        shift_ranges(&options.line_ranges, &replacements)
    } else {
        options.line_ranges.clone()
    };
    let working = working_lines(&source, replacements);

    let working_texts: Vec<&str> = working.iter().map(|line| line.text.as_ref()).collect();
    let (output, prose_violations, notices) = if lines_changed {
        // Splitting a line shifts the lines below it,
        // so the violations come from the original numbering and the fixed text from the new lines,
        // which need their own scan.
        let (_, original_violations, original_notices) =
            prose_pass(&texts, kind, options, &options.line_ranges, false, scan.as_ref());
        let output = produce_fix.then(|| prose_pass(&working_texts, kind, options, &working_ranges, true, None).0);
        (output, original_violations, original_notices)
    } else {
        let (output, prose_violations, notices) = prose_pass(
            &working_texts,
            kind,
            options,
            &working_ranges,
            produce_fix,
            scan.as_ref(),
        );
        (produce_fix.then_some(output), prose_violations, notices)
    };
    violations.extend(prose_violations);
    violations.sort_by_key(|violation| (violation.line, violation.kind));

    let mut fixed_line_ranges = LineRanges::default();
    let fixed_text = output.and_then(|output| {
        let fixed = assemble(&output.lines, &output.origins, &working, text);
        fixed_line_ranges = output.ranges();
        (fixed != text).then_some(fixed)
    });
    FormatResult {
        violations,
        fixed_text,
        fixed_line_ranges,
        skips: notices,
    }
}

/// Split text into lines keeping each line's own ending.
///
/// Every newline is found in one SIMD pass over the whole text,
/// which is faster than searching again from the start of each line.
fn split_lines(text: &str) -> Vec<SourceLine<'_>> {
    let newlines = cli_tools_common::simd::byte_positions(text.as_bytes(), b'\n');
    let mut lines = Vec::with_capacity(newlines.len() + 1);
    let mut start = 0;
    for index in newlines {
        let line_end = if index.checked_sub(1).and_then(|before| text.as_bytes().get(before)) == Some(&b'\r') {
            index - 1
        } else {
            index
        };
        lines.push(SourceLine {
            text: text.get(start..line_end).unwrap_or_default(),
            eol: text.get(line_end..=index).unwrap_or_default(),
        });
        start = index + 1;
    }
    if start < text.len() {
        lines.push(SourceLine {
            text: text.get(start..).unwrap_or_default(),
            eol: "",
        });
    }
    lines
}

/// Reflow every selected prose paragraph in the lines and return the new lines and the violations found.
///
/// The lines are only collected when `produce_fix` is set,
/// so a check run never builds the text it would not use.
///
/// A paragraph outside `ranges` is left alone entirely,
/// so neither a violation nor a change comes out of a line the caller did not ask about.
/// The ranges are the ones matching `lines`,
/// which are not the original line numbers once the trailing comment pass has added lines of its own.
fn prose_pass<'a>(
    lines: &[&'a str],
    kind: FileKind,
    options: &FormatOptions,
    ranges: &LineRanges,
    produce_fix: bool,
    scan: Option<&comments::LineScan>,
) -> (ProseOutput<'a>, Vec<Violation>, Vec<SkipNotice>) {
    let (regions, notices) = if kind == FileKind::Markdown {
        markdown::split_paragraphs_with_notices(lines, "", 0, true)
    } else {
        scan.map_or_else(
            || comments::split_source_regions_with_notices(lines, kind),
            |scan| comments::split_source_regions_scanned_with_notices(lines, kind, scan),
        )
    };
    let capacity = if produce_fix { lines.len() } else { 0 };
    let mut output = ProseOutput::new(capacity, produce_fix && !ranges.is_empty());
    let mut violations = Vec::new();
    let mut cursor = 0;
    for region in regions {
        match region {
            Region::Verbatim { end, .. } => {
                if produce_fix {
                    output.copy(lines, cursor, end, ranges);
                }
                cursor = cursor.max(end);
            }
            Region::Paragraph(paragraph) => {
                // A paragraph is reflowed as one unit, so overlapping the selection is enough to take all of it,
                // and a paragraph the selection misses is copied with the lines leading up to it.
                if !ranges.intersects(paragraph.start_line, paragraph.end_line) {
                    if produce_fix {
                        output.copy(lines, cursor, paragraph.end_line, ranges);
                    }
                    cursor = cursor.max(paragraph.end_line);
                    continue;
                }
                if produce_fix {
                    output.copy(lines, cursor, paragraph.start_line, ranges);
                }
                let outcome = reflow::reflow_paragraph(&paragraph, options, produce_fix);
                violations.extend(outcome.violations);
                if produce_fix {
                    match outcome.lines {
                        Some(new_lines) => {
                            let last_index = new_lines.len().saturating_sub(1);
                            let last_source = paragraph.end_line.saturating_sub(1).max(paragraph.start_line);
                            for (index, content) in new_lines.iter().enumerate() {
                                let suffix = if index == last_index {
                                    paragraph.last_suffix.as_str()
                                } else {
                                    ""
                                };
                                // The new lines take the endings of the paragraph lines in order,
                                // and lines past the end of the paragraph take the ending of its last line.
                                let origin = if index == last_index {
                                    last_source
                                } else {
                                    (paragraph.start_line + index).min(last_source)
                                };
                                output.push_selected(
                                    Cow::Owned(format!("{}{content}{suffix}", paragraph.prefix_for(index))),
                                    origin,
                                );
                            }
                        }
                        None => output.copy(lines, paragraph.start_line, paragraph.end_line, ranges),
                    }
                }
                cursor = cursor.max(paragraph.end_line);
            }
        }
    }
    if produce_fix {
        output.copy(lines, cursor, lines.len(), ranges);
    }
    (output, violations, notices)
}

/// Take the replacements of one pass into the replacements collected so far.
///
/// Two passes never claim the same line in practice,
/// since a comment sharing a line with code is not inside a docstring,
/// and the line a pass claimed first is kept in case they ever do.
fn merge_replacements(collected: &mut [Option<(String, String)>], from_pass: Vec<Option<(String, String)>>) {
    for (slot, replacement) in collected.iter_mut().zip(from_pass) {
        if slot.is_none() {
            *slot = replacement;
        }
    }
}

/// Build the lines the prose pass works on, splitting each replaced line into the two lines it became.
fn working_lines<'a>(source: &[SourceLine<'a>], replacements: Vec<Option<(String, String)>>) -> Vec<WorkingLine<'a>> {
    let mut working = Vec::with_capacity(source.len());
    for (line, replacement) in source.iter().zip(replacements) {
        match replacement {
            Some((first, second)) => {
                working.push(WorkingLine {
                    text: Cow::Owned(first),
                    eol: line.eol,
                });
                working.push(WorkingLine {
                    text: Cow::Owned(second),
                    eol: line.eol,
                });
            }
            None => working.push(WorkingLine {
                text: Cow::Borrowed(line.text),
                eol: line.eol,
            }),
        }
    }
    working
}

/// Move a selection of original lines onto the lines the line splitting passes produced.
///
/// Every applied replacement turns one line into two,
/// so a line moves down by the number of replacements above it,
/// and a replaced line covers both of the lines it became.
fn shift_ranges(ranges: &LineRanges, replacements: &[Option<(String, String)>]) -> LineRanges {
    if ranges.is_empty() || replacements.iter().all(Option::is_none) {
        return ranges.clone();
    }
    // Number of replacements strictly above each one based line, so the shift of a line is a lookup.
    let mut shifts = Vec::with_capacity(replacements.len() + 1);
    let mut applied = 0;
    for replacement in replacements {
        shifts.push(applied);
        if replacement.is_some() {
            applied += 1;
        }
    }
    shifts.push(applied);
    let shift_of = |line: usize| shifts.get(line.saturating_sub(1)).copied().unwrap_or(applied);
    let was_replaced = |line: usize| replacements.get(line.saturating_sub(1)).is_some_and(Option::is_some);
    LineRanges::new(ranges.iter().map(|range| {
        let start = range.start().saturating_add(shift_of(*range.start()));
        let end = range
            .end()
            .saturating_add(shift_of(*range.end()))
            .saturating_add(usize::from(was_replaced(*range.end())));
        start..=end
    }))
}

/// Join output lines with the line ending of the working line each of them came from.
///
/// A line whose source has no ending, such as a new line split from a last line without a final newline,
/// takes the dominant line ending of the original text.
fn assemble(output: &[Cow<'_, str>], origins: &[usize], working: &[WorkingLine<'_>], original: &str) -> String {
    let crlf_count = working.iter().filter(|line| line.eol == "\r\n").count();
    let lf_count = working.iter().filter(|line| line.eol == "\n").count();
    let default_eol = if crlf_count > lf_count { "\r\n" } else { "\n" };
    let trailing_newline = original.ends_with('\n') || original.is_empty();
    let mut result = String::with_capacity(original.len() + 64);
    let last_index = output.len().saturating_sub(1);
    for (index, line) in output.iter().enumerate() {
        result.push_str(line.as_ref());
        if index == last_index && !trailing_newline {
            continue;
        }
        let eol = origins
            .get(index)
            .and_then(|origin| working.get(*origin))
            .map_or(default_eol, |line| line.eol);
        result.push_str(if eol.is_empty() { default_eol } else { eol });
    }
    result
}

#[cfg(test)]
mod test_split_and_assemble {
    use super::*;

    #[test]
    fn split_lines_preserves_line_endings() {
        let lines = split_lines("a\r\nb\nc");
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0].text, lines[0].eol), ("a", "\r\n"));
        assert_eq!((lines[1].text, lines[1].eol), ("b", "\n"));
        assert_eq!((lines[2].text, lines[2].eol), ("c", ""));
        assert_eq!(split_lines(""), [] as [SourceLine<'_>; 0]);
        assert_eq!(split_lines("\n").len(), 1);
    }

    #[test]
    fn unchanged_text_round_trips_byte_for_byte() {
        for text in ["a\r\nb\r\n", "a\nb", "\n\n", "", "x\n\ny\n"] {
            let result = format(text, FileKind::Markdown, &FormatOptions::default());
            assert_eq!(result.fixed_text, None, "{text:?}");
        }
    }
}

#[cfg(test)]
mod test_format {
    use super::*;
    use crate::options::RuleSet;
    use crate::violation::ViolationKind;

    /// Options with every rule on, including the opt-in trailing comment rule.
    fn all_rules() -> FormatOptions {
        FormatOptions {
            rules: RuleSet::ALL,
            ..FormatOptions::default()
        }
    }

    #[test]
    fn a_break_before_a_token_wider_than_the_line_is_final_after_one_run() {
        let path = "crates/slb/a/very/long/path/that/keeps/going/and/going/and/going/and/going/and/going/and/going/and/to/the/end.rs";
        assert!(path.len() > 107);
        let options = FormatOptions {
            rules: RuleSet::from_kinds(&[ViolationKind::LineTooLong, ViolationKind::MidClauseBreak]),
            ..FormatOptions::with_width(107)
        };
        let text = format!("# but\n# {path}\n# fox\n# which colon: — x\n# {path} 2)\n");
        let once = format(&text, FileKind::Makefile, &options).fixed_text.unwrap_or(text);
        assert_eq!(format(&once, FileKind::Makefile, &options).fixed_text, None, "{once:?}");
    }

    #[test]
    fn dashes_packed_onto_one_line_stay_as_written() {
        let options = FormatOptions {
            join_sentences: true,
            rules: RuleSet::from_kinds(&[ViolationKind::EmDash, ViolationKind::MidClauseBreak]),
            ..FormatOptions::with_width(40)
        };
        let text = "-- the —\n-- the";
        let once = format(text, FileKind::Markdown, &options)
            .fixed_text
            .unwrap_or_else(|| text.to_string());
        assert_eq!(format(&once, FileKind::Markdown, &options).fixed_text, None, "{once:?}");
        assert!(
            check(&once, FileKind::Markdown, &options)
                .violations
                .iter()
                .all(|violation| !violation.fixable)
        );
    }

    #[test]
    fn a_reworded_list_item_with_lazy_lines_is_final_after_one_run() {
        let options = FormatOptions {
            rules: RuleSet::from_kinds(&[ViolationKind::EmDash, ViolationKind::MidClauseBreak]),
            ..FormatOptions::with_width(40)
        };
        let text = "- the — the\n/*\n/*";
        let once = format(text, FileKind::Markdown, &options)
            .fixed_text
            .expect("the dash should be reworded");
        assert_eq!(format(&once, FileKind::Markdown, &options).fixed_text, None, "{once:?}");
    }

    #[test]
    fn check_matches_format_violations() {
        let text = "/// the quick brown fox\n/// jumps over; it is fast — really.\nfn f() {}\n";
        let options = FormatOptions::default();
        assert_eq!(
            check(text, FileKind::Rust, &options).violations,
            format(text, FileKind::Rust, &options).violations
        );
    }

    #[test]
    fn a_code_like_comment_line_is_reported_as_a_skip_notice() {
        let text = "/// Some prose here.\n/// let x = foo(bar);\nfn f() {}\n";
        let result = format(text, FileKind::Rust, &FormatOptions::default());
        assert_eq!(result.fixed_text, None);
        assert_eq!(result.skips.len(), 1);
        assert_eq!(result.skips[0].message, "the line looks like code");
    }

    #[test]
    fn reflows_rust_doc_comment_and_keeps_code() {
        let text = "/// the quick brown fox\n/// jumps over; it is fast — really.\nfn f() {}\n";
        let result = format(text, FileKind::Rust, &FormatOptions::default());
        assert_eq!(
            result.fixed_text.as_deref(),
            Some("/// the quick brown fox jumps over.\n/// It is fast, really.\nfn f() {}\n")
        );
        let kinds: Vec<ViolationKind> = result.violations.iter().map(|violation| violation.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ViolationKind::MidClauseBreak,
                ViolationKind::Semicolon,
                ViolationKind::EmDash
            ]
        );
    }

    #[test]
    fn moves_trailing_comment_above_code_with_crlf() {
        let text = "fn f() {\r\n    let x = 1; // one\r\n}\r\n";
        let result = format(text, FileKind::Rust, &all_rules());
        assert_eq!(
            result.fixed_text.as_deref(),
            Some("fn f() {\r\n    // one\r\n    let x = 1;\r\n}\r\n")
        );
        assert_eq!(result.violations[0].kind, ViolationKind::TrailingComment);
        assert_eq!(result.violations[0].line, 2);
    }

    #[test]
    fn a_trailing_comment_under_a_comment_is_reported_but_left_in_place() {
        let text = concat!(
            "// Various dotted prefixes all below threshold of 15\n",
            "std::fs::write(root.join(\"One.Two.File.001.mp4\"), \"\").unwrap(); // 6 chars\n",
        );
        let result = format(text, FileKind::Rust, &all_rules());
        assert_eq!(result.fixed_text, None);
        assert_eq!(result.violations.len(), 1);
        assert_eq!(result.violations[0].kind, ViolationKind::TrailingComment);
        assert_eq!(result.violations[0].line, 2);
        assert!(!result.violations[0].fixable);
    }

    #[test]
    fn a_trailing_comment_without_a_comment_above_is_still_moved() {
        let text = "let x = 1; // 6 chars\n";
        let result = format(text, FileKind::Rust, &all_rules());
        assert_eq!(result.fixed_text.as_deref(), Some("// 6 chars\nlet x = 1;\n"));
        assert!(result.violations[0].fixable);
        // The fixed text is stable, the moved comment is not merged into anything.
        let second = format("// 6 chars\nlet x = 1;\n", FileKind::Rust, &all_rules());
        assert_eq!(second.fixed_text, None);
        assert_eq!(second.violations, [] as [Violation; 0]);
    }

    #[test]
    fn the_trailing_rule_is_off_unless_it_is_enabled() {
        let text = "let x = 1; // one\n";
        let result = format(text, FileKind::Rust, &FormatOptions::default());
        assert_eq!(result.fixed_text, None);
        assert_eq!(result.violations, [] as [Violation; 0]);
    }

    #[test]
    fn ignore_file_marker_disables_formatting() {
        let text = "<!-- slb-ignore-file -->\nthe quick brown fox\njumps over the dog.\n";
        let result = format(text, FileKind::Markdown, &FormatOptions::default());
        assert_eq!(result, FormatResult::default());
    }

    #[test]
    fn a_multi_line_python_docstring_gets_its_own_quote_lines() {
        let text = "def f():\n    \"\"\"Parse the header\n    of the file and return it.\n\n    Args:\n        x: the input\n    \"\"\"\n    return 1\n";
        let result = format(text, FileKind::Python, &FormatOptions::default());
        assert_eq!(
            result.fixed_text.as_deref(),
            Some(
                "def f():\n    \"\"\"\n    Parse the header of the file and return it.\n\n    Args:\n        x: the input\n    \"\"\"\n    return 1\n"
            )
        );
        assert!(
            result
                .violations
                .iter()
                .any(|violation| violation.kind == ViolationKind::DocstringQuotes && violation.line == 2)
        );
    }

    #[test]
    fn a_one_line_python_docstring_keeps_its_quotes_in_place() {
        let text = "def f():\n    \"\"\"Parse the header of the file.\"\"\"\n    return 1\n";
        let result = format(text, FileKind::Python, &FormatOptions::default());
        assert_eq!(result.fixed_text, None);
        assert_eq!(result.violations, [] as [Violation; 0]);
    }

    #[test]
    fn the_docstring_quote_rule_can_be_turned_off() {
        let text = "def f():\n    \"\"\"Parse the header of the file.\n    Missing files raise.\n    \"\"\"\n";
        let options = FormatOptions {
            rules: RuleSet {
                docstring_quotes: false,
                ..RuleSet::DEFAULT
            },
            ..FormatOptions::default()
        };
        let result = format(text, FileKind::Python, &options);
        assert!(
            result
                .violations
                .iter()
                .all(|violation| violation.kind != ViolationKind::DocstringQuotes)
        );
    }

    #[test]
    fn markdown_list_item_is_reflowed_with_continuation_indent() {
        let text = "# Title\n\n- the quick brown fox\n  jumps over the dog.\n- second item.\n";
        let result = format(text, FileKind::Markdown, &FormatOptions::default());
        assert_eq!(
            result.fixed_text.as_deref(),
            Some("# Title\n\n- the quick brown fox jumps over the dog.\n- second item.\n")
        );
    }

    #[test]
    fn a_javascript_comment_block_is_rewrapped_instead_of_left_alone() {
        // Pulling the bracketed aside onto the first line would leave it two characters past the limit.
        // That is inside the overflow the width tolerates but outside the cap a plain rewrap has to keep,
        // so planning against the overflow would throw the whole fix away.
        // The break before the bracket reads as well and fits, so the block is reflowed.
        let text = concat!(
            "      // Only the fallback path reads that flag (the null backend, the editor preview,\n",
            "      // older engines), and there it really is required.\n",
            "      // Capture through the new sandbox does not need it, so this is no longer\n",
            "      // the answer to a blank preview in general.\n",
            "      status.textContent = \"no frame (the fallback path needs --someflagname)\";\n",
        );
        let expected = concat!(
            "      // Only the fallback path reads that flag\n",
            "      // (the null backend, the editor preview, older engines),\n",
            "      // and there it really is required.\n",
            "      // Capture through the new sandbox does not need it,\n",
            "      // so this is no longer the answer to a blank preview in general.\n",
            "      status.textContent = \"no frame (the fallback path needs --someflagname)\";\n",
        );
        let options = FormatOptions::with_width(100);
        let result = format(text, FileKind::JavaScript, &options);
        assert_eq!(result.fixed_text.as_deref(), Some(expected));
        assert!(result.violations.iter().all(|violation| violation.fixable));
        assert_eq!(
            format(expected, FileKind::JavaScript, &options),
            FormatResult::default()
        );
    }

    #[test]
    fn formatting_is_idempotent_on_fixed_output() {
        let text = "//! Module docs that were hard wrapped at eighty\n//! columns by an editor; which is exactly the kind\n//! of text the formatter repairs — always.\n\nfn main() {\n    let width = 80; // default\n}\n";
        let options = FormatOptions::default();
        let first = format(text, FileKind::Rust, &options);
        let fixed = first.fixed_text.expect("first pass should change the text");
        let second = format(&fixed, FileKind::Rust, &options);
        assert_eq!(second.fixed_text, None, "second pass changed:\n{fixed}");
        assert!(second.violations.iter().all(|violation| !violation.fixable));
    }

    #[test]
    fn regex_object_is_preserved_while_real_comments_are_formatted() {
        let text = concat!(
            "const config = {\n",
            "  test: /node_modules\\/(react|react-dom)\\//,\n",
            "  name: 'react',\n",
            "  chunks: 'all',\n",
            "};\n",
            "const expression = /[/*]/g; // Match a delimiter.\n",
            "const next = 1; // Keep this comment.\n",
        );
        let expected = concat!(
            "const config = {\n",
            "  test: /node_modules\\/(react|react-dom)\\//,\n",
            "  name: 'react',\n",
            "  chunks: 'all',\n",
            "};\n",
            "// Match a delimiter.\n",
            "const expression = /[/*]/g;\n",
            "// Keep this comment.\n",
            "const next = 1;\n",
        );
        let options = all_rules();
        for kind in [FileKind::JavaScript, FileKind::CLike, FileKind::Rust, FileKind::Go] {
            let first = format(text, kind, &options);
            assert_eq!(first.fixed_text.as_deref(), Some(expected), "{kind:?}");
            assert_eq!(check(text, kind, &options).violations, first.violations);
            assert_eq!(format(expected, kind, &options), FormatResult::default());
        }
    }

    #[test]
    fn regex_only_source_needs_no_formatting() {
        let text = concat!(
            "const config = {\n",
            "  test: /node_modules\\/(react|react-dom)\\//,\n",
            "};\n",
            "if (ready) /path\\//.test(value);\n",
            "const expression = /[/*\"'`]/g;\n",
            "const nested = /[[a]--[/]]/v;\n",
        );
        let options = FormatOptions::default();
        for kind in [FileKind::JavaScript, FileKind::CLike, FileKind::Rust, FileKind::Go] {
            assert_eq!(format(text, kind, &options), FormatResult::default(), "{kind:?}");
            assert_eq!(check(text, kind, &options).violations, [] as [Violation; 0]);
        }
    }

    #[test]
    fn contextual_identifiers_format_real_comments_without_changing_block_contents() {
        let text = concat!(
            "let value = new / divisor; // note\n",
            "let value = new / divisor; /// doc note\n",
            "let value = new / divisor; //// longer note\n",
            "let value = new / divisor; /* block\n",
            "code // literal; not prose\n",
            "code /// literal; not prose\n",
            "code //// literal; not prose\n",
            "// wrapped block\n",
            "// content.\n",
            "*/ let next = 1; // next note\n",
        );
        let expected = concat!(
            "// note\n",
            "let value = new / divisor;\n",
            "let value = new / divisor; /// doc note\n",
            "let value = new / divisor; //// longer note\n",
            "let value = new / divisor; /* block\n",
            "code // literal; not prose\n",
            "code /// literal; not prose\n",
            "code //// literal; not prose\n",
            "// wrapped block\n",
            "// content.\n",
            // The block content line above the code keeps the trailing comment in place,
            // so nothing is inserted inside the block comment.
            "*/ let next = 1; // next note\n",
        );
        let options = all_rules();
        for kind in [FileKind::Rust, FileKind::Go, FileKind::CLike, FileKind::JavaScript] {
            let first = format(text, kind, &options);
            assert_eq!(first.fixed_text.as_deref(), Some(expected), "{kind:?}");
            assert_eq!(check(text, kind, &options).violations, first.violations, "{kind:?}");
            // The trailing comment that cannot be moved is still reported, so only the fix is checked.
            let second = format(expected, kind, &options);
            assert_eq!(second.fixed_text, None, "{kind:?}");
            assert!(
                second.violations.iter().all(|violation| !violation.fixable),
                "{kind:?}: {:?}",
                second.violations
            );
        }
    }

    #[test]
    fn contextual_regexes_keep_attached_comments_and_format_idempotently() {
        let text = concat!(
            "return /foo/;\n",
            "return /foo/// attached note\n",
            "return /foo;/// comment\n",
            "return /foo;//// comment\n",
            "return /path\\//// note\n",
            "new /[/*]//* block\n",
            "code // literal; not prose\n",
            "*/ let next = 1; // next note\n",
        );
        let expected = concat!(
            "return /foo/;\n",
            "// attached note\n",
            "return /foo/\n",
            "return /foo;/// comment\n",
            "return /foo;//// comment\n",
            "// note\n",
            "return /path\\//\n",
            "new /[/*]//* block\n",
            "code // literal; not prose\n",
            "// next note\n",
            "*/ let next = 1;\n",
        );
        let options = all_rules();
        for kind in [FileKind::Rust, FileKind::Go, FileKind::CLike, FileKind::JavaScript] {
            let first = format(text, kind, &options);
            assert_eq!(first.fixed_text.as_deref(), Some(expected), "{kind:?}");
            assert_eq!(check(text, kind, &options).violations, first.violations, "{kind:?}");
            assert_eq!(format(expected, kind, &options), FormatResult::default(), "{kind:?}");
        }
    }

    #[test]
    fn regex_hashes_are_preserved_while_real_hash_comments_are_formatted() {
        let text = "pattern = /[ #/]/ # Match a delimiter.\nnext = 1 # Keep this comment.\n";
        let expected = "# Match a delimiter.\npattern = /[ #/]/\n# Keep this comment.\nnext = 1\n";
        let options = all_rules();
        for kind in [FileKind::Python, FileKind::Shell, FileKind::Toml, FileKind::Yaml] {
            assert_eq!(
                format(text, kind, &options).fixed_text.as_deref(),
                Some(expected),
                "{kind:?}"
            );
            assert_eq!(format(expected, kind, &options), FormatResult::default(), "{kind:?}");
        }
    }

    #[test]
    fn quoted_slashes_in_division_and_paths_preserve_code() {
        let options = all_rules();
        for (kind, code) in [
            (FileKind::Python, r#"value = default / len("/# not a comment")"#),
            (FileKind::Python, r#"value = default / len(["]/# not a comment"])"#),
            (FileKind::Shell, r#"path=/"foo/bar # literal""#),
            (FileKind::Shell, r#"path=/["]foo/bar # literal""#),
        ] {
            assert_eq!(format(code, kind, &options), FormatResult::default(), "{kind:?}");
            let text = format!("{code}\nnext = 1 # Keep this comment.\n");
            let expected = format!("{code}\n# Keep this comment.\nnext = 1\n");
            assert_eq!(
                format(&text, kind, &options).fixed_text.as_deref(),
                Some(expected.as_str()),
                "{kind:?}"
            );
            assert_eq!(format(&expected, kind, &options), FormatResult::default(), "{kind:?}");
        }
    }

    #[test]
    fn uncertain_slashes_preserve_heredocs_and_block_scalars() {
        let options = FormatOptions::default();
        for (kind, text) in [
            (
                FileKind::Shell,
                "DIR=/root cat <<EOF /dev/stdin\nliteral # not a comment\nEOF\n",
            ),
            (FileKind::Yaml, "foo/\"bar\": |\n  literal # not a comment\n"),
            (
                FileKind::Shell,
                "DIR=/\"root\" cat <<'EOF'\nliteral # not a comment\nEOF\n",
            ),
            (
                FileKind::Shell,
                "cat <<'EOF' DIR=/\"root\"\nliteral # not a comment\nEOF\n",
            ),
            (
                FileKind::Yaml,
                "/path\"key\": |\n  literal # not a comment\nnext: value\n",
            ),
        ] {
            assert_eq!(format(text, kind, &options), FormatResult::default(), "{text}");
            assert!(check(text, kind, &options).violations.is_empty(), "{text}");
        }
    }

    #[test]
    fn yaml_block_scalars_preserve_hash_lines_verbatim() {
        let options = FormatOptions::default();
        for text in [
            "steps:\n  - name: Build\n    run: |\n      # First clause; second clause\n      # continues on next line\n      echo ok\n",
            "items:\n  - |\n    # First clause; second clause\n",
            "script: |2-\n  # First clause; second clause\n",
            "run: | # comment\n  # First clause; second clause\n",
        ] {
            assert_eq!(
                format(text, FileKind::Yaml, &options),
                FormatResult::default(),
                "YAML block scalar must stay untouched:\n{text}"
            );
        }
    }

    #[test]
    fn escaped_quote_char_literal_preserves_subsequent_multiline_string() {
        let text = concat!(
            "fn demo(c: char) {\n",
            "    let is_quote = matches!(c, '\\''|'\"');\n",
            "    let msg = \"\n",
            "// This string literal has a semicolon; it must never be changed.\n",
            "\";\n",
            "}\n",
        );
        assert_eq!(
            format(text, FileKind::Rust, &FormatOptions::default()),
            FormatResult::default()
        );
    }

    #[test]
    fn block_comment_lines_and_nested_comments_do_not_rewrite_live_code() {
        let c_text = "int x = 1; /* block comment\n// close block */ continue; break;\n";
        assert_eq!(
            format(c_text, FileKind::CLike, &FormatOptions::default()),
            FormatResult::default()
        );

        let rust_nested = "/* outer /* inner */\n// close outer */ continue; break;\n";
        assert_eq!(
            format(rust_nested, FileKind::Rust, &FormatOptions::default()),
            FormatResult::default()
        );

        let trailing_after_block = "/* block\ninside block\n*/ int x = 1; // handles glob /*/foo\n";
        let result = format(trailing_after_block, FileKind::CLike, &all_rules());
        assert!(
            result.fixed_text.is_none(),
            "trailing comment after closing block comment must not be moved inside block comment: {:?}",
            result.fixed_text
        );
    }

    #[test]
    fn multiline_strings_heredocs_templates_and_other_languages_are_preserved() {
        let options = FormatOptions::default();
        let cases = [
            (
                FileKind::Shell,
                "MSG=\"first line\n# not a comment; second clause\n\"\n",
            ),
            (
                FileKind::Shell,
                "cat <<EOF # write config\n# inside heredoc; must not change\nEOF\n",
            ),
            (
                FileKind::Toml,
                "path = '''\nC:\\dir\\'''\n# First clause; second clause.\n",
            ),
            (
                FileKind::JavaScript,
                "const s = `a ${x === '`' ? 1 : 2}\n// inside template; must not change\n`;\n",
            ),
            (
                FileKind::CLike,
                "const char* s = R\"(\n// not a comment; must not change\n)\";\n",
            ),
            (FileKind::Sql, "SELECT '\n-- not a comment; must not change\n';\n"),
            (
                FileKind::Sql,
                "CREATE FUNCTION f() AS $$\n-- not a comment; must not change\n$$;\n",
            ),
            (FileKind::Sql, "/*\n-- close */ DROP TABLE foo; SELECT 1;\n"),
            (FileKind::Lua, "local s = [[\n-- not a comment; must not change\n]]\n"),
            (FileKind::Ruby, "s = <<~EOF\n# not a comment; must not change\nEOF\n"),
            (FileKind::CMake, "set(S \"\n# not a comment; must not change\n\")\n"),
            (FileKind::Dockerfile, "COPY <<EOF /app.conf\n# key; val\nEOF\n"),
        ];

        for (kind, text) in cases {
            if kind == FileKind::Toml {
                // TOML literal string closes properly on line 2, so line 3's comment IS formatted.
                let fixed = format(text, kind, &options)
                    .fixed_text
                    .expect("TOML comment after ''' should format");
                assert!(fixed.contains("# First clause.\n# Second clause.\n"), "{fixed}");
            } else {
                assert_eq!(
                    format(text, kind, &options),
                    FormatResult::default(),
                    "multiline construct must stay verbatim for {kind:?}:\n{text}"
                );
            }
        }
    }

    #[test]
    fn python_docstring_edge_cases_preserve_code_and_fix_quotes() {
        let options = FormatOptions::default();

        // f-strings and bytes literals are never docstrings.
        for code in [
            "def f(x):\n    f\"\"\"\n    First clause; second clause {x}.\n    \"\"\"\n",
            "def f():\n    b\"\"\"\n    First clause; second clause.\n    \"\"\"\n",
            // Implicit string concatenation.
            "def f():\n    s = (\n        \"hello \"\n        \"\"\"\n        First clause; second clause.\n        \"\"\"\n    )\n",
            // Hash inside string on preceding continuation line.
            "def f():\n    s = \"http://x#frag\" + \\\n        \"\"\"\n        First clause; second clause.\n        \"\"\"\n",
        ] {
            assert_eq!(
                format(code, FileKind::Python, &options),
                FormatResult::default(),
                "must not treat Python value literal as docstring:\n{code}"
            );
        }

        // Escaped triple quote inside docstring must not end docstring early.
        let escaped =
            "def f():\n    \"\"\"\n    Example \\\"\"\" text.\n    Second sentence; another clause.\n    \"\"\"\n";
        let escaped_result = format(escaped, FileKind::Python, &options);
        assert!(
            escaped_result
                .fixed_text
                .as_deref()
                .is_some_and(|text| text.contains("Second sentence.\n    Another clause.")),
            "escaped triple quote must not truncate docstring parsing: {escaped_result:?}"
        );

        // Opening-line list marker must not be dropped.
        let opening_list = "def f():\n    \"\"\"- First item; second part.\n    \"\"\"\n";
        let opening_result = format(opening_list, FileKind::Python, &options);
        if let Some(fixed) = opening_result.fixed_text {
            assert!(
                fixed.contains("- First item"),
                "opening-line list marker must be preserved:\n{fixed}"
            );
        }

        // Opening shares line but closing is on its own line: --docstring-quotes must still move opening quotes.
        let quote_options = FormatOptions {
            rules: RuleSet {
                docstring_quotes: true,
                ..RuleSet::default()
            },
            ..FormatOptions::default()
        };
        let split_opening = "def f():\n    \"\"\"One short\n    sentence.\n    \"\"\"\n";
        let fixed = format(split_opening, FileKind::Python, &quote_options)
            .fixed_text
            .expect("opening quotes should move onto their own line");
        assert!(
            fixed.starts_with("def f():\n    \"\"\"\n"),
            "opening quotes must move to their own line when closing quotes are on their own line:\n{fixed}"
        );
    }

    #[test]
    fn join_sentences_reports_fixable_violation_and_converges() {
        let options = FormatOptions {
            join_sentences: true,
            ..FormatOptions::default()
        };
        let text = "Short first.\nShort second.\n";
        let checked = check(text, FileKind::Markdown, &options);
        assert!(
            checked.violations.iter().any(|violation| violation.fixable),
            "check() with --join-sentences must report a fixable violation: {checked:?}"
        );
        let formatted = format(text, FileKind::Markdown, &options);
        assert_eq!(formatted.fixed_text.as_deref(), Some("Short first. Short second.\n"));
        assert_eq!(checked.violations, formatted.violations);
        assert_eq!(
            format("Short first. Short second.\n", FileKind::Markdown, &options),
            FormatResult::default()
        );
    }

    #[test]
    fn line_too_long_respects_rule_toggle_per_line_fixability_and_last_suffix() {
        let only_semicolons = FormatOptions {
            max_width: 30,
            rules: RuleSet {
                semicolon: true,
                line_too_long: false,
                mid_clause_break: false,
                em_dash: false,
                trailing_comment: false,
                docstring_quotes: false,
            },
            ..FormatOptions::default()
        };
        let text = "First clause; see https://example.com/very/long/unbreakable/url/path.\n";
        let checked = check(text, FileKind::Markdown, &only_semicolons);
        assert!(
            !checked
                .violations
                .iter()
                .any(|violation| violation.kind == ViolationKind::LineTooLong),
            "LineTooLong must not be emitted when rules.line_too_long is false: {checked:?}"
        );

        let all = FormatOptions {
            max_width: 30,
            strict: true,
            ..FormatOptions::default()
        };
        let mixed = "First clause; second clause.\nSupercalifragilisticexpialidocious123.\n";
        let mixed_checked = check(mixed, FileKind::Markdown, &all);
        let url_violation = mixed_checked
            .violations
            .iter()
            .find(|violation| violation.line == 2 && violation.kind == ViolationKind::LineTooLong)
            .expect("URL line should report LineTooLong");
        assert!(
            !url_violation.fixable,
            "unchanged unbreakable URL line must report fixable = false even when another line changed: {url_violation:?}"
        );

        let docstring = "def f():\n    \"\"\"\n    12345678901234567890123\"\"\"\n";
        let doc_opts = FormatOptions {
            max_width: 28,
            strict: true,
            ..FormatOptions::default()
        };
        // Line 3 is 4 indent + 23 chars + 3 closing quotes = 30 chars (> 28).
        let doc_checked = check(docstring, FileKind::Python, &doc_opts);
        assert!(
            doc_checked
                .violations
                .iter()
                .any(|violation| violation.kind == ViolationKind::LineTooLong),
            "closing docstring quotes width must count toward max_width: {doc_checked:?}"
        );
    }

    #[test]
    fn atom_attached_em_dash_and_dash_semicolon_combination_converge_in_one_pass() {
        let options = FormatOptions::default();

        let atom_dash = "Use `foo`—it is faster.\n";
        let atom_result = format(atom_dash, FileKind::Markdown, &options);
        assert!(
            atom_result
                .fixed_text
                .as_deref()
                .is_some_and(|fixed| !fixed.contains('—')),
            "em dash attached directly after inline code atom should be rewritten: {atom_result:?}"
        );

        let mixed = "First — alpha; second — beta.\n";
        let first = format(mixed, FileKind::Markdown, &options);
        let fixed = first.fixed_text.expect("should rewrite mixed dash and semicolon");
        assert_eq!(
            format(&fixed, FileKind::Markdown, &options),
            FormatResult::default(),
            "mixed dash and semicolon must converge in a single pass:\n{fixed}"
        );
    }

    #[test]
    fn javascript_division_preserves_multiline_template_content() {
        let text = concat!(
            "const value = total / count + `\n",
            "// literal; text must stay unchanged\n",
            "// even when it looks like wrapped\n",
            "// prose.\n",
            "`;\n",
            "const next = 1; // Keep this comment.\n",
        );
        let expected = concat!(
            "const value = total / count + `\n",
            "// literal; text must stay unchanged\n",
            "// even when it looks like wrapped\n",
            "// prose.\n",
            "`;\n",
            "// Keep this comment.\n",
            "const next = 1;\n",
        );
        let options = all_rules();
        assert_eq!(
            format(text, FileKind::JavaScript, &options).fixed_text.as_deref(),
            Some(expected)
        );
        assert_eq!(
            format(expected, FileKind::JavaScript, &options),
            FormatResult::default()
        );
    }

    #[test]
    fn javascript_uncertain_slashes_preserve_remaining_source() {
        let options = FormatOptions::default();
        for opening in [
            "const value = total() / count + `\n",
            "const value = /[[a]--[/]]/v + `\n",
        ] {
            let text = format!(
                "{opening}{}",
                concat!(
                    "// literal; text must stay unchanged\n",
                    "// even when it looks like wrapped\n",
                    "// prose.\n",
                    "`;\n",
                    "const next = 1; // Keep this comment in place when state is uncertain.\n",
                )
            );
            assert_eq!(format(&text, FileKind::JavaScript, &options), FormatResult::default());
            assert_eq!(
                check(&text, FileKind::JavaScript, &options).violations,
                [] as [Violation; 0]
            );
        }
    }

    #[test]
    fn jsx_preserves_rendered_text_and_formats_expression_comments() {
        let options = FormatOptions::default();

        // Exact reproduced <p> element with two visible `//`-prefixed JSX text lines.
        let literal_p = concat!(
            "const message = <p>\n",
            "  // the quick brown fox\n",
            "  // jumps over the fence.\n",
            "</p>;\n",
        );
        assert_eq!(format(literal_p, FileKind::Jsx, &options), FormatResult::default());
        assert_eq!(check(literal_p, FileKind::Jsx, &options).violations, Vec::new());

        // Real comments inside `{ ... }` expressions format while fragments, nested tags, and sibling text stay intact.
        let mixed = concat!(
            "const View = () => (\n",
            "  <>\n",
            "    // rendered fragment text\n",
            "    // stays verbatim.\n",
            "    {\n",
            "      // This real comment inside an expression breaks\n",
            "      // in the middle of a clause.\n",
            "      items.map((item) => (\n",
            "        <section>\n",
            "          // nested literal text\n",
            "          // also stays verbatim.\n",
            "        </section>\n",
            "      ))\n",
            "    }\n",
            "  </>\n",
            ");\n",
        );
        let expected = concat!(
            "const View = () => (\n",
            "  <>\n",
            "    // rendered fragment text\n",
            "    // stays verbatim.\n",
            "    {\n",
            "      // This real comment inside an expression breaks in the middle of a clause.\n",
            "      items.map((item) => (\n",
            "        <section>\n",
            "          // nested literal text\n",
            "          // also stays verbatim.\n",
            "        </section>\n",
            "      ))\n",
            "    }\n",
            "  </>\n",
            ");\n",
        );
        let first = format(mixed, FileKind::Jsx, &options);
        assert_eq!(first.fixed_text.as_deref(), Some(expected));
        assert_eq!(check(mixed, FileKind::Jsx, &options).violations.len(), 1);
        // Idempotent and check/fix agree on formatted output.
        assert_eq!(format(expected, FileKind::Jsx, &options), FormatResult::default());
        assert_eq!(check(expected, FileKind::Jsx, &options).violations, Vec::new());

        // TypeScript generics and ordinary comparisons do not enter JSX text mode.
        let generic_ts = concat!(
            "const id = <T extends object>(value: T) => {\n",
            "  // A normal comment after a generic arrow\n",
            "  // function still formats cleanly.\n",
            "  return value;\n",
            "};\n",
        );
        let fixed_generic = format(generic_ts, FileKind::Jsx, &options)
            .fixed_text
            .expect("comment after TS generic should format");
        assert!(
            fixed_generic.contains("// A normal comment after a generic arrow function still formats cleanly."),
            "{fixed_generic}"
        );
        assert_eq!(format(&fixed_generic, FileKind::Jsx, &options), FormatResult::default());
    }
}

#[cfg(test)]
mod test_line_range_scoping {
    use super::*;
    use crate::options::RuleSet;

    /// Three doc comment blocks, each one sentence too long for the width, with code between them.
    const THREE_BLOCKS: &str = "\
/// One sentence in the first block. Another sentence that does not fit.
fn first() {}

/// One sentence in the second block. Another sentence that does not fit.
fn second() {}

/// One sentence in the third block. Another sentence that does not fit.
fn third() {}
";

    /// Options with a width that forces every block of [`THREE_BLOCKS`] to split, and the given selection.
    fn options(selection: &str) -> FormatOptions {
        FormatOptions {
            line_ranges: ranges(selection),
            ..FormatOptions::with_width(50)
        }
    }

    /// The given selection, where empty text means no selection at all.
    fn ranges(selection: &str) -> LineRanges {
        if selection.is_empty() {
            return LineRanges::default();
        }
        selection.parse().expect("the selection should parse")
    }

    /// Lines of the fixed text, or of the input when nothing changed.
    fn fixed_lines(text: &str, options: &FormatOptions) -> Vec<String> {
        let result = format(text, FileKind::Rust, options);
        let fixed = result.fixed_text.unwrap_or_else(|| text.to_string());
        fixed.lines().map(str::to_string).collect()
    }

    #[test]
    fn only_the_selected_block_is_reflowed() {
        let lines = fixed_lines(THREE_BLOCKS, &options("4"));
        assert_eq!(
            lines,
            vec![
                "/// One sentence in the first block. Another sentence that does not fit.",
                "fn first() {}",
                "",
                "/// One sentence in the second block.",
                "/// Another sentence that does not fit.",
                "fn second() {}",
                "",
                "/// One sentence in the third block. Another sentence that does not fit.",
                "fn third() {}",
            ]
        );
    }

    #[test]
    fn only_the_selected_block_is_reported() {
        let violations = check(THREE_BLOCKS, FileKind::Rust, &options("4")).violations;
        assert_eq!(
            violations.iter().map(|violation| violation.line).collect::<Vec<_>>(),
            vec![4]
        );
    }

    #[test]
    fn separate_ranges_each_select_their_own_block() {
        let violations = check(THREE_BLOCKS, FileKind::Rust, &options("1,7")).violations;
        assert_eq!(
            violations.iter().map(|violation| violation.line).collect::<Vec<_>>(),
            vec![1, 7]
        );
    }

    #[test]
    fn an_empty_selection_gives_the_unscoped_result() {
        let scoped = format(THREE_BLOCKS, FileKind::Rust, &options(""));
        let unscoped = format(THREE_BLOCKS, FileKind::Rust, &FormatOptions::with_width(50));
        assert_eq!(scoped.fixed_text, unscoped.fixed_text);
        assert_eq!(scoped.violations, unscoped.violations);
    }

    #[test]
    fn a_selection_matching_no_block_changes_nothing() {
        let result = format(THREE_BLOCKS, FileKind::Rust, &options("2-3"));
        assert_eq!(result.fixed_text, None);
        assert_eq!(result.violations, [] as [Violation; 0]);
    }

    #[test]
    fn a_block_overlapping_the_selection_is_reflowed_in_full() {
        let text = "\
/// One sentence in a block spread over two lines. Another
/// sentence that does not fit on one line.
fn only() {}
";
        // The selection names only the second line of the block,
        // so taking the block as a whole has to rewrite the first line and report its violations too.
        let result = format(text, FileKind::Rust, &options("2"));
        assert_eq!(
            result.fixed_text.as_deref(),
            Some(
                "/// One sentence in a block spread over two lines.\n\
                 /// Another sentence that does not fit on one line.\nfn only() {}\n"
            )
        );
        assert!(result.violations.iter().all(|violation| violation.line == 1));
        let unscoped = format(text, FileKind::Rust, &options(""));
        assert_eq!(result.fixed_text, unscoped.fixed_text);
        assert_eq!(result.violations, unscoped.violations);
    }

    #[test]
    fn a_trailing_comment_outside_the_selection_is_left_alone() {
        let text = "fn first() {} // A note.\nfn second() {} // Another note.\n";
        let options = FormatOptions {
            rules: RuleSet::ALL,
            line_ranges: "2".parse().expect("the selection should parse"),
            ..FormatOptions::default()
        };
        let result = format(text, FileKind::Rust, &options);
        assert_eq!(
            result.fixed_text.as_deref(),
            Some("fn first() {} // A note.\n// Another note.\nfn second() {}\n")
        );
        assert_eq!(
            result
                .violations
                .iter()
                .map(|violation| violation.line)
                .collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn a_block_below_a_moved_trailing_comment_keeps_its_place() {
        let text = "\
fn first() {} // A note that moves onto its own line.
/// One sentence in the block. Another sentence that does not fit.
fn second() {}
";
        let options = FormatOptions {
            rules: RuleSet::ALL,
            line_ranges: "1".parse().expect("the selection should parse"),
            ..FormatOptions::with_width(50)
        };
        // The move adds a line, so the block that was on line 2 is on line 3 of the fixed text.
        // It is outside the selection either way, so it has to come through untouched.
        let result = format(text, FileKind::Rust, &options);
        assert_eq!(
            result.fixed_text.as_deref(),
            Some(
                "// A note that moves onto its own line.\nfn first() {}\n\
                 /// One sentence in the block. Another sentence that does not fit.\nfn second() {}\n"
            )
        );
    }

    #[test]
    fn the_fixed_ranges_follow_the_lines_a_reflow_adds() {
        // Lines 1 to 4 hold the first two blocks, and each of them splits into two lines,
        // so the four selected lines are six lines of the fixed text.
        let result = format(THREE_BLOCKS, FileKind::Rust, &options("1-4"));
        assert_eq!(
            result
                .fixed_line_ranges
                .iter()
                .map(|range| (*range.start(), *range.end()))
                .collect::<Vec<_>>(),
            vec![(1, 6)]
        );
    }

    #[test]
    fn the_fixed_ranges_stay_empty_without_a_selection() {
        let result = format(THREE_BLOCKS, FileKind::Rust, &FormatOptions::with_width(50));
        assert!(result.fixed_line_ranges.is_empty());
    }
}

#[cfg(test)]
mod test_shift_ranges {
    use super::*;

    fn replacements(replaced: &[usize], length: usize) -> Vec<Option<(String, String)>> {
        (0..length)
            .map(|index| replaced.contains(&index).then(|| (String::new(), String::new())))
            .collect()
    }

    fn shifted(selection: &str, replaced: &[usize], length: usize) -> Vec<(usize, usize)> {
        let ranges: LineRanges = selection.parse().expect("the selection should parse");
        shift_ranges(&ranges, &replacements(replaced, length))
            .iter()
            .map(|range| (*range.start(), *range.end()))
            .collect()
    }

    #[test]
    fn nothing_moves_without_a_replacement() {
        assert_eq!(shifted("5-10", &[], 20), vec![(5, 10)]);
    }

    #[test]
    fn an_empty_selection_stays_empty() {
        let empty = LineRanges::default();
        assert!(shift_ranges(&empty, &replacements(&[0], 5)).is_empty());
    }

    #[test]
    fn a_replacement_above_the_selection_moves_it_down() {
        assert_eq!(shifted("5-10", &[0], 20), vec![(6, 11)]);
        assert_eq!(shifted("5-10", &[0, 1, 2], 20), vec![(8, 13)]);
    }

    #[test]
    fn a_replacement_below_the_selection_leaves_it_alone() {
        assert_eq!(shifted("5-10", &[14], 20), vec![(5, 10)]);
    }

    #[test]
    fn a_replacement_inside_the_selection_stretches_it() {
        assert_eq!(shifted("5-10", &[6], 20), vec![(5, 11)]);
    }

    #[test]
    fn a_replaced_line_covers_both_lines_it_became() {
        // Line 5 is the zero based index 4, and becomes lines 5 and 6.
        assert_eq!(shifted("5", &[4], 20), vec![(5, 6)]);
        assert_eq!(shifted("1", &[0], 20), vec![(1, 2)]);
    }

    #[test]
    fn a_replacement_on_the_last_line_is_covered() {
        assert_eq!(shifted("20", &[19], 20), vec![(20, 21)]);
    }

    #[test]
    fn several_ranges_each_take_the_replacements_above_them() {
        assert_eq!(shifted("5,15", &[0, 9], 20), vec![(6, 6), (17, 17)]);
    }
}

#[cfg(test)]
mod test_string_literals_stay_verbatim {
    use super::*;

    /// A line inside a string literal that looks like a long comment.
    const LONG_LINE: &str =
        "this line is inside the string literal, with a clause, and another clause that keeps going past the limit";

    /// Options with a narrow width, so `LONG_LINE` would be reflowed if it were prose.
    fn narrow() -> FormatOptions {
        FormatOptions {
            max_width: 80,
            ..FormatOptions::default()
        }
    }

    /// Assert that formatting `text` as `kind` changes nothing and reports nothing.
    fn assert_unchanged(text: &str, kind: FileKind) {
        assert_eq!(
            format(text, kind, &narrow()),
            FormatResult::default(),
            "{kind:?}:\n{text}"
        );
    }

    #[test]
    fn a_bash_ansi_c_quoted_escape_does_not_open_a_string() {
        let text = format!("z=$'it\\'s'\necho 'first line of a multi line string\n# {LONG_LINE}\n'\n");
        assert_unchanged(&text, FileKind::Shell);
    }

    #[test]
    fn an_escaped_shell_quote_does_not_open_a_string() {
        for code in [
            r"echo it\'s ready",
            r"echo 'it'\''s'",
            r#"echo \"quoted"#,
            r"echo \# it\'s",
            r"echo a\ # it\'s",
            r"echo a\ 'b' it\'s",
            r"echo \\",
        ] {
            let text = format!("{code}\necho 'first line\n# {LONG_LINE}\n# {LONG_LINE}\n'\n");
            assert_unchanged(&text, FileKind::Shell);
            assert_unchanged(&format!("RUN {text}"), FileKind::Dockerfile);
        }
    }

    #[test]
    fn no_break_spaces_survive_a_reflow() {
        for space in ['\u{a0}', '\u{2007}', '\u{202f}'] {
            let text =
                format!("The distance between the two of them is\nabout 10{space}km when measured along the road.\n");
            let fixed = format(&text, FileKind::Markdown, &FormatOptions::with_width(120)).fixed_text;
            let expected =
                format!("The distance between the two of them is about 10{space}km when measured along the road.\n");
            assert_eq!(fixed, Some(expected));

            // A width that ends right after the number moves the unit with it.
            let narrow_text = format!("The distance between the two of them is about 10{space}km along the road\n");
            let fixed = format(&narrow_text, FileKind::Markdown, &FormatOptions::with_width(49)).fixed_text;
            assert!(fixed.is_some_and(|fixed| fixed.contains(&format!("10{space}km"))));
        }
    }

    #[test]
    fn a_multi_line_dart_string_stays_verbatim() {
        let dart = FileKind::from_extension("dart").unwrap();
        for quotes in ["'''", "\"\"\""] {
            for prefix in ["", "r"] {
                let text = format!("var a = {prefix}{quotes}\n// {LONG_LINE}\n// {LONG_LINE}\n{quotes};\n");
                assert_unchanged(&text, dart);
            }
        }
        let raw = format!("var a = r'''\n\\''';\n// {LONG_LINE}\n");
        assert!(format(&raw, dart, &narrow()).fixed_text.is_some());
        let word = format!("var a = for'''\n\\'''\n// {LONG_LINE}\n''';\n");
        assert_unchanged(&word, dart);
    }

    #[test]
    fn a_shift_in_shell_arithmetic_is_not_a_heredoc() {
        for code in [
            "size=$((1 << 4))",
            "((size = 1 << BITS))",
            "size=$(((1 + 2) << (3 + BITS)))",
            "echo $((1 + 1)) $((1 << 4))",
        ] {
            let result = format(&format!("{code}\n# {LONG_LINE}\n"), FileKind::Shell, &narrow());
            assert!(
                result.fixed_text.is_some(),
                "{code}: the real comment should be reflowed"
            );
        }
        assert_unchanged(
            &format!("size=$((123456 << 4)) '\n# {LONG_LINE}\n# {LONG_LINE}\n'\n"),
            FileKind::Shell,
        );
        for code in ["echo $((1 + 1)) && cat <<4", "(cat <<4)", "x=$(cat <<4)"] {
            assert_unchanged(&format!("{code}\n# {LONG_LINE}\n4\n"), FileKind::Shell);
        }
    }

    #[test]
    fn an_inner_attribute_on_the_first_rust_line_is_code() {
        let text = format!("#![doc = r#\"\n// {LONG_LINE}\n// {LONG_LINE}\n\"#]\n");
        assert_unchanged(&text, FileKind::Rust);
    }

    #[test]
    fn a_shebang_on_the_first_line_is_not_scanned() {
        for (shebang, kind, marker) in [
            ("#!/usr/bin/env run\"it", FileKind::Rust, "//"),
            ("#!/usr/bin/env run'it", FileKind::Shell, "#"),
        ] {
            let text = format!("{shebang}\n{marker} {LONG_LINE}\n");
            assert!(format(&text, kind, &narrow()).fixed_text.is_some(), "{kind:?}");
        }
    }

    #[test]
    fn a_bash_ansi_c_quoted_string_may_span_lines() {
        let text = format!("z=$'first line \\'\n# {LONG_LINE}\n'\n");
        assert_unchanged(&text, FileKind::Shell);
    }

    #[test]
    fn a_sql_escape_string_does_not_open_a_string() {
        let text = format!("SELECT E'it\\'s\n-- {LONG_LINE}\n';\n");
        assert_unchanged(&text, FileKind::Sql);
    }

    #[test]
    fn an_apostrophe_in_a_plain_yaml_value_does_not_open_a_string() {
        for value in [
            "Don't panic",
            "see [the 'guide",
            "rock, paper, 'n scissors",
            "rock - 'n roll",
            "5 \" wide",
            "a !b 'n c",
            "a:'n b",
        ] {
            let text = format!("title: {value}\nbody: |\n  It's a summary\n  # {LONG_LINE}\n  # {LONG_LINE}\n");
            assert_unchanged(&text, FileKind::Yaml);

            let comment = format!("title: {value}\n# {LONG_LINE}\nname: other\n");
            let result = format(&comment, FileKind::Yaml, &narrow());
            assert!(
                result.fixed_text.is_some(),
                "{value}: the real comment should be reflowed"
            );
        }
        let text = "title: Don't panic\nbody: |\n  It's a summary\n  # Changes in the build that the\n  # pipeline produced today\n";
        assert_unchanged(text, FileKind::Yaml);
    }

    #[test]
    fn a_quoted_yaml_scalar_may_span_lines_wherever_a_scalar_starts() {
        for start in [
            "",
            "key: ",
            "- ",
            "- - ",
            "? ",
            "--- ",
            "- key: ",
            "key: [",
            "key: [a, ",
            "key: {a: ",
            "key: !!str ",
            "key: &anchor ",
            "key: !tag &anchor ",
            "{\"key\":",
        ] {
            for quote in ['\'', '"'] {
                let text = format!("{start}{quote}first line\n\n  # {LONG_LINE}\n  end{quote}\n");
                assert_unchanged(&text, FileKind::Yaml);
            }
        }
    }

    #[test]
    fn every_ruby_percent_literal_is_a_string() {
        for (open, close) in [
            ("SQL = %Q{", "}"),
            ("text = %(", ")"),
            ("words = %w[", "]"),
            ("words = %W<", ">"),
            ("symbols = %i(", ")"),
            ("command = %x|", "|"),
            ("call(%[", "])"),
        ] {
            let text = format!("{open}\n# {LONG_LINE}\n{close}\n");
            assert_unchanged(&text, FileKind::Ruby);
        }
    }

    #[test]
    fn a_ruby_modulo_before_a_parenthesis_is_not_a_percent_literal() {
        for code in ["remainder = total % (count)", "remainder = total%(count)"] {
            let text = format!("{code}\n# {LONG_LINE}\n");
            let result = format(&text, FileKind::Ruby, &narrow());
            assert!(
                result.fixed_text.is_some(),
                "{code}: the real comment should be reflowed"
            );
        }
    }

    #[test]
    fn doctest_expected_output_in_a_docstring_is_kept() {
        let text = format!(
            "def f():\n    \"\"\"\n    Summary line.\n\n    >>> print(\"output\")\n    {LONG_LINE}\n    ... continued\n    {LONG_LINE}\n    \"\"\"\n"
        );
        assert_unchanged(&text, FileKind::Python);
    }

    #[test]
    fn prose_after_a_doctest_is_still_formatted() {
        let text = format!("def f():\n    \"\"\"\n    >>> run()\n    done\n\n    {LONG_LINE}\n    \"\"\"\n");
        let result = format(&text, FileKind::Python, &narrow());
        assert!(
            result.fixed_text.is_some(),
            "the prose after the blank line should be reflowed"
        );
    }

    #[test]
    fn reflow_never_starts_a_markdown_line_with_an_html_block() {
        let options = FormatOptions {
            max_width: 60,
            ..FormatOptions::default()
        };
        for (sentence, tag) in [
            (
                "The first part of this sentence is long enough to need a break, <table> elements then follow it here.",
                "<table>",
            ),
            (
                "The first part of this sentence is long enough to need a break, </div> closes the block right here.",
                "</div>",
            ),
            (
                "The first part of this sentence is long enough to need a break, <!-- note --> sits right here too.",
                "<!--",
            ),
        ] {
            let text = format!("{sentence}\n");
            let result = format(&text, FileKind::Markdown, &options);
            let fixed = result.fixed_text.unwrap_or(text);
            assert!(
                fixed.lines().all(|line| !line.starts_with(tag)),
                "{tag} starts a line:\n{fixed}"
            );
        }
    }

    #[test]
    fn a_word_ending_in_e_before_a_quote_is_not_an_escape_string() {
        let text = format!("SELECT name'\\';\n-- {LONG_LINE}\n");
        let result = format(&text, FileKind::Sql, &narrow());
        assert!(
            result.fixed_text.is_some(),
            "the real comment after the string should be reflowed"
        );
    }
}

#[cfg(test)]
mod test_formatter_mutation_gaps {
    use super::*;

    #[test]
    fn mixed_line_endings_choose_dominant_ending_when_splitting_final_line() {
        // Two CRLF lines and one LF line -> dominant ending is CRLF; splitting final line without newline uses CRLF.
        let source = "First line.\r\nSecond line.\r\nThird line.\nAlpha sentence. Beta sentence.";
        let options = FormatOptions::with_width(25);
        let result = format(source, FileKind::Markdown, &options);
        let fixed = result.fixed_text.expect("final line should split");
        assert!(fixed.contains("Alpha sentence.\r\nBeta sentence."), "{fixed:?}");

        // Equal CRLF and LF lines default to LF (`>` not `>=`).
        let tied = "First line.\r\nSecond line.\nAlpha sentence. Beta sentence.";
        let tied_fixed = format(tied, FileKind::Markdown, &options)
            .fixed_text
            .expect("tied endings should split");
        assert!(tied_fixed.contains("Alpha sentence.\nBeta sentence."), "{tied_fixed:?}");
    }

    #[test]
    fn shift_ranges_leaves_empty_selection_empty_when_replacements_exist() {
        let empty = LineRanges::default();
        let replacements = vec![Some(("// a".to_string(), "let x = 1;".to_string()))];
        let shifted = shift_ranges(&empty, &replacements);
        assert!(shifted.is_empty());
    }
}
