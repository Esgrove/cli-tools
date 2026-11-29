//! Check the order of items in Rust source files.
//!
//! The order follows the rule in `.agents/rules/code-organization.md`:
//! use and mod items, constants and statics, public then private types, public then private enums,
//! impl blocks in the order of their types, public functions, private functions, and item-level macro calls.
//! Inherent impl blocks list associated constants and types, constructors and factories,
//! and then the methods by visibility and receiver.
//! Everything from the first `#[cfg(test)]` module onward is left out.
//!
//! `check_source` and `check_file` return the violations of one source text or file.

mod check;
mod layout;
mod rank;
mod source;
mod violation;

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

pub use rank::RankClass;
pub use violation::{ItemLabel, Violation};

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

#[cfg(test)]
mod test_check_source {
    use super::*;

    fn misplaced(code: &str) -> Vec<(usize, String, String)> {
        check_source(code)
            .unwrap()
            .into_iter()
            .map(|violation| (violation.line, violation.item.name, violation.before.name))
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
        assert_eq!(
            misplaced(code),
            [] as [(usize, std::string::String, std::string::String); 0]
        );
    }

    #[test]
    fn reports_a_public_function_after_a_private_one() {
        let code = "fn helper() {}\n\n/// Entry.\npub fn entry() {}\n";
        assert_eq!(
            misplaced(code),
            vec![(3, "fn entry".to_string(), "fn helper".to_string())]
        );
    }

    #[test]
    fn reports_against_the_first_earlier_item_with_a_later_class() {
        let code = "fn a() {}\npub struct S;\nconst C: u8 = 1;\n";
        assert_eq!(
            misplaced(code),
            vec![
                (2, "struct S".to_string(), "fn a".to_string()),
                (3, "const C".to_string(), "fn a".to_string()),
            ]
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
                (5, "fn run".to_string(), "fn helper".to_string()),
                (6, "fn open".to_string(), "fn helper".to_string()),
            ]
        );
    }

    #[test]
    fn impl_blocks_follow_the_order_of_their_types() {
        let code = "pub struct A;\npub struct B;\nimpl B {}\nimpl A {}\n";
        assert_eq!(misplaced(code), vec![(4, "impl A".to_string(), "impl B".to_string())]);
    }

    #[test]
    fn inline_modules_are_checked_but_test_modules_are_not() {
        let code = "mod inner {\n    fn a() {}\n    pub fn b() {}\n}\n\n#[cfg(test)]\nmod tests {\n    fn c() {}\n    pub fn d() {}\n}\n";
        assert_eq!(misplaced(code), vec![(3, "fn b".to_string(), "fn a".to_string())]);
    }

    #[test]
    fn items_after_the_first_test_module_are_not_checked() {
        let code = "#[cfg(test)]\nmod tests {}\n\nfn late() {}\npub fn later() {}\n";
        assert_eq!(
            misplaced(code),
            [] as [(usize, std::string::String, std::string::String); 0]
        );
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
        assert_eq!(
            misplaced(code),
            [] as [(usize, std::string::String, std::string::String); 0]
        );
    }

    #[test]
    fn macro_calls_go_last_and_barriers_split_runs() {
        let code = "criterion_main!(benches);\nfn bench() {}\nextern \"C\" { fn native(); }\npub fn entry() {}\n";
        assert_eq!(
            misplaced(code),
            vec![(2, "fn bench".to_string(), "criterion_main!".to_string())]
        );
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
        assert_eq!(
            misplaced(code),
            [] as [(usize, std::string::String, std::string::String); 0]
        );
    }

    #[test]
    fn invalid_rust_is_an_error() {
        assert!(check_source("fn broken( {}").is_err());
    }
}
