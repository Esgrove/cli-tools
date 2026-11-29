//! Rewriting regions into the documented order, and the safety checks on the result.
//!
//! Each unit becomes a piece of text: the line break and blank lines before it,
//! its comments, attributes, and item text with the nested regions already rewritten,
//! and the rest of its last line.
//! The pieces are stably sorted by their sort keys within each run between barriers,
//! and a `macro_rules!` definition is merged into the piece before it so the two move together.
//! A piece keeps its own separator while it follows the same piece as before,
//! and gets a blank line otherwise, so groups of single line items stay together when they do not move.

use anyhow::{Result, bail};

use crate::layout::{Placement, Region, SortKey, Unit};
use crate::source::slice;

/// Text of one unit, ready to be placed in a new order.
struct Piece<'source> {
    /// Line break and blank lines between the previous line and the unit, or an empty string at the region start.
    separator: &'source str,
    /// Comments, attributes, and item text, with the nested regions rewritten.
    body: String,
    /// Rest of the last line after the item, such as a trailing comment.
    trailing: &'source str,
    /// Byte offset where the trailing text ends.
    trail_end: usize,
    /// How the unit takes part in the ordering.
    placement: Placement,
}

/// Return the rewritten text of `region`, which replaces the source text from its start to its end.
///
/// # Errors
/// Returns an error if an item shares a line with the item before it, which the pieces cannot represent.
pub fn render_region(source: &str, region: &Region, newline: &str) -> Result<String> {
    let prefix_end = if starts_line(source, region.start) {
        region.start
    } else {
        line_rest_end(source, region.start, region.end)
    };
    let mut pieces: Vec<Piece<'_>> = Vec::new();
    let mut previous_end = prefix_end;
    let region_starts_line = starts_line(source, region.start);
    for (index, unit) in region.units.iter().enumerate() {
        let trail_limit = region.units.get(index + 1).map_or(region.end, |next| next.span.start);
        let piece = unit_piece(
            source,
            unit,
            previous_end,
            index == 0 && region_starts_line,
            trail_limit,
            newline,
        )?;
        previous_end = piece.trail_end;
        match (piece.placement, pieces.last_mut()) {
            (Placement::FollowPrevious, Some(previous)) => {
                previous.body.push_str(previous.trailing);
                previous.body.push_str(piece.separator);
                previous.body.push_str(&piece.body);
                previous.trailing = piece.trailing;
                previous.trail_end = piece.trail_end;
            }
            (Placement::FollowPrevious, None) => pieces.push(Piece {
                placement: Placement::Barrier,
                ..piece
            }),
            _ => pieces.push(piece),
        }
    }
    let mut output = slice(source, region.start..prefix_end)?.to_string();
    let Some(first_piece) = pieces.first() else {
        output.push_str(slice(source, prefix_end..region.end)?);
        return Ok(output);
    };
    let blank_separator = newline.repeat(2);
    let order = sorted_order(&pieces);
    let mut previous_index = None;
    for (position, &index) in order.iter().enumerate() {
        let Some(piece) = pieces.get(index) else {
            continue;
        };
        let separator = if position == 0 {
            first_piece.separator
        } else if previous_index.is_some_and(|previous| previous + 1 == index) || has_blank_line(piece.separator) {
            piece.separator
        } else {
            &blank_separator
        };
        output.push_str(separator);
        output.push_str(&piece.body);
        output.push_str(piece.trailing);
        previous_index = Some(index);
    }
    let last_end = pieces.last().map_or(prefix_end, |piece| piece.trail_end);
    output.push_str(slice(source, last_end..region.end)?);
    Ok(output)
}

/// Return an error unless `fixed` is a valid reordering of `original`.
///
/// The fixed text must parse, hold the same number of items, consist of the same non-blank lines,
/// and pass the order check.
///
/// # Errors
/// Returns an error describing the first failed check.
pub fn verify(original: &str, fixed: &str) -> Result<()> {
    let item_count = |text: &str| crate::source::with_parsed(text, |file, _| Ok(file.items.len()));
    if item_count(original)? != item_count(fixed)? {
        bail!("the reordered text has a different number of items");
    }
    if non_blank_lines(original) != non_blank_lines(fixed) {
        bail!("the reordered text changed the content of a line");
    }
    if let Some(violation) = crate::check_source(fixed)?.first() {
        bail!("the reordered text still has {violation} at line {}", violation.line);
    }
    Ok(())
}

