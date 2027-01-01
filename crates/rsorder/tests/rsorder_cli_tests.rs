//! End to end tests for the `rsorder` binary.
//!
//! Each test builds a temporary tree, runs the compiled binary inside it with an empty user config,
//! and checks the exit code, the output, and the files afterwards.

use std::path::Path;
use std::process::{Command, Output};

use cli_tools_common::test_support::TempTree;

/// A documented file with a private function before a public one.
const MISPLACED: &str = "//! Test module.\n\n/// Helper.\nfn helper() {}\n\n/// Entry.\npub fn entry() {}\n";

/// The fixed form of `MISPLACED`.
const FIXED: &str = "//! Test module.\n\n/// Entry.\npub fn entry() {}\n\n/// Helper.\nfn helper() {}\n";

/// A documented file that is already in order.
const ORDERED: &str = "//! Test module.\n\n/// Entry.\npub fn entry() {}\n\n/// Helper.\nfn helper() {}\n";

/// Run the binary in `directory` with the given arguments and color disabled.
fn run(directory: &Path, arguments: &[&str]) -> Output {
    run_with_config(directory, "", arguments)
}

/// Run the binary in `directory` with `config_path` set in `CLI_TOOLS_CONFIG` and color disabled.
fn run_with_config(directory: &Path, config_path: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsorder"))
        .current_dir(directory)
        .env("CLI_TOOLS_CONFIG", config_path)
        .env("NO_COLOR", "1")
        .args(arguments)
        .output()
        .expect("the rsorder binary should run")
}

/// Run the binary in `directory` with ANSI color output forced on.
fn run_colored(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsorder"))
        .current_dir(directory)
        .env("CLI_TOOLS_CONFIG", "")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env("CLICOLOR_FORCE", "1")
        .args(arguments)
        .output()
        .expect("the rsorder binary should run")
}

/// Standard output of a finished process.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace('\\', "/")
}

/// Standard error of a finished process.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[cfg(test)]
mod test_check_mode {
    use super::*;

    #[test]
    fn reports_violations_with_their_location_and_exits_with_one() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", MISPLACED);
        tree.file_with("src/ordered.rs", ORDERED);
        let output = run(tree.path(), &[]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(
            text.contains(
                "src/lib.rs:6: `fn entry` (public function) should come before `fn helper` (private function)"
            ),
            "{text}"
        );
        assert!(text.contains("Checked 2 files, found 1 violation in 1 file"), "{text}");
        assert_eq!(tree.read("src/lib.rs"), MISPLACED);
    }

    #[test]
    fn ordered_files_exit_with_zero() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", ORDERED);
        let output = run(tree.path(), &[]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(stdout(&output).contains("Checked 1 file, no issues found"));
    }

    #[test]
    fn an_excluded_name_above_a_root_outside_the_working_directory_hides_nothing() {
        let tree = TempTree::new();
        let working_directory = tree.dir("work");
        let root = tree.dir("target/project");
        let file = tree.file_with("target/project/src/lib.rs", MISPLACED);
        tree.file_with("target/project/target/generated.rs", MISPLACED);

        for path in [&root, &file] {
            let output = run(&working_directory, &[&path.to_string_lossy()]);
            let text = stdout(&output);
            assert_eq!(output.status.code(), Some(1), "{text}{}", stderr(&output));
            assert!(text.contains("Checked 1 file, found 1 violation in 1 file"), "{text}");
        }
    }

    #[test]
    fn walks_nested_directories_and_skips_target_and_hidden_ones() {
        let tree = TempTree::new();
        tree.file_with("crates/tool/src/deep/nested/mod.rs", MISPLACED);
        tree.file_with("target/debug/build/generated.rs", MISPLACED);
        tree.file_with(".hidden/lib.rs", MISPLACED);
        tree.file_with("notes/README.md", "fn helper() {}\npub fn entry() {}\n");
        let text = stdout(&run(tree.path(), &[]));
        assert!(text.contains("crates/tool/src/deep/nested/mod.rs:6:"), "{text}");
        assert!(!text.contains("generated.rs"), "{text}");
        assert!(!text.contains(".hidden"), "{text}");
        assert!(text.contains("Checked 1 file,"), "{text}");
    }

