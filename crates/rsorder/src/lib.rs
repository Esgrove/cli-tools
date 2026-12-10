//! Check and fix the order of items in Rust source files.
//!
//! The order follows the rule in `.agents/rules/code-organization.md`:
//! use and mod items, constants and statics, public then private types, public then private enums,
//! impl blocks in the order of their types, public functions, private functions,
//! and the macro calls that close a file.
//! Macro calls that define statics or structs sort with those,
//! and other macro calls keep their place.
//! Inherent impl blocks list associated constants and types, constructors and factories,
//! and then the methods by visibility and receiver.
//! Everything from the first `#[cfg(test)]` module onward is left out.
//!
//! `check_source` and `check_file` return the violations of one source text or file,
//! and `fix_source` and `fix_file` move the items into place.
//! A fix keeps every comment and attribute with the item below it,
//! and is only applied when the result parses, holds the same items and lines, and passes the check.

mod check;
mod fix;
mod layout;
mod rank;
mod source;
mod violation;
mod warnings;

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

pub use rank::RankClass;
pub use violation::{ItemLabel, Relation, Violation};
pub use warnings::{CheckReport, DEFAULT_MAX_LINES, Warning, WarningKind, WarningOptions};

/// Return the order violations of a Rust source text, sorted by line.
///
/// # Errors
/// Returns an error if the text is not valid Rust, or starts with a byte order mark or a shebang line.
pub fn check_source(source: &str) -> Result<Vec<Violation>> {
    source::with_parsed(source, |file, index| {
        Ok(check::violations(&layout::file_region(file, index)))
    })
}

/// Return the order violations of a Rust source file, sorted by line.
///
/// # Errors
/// Returns an error if the file cannot be read or is not valid Rust.
pub fn check_file(path: &Path) -> Result<Vec<Violation>> {
    let source = fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    check_source(&source).with_context(|| format!("Failed to check {}", path.display()))
}

/// Return both the order violations and guideline warnings of a Rust source text in a single parse.
///
/// # Errors
/// Returns an error if the text is not valid Rust, or starts with a byte order mark or a shebang line.
pub fn check_source_with_warnings(source: &str, options: &WarningOptions) -> Result<CheckReport> {
    source::with_parsed(source, |file, index| {
        let violations = check::violations(&layout::file_region(file, index));
        let warnings = warnings::collect_warnings(source, file, index, options);
        Ok(CheckReport { violations, warnings })
    })
}

/// Return both the order violations and guideline warnings of a Rust source file in a single parse.
///
/// # Errors
/// Returns an error if the file cannot be read or is not valid Rust.
pub fn check_file_with_warnings(path: &Path, options: &WarningOptions) -> Result<CheckReport> {
    let source = fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    check_source_with_warnings(&source, options).with_context(|| format!("Failed to check {}", path.display()))
}

/// Return the source text with its items in the documented order, or `None` when they already are.
///
/// # Errors
/// Returns an error if the text is not valid Rust,
/// if an item shares a line with the item before it,
/// or if the reordered text fails the safety checks, which leaves the text unchanged.
pub fn fix_source(source: &str) -> Result<Option<String>> {
    let fixed = source::with_parsed(source, |file, index| {
        let region = layout::file_region(file, index);
        if check::violations(&region).is_empty() {
            return Ok(None);
        }
        let newline = if source.contains("\r\n") { "\r\n" } else { "\n" };
        let body = fix::render_region(source, &region, newline)?;
        let prefix = source::slice(source, 0..region.start)?;
        let suffix = source::slice(source, region.end..source.len())?;
        Ok(Some(format!("{prefix}{body}{suffix}")))
    })?;
    let Some(fixed) = fixed else {
        return Ok(None);
    };
    fix::verify(source, &fixed)?;
    Ok(Some(fixed))
}