/// Build the piece of one unit, whose leading text starts at `leading_start`.
///
/// The trailing text of the unit ends at its line break or at `trail_limit`, where the next unit starts.
fn unit_piece<'source>(
    source: &'source str,
    unit: &Unit,
    leading_start: usize,
    at_line_start: bool,
    trail_limit: usize,
    newline: &str,
) -> Result<Piece<'source>> {
    let leading = slice(source, leading_start..unit.span.start)?;
    let mut body_start = if at_line_start {
        leading_start
    } else {
        let Some(line_break) = leading.find('\n') else {
            bail!(
                "`{}` at line {} shares a line with the item before it",
                unit.label,
                unit.line
            );
        };
        leading_start + line_break + 1
    };
    for line in slice(source, body_start..unit.span.start)?.split_inclusive('\n') {
        if line.ends_with('\n') && line.trim().is_empty() {
            body_start += line.len();
        } else {
            break;
        }
    }
    let mut body = slice(source, body_start..unit.span.start)?.to_string();
    let mut cursor = unit.span.start;
    for nested in &unit.nested {
        body.push_str(slice(source, cursor..nested.start)?);
        body.push_str(&render_region(source, nested, newline)?);
        cursor = nested.end;
    }
    body.push_str(slice(source, cursor..unit.span.end)?);
    let trail_end = line_rest_end(source, unit.span.end, trail_limit);
    Ok(Piece {
        separator: slice(source, leading_start..body_start)?,
        body,
        trailing: slice(source, unit.span.end..trail_end)?,
        trail_end,
        placement: unit.placement,
    })
}

/// Return the piece indices in their sorted order, keeping barriers in place.
fn sorted_order(pieces: &[Piece<'_>]) -> Vec<usize> {
    let mut run = 0_usize;
    let mut keys: Vec<(usize, Option<SortKey>, usize)> = Vec::with_capacity(pieces.len());
    for (index, piece) in pieces.iter().enumerate() {
        match piece.placement {
            Placement::Ranked(key) => keys.push((run * 2, Some(key), index)),
            Placement::Barrier | Placement::FollowPrevious => {
                keys.push((run * 2 + 1, None, index));
                run += 1;
            }
        }
    }
    keys.sort();
    keys.into_iter().map(|(_, _, index)| index).collect()
}

/// Return the byte offset where the line containing `from` ends, before its line break, within `limit`.
fn line_rest_end(source: &str, from: usize, limit: usize) -> usize {
    let rest = source.get(from..limit).unwrap_or_default();
    rest.find('\n').map_or(limit, |line_break| {
        let end = from + line_break;
        if rest.get(..line_break).is_some_and(|line| line.ends_with('\r')) {
            end - 1
        } else {
            end
        }
    })
}

/// Return whether `offset` is at the start of a line.
fn starts_line(source: &str, offset: usize) -> bool {
    offset == 0 || source.get(..offset).is_some_and(|before| before.ends_with('\n'))
}

/// Return whether a separator holds at least one blank line.
fn has_blank_line(separator: &str) -> bool {
    separator.matches('\n').count() >= 2
}

/// Return the sorted non-blank lines of a text, without line break characters.
fn non_blank_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines.sort_unstable();
    lines
}

#[cfg(test)]
mod test_fix_source {
    use crate::fix_source;

    fn fixed(code: &str) -> String {
        fix_source(code).unwrap().expect("the code should need a fix")
    }

    #[test]
    fn moves_a_public_function_before_a_private_one_with_its_docs() {
        let code = "//! Module.\n\nuse std::fs;\n\n/// Helper.\nfn helper() {}\n\n/// Entry.\npub fn entry() {}\n";
        assert_eq!(
            fixed(code),
            "//! Module.\n\nuse std::fs;\n\n/// Entry.\npub fn entry() {}\n\n/// Helper.\nfn helper() {}\n"
        );
    }

    #[test]
    fn an_ordered_file_needs_no_fix() {
        assert_eq!(fix_source("const A: u8 = 1;\n\npub fn entry() {}\n").unwrap(), None);
    }

    #[test]
    fn groups_that_stay_together_keep_their_spacing() {
        let code = "use std::fs;\nuse std::io;\n\nconst A: u8 = 1;\nconst B: u8 = 2;\n\nfn a() {}\n\npub fn b() {}\n";
        assert_eq!(
            fixed(code),
            "use std::fs;\nuse std::io;\n\nconst A: u8 = 1;\nconst B: u8 = 2;\n\npub fn b() {}\n\nfn a() {}\n"
        );
    }

    #[test]
    fn moved_items_get_a_blank_line() {
        assert_eq!(
            fixed("const A: u8 = 1;\nfn a() {}\npub fn b() {}\n"),
            "const A: u8 = 1;\n\npub fn b() {}\n\nfn a() {}\n"
        );
    }

    #[test]
    fn factories_move_first_in_impl_blocks() {
        let code = "pub struct Store;\n\nimpl Store {\n    /// Owner.\n    pub fn owner(&self) -> &str {\n        \"\"\n    }\n\n    /// Open.\n    pub fn open(path: &str) -> Result<Self> {\n        todo!()\n    }\n}\n";
        assert_eq!(
            fixed(code),
            "pub struct Store;\n\nimpl Store {\n    /// Open.\n    pub fn open(path: &str) -> Result<Self> {\n        todo!()\n    }\n\n    /// Owner.\n    pub fn owner(&self) -> &str {\n        \"\"\n    }\n}\n"
        );
    }

