//! Rewriting regions into the documented order, and the safety checks on the result.
//!
//! Each unit becomes a piece of text: the line break and blank lines before it,
//! its comments, attributes, and item text with the nested regions already rewritten,
//! the rest of its last line,
//! and a comment that starts on the next line and has a blank line after it, since it closes the item.
//! Every other comment between two items belongs to the item below it.
//! The pieces are stably sorted by their sort keys within each run between barriers,
//! and a `macro_rules!` definition is merged into the piece before it so the two move together.
//! A piece keeps its own separator while it follows the same piece as before,
//! and gets a blank line otherwise, so groups of single line items stay together when they do not move.

use anyhow::{Result, bail};
use quote::ToTokens;

use crate::layout::{Placement, Region, SortKey, Unit};
use crate::rank::{is_test_module, item_references_macro, unexported_macro_rules_name};
use crate::source::slice;

/// Text of one unit, ready to be placed in a new order.
struct Piece<'source> {
    /// Line break and blank lines between the previous line and the unit, or an empty string at the region start.
    separator: &'source str,
    /// Comments, attributes, and item text, with the nested regions rewritten.
    body: String,
    /// Rest of the last line after the item, such as a trailing comment, and the comment lines that close the item.
    trailing: &'source str,
    /// Byte offset where the trailing text ends.
    trail_end: usize,
    /// How the unit takes part in the ordering.
    placement: Placement,
}

/// An item that references a `macro_rules!` definition coming after it.
#[derive(Debug, PartialEq, Eq)]
struct EarlyMacroReference {
    /// Name of the macro.
    macro_name: String,
    /// Tokens of the item.
    item: String,
}