/// Rewrite a Rust source file with its items in the documented order, returning whether it changed.
///
/// The file is replaced atomically, so an interrupted run leaves either the old or the new content.
///
/// # Errors
/// Returns an error if the file cannot be read or written, or if `fix_source` fails for its content.
pub fn fix_file(path: &Path) -> Result<bool> {
    let source = fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let Some(fixed) = fix_source(&source).with_context(|| format!("Failed to fix {}", path.display()))? else {
        return Ok(false);
    };
    cli_tools_common::write_atomically(path, fixed).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod test_check_source {
    use super::*;

    /// Return each violation as its line and "item relation other", such as "fn entry before fn helper".
    fn misplaced(code: &str) -> Vec<(usize, String)> {
        check_source(code)
            .unwrap()
            .into_iter()
            .map(|violation| {
                let description = format!(
                    "{} {} {}",
                    violation.item.name, violation.relation, violation.other.name
                );
                (violation.line, description)
            })
            .collect()
    }

    #[test]
    fn an_ordered_file_has_no_violations() {
        let code = r"//! Module.

use std::fmt;

const LIMIT: usize = 3;

pub struct Public;

struct Private;

pub enum Kind { A }

impl Public {
    pub fn new() -> Self { Self }

    pub fn run(&self) {}
}

impl fmt::Display for Private {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) }
}

pub fn entry() {}

fn helper() {}

#[cfg(test)]
mod tests {
    fn helper_first() {}
    pub fn after() {}
}
";
        assert_eq!(misplaced(code), [] as [(usize, String); 0]);
    }

    #[test]
    fn reports_a_public_function_after_a_private_one() {
        let code = "fn helper() {}\n\n/// Entry.\npub fn entry() {}\n";
        assert_eq!(misplaced(code), vec![(3, "fn entry before fn helper".to_string())]);
    }

    #[test]
    fn reports_against_the_first_earlier_item_with_a_later_class() {
        let code = "fn a() {}\npub struct S;\nconst C: u8 = 1;\n";
        assert_eq!(
            misplaced(code),
            vec![
                (2, "struct S before fn a".to_string()),
                (3, "const C before fn a".to_string()),
            ]
        );
    }

    #[test]
    fn one_early_item_is_reported_once_and_not_the_items_after_it() {
        let code = r"struct A;

impl A {
    pub fn new() -> Self { Self }
    pub fn count(path: &str) -> usize { 0 }
    pub fn first(&self) {}
    pub fn second(&self) {}
    pub fn third(&self) {}
}
";
        assert_eq!(misplaced(code), vec![(5, "fn count after fn third".to_string())]);
    }

    #[test]
    fn a_foreign_impl_before_local_impls_is_the_only_report() {
        let code = "pub struct A;\nimpl Display for Vec<u8> {}\nimpl A {}\nimpl Clone for A {}\n";
        assert_eq!(
            misplaced(code),
            vec![(2, "impl Display for Vec<u8> after impl Clone for A".to_string())]
        );
    }

    #[test]
    fn impl_members_are_ordered_and_trait_impls_are_not() {
        let code = r"struct A;

impl A {
    fn helper(&self) {}
    pub fn run(&self) {}
    pub fn open(path: &str) -> Result<Self> { todo!() }
}

impl Clone for A {
    fn clone(&self) -> Self { Self }
    fn clone_from(&mut self, source: &Self) {}
}
";
        assert_eq!(
            misplaced(code),
            vec![
                (5, "fn run before fn helper".to_string()),
                (6, "fn open before fn helper".to_string()),
            ]
        );
    }

    #[test]
    fn impl_blocks_follow_the_order_of_their_types() {
        let code = "pub struct A;\npub struct B;\nimpl B {}\nimpl A {}\n";
        assert_eq!(misplaced(code), vec![(4, "impl A before impl B".to_string())]);
    }

    #[test]
    fn inline_modules_are_checked_but_test_modules_are_not() {
        let code = "mod inner {\n    fn a() {}\n    pub fn b() {}\n}\n\n#[cfg(test)]\nmod tests {\n    fn c() {}\n    pub fn d() {}\n}\n";
        assert_eq!(misplaced(code), vec![(3, "fn b before fn a".to_string())]);
    }

    #[test]
    fn items_after_the_first_test_module_are_not_checked() {
        let code = "#[cfg(test)]\nmod tests {}\n\nfn late() {}\npub fn later() {}\n";
        assert_eq!(misplaced(code), [] as [(usize, String); 0]);
    }

    #[test]
    fn macro_rules_definitions_and_cfg_variants_keep_their_place() {
        let code = r"pub fn print_error(message: &str) {}

#[macro_export]
macro_rules! print_error {
    ($($arg:tt)*) => {};
}

#[cfg(windows)]
pub fn path_separator() -> char { '\\' }

#[cfg(not(windows))]
pub fn path_separator() -> char { '/' }
";
        assert_eq!(misplaced(code), [] as [(usize, String); 0]);
    }

    #[test]
    fn macro_calls_go_last_and_barriers_split_runs() {
        let code = "criterion_main!(benches);
fn bench() {}
extern \"C\" { fn native(); }
pub fn entry() {}
";
        assert_eq!(
            misplaced(code),
            vec![(2, "fn bench before criterion_main!".to_string())]
        );
    }

    #[test]
    fn a_compile_error_guard_keeps_its_place_at_the_top() {
        let code = "#[cfg(not(unix))]
compile_error!(\"unix only\");

const LIMIT: u8 = 1;

pub fn entry() {}
";
        assert_eq!(misplaced(code), [] as [(usize, String); 0]);
    }

    #[test]
    fn thread_local_sorts_with_the_statics() {
        let code = "thread_local! { static CACHE: u8 = 0; }

pub struct A;

fn helper() {}
";
        assert_eq!(misplaced(code), [] as [(usize, String); 0]);
        let late = "pub struct A;

thread_local! { static CACHE: u8 = 0; }
";
        assert_eq!(misplaced(late), vec![(3, "thread_local! before struct A".to_string())]);
    }

    #[test]
    fn impl_blocks_follow_the_struct_a_bitflags_call_defines() {
        let code = "pub struct A;

bitflags! { pub struct Flags: u8 {} }

impl Flags {}

impl A {}
";
        assert_eq!(misplaced(code), vec![(7, "impl A before impl Flags".to_string())]);
    }

    #[test]
    fn multi_line_attributes_and_raw_strings_do_not_confuse_items() {
        let code = r##"const SCRIPT: &str = r#"
fn fake() {
}
};
"#;

#[expect(
    clippy::too_many_arguments,
    reason = "test"
)]
pub fn entry() {}
"##;
        assert_eq!(misplaced(code), [] as [(usize, String); 0]);
    }

    #[test]
    fn invalid_rust_is_an_error() {
        assert!(check_source("fn broken( {}").is_err());
    }
}

