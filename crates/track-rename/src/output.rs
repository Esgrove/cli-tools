//! Terminal output helpers specific to track-rename.
//!
//! The colored print functions and macros come from `cli-tools-common`.
//! This module adds the rename diffs and the divider lines that track-rename prints.

use cli_tools_common::color_diff;

/// Print a single line diff of the changes.
pub fn print_diff(old: &str, new: &str) {
    let (old_diff, new_diff) = color_diff(old, new, false);
    println!("{old_diff} -> {new_diff}");
}

/// Print a stacked diff of the changes, with the new value aligned under the old one.
pub fn print_stacked_diff(old: &str, new: &str) {
    let (old_diff, new_diff) = color_diff(old, new, true);
    println!("{old_diff}");
    println!("{new_diff}");
}

/// Print a divider line that matches the length of the reference text plus an optional prefix width.
pub fn print_divider(text: &str, prefix_width: usize) {
    println!("{}", divider(text, prefix_width));
}

/// Return a divider line as long as the reference text plus the prefix width.
fn divider(text: &str, prefix_width: usize) -> String {
    "-".repeat(prefix_width + text.chars().count())
}

#[cfg(test)]
mod test_divider {
    use super::*;

    #[test]
    fn matches_text_length() {
        assert_eq!(divider("abc", 0), "---");
    }

    #[test]
    fn adds_prefix_width() {
        assert_eq!(divider("abc", 2), "-----");
    }

    #[test]
    fn counts_characters_not_bytes() {
        assert_eq!(divider("äö", 0), "--");
    }
}