    #[test]
    fn banner_comments_move_with_the_item_below_them() {
        let code = "// ---\n// Helpers\n// ---\n\nfn helper() {}\n\nconst A: u8 = 1;\n";
        assert_eq!(
            fixed(code),
            "const A: u8 = 1;\n\n// ---\n// Helpers\n// ---\n\nfn helper() {}\n"
        );
    }

    #[test]
    fn macro_calls_stay_last() {
        let code = "fn bench_a() {}\n\ncriterion_group!(benches, bench_a);\n\npub fn shared() {}\n";
        assert_eq!(
            fixed(code),
            "pub fn shared() {}\n\nfn bench_a() {}\n\ncriterion_group!(benches, bench_a);\n"
        );
    }

    #[test]
    fn macro_rules_definitions_move_with_the_item_before_them() {
        let code = "fn helper() {}\n\npub fn print_error() {}\n\n#[macro_export]\nmacro_rules! print_error {\n    () => {};\n}\n";
        assert_eq!(
            fixed(code),
            "pub fn print_error() {}\n\n#[macro_export]\nmacro_rules! print_error {\n    () => {};\n}\n\nfn helper() {}\n"
        );
    }

    #[test]
    fn cfg_variants_keep_their_relative_order() {
        let code = "fn helper() {}\n\n#[cfg(windows)]\npub fn separator() -> char { '\\\\' }\n\n#[cfg(not(windows))]\npub fn separator() -> char { '/' }\n";
        assert_eq!(
            fixed(code),
            "#[cfg(windows)]\npub fn separator() -> char { '\\\\' }\n\n#[cfg(not(windows))]\npub fn separator() -> char { '/' }\n\nfn helper() {}\n"
        );
    }

    #[test]
    fn trailing_comments_stay_with_their_item() {
        assert_eq!(
            fixed("fn a() {} // keep\npub fn b() {}\n"),
            "pub fn b() {}\n\nfn a() {} // keep\n"
        );
    }

    #[test]
    fn crlf_line_endings_are_kept() {
        let code = "fn a() {}\r\n\r\n/// B.\r\npub fn b() {\r\n}\r\n";
        assert_eq!(fixed(code), "/// B.\r\npub fn b() {\r\n}\r\n\r\nfn a() {}\r\n");
    }

    #[test]
    fn crlf_blank_lines_added_between_moved_items_use_crlf() {
        assert_eq!(
            fixed("const A: u8 = 1;\r\nfn a() {}\r\npub fn b() {}\r\n"),
            "const A: u8 = 1;\r\n\r\npub fn b() {}\r\n\r\nfn a() {}\r\n"
        );
    }

    #[test]
    fn crlf_after_inner_doc_comments_is_kept_when_the_first_item_moves() {
        let code =
            "//! Module.\r\n\r\npub enum Kind {\r\n    First,\r\n}\r\n\r\nstruct Holder {\r\n    value: u8,\r\n}\r\n";
        assert_eq!(
            fixed(code),
            "//! Module.\r\n\r\nstruct Holder {\r\n    value: u8,\r\n}\r\n\r\npub enum Kind {\r\n    First,\r\n}\r\n"
        );
    }

    #[test]
    fn test_modules_and_later_items_stay_as_written() {
        let code = "fn a() {}\n\npub fn b() {}\n\n#[cfg(test)]\nmod tests {\n    fn c() {}\n    pub fn d() {}\n}\n";
        assert_eq!(
            fixed(code),
            "pub fn b() {}\n\nfn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn c() {}\n    pub fn d() {}\n}\n"
        );
    }

    #[test]
    fn inline_modules_are_reordered_inside() {
        let code = "mod inner {\n    fn a() {}\n\n    pub fn b() {}\n}\n";
        assert_eq!(fixed(code), "mod inner {\n    pub fn b() {}\n\n    fn a() {}\n}\n");
    }

    #[test]
    fn fixing_is_idempotent() {
        let code = "fn z() {}\nstruct S;\nimpl S {\n    fn helper(&self) {}\n    pub fn new() -> Self { Self }\n}\npub enum E { A }\nconst C: u8 = 1;\nuse std::fs;\n";
        let once = fixed(code);
        assert_eq!(fix_source(&once).unwrap(), None, "{once}");
    }

    #[test]
    fn an_item_sharing_a_line_with_the_item_before_it_is_an_error() {
        let error = fix_source("fn a() {} pub fn b() {}\n").unwrap_err();
        assert!(error.to_string().contains("shares a line"), "{error}");
    }
}

#[cfg(test)]
mod test_verify {
    use super::*;

    #[test]
    fn accepts_a_reordering() {
        assert!(verify("fn a() {}\npub fn b() {}\n", "pub fn b() {}\n\nfn a() {}\n").is_ok());
    }

    #[test]
    fn rejects_changed_lines_lost_items_and_remaining_violations() {
        assert!(verify("fn a() {}\npub fn b() {}\n", "pub fn c() {}\n\nfn a() {}\n").is_err());
        assert!(verify("fn a() {}\npub fn b() {}\n", "fn a() {}\n").is_err());
        assert!(verify("fn a() {}\npub fn b() {}\n", "fn a() {}\n\npub fn b() {}\n").is_err());
    }
}