#[cfg(test)]
mod test_file_entry_points {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn check_file_and_fix_file_report_and_rewrite_on_disk() {
        let tree = TempTree::new();
        tree.file_with("misordered.rs", "fn helper() {}\n\npub fn entry() {}\n");
        let path = tree.path().join("misordered.rs");

        let violations = check_file(&path).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].item.name, "fn entry");

        assert!(fix_file(&path).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "pub fn entry() {}\n\nfn helper() {}\n"
        );
        assert_eq!(check_file(&path).unwrap(), Vec::new());
        assert!(!fix_file(&path).unwrap());
    }
}

#[cfg(test)]
mod test_macro_use_barriers {
    use super::*;

    #[test]
    fn macro_use_inline_modules_do_not_move_across_macro_callers() {
        let code = concat!(
            "#[macro_use]\n",
            "mod first {\n",
            "    macro_rules! value { () => { 1 }; }\n",
            "}\n",
            "\n",
            "fn read() -> u8 { value!() }\n",
            "\n",
            "#[macro_use]\n",
            "mod second {\n",
            "    macro_rules! value { () => { 2 }; }\n",
            "}\n",
        );

        assert_eq!(check_source(code).unwrap(), Vec::new());
        assert_eq!(fix_source(code).unwrap(), None);
    }

    #[test]
    fn macro_use_external_and_conditional_modules_stay_in_place() {
        let cases = [
            "fn helper() {}\n\n#[macro_use]\nmod external_macros;\n",
            "fn helper() {}\n\nmod inner_macros {\n    #![macro_use]\n    macro_rules! m { () => {}; }\n}\n",
            "fn helper() {}\n\n#[cfg_attr(unix, macro_use)]\nmod conditional_macros;\n",
            "fn helper() {}\n\n#[cfg_attr(unix, cfg_attr(debug_assertions, macro_use))]\nmod nested_conditional;\n",
            "fn helper() {}\n\n#[macro_use]\nextern crate sample;\n",
            "fn helper() {}\n\n#[cfg_attr(unix, macro_use(demo))]\nextern crate sample;\n",
        ];

        for code in cases {
            assert_eq!(check_source(code).unwrap(), Vec::new(), "case:\n{code}");
            assert_eq!(fix_source(code).unwrap(), None, "case:\n{code}");
        }
    }

    #[test]
    fn ordinary_modules_and_non_macro_use_cfg_attr_still_sort_as_headers() {
        let plain_mod = "fn helper() {}\n\nmod ordinary;\n";
        assert_eq!(check_source(plain_mod).unwrap().len(), 1);
        assert_eq!(
            fix_source(plain_mod).unwrap().unwrap(),
            "mod ordinary;\n\nfn helper() {}\n"
        );

        let predicate_only = "fn helper() {}\n\n#[cfg_attr(macro_use, allow(dead_code))]\nmod ordinary;\n";
        assert_eq!(check_source(predicate_only).unwrap().len(), 1);
        assert_eq!(
            fix_source(predicate_only).unwrap().unwrap(),
            "#[cfg_attr(macro_use, allow(dead_code))]\nmod ordinary;\n\nfn helper() {}\n"
        );
    }
}