/// Return the rewritten text of `region`, which replaces the source text from its start to its end.
///
/// # Errors
/// Returns an error if an item shares a line with the item before it, which the pieces cannot represent.
pub fn render_region(source: &str, region: &Region, newline: &str) -> Result<String> {
    if !region_own_order_needs_change(region) {
        let mut output = String::with_capacity(region.end.saturating_sub(region.start));
        let mut cursor = region.start;
        for unit in &region.units {
            for nested in &unit.nested {
                output.push_str(slice(source, cursor..nested.start)?);
                output.push_str(&render_region(source, nested, newline)?);
                cursor = nested.end;
            }
        }
        output.push_str(slice(source, cursor..region.end)?);
        return Ok(output);
    }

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
/// keep every unexported `macro_rules!` definition ahead of the items that invoke it,
/// and pass the order check.
///
/// # Errors
/// Returns an error describing the first failed check.
pub fn verify(original: &str, fixed: &str) -> Result<()> {
    let (original_count, original_references) = crate::source::with_parsed(original, |file, _| {
        Ok((file.items.len(), early_macro_references(&file.items)))
    })?;
    let (fixed_count, fixed_references) = crate::source::with_parsed(fixed, |file, _| {
        Ok((file.items.len(), early_macro_references(&file.items)))
    })?;
    if original_count != fixed_count {
        bail!("the reordered text has a different number of items");
    }
    if let Some(reference) = fixed_references
        .iter()
        .find(|reference| !original_references.contains(reference))
    {
        let name = &reference.macro_name;
        bail!("the reordered text places `macro_rules! {name}` after an item that references `{name}`");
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
/// The trailing text of the unit ends at its line break, after the comment that closes it,
/// or at `trail_limit`, where the next unit starts.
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
    let trail_end = closing_comment_end(source, line_rest_end(source, unit.span.end, trail_limit), trail_limit);
    Ok(Piece {
        separator: slice(source, leading_start..body_start)?,
        body,
        trailing: slice(source, unit.span.end..trail_end)?,
        trail_end,
        placement: unit.placement,
    })
}

/// Return whether the units directly inside `region` are out of order and require moving.
fn region_own_order_needs_change(region: &Region) -> bool {
    let mut previous_key: Option<SortKey> = None;
    for unit in &region.units {
        match unit.placement {
            Placement::Barrier => previous_key = None,
            Placement::FollowPrevious => {}
            Placement::Ranked(key) => {
                if previous_key.is_some_and(|previous| key < previous) {
                    return true;
                }
                previous_key = Some(key);
            }
        }
    }
    false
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

/// Return the end of the comment lines that directly follow the line ending at `from`, before their last line break.
///
/// Only comments followed by a blank line within `limit` count. Returns `from` when there are none.
fn closing_comment_end(source: &str, from: usize, limit: usize) -> usize {
    let mut lines = source.get(from..limit).unwrap_or_default().split_inclusive('\n');
    let mut offset = from + lines.next().map_or(0, str::len);
    let mut comment_end = from;
    let mut in_block_comment = false;
    for line in lines {
        let text = line.trim();
        if in_block_comment || text.starts_with("/*") {
            in_block_comment = !text.contains("*/");
        } else if text.is_empty() && line.ends_with('\n') {
            return comment_end;
        } else if !text.starts_with("//") {
            return from;
        }
        comment_end = offset + line.trim_end_matches(['\r', '\n']).len();
        offset += line.len();
    }
    from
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

/// Return the items of every region that reference an unexported `macro_rules!` definition coming after them.
///
/// Code that compiles only has them when an unrelated name matches, such as a variable passed to `println!`.
fn early_macro_references(items: &[syn::Item]) -> Vec<EarlyMacroReference> {
    let mut references = Vec::new();
    let end = items
        .iter()
        .position(|item| matches!(item, syn::Item::Mod(module) if is_test_module(module)))
        .unwrap_or(items.len());
    let region_items = items.get(..end).unwrap_or(items);
    for (macro_index, item) in region_items.iter().enumerate() {
        if let Some(name) = unexported_macro_rules_name(item) {
            let earlier_items = region_items.get(..macro_index).unwrap_or_default();
            references.extend(
                earlier_items
                    .iter()
                    .filter(|earlier| item_references_macro(earlier, &name))
                    .map(|earlier| EarlyMacroReference {
                        macro_name: name.clone(),
                        item: earlier.to_token_stream().to_string(),
                    }),
            );
        }
        if let syn::Item::Mod(module) = item
            && let Some((_, nested_items)) = &module.content
        {
            references.extend(early_macro_references(nested_items));
        }
    }
    references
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
    fn unchanged_one_line_nested_region_does_not_block_outer_fix() {
        let code = "mod nested { fn local() {} }\nfn helper() {}\npub fn entry() {}\n";
        let result = fixed(code);
        assert_eq!(
            result,
            "mod nested { fn local() {} }\n\npub fn entry() {}\n\nfn helper() {}\n"
        );
        assert_eq!(fix_source(&result).unwrap(), None);

        let one_line_impl = "struct Thing;\nimpl Thing { fn local(&self) {} }\nfn helper() {}\npub fn entry() {}\n";
        let fixed_impl = fixed(one_line_impl);
        assert!(fixed_impl.contains("impl Thing { fn local(&self) {} }"), "{fixed_impl}");
        assert_eq!(fix_source(&fixed_impl).unwrap(), None);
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
    fn a_comment_that_closes_an_item_moves_with_that_item() {
        let code =
            "fn a() {}\n// end of a\n\npub fn b() {}\n// end of b\n// for real\n\n/// Constant.\nconst C: u8 = 1;\n";
        let expected =
            "/// Constant.\nconst C: u8 = 1;\n\npub fn b() {}\n// end of b\n// for real\n\nfn a() {}\n// end of a\n";
        assert_eq!(fixed(code), expected);
        assert_eq!(
            fixed(&code.replace('\n', "\r\n")),
            expected.replace('\n', "\r\n"),
            "with CRLF line breaks"
        );

        let block = "fn a() {}\n/* end\n\n   of a */\n\npub fn b() {}\n";
        assert_eq!(fixed(block), "pub fn b() {}\n\nfn a() {}\n/* end\n\n   of a */\n");
    }

    #[test]
    fn a_comment_that_touches_the_next_item_moves_with_that_item() {
        let code = "fn a() {}\n// about b\npub fn b() {}\n";
        assert_eq!(fixed(code), "// about b\npub fn b() {}\n\nfn a() {}\n");

        let nested = "mod inner {\n    fn a() {}\n    // about b\n    pub fn b() {}\n}\n";
        assert_eq!(
            fixed(nested),
            "mod inner {\n    // about b\n    pub fn b() {}\n\n    fn a() {}\n}\n"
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

#[cfg(test)]
mod test_textually_scoped_macros {
    use super::verify;
    use crate::{check_source, fix_source};

    #[test]
    fn unexported_macro_rules_acts_as_barrier_when_invoked_in_region() {
        let code = concat!(
            "fn setup() {}\n\n",
            "macro_rules! local_value {\n    () => { 42 };\n}\n\n",
            "fn helper() {}\n\n",
            "pub fn entry() -> u8 {\n    vec![local_value!()][0]\n}\n",
        );
        let fixed = fix_source(code)
            .expect("fix_source should succeed")
            .expect("items after barrier should reorder");
        assert_eq!(
            fixed,
            concat!(
                "fn setup() {}\n\n",
                "macro_rules! local_value {\n    () => { 42 };\n}\n\n",
                "pub fn entry() -> u8 {\n    vec![local_value!()][0]\n}\n\n",
                "fn helper() {}\n",
            )
        );
        assert_eq!(check_source(&fixed).expect("check_source"), Vec::new());
    }

    #[test]
    fn constant_invoking_unexported_macro_does_not_move_above_macro_definition() {
        let code = concat!(
            "pub struct Header;\n\n",
            "macro_rules! magic {\n    () => { 7 };\n}\n\n",
            "const MAGIC: u8 = magic!();\n",
        );
        assert_eq!(check_source(code).expect("check_source"), Vec::new());
        assert_eq!(fix_source(code).expect("fix_source"), None);
    }

    #[test]
    fn verify_rejects_unexported_macro_placed_after_its_invocation() {
        let original = concat!(
            "macro_rules! local_macro {\n    () => { 1 };\n}\n\n",
            "pub fn entry() -> u8 {\n    local_macro!()\n}\n",
        );
        let invalid_reordering = concat!(
            "pub fn entry() -> u8 {\n    local_macro!()\n}\n\n",
            "macro_rules! local_macro {\n    () => { 1 };\n}\n",
        );
        let error = verify(original, invalid_reordering).expect_err("must reject macro after invocation");
        assert!(error.to_string().contains("local_macro"), "{error}");
    }

    #[test]
    fn exported_and_test_only_macros_still_follow_previous_item() {
        let exported = concat!(
            "fn helper() {\n    exported_macro!();\n}\n\n",
            "pub fn print_msg() {}\n\n",
            "#[macro_export]\nmacro_rules! exported_macro {\n    () => {};\n}\n",
        );
        assert_eq!(
            fix_source(exported).expect("fix_source").expect("should move"),
            concat!(
                "pub fn print_msg() {}\n\n",
                "#[macro_export]\nmacro_rules! exported_macro {\n    () => {};\n}\n\n",
                "fn helper() {\n    exported_macro!();\n}\n",
            )
        );

        let test_only = concat!(
            "fn helper() {}\n\n",
            "pub fn api() {}\n\n",
            "macro_rules! test_macro {\n    () => { 1 };\n}\n\n",
            "#[cfg(test)]\nmod test_macro_call {\n    #[test]\n    fn calls_it() {\n        let _ = test_macro!();\n    }\n}\n",
        );
        assert_eq!(
            fix_source(test_only).expect("fix_source").expect("should move"),
            concat!(
                "pub fn api() {}\n\n",
                "macro_rules! test_macro {\n    () => { 1 };\n}\n\n",
                "fn helper() {}\n\n",
                "#[cfg(test)]\nmod test_macro_call {\n    #[test]\n    fn calls_it() {\n        let _ = test_macro!();\n    }\n}\n",
            )
        );
    }

    #[test]
    fn external_mod_and_nested_external_mod_stay_after_unexported_macro_rules() {
        let direct = concat!(
            "fn setup() {}\n\n",
            "macro_rules! local_value {\n    () => { 7 };\n}\n\n",
            "fn helper() {}\n\n",
            "mod consumer;\n\n",
            "pub fn entry() {}\n",
        );
        let fixed = fix_source(direct)
            .expect("fix_source should succeed")
            .expect("items after macro barrier should reorder");
        assert_eq!(
            fixed,
            concat!(
                "fn setup() {}\n\n",
                "macro_rules! local_value {\n    () => { 7 };\n}\n\n",
                "mod consumer;\n\n",
                "pub fn entry() {}\n\n",
                "fn helper() {}\n",
            )
        );
        assert_eq!(check_source(&fixed).expect("check_source"), Vec::new());

        let nested = concat!(
            "fn setup() {}\n\n",
            "macro_rules! local_value {\n    () => { 7 };\n}\n\n",
            "mod wrapper {\n    mod consumer;\n}\n",
        );
        assert_eq!(check_source(nested).expect("check_source"), Vec::new());
        assert_eq!(fix_source(nested).expect("fix_source"), None);
    }
}

#[cfg(test)]
mod test_fix_mutation_gaps {
    use crate::{check_source, fix_source};

    /// Return whether `rustc` accepts `source` as a library.
    fn compiles_with_rustc(source: &str) -> bool {
        let tree = cli_tools_common::test_support::TempTree::new();
        let input = tree.file_with("lib.rs", source);
        let output = tree.join("lib.rmeta");
        std::process::Command::new("rustc")
            .args(["--edition=2024", "--crate-type=lib", "--emit=metadata", "-o"])
            .arg(&output)
            .arg(&input)
            .output()
            .unwrap()
            .status
            .success()
    }

    #[test]
    fn leading_macro_rules_acts_as_barrier_before_out_of_order_items() {
        let code = concat!(
            "macro_rules! greet {\n    () => {};\n}\n\n",
            "fn helper() {}\n\n",
            "pub fn entry() {}\n",
        );
        let fixed = fix_source(code).unwrap().unwrap();
        assert_eq!(
            fixed,
            concat!(
                "macro_rules! greet {\n    () => {};\n}\n\n",
                "pub fn entry() {}\n\n",
                "fn helper() {}\n",
            )
        );
        assert_eq!(check_source(&fixed).unwrap(), Vec::new());
    }

    #[test]
    fn inline_module_with_comment_on_opening_brace_line_reorders_cleanly() {
        let code = concat!(
            "mod inner { // header comment\n",
            "    fn helper() {}\n",
            "    pub fn entry() {}\n",
            "}\n",
        );
        let fixed = fix_source(code).unwrap().unwrap();
        assert_eq!(
            fixed,
            concat!(
                "mod inner { // header comment\n",
                "    pub fn entry() {}\n\n",
                "    fn helper() {}\n",
                "}\n",
            )
        );
    }

    #[test]
    fn outer_equal_rank_items_stay_untouched_when_only_nested_impl_reorders() {
        let code = concat!(
            "pub struct First;\n",
            "pub struct Second;\n",
            "impl First {\n",
            "    fn private_method(&self) {}\n",
            "    pub fn public_method(&self) {}\n",
            "}\n",
        );
        let fixed = fix_source(code).unwrap().unwrap();
        // Outer structs keep their single newline separator because outer order did not change.
        assert!(fixed.starts_with("pub struct First;\npub struct Second;\nimpl First {\n"));
    }

    #[test]
    fn rejects_items_sharing_a_line_even_inside_ordered_outer_file() {
        let code = "mod inner { fn helper() {} pub fn entry() {} }\n";
        assert!(fix_source(code).is_err());
    }

    #[test]
    fn preserves_extra_blank_lines_above_a_moved_item() {
        let code = "fn helper() {}\n\n\npub fn entry() {}\n";
        let fixed = fix_source(code).unwrap().unwrap();
        assert_eq!(fixed, "pub fn entry() {}\n\nfn helper() {}\n");

        let with_triple = "pub fn first() {}\nfn helper() {}\n\n\npub fn second() {}\n";
        let fixed_triple = fix_source(with_triple).unwrap().unwrap();
        // `pub fn second` had two blank lines before it and keeps them after moving ahead of `fn helper`.
        assert!(fixed_triple.contains("pub fn first() {}\n\n\npub fn second() {}"));
    }

    #[test]
    fn a_macro_passed_to_another_macro_stays_above_its_use_and_still_compiles() {
        let code = concat!(
            "macro_rules! apply {\n    ($name:ident) => {\n        $name!()\n    };\n}\n\n",
            "fn helper() {}\n\n",
            "macro_rules! seven {\n    () => {\n        7\n    };\n}\n\n",
            "fn local() {\n    helper();\n}\n\n",
            "pub fn entry() -> i32 {\n    local();\n    apply!(seven)\n}\n",
        );
        assert!(compiles_with_rustc(code), "original snippet must compile");

        let fixed = fix_source(code).unwrap().expect("the public function should move");

        assert!(
            compiles_with_rustc(&fixed),
            "reordered snippet must still compile:\n{fixed}"
        );
        assert_eq!(
            fixed,
            concat!(
                "macro_rules! apply {\n    ($name:ident) => {\n        $name!()\n    };\n}\n\n",
                "fn helper() {}\n\n",
                "macro_rules! seven {\n    () => {\n        7\n    };\n}\n\n",
                "pub fn entry() -> i32 {\n    local();\n    apply!(seven)\n}\n\n",
                "fn local() {\n    helper();\n}\n",
            )
        );
        assert_eq!(fix_source(&fixed).unwrap(), None);
    }

    #[test]
    fn a_variable_named_like_a_later_macro_does_not_block_the_fix() {
        let code = concat!(
            "fn print() {\n    let seven = 7;\n    println!(\"{}\", seven);\n}\n\n",
            "macro_rules! seven {\n    () => {\n        7\n    };\n}\n\n",
            "fn local() {\n    print();\n}\n\n",
            "pub fn entry() -> i32 {\n    local();\n    seven!()\n}\n",
        );
        assert!(compiles_with_rustc(code), "original snippet must compile");

        let fixed = fix_source(code).unwrap().expect("the public function should move");

        assert!(
            compiles_with_rustc(&fixed),
            "reordered snippet must still compile:\n{fixed}"
        );
        assert!(fixed.find("pub fn entry").unwrap() < fixed.find("fn local").unwrap());
    }

    #[test]
    fn macro_reexports_keep_local_macro_rules_as_a_barrier_and_still_compile() {
        let code = concat!(
            "fn helper() {}\n\n",
            "macro_rules! make {\n    () => {\n        1\n    };\n}\n\n",
            "pub(crate) use make as make_number;\n\n",
            "fn use_alias() -> i32 {\n    helper();\n    make_number!()\n}\n\n",
            "pub fn exported() -> i32 {\n    use_alias()\n}\n",
        );
        assert!(compiles_with_rustc(code), "original snippet must compile");

        let fixed = fix_source(code).unwrap().expect("unrelated public fn should reorder");
        assert!(
            compiles_with_rustc(&fixed),
            "reordered snippet must still compile:\n{fixed}"
        );
        assert_eq!(
            fixed,
            concat!(
                "fn helper() {}\n\n",
                "macro_rules! make {\n    () => {\n        1\n    };\n}\n\n",
                "pub(crate) use make as make_number;\n\n",
                "pub fn exported() -> i32 {\n    use_alias()\n}\n\n",
                "fn use_alias() -> i32 {\n    helper();\n    make_number!()\n}\n",
            )
        );
        assert_eq!(check_source(&fixed).unwrap(), Vec::new());
        assert_eq!(fix_source(&fixed).unwrap(), None);

        let grouped = concat!(
            "fn helper() {}\n\n",
            "macro_rules! first {\n    () => {\n        1\n    };\n}\n\n",
            "macro_rules! second {\n    () => {\n        2\n    };\n}\n\n",
            "pub(crate) use {first as first_num, second as second_num};\n\n",
            "fn caller() -> i32 {\n    helper();\n    first_num!() + second_num!()\n}\n",
        );
        assert!(compiles_with_rustc(grouped), "grouped original snippet must compile");
        assert_eq!(check_source(grouped).unwrap(), Vec::new());
        assert_eq!(fix_source(grouped).unwrap(), None);
    }
}