    #[test]
    fn excludes_paths_given_with_the_exclude_option() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", ORDERED);
        tree.file_with("tests/fixtures/order.rs", MISPLACED);
        let output = run(tree.path(), &["-x", "tests/fixtures"]);
        assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
        let explicit = run(tree.path(), &["--exclude", "tests/fixtures", "tests/fixtures/order.rs"]);
        assert!(stdout(&explicit).contains("Checked 0 files"), "{}", stdout(&explicit));
    }

    #[test]
    fn checks_only_the_files_given_and_skips_other_file_types() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", MISPLACED);
        tree.file_with("src/other.rs", MISPLACED);
        tree.file_with("Cargo.toml", "[package]\n");
        let output = run(tree.path(), &["src/lib.rs", "Cargo.toml"]);
        let text = stdout(&output);
        assert!(text.contains("src/lib.rs:6:"), "{text}");
        assert!(!text.contains("other.rs"), "{text}");
        assert!(
            stderr(&output).contains("Skipping a file that is not Rust"),
            "{}",
            stderr(&output)
        );
    }

    #[test]
    fn invalid_rust_is_reported_and_fails_the_run() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", "fn broken( {}\n");
        let output = run(tree.path(), &[]);
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr(&output).contains("parse error at line 1"), "{}", stderr(&output));
        assert!(!stdout(&output).contains("no issues found"), "{}", stdout(&output));
    }

    #[test]
    fn quiet_prints_only_the_violations() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", MISPLACED);
        let output = run(tree.path(), &["-q"]);
        assert_eq!(output.status.code(), Some(1));
        let text = stdout(&output);
        assert!(text.contains("src/lib.rs:6:"), "{text}");
        assert!(!text.contains("Checked"), "{text}");
    }

    #[test]
    fn quiet_prints_nothing_when_files_are_ordered() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", ORDERED);
        let output = run(tree.path(), &["-q"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(output.stdout.is_empty(), "{}", stdout(&output));
        assert!(output.stderr.is_empty(), "{}", stderr(&output));
    }

    #[test]
    fn quiet_fix_prints_nothing() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", MISPLACED);
        let output = run(tree.path(), &["-q", "-f"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(output.stdout.is_empty(), "{}", stdout(&output));
        assert_eq!(tree.read("src/lib.rs"), FIXED);
    }
}

#[cfg(test)]
mod test_fix_mode {
    use super::*;

    #[test]
    fn rewrites_misplaced_files_and_exits_with_zero() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", MISPLACED);
        tree.file_with("src/ordered.rs", ORDERED);
        let output = run(tree.path(), &["--fix"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(text.contains("Fixed src/lib.rs"), "{text}");
        assert!(!text.contains("Fixed src/ordered.rs"), "{text}");
        assert!(text.contains("Checked 2 files, fixed 1 file"), "{text}");
        assert_eq!(tree.read("src/lib.rs"), FIXED);
        assert_eq!(tree.read("src/ordered.rs"), ORDERED);
    }

    #[test]
    fn a_fixed_tree_passes_the_check() {
        let tree = TempTree::new();
        tree.file_with("a/lib.rs", MISPLACED);
        tree.file_with(
            "b/c/lib.rs",
            "struct Private;\npub struct Public;\nimpl Private {}\nimpl Public {}\n",
        );
        assert_eq!(run(tree.path(), &["-f"]).status.code(), Some(0));
        let output = run(tree.path(), &[]);
        assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    }

    #[test]
    fn ordered_files_report_no_issues_found() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", ORDERED);
        let output = run(tree.path(), &["-f"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(text.contains("Checked 1 file, no issues found"), "{text}");
        assert!(!text.contains("fixed 0"), "{text}");
    }

    #[test]
    fn a_file_that_cannot_be_fixed_is_left_unchanged_and_fails_the_run() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", "fn a() {} pub fn b() {}\n");
        let output = run(tree.path(), &["-f"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr(&output).contains("shares a line"), "{}", stderr(&output));
        assert!(!stdout(&output).contains("no issues found"), "{}", stdout(&output));
        assert_eq!(tree.read("src/lib.rs"), "fn a() {} pub fn b() {}\n");
    }

    #[test]
    fn summary_color_reflects_whether_changes_were_needed_or_made() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", MISPLACED);

        let check_colored = stdout(&run_colored(tree.path(), &[]));
        assert!(
            check_colored.contains("\x1b[33mChecked 1 file, found 1 violation in 1 file\x1b[0m"),
            "{check_colored:?}"
        );

        let fixed_colored = stdout(&run_colored(tree.path(), &["-f"]));
        assert!(
            fixed_colored.contains("\x1b[33mChecked 1 file, fixed 1 file\x1b[0m"),
            "{fixed_colored:?}"
        );

        let clean_fix_colored = stdout(&run_colored(tree.path(), &["-f"]));
        assert!(
            clean_fix_colored.contains("\x1b[32mChecked 1 file, no issues found\x1b[0m"),
            "{clean_fix_colored:?}"
        );

        let clean_check_colored = stdout(&run_colored(tree.path(), &[]));
        assert!(
            clean_check_colored.contains("\x1b[32mChecked 1 file, no issues found\x1b[0m"),
            "{clean_check_colored:?}"
        );

        let plain = stdout(&run(tree.path(), &["-f"]));
        assert!(!plain.contains("\x1b["), "{plain:?}");
        assert!(plain.contains("Checked 1 file, no issues found"), "{plain:?}");
    }

    #[test]
    fn fix_preserves_textual_macro_scope_for_external_module_and_compiles() {
        let tree = TempTree::new();
        let lib_rs = tree.file_with(
            "src/lib.rs",
            concat!(
                "fn setup() {}\n\n",
                "macro_rules! local_value {\n    () => { 7 };\n}\n\n",
                "fn helper() {}\n\n",
                "mod consumer;\n\n",
                "pub fn entry() -> u8 {\n    consumer::VALUE\n}\n",
            ),
        );
        tree.file_with("src/consumer.rs", "pub const VALUE: u8 = local_value!();\n");
        let out_dir = tree.dir("out");

        let compile = || {
            Command::new("rustc")
                .args(["--edition", "2024", "--crate-type", "lib", "--out-dir"])
                .arg(&out_dir)
                .arg(&lib_rs)
                .output()
                .expect("rustc should run")
        };

        let before = compile();
        assert!(before.status.success(), "{}", stderr(&before));

        let fixed = run(tree.path(), &["--fix"]);
        assert_eq!(fixed.status.code(), Some(0), "{}", stderr(&fixed));
        let rewritten = tree.read("src/lib.rs");
        assert!(
            rewritten.find("macro_rules! local_value").unwrap() < rewritten.find("mod consumer;").unwrap(),
            "mod consumer must stay after macro_rules!:\n{rewritten}"
        );
        assert!(
            rewritten.find("pub fn entry").unwrap() < rewritten.find("fn helper").unwrap(),
            "unrelated sortable items after the macro should still sort:\n{rewritten}"
        );

        let after = compile();
        assert!(after.status.success(), "{}", stderr(&after));
    }
}

#[cfg(test)]
mod test_warnings {
    use super::*;

    /// A file with no order violations but missing module and item docstrings and a nested test module.
    const WARNED: &str = concat!(
        "pub fn entry() {}\n",
        "\n",
        "#[cfg(test)]\n",
        "mod test_suite {\n",
        "    mod nested {}\n",
        "}\n",
    );

    #[test]
    fn default_mode_reports_warnings_and_exits_with_zero() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", WARNED);
        let output = run(tree.path(), &[]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(
            text.contains("src/lib.rs:1: warning: missing module-level `//!` documentation"),
            "{text}"
        );
        assert!(
            text.contains("src/lib.rs:1: warning: missing docstring on `fn entry`"),
            "{text}"
        );
        assert!(
            text.contains(
                "src/lib.rs:5: warning: nested module `mod nested` inside `#[cfg(test)]` module `test_suite`"
            ),
            "{text}"
        );
        assert!(text.contains("Checked 1 file, found 3 warnings in 1 file"), "{text}");
    }

    #[test]
    fn deny_warnings_exits_with_one_and_prints_under_quiet() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", WARNED);

        let denied = run(tree.path(), &["-D"]);
        assert_eq!(denied.status.code(), Some(1), "{}", stderr(&denied));
        assert!(
            stdout(&denied).contains("warning: missing module-level"),
            "{}",
            stdout(&denied)
        );

        let quiet_denied = run(tree.path(), &["-q", "-D"]);
        assert_eq!(quiet_denied.status.code(), Some(1), "{}", stderr(&quiet_denied));
        let text = stdout(&quiet_denied);
        assert!(text.contains("warning: missing module-level"), "{text}");
        assert!(!text.contains("Checked"), "{text}");
    }

    #[test]
    fn quiet_and_fix_hide_non_failing_warnings() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", WARNED);

        let quiet = run(tree.path(), &["-q"]);
        assert_eq!(quiet.status.code(), Some(0), "{}", stderr(&quiet));
        assert!(quiet.stdout.is_empty(), "{}", stdout(&quiet));

        let fix = run(tree.path(), &["-f"]);
        assert_eq!(fix.status.code(), Some(0), "{}", stderr(&fix));
        assert!(!stdout(&fix).contains("warning:"), "{}", stdout(&fix));
    }

    #[test]
    fn max_lines_no_docs_and_no_warnings_flags_control_checks() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", WARNED);

        let no_docs = run(tree.path(), &["--no-docs", "--max-lines", "1"]);
        assert_eq!(no_docs.status.code(), Some(0), "{}", stderr(&no_docs));
        let text = stdout(&no_docs);
        assert!(!text.contains("missing module-level"), "{text}");
        assert!(!text.contains("missing docstring"), "{text}");
        assert!(text.contains("nested module `mod nested`"), "{text}");

        let zero_limit = run(tree.path(), &["--no-docs", "--max-lines", "0"]);
        let zero_text = stdout(&zero_limit);
        assert!(!zero_text.contains("non-test lines"), "{zero_text}");
        assert!(zero_text.contains("nested module `mod nested`"), "{zero_text}");

        let muted = run(tree.path(), &["-W"]);
        assert_eq!(muted.status.code(), Some(0), "{}", stderr(&muted));
        assert!(
            stdout(&muted).contains("Checked 1 file, no issues found"),
            "{}",
            stdout(&muted)
        );
    }

    #[test]
    fn user_config_controls_warning_options() {
        let tree = TempTree::new();
        tree.file_with("src/lib.rs", WARNED);
        let config_file = tree.file_with(
            "config.toml",
            "[rsorder]\nno_docs = true\ndeny_warnings = true\nmax_lines = 1\n",
        );
        let config_path = config_file.to_string_lossy().into_owned();

        let output = run_with_config(tree.path(), &config_path, &[]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(!text.contains("missing docstring"), "{text}");
        assert!(text.contains("nested module `mod nested`"), "{text}");

        let overridden = run_with_config(tree.path(), &config_path, &["-W"]);
        assert_eq!(overridden.status.code(), Some(0), "{}", stderr(&overridden));
        assert!(
            stdout(&overridden).contains("Checked 1 file, no issues found"),
            "{}",
            stdout(&overridden)
        );
    }
}
