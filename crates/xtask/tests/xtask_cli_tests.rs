//! End to end tests that run the `xtask` binary against task files in temporary git repositories.
//!
//! They cover task file discovery from nested directories, project flags,
//! variables and notes exported between tasks, and the end of run output.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use cli_tools_common::test_support::TempTree;
use cli_tools_xtask::Platform;

const TASK_FILE: &str = r#"
[settings]
rerun_prefix = "./run.sh"

[flags.all]
short = "a"
help = "Run every check"

[[tasks]]
id = "prepare"
label = "Prepare"
priority = 1
command = ["sh", "-c", "echo DEVICE=dev-42 >> \"$XTASK_ENV\"; echo 'Report: out/index.html' >> \"$XTASK_NOTES\""]

[[tasks]]
id = "use-device"
label = "Use device"
deps = ["prepare"]
command = ["sh", "-c", "test \"$0\" = dev-42", "${DEVICE}"]

[[tasks]]
id = "failing"
label = "Failing check"
when = "all"
command = ["sh", "-c", "echo boom >&2; exit 3"]

[[tasks]]
id = "after-failing"
label = "After failing"
when = "all"
deps = ["failing"]
command = ["true"]
"#;

/// Task file where `docs` should only run after `lint` when both run, and `lint` always fails.
const AFTER_TASK_FILE: &str = r#"
[[tasks]]
id = "lint"
label = "Lint"
command = ["sh", "-c", "sleep 0.2; exit 1"]

[[tasks]]
id = "docs"
label = "Docs"
after = ["lint"]
command = ["sh", "-c", "test ! -e started-docs && touch started-docs"]
"#;

/// Hard prerequisites and soft ordering after a task that skips itself.
const SKIPPED_PREREQUISITE_TASK_FILE: &str = r#"
[[tasks]]
id = "prepare"
label = "Prepare"
priority = 10
skip_if_missing = "cli-tools-xtask-test-missing-prerequisite-8pkw"
command = ["sh", "-c", "exit 1"]

[[tasks]]
id = "hard"
label = "Hard dependent"
priority = 1
deps = ["prepare"]
command = ["sh", "-c", "exit 0"]

[[tasks]]
id = "transitive"
label = "Transitive dependent"
deps = ["hard"]
command = ["sh", "-c", "exit 0"]

[[tasks]]
id = "soft"
label = "Soft dependent"
priority = 1
after = ["prepare"]
command = ["sh", "-c", "exit 0"]
"#;

const GROUPED_TASK_FILE: &str = r#"
[settings]
default_group = "test"

[groups.test]
tasks = ["unit-tests", "build"]

[groups.install]
help = "Build and install the binaries"
tasks = ["build", "copy"]

[tasks.ungrouped]
label = "Ungrouped"
command = ["true"]

[tasks.unit-tests]
label = "Unit tests"
command = ["true"]

[tasks.build]
label = "Build"
command = ["true"]

[tasks.copy]
label = "Copy"
deps = ["build"]
command = ["true"]
"#;

const FLAGGED_TASK_FILE: &str = r#"
[settings]
default_group = "test"

[flags.commit]
short = "c"
help = "Commit the changes"

[flags.all]
short = "a"
help = "Run everything"
implies = ["web"]

[flags.web]
short = "w"
help = "Run the web tests"

[groups.test]
tasks = ["unit-tests", "web-tests"]

[groups.update]
tasks = ["upgrade", "commit-changes"]

[tasks.unit-tests]
label = "Unit tests"
command = ["true"]

[tasks.web-tests]
label = "Web tests"
when = "web"
command = ["true"]

[tasks.upgrade]
label = "Upgrade"
command = ["true"]

[tasks.commit-changes]
label = "Commit"
when = "commit"
deps = ["upgrade"]
command = ["true"]
"#;

/// Temporary git repository with the task file at its root and a nested working directory.
fn repository() -> TempTree {
    let tree = repository_with_tasks(TASK_FILE);
    tree.dir("nested/dir");
    tree
}

/// Temporary git repository with the given task file at its root.
fn repository_with_tasks(task_file: &str) -> TempTree {
    let tree = TempTree::with_entries(&[".git/"]);
    tree.file_with("xtask.toml", task_file);
    tree
}

/// Run `xtask` in `directory` with plain, non-colored output and isolated configuration.
fn run_xtask(directory: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["--output", "plain", "--color", "never"])
        .args(args)
        .current_dir(directory)
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env("CLI_TOOLS_CONFIG", "")
        .env("HOME", directory)
        .output()
        .expect("xtask should start")
}

/// Decode `output.stdout` as lossy UTF-8.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn runs_tasks_found_from_a_nested_directory() {
    let repository = repository();
    let output = run_xtask(&repository.path().join("nested").join("dir"), &[]);
    let text = stdout(&output);
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("PASS  prepare"));
    assert!(
        text.contains("PASS  use-device"),
        "the exported variable reaches the dependent task"
    );
    assert!(!text.contains("failing"), "tasks behind a flag do not run without it");
}

#[test]
fn ends_with_failure_recap_and_result_lines_without_a_summary_table() {
    let repository = repository();
    let output = run_xtask(repository.path(), &["-a"]);
    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");

    let failures = text.find("=== FAILURES ===").expect("failure recap should be printed");
    let result = text
        .find("Result: 2 passed, 1 failed, 1 blocked, 0 skipped")
        .expect("result line");
    assert!(failures < result, "the recap comes before the result line");
    assert!(text.contains("Re-run: ./run.sh --all failing"));
    assert!(!text.contains("Summary"));
    assert_eq!(text.matches("PASS  prepare").count(), 1, "passed tasks are listed once");

    let tail: Vec<&str> = text.lines().rev().take(3).collect();
    assert_eq!(tail[0], "Note:   Report: out/index.html");
    let logs_line = tail[1].replace('\\', "/");
    assert!(logs_line.starts_with("Logs:   target/xtask-logs/"), "{logs_line}");
    assert!(tail[2].starts_with("Result: "));
}

#[test]
fn runs_selected_task_ids_with_prerequisites() {
    let repository = repository();
    let output = run_xtask(repository.path(), &["list", "use-device"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("use-device (2 tasks):"), "{text}");
    assert!(text.contains("prepare"));

    let unknown = run_xtask(repository.path(), &["missing-task"]);
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("Unknown task or group 'missing-task'"));
}

#[test]
fn does_not_search_past_the_repository_root() {
    let outer = tempfile::tempdir().expect("should create temp dir");
    std::fs::write(outer.path().join("xtask.toml"), TASK_FILE).expect("should write task file");
    let inner = outer.path().join("inner");
    std::fs::create_dir_all(inner.join(".git")).expect("should create inner repository");

    let output = run_xtask(&inner, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("No xtask.toml or Cargo project found"));

    let explicit = run_xtask(&inner, &["--config", "../xtask.toml", "list"]);
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
}

#[test]
fn help_omits_project_flags_and_shows_the_task_file() {
    let repository = repository();
    let output = run_xtask(repository.path(), &["--help"]);
    let text = stdout(&output);
    assert!(output.status.success());
    assert!(!text.contains("Project flags:"), "{text}");
    assert!(!text.contains("-a, --all"), "{text}");
    assert!(
        text.contains("-h' for its tasks and the project flags it uses"),
        "{text}"
    );
    assert!(text.contains("Task file: "));
}

#[test]
fn help_without_a_task_file_has_no_task_file_note() {
    let directory = tempfile::tempdir().expect("should create temp dir");
    std::fs::create_dir_all(directory.path().join(".git")).expect("should create repository");
    let output = run_xtask(directory.path(), &["-h"]);
    let text = stdout(&output);
    assert!(output.status.success());
    assert!(text.contains("list"));
    assert!(!text.contains("xtask.toml found"));
    assert!(!text.contains("Task file: "));
}

#[test]
fn rejects_builtins_without_a_project_runner() {
    let repository = repository();
    std::fs::write(
        repository.path().join("xtask.toml"),
        "[[tasks]]\nid = \"setup\"\nlabel = \"Setup\"\nbuiltin = \"prepare-device\"\n",
    )
    .expect("should write task file");
    let output = run_xtask(repository.path(), &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("needs the project's own runner"));
}

#[cfg(unix)]
#[test]
fn hands_the_run_over_to_the_project_runner() {
    let repository = repository();
    std::fs::write(
        repository.path().join("xtask.toml"),
        "[settings]\nrunner = [\"sh\", \"-c\", \"echo delegated $XTASK_DELEGATED \\\"$*\\\"; exit 7\", \"runner\"]\n",
    )
    .expect("should write task file");
    let output = run_xtask(repository.path(), &["-a", "fmt"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        stdout(&output).trim(),
        "delegated 1 --output plain --color never -a fmt"
    );
}

#[test]
fn list_does_not_hand_the_run_over_to_the_project_runner() {
    let repository = repository();
    std::fs::write(
        repository.path().join("xtask.toml"),
        "[settings]\nrunner = [\"definitely_nonexistent_xtask_runner_binary_xyz\"]\n\n\
         [[tasks]]\nid = \"setup\"\nlabel = \"Setup device\"\nbuiltin = \"prepare-device\"\n\n\
         [[tasks]]\nid = \"check\"\nlabel = \"Check\"\ndeps = [\"setup\"]\ncommand = [\"echo\", \"check\"]\n",
    )
    .expect("should write task file");

    for args in [&["list"][..], &["list", "check", "--verbose"]] {
        let output = run_xtask(repository.path(), args);
        let text = stdout(&output);
        assert!(
            output.status.success(),
            "{args:?}\n{text}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("setup"), "{text}");
        assert!(text.contains("Check"), "{text}");
    }

    let run = run_xtask(repository.path(), &["check"]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("Failed to start the project runner"));
}

#[test]
fn version_and_completion_do_not_hand_the_run_over_to_the_project_runner() {
    let repository =
        repository_with_tasks("[settings]\nrunner = [\"definitely_nonexistent_xtask_runner_binary_xyz\"]\n");

    let version = run_xtask(repository.path(), &["--version"]);
    let text = stdout(&version);
    assert!(
        version.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&version.stderr)
    );
    assert!(text.starts_with("xtask "), "{text}");

    let completion = run_xtask(repository.path(), &["completion", "zsh"]);
    let text = stdout(&completion);
    assert!(
        completion.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&completion.stderr)
    );
    assert!(text.contains("#compdef xtask"), "{text}");

    let verbose_completion = run_xtask(repository.path(), &["completion", "zsh", "--verbose"]);
    assert!(
        verbose_completion.status.success(),
        "{}\n{}",
        stdout(&verbose_completion),
        String::from_utf8_lossy(&verbose_completion.stderr)
    );
    assert!(stdout(&verbose_completion).contains("#compdef xtask"));
}

#[test]
fn selecting_a_task_does_not_pull_in_its_after_tasks() {
    let repository = repository_with_tasks(AFTER_TASK_FILE);
    let output = run_xtask(repository.path(), &["docs"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("PASS  docs"), "{text}");
    assert!(!text.contains("lint"), "{text}");
}

#[test]
fn a_failed_after_task_does_not_block_the_task_waiting_for_it() {
    let repository = repository_with_tasks(AFTER_TASK_FILE);
    let output = run_xtask(repository.path(), &[]);
    let text = stdout(&output);
    assert!(text.contains("FAIL  lint"), "{text}");
    assert!(text.contains("PASS  docs"), "{text}");
}

/// Skipping a hard prerequisite blocks its dependents but releases soft ordering.
#[cfg(unix)]
#[test]
fn skipped_prerequisite_blocks_hard_dependents_but_not_soft_ordering() {
    let repository = repository_with_tasks(SKIPPED_PREREQUISITE_TASK_FILE);
    let output = run_xtask(repository.path(), &["--jobs", "1"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("BLOCK hard"), "{text}");
    assert!(text.contains("BLOCK transitive"), "{text}");
    let skip = text
        .find("SKIP  prepare")
        .expect("the optional prerequisite should skip");
    let soft_start = text
        .find("START soft")
        .expect("soft ordering should still allow the task to run");
    assert!(skip < soft_start, "{text}");
    assert!(text.contains("PASS  soft"), "{text}");
}

/// An explicitly requested task blocked by a skip produces a nonzero exit status.
#[test]
fn explicitly_requested_blocked_task_fails_the_run() {
    let repository = repository_with_tasks(SKIPPED_PREREQUISITE_TASK_FILE);
    let output = run_xtask(repository.path(), &["transitive"]);
    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("BLOCK transitive"), "{text}");
    assert!(
        text.contains("Result: 0 passed, 0 failed, 2 blocked, 1 skipped"),
        "{text}"
    );

    let skipped = run_xtask(repository.path(), &["prepare"]);
    assert!(skipped.status.success(), "{}", stdout(&skipped));
    let dry_run = run_xtask(repository.path(), &["--dryrun", "transitive"]);
    assert!(dry_run.status.success(), "{}", stdout(&dry_run));
    assert!(stdout(&dry_run).contains("Dry run resolved 3 tasks."));
}

/// Scoped and explicit selections ignore an unrelated task's disabled prerequisite.
#[test]
fn selecting_fmt_ignores_an_unrelated_disabled_prerequisite() {
    let repository = repository_with_tasks(
        r#"
[flags.web]

[[tasks]]
id = "setup"
label = "Setup"
when = "web"
command = ["true"]

[[tasks]]
id = "web-tests"
label = "Web tests"
deps = ["setup"]
command = ["true"]

[[tasks]]
id = "fmt"
label = "Format"
scopes = ["rust"]
after = ["setup", "web-tests"]
command = ["true"]
"#,
    );
    for args in [&["list", "fmt"][..], &["--scope", "rust", "list"]] {
        let listed = run_xtask(repository.path(), args);
        assert!(listed.status.success(), "{listed:?}");
        assert!(stdout(&listed).contains(" (1 task):"));
        assert!(stdout(&listed).contains("  fmt"));
    }
    #[cfg(unix)]
    {
        let run = run_xtask(repository.path(), &["fmt"]);
        assert!(run.status.success(), "{run:?}");
        assert!(stdout(&run).contains("PASS  fmt"));
    }

    for args in [&["list", "web-tests"][..], &["web-tests"]] {
        let rejected = run_xtask(repository.path(), args);
        assert!(!rejected.status.success(), "{rejected:?}");
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("'setup', which is not enabled"));
    }
}

/// An unknown ordering ID is an error rather than an ordering silently ignored.
#[test]
fn naming_a_task_of_another_platform_explains_the_platform() {
    let current = Platform::current();
    let other = if current == Platform::Windows {
        Platform::MacOs
    } else {
        Platform::Windows
    };
    let repository = repository_with_tasks(&format!(
        r#"
[tasks.elsewhere]
label = "Elsewhere"
platforms = ["{other}"]
command = ["true"]

[tasks.dependent]
label = "Dependent"
deps = ["elsewhere"]
command = ["true"]
"#
    ));
    for args in [&["elsewhere"][..], &["list", "elsewhere"]] {
        let rejected = run_xtask(repository.path(), args);
        assert_eq!(rejected.status.code(), Some(1), "{rejected:?}");
        let error = stderr(&rejected);
        assert!(
            error.contains(&format!("Task 'elsewhere' only runs on {other}, not on {current}")),
            "{error}"
        );
    }

    let rejected = run_xtask(repository.path(), &["dependent"]);
    assert_eq!(rejected.status.code(), Some(1), "{rejected:?}");
    let error = stderr(&rejected);
    assert!(
        error.contains(&format!(
            "depends on 'elsewhere', which only runs on {other}, not on {current}"
        )),
        "{error}"
    );
}

#[test]
fn list_and_run_reject_unknown_after_ids() {
    let repository = repository_with_tasks(
        r#"
[[tasks]]
id = "fmt"
label = "Format"
after = ["typo"]
command = ["true"]
"#,
    );
    for args in [&["list", "fmt"][..], &["--dryrun", "fmt"]] {
        let output = run_xtask(repository.path(), args);
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("orders after unknown task 'typo'"));
    }
}

/// Listing reports broken hard prerequisites in the selected transitive closure.
#[test]
fn list_rejects_unknown_hard_prerequisites_in_the_selected_closure() {
    let repository = repository_with_tasks(
        r#"
[[tasks]]
id = "fmt"
label = "Format"
deps = ["setup"]
command = ["true"]

[[tasks]]
id = "setup"
label = "Setup"
deps = ["missing"]
command = ["true"]
"#,
    );
    let output = run_xtask(repository.path(), &["list", "fmt"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Task 'setup' depends on unknown task 'missing'"));
}

/// Mixed hard and soft cycles are rejected only when all their edges are selected.
#[test]
fn list_and_run_reject_selected_cycles() {
    let repository = repository_with_tasks(
        r#"
[[tasks]]
id = "lint"
label = "Lint"
deps = ["fmt"]
command = ["true"]

[[tasks]]
id = "fmt"
label = "Format"
after = ["lint"]
command = ["true"]
"#,
    );
    for args in [&["list", "lint"][..], &["--dryrun", "lint"]] {
        let output = run_xtask(repository.path(), args);
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("dependency graph contains a cycle"));
    }
    let output = run_xtask(repository.path(), &["list", "fmt"]);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout(&output).contains("fmt (1 task):"));
}

/// IDs of the enabled tasks listed by `xtask list` with the given extra arguments.
fn listed_task_ids(directory: &Path, args: &[&str]) -> Vec<String> {
    let output = run_xtask(directory, &[&["list"], args].concat());
    let text = stdout(&output);
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .skip(1)
        .filter(|line| !line.contains(" (off"))
        .filter_map(|line| line.split_whitespace().next())
        .map(ToOwned::to_owned)
        .collect()
}

#[test]
fn plain_run_takes_ungrouped_tasks_and_the_default_group() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["--dryrun"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    for id in ["ungrouped", "unit-tests", "build"] {
        assert!(text.contains(id), "{text}");
    }
    assert!(!text.contains("copy"), "{text}");
}

#[test]
fn list_without_names_shows_every_group_and_the_ungrouped_tasks() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["list"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    let headers: Vec<&str> = text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with(' '))
        .collect();
    assert_eq!(
        headers,
        [
            "test (2 tasks, default):",
            "cache-check (1 task):",
            "cache-clean (1 task):",
            "install (2 tasks):",
            "Ungrouped tasks (1 task):"
        ],
        "{text}"
    );
}

#[test]
fn list_sorts_tasks_by_priority_after_their_prerequisites() {
    let repository = repository_with_tasks(
        r#"
[groups.test]
tasks = ["copy", "build", "lint", "fmt"]

[tasks.copy]
label = "Copy"
priority = 1
deps = ["build"]
command = ["true"]

[tasks.build]
label = "Build"
priority = 4
command = ["true"]

[tasks.lint]
label = "Lint"
priority = 2
command = ["true"]

[tasks.fmt]
label = "Format"
priority = 1
command = ["true"]
"#,
    );
    assert_eq!(
        listed_task_ids(repository.path(), &["test"]),
        ["fmt", "lint", "build", "copy"]
    );
}

#[test]
fn named_group_runs_only_its_tasks() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    assert_eq!(listed_task_ids(repository.path(), &["install"]), ["build", "copy"]);

    let output = run_xtask(repository.path(), &["--dryrun", "install"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("copy"));
    assert!(!text.contains("unit-tests"));
}

#[test]
fn groups_and_task_ids_combine() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    assert_eq!(
        listed_task_ids(repository.path(), &["install", "ungrouped"]),
        ["ungrouped", "build", "copy"]
    );
}

#[test]
fn help_lists_the_task_groups() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["--help"]);
    let text = stdout(&output);
    assert!(output.status.success());
    assert!(text.contains("Task groups:"), "{text}");
    assert!(text.contains("cache-check  Check project and cache sizes"), "{text}");
    assert!(text.contains("cache-clean  Clean stale build artifacts"), "{text}");
    assert!(text.contains("install      Build and install the binaries"), "{text}");
    assert!(text.contains("test         (default)"), "{text}");
}

#[test]
fn unknown_name_lists_groups_and_tasks() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["deploy"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Unknown task or group 'deploy'"), "{error}");
    assert!(
        error.contains("Groups: cache-check, cache-clean, install, test"),
        "{error}"
    );
}

#[test]
fn help_after_a_group_shows_the_group() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["install", "-h"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.starts_with("Build and install the binaries\n"), "{text}");
    assert!(text.contains("Usage: xtask [OPTIONS] install"), "{text}");
    assert!(text.contains("  build  Build\n  copy   Copy\n"), "{text}");
    assert!(!text.contains("Task groups:"), "{text}");
}

#[test]
fn help_shows_every_named_task() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["--help", "copy", "ungrouped"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Usage: xtask [OPTIONS] copy"), "{text}");
    assert!(text.contains("  Needs:     build"), "{text}");
    assert!(text.contains("Usage: xtask [OPTIONS] ungrouped"), "{text}");
    assert!(text.contains("Commands:\n  true"), "{text}");
}

#[test]
fn help_for_an_unknown_name_fails() {
    let repository = repository_with_tasks(GROUPED_TASK_FILE);
    let output = run_xtask(repository.path(), &["deploy", "-h"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Unknown task or group 'deploy'"), "{error}");
}

/// Decode `output.stderr` as lossy UTF-8.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn notes_a_given_flag_that_the_selected_tasks_do_not_use() {
    let repository = repository_with_tasks(FLAGGED_TASK_FILE);
    let output = run_xtask(repository.path(), &["--dryrun", "-c", "test"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Note: --commit does not change the selected tasks"),
        "{}",
        stderr(&output)
    );

    let listed = run_xtask(repository.path(), &["list", "-c", "test"]);
    assert!(
        stderr(&listed).contains("Note: --commit does not change the selected tasks"),
        "{}",
        stderr(&listed)
    );
}

#[test]
fn no_note_for_flags_the_selected_tasks_use() {
    let repository = repository_with_tasks(FLAGGED_TASK_FILE);
    for args in [
        ["--dryrun", "-c", "update"],
        ["--dryrun", "-a", "test"],
        ["--dryrun", "-w", "test"],
    ] {
        let output = run_xtask(repository.path(), &args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(!stderr(&output).contains("Note:"), "{args:?}: {}", stderr(&output));
    }
}

#[test]
fn no_note_for_a_flag_used_only_by_a_task_its_condition_leaves_out() {
    let repository = repository_with_tasks(FLAGGED_TASK_FILE);
    let output = run_xtask(repository.path(), &["--dryrun", "-c", "commit-changes"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stderr(&output).contains("Note:"), "{}", stderr(&output));
}

#[test]
fn list_shows_the_tasks_their_conditions_turn_off_in_place() {
    let repository = repository_with_tasks(FLAGGED_TASK_FILE);
    let output = run_xtask(repository.path(), &["list", "update"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert_eq!(
        text,
        "update (1 task, 1 off):\n  upgrade         Upgrade\n  commit-changes  Commit (off)\n"
    );

    let verbose = run_xtask(repository.path(), &["list", "--verbose", "update"]);
    let verbose_text = stdout(&verbose);
    assert!(verbose.status.success(), "{verbose_text}");
    assert_eq!(
        verbose_text,
        "update (1 task, 1 off):\n  upgrade         Upgrade\n  commit-changes  Commit (off, when commit; needs upgrade)\n"
    );
}

#[test]
fn list_uses_dimmed_styling_with_colors_and_off_marker_only_without_colors() {
    let repository = repository_with_tasks(FLAGGED_TASK_FILE);

    let run_list = |extra_args: &[&str], env_vars: &[(&str, &str)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
        command
            .args(["list", "update"])
            .args(extra_args)
            .current_dir(repository.path())
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env("CLI_TOOLS_CONFIG", "")
            .env("HOME", repository.path());
        for (key, value) in env_vars {
            command.env(key, value);
        }
        command.output().expect("xtask should start")
    };

    // With ANSI colors enabled, disabled tasks are dimmed and omit `(off)`.
    let colored = run_list(&["--color", "always"], &[]);
    let colored_text = stdout(&colored);
    assert!(colored.status.success(), "{colored_text}");
    let colored_lines: Vec<&str> = colored_text.lines().collect();
    assert_eq!(colored_lines[1], "  upgrade         Upgrade");
    assert!(colored_lines[2].starts_with("\x1b[2m"), "{:?}", colored_lines[2]);
    assert!(
        colored_lines[2].contains("commit-changes  Commit"),
        "{:?}",
        colored_lines[2]
    );
    assert!(!colored_lines[2].contains("(off)"), "{:?}", colored_lines[2]);

    // Non-TTY default, `--color never`, and `NO_COLOR=1` disable colors and append `(off)`.
    for (args, envs) in [
        (&[][..], &[][..]),
        (&["--color", "never"][..], &[][..]),
        (&[][..], &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")][..]),
    ] {
        let plain = run_list(args, envs);
        let plain_text = stdout(&plain);
        assert!(plain.status.success(), "{plain_text}");
        assert_eq!(
            plain_text,
            "update (1 task, 1 off):\n  upgrade         Upgrade\n  commit-changes  Commit (off)\n"
        );
    }
}

#[test]
fn list_sorts_ungrouped_tasks_alphabetically_and_keeps_groups_in_priority_order() {
    let repository = repository_with_tasks(
        r#"
[groups.build]
tasks = ["pack", "compile", "lint"]

[tasks.pack]
label = "Pack"
priority = 1
deps = ["compile"]
locks = ["target"]
command = ["true"]

[tasks.compile]
label = "Compile"
priority = 4
command = ["true"]

[tasks.lint]
label = "Lint"
priority = 2
command = ["true"]

[tasks.zebra]
label = "Zebra"
priority = 1
locks = ["target"]
command = ["true"]

[tasks.alpha]
label = "Alpha"
priority = 9
after = ["zebra"]
command = ["true"]

[tasks.middle]
label = "Middle"
priority = 5
command = ["true"]
"#,
    );
    let output = run_xtask(repository.path(), &["list"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("(locks "), "{text}");
    assert!(!text.contains("(needs "), "{text}");
    assert!(!text.contains("(after "), "{text}");

    let build_section = text
        .split("\n\n")
        .find(|section| section.starts_with("build ("))
        .expect("build section should be present");
    let build_ids: Vec<&str> = build_section
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(build_ids, ["lint", "compile", "pack"]);

    let ungrouped_section = text
        .split("\n\n")
        .find(|section| section.starts_with("Ungrouped tasks ("))
        .expect("ungrouped section should be present");
    let ungrouped_ids: Vec<&str> = ungrouped_section
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(ungrouped_ids, ["alpha", "middle", "zebra"]);
}

#[test]
fn list_builtin_preset_lines_fit_within_120_columns() {
    let cargo_repo = TempTree::with_entries(&[".git/"]);
    cargo_repo.file_with(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    cargo_repo.file("src/lib.rs");

    let output = run_xtask(cargo_repo.path(), &["list"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}");
    for line in text.lines() {
        assert!(
            line.len() <= 120,
            "line exceeded 120 columns ({} chars): {line}",
            line.len()
        );
    }
}

#[test]
fn dryrun_fails_on_undefined_variable_and_conflicting_bump_flags() {
    let missing_var_repo = repository_with_tasks(
        r#"
[[tasks]]
id = "deploy"
label = "Deploy"
command = ["echo", "${XTASK_DEFINITELY_UNDEFINED_VAR_991}"]
"#,
    );
    let missing_out = run_xtask(missing_var_repo.path(), &["--dryrun"]);
    assert!(!missing_out.status.success(), "{}", stdout(&missing_out));
    assert!(
        stdout(&missing_out).contains("XTASK_DEFINITELY_UNDEFINED_VAR_991"),
        "{}",
        stdout(&missing_out)
    );

    let cargo_repo = TempTree::with_entries(&[".git/"]);
    cargo_repo.file_with(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    cargo_repo.file("src/lib.rs");
    let conflict_out = run_xtask(cargo_repo.path(), &["--dryrun", "-m", "-n", "bump"]);
    assert!(!conflict_out.status.success(), "{}", stdout(&conflict_out));
    assert!(
        stdout(&conflict_out).contains("Choose only one of major, minor, and patch"),
        "{}",
        stdout(&conflict_out)
    );
}

#[cfg(unix)]
#[test]
fn task_subprocesses_do_not_inherit_xtask_delegated() {
    let outer = TempTree::with_entries(&[".git/"]);
    outer.dir("child/.git");
    outer.file_with(
        "child/xtask.toml",
        "[settings]\nrunner = [\"sh\", \"-c\", \"echo child-delegated=$XTASK_DELEGATED; exit 0\", \"runner\"]\n\
         [[tasks]]\nid = \"noop\"\nlabel = \"Noop\"\ncommand = [\"sh\", \"-c\", \"echo skipped-delegation; exit 1\"]\n",
    );
    outer.file_with(
        "xtask.toml",
        format!(
            "[[tasks]]\nid = \"invoke-child\"\nlabel = \"Invoke child\"\ncommand = [{:?}, \"--output\", \"plain\", \"--color\", \"never\", \"-C\", \"child/xtask.toml\"]\n",
            env!("CARGO_BIN_EXE_xtask")
        ),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["--output", "plain", "--color", "never"])
        .current_dir(outer.path())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env("CLI_TOOLS_CONFIG", "")
        .env("HOME", outer.path())
        .env("XTASK_DELEGATED", "1")
        .output()
        .expect("xtask should start");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(stdout(&output).contains("PASS  invoke-child"), "{}", stdout(&output));
}

/// Build a temporary Git repository with a workspace package, a separate fuzz lockfile,
/// and an `xtask.toml` matching the repository's `fuzz-lock-update` bump override.
#[cfg(unix)]
fn create_bump_retry_repository() -> TempTree {
    let repo = TempTree::new();
    repo.file_with(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.file_with("src/lib.rs", "pub fn demo() {}\n");
    repo.file_with(
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.file_with(
        "fuzz/Cargo.toml",
        "[package]\nname = \"demo-fuzz\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n\n[dependencies]\ndemo = { path = \"..\" }\n",
    );
    repo.file_with("fuzz/src/lib.rs", "pub fn fuzz_entry() { demo::demo(); }\n");
    repo.file_with(
        "fuzz/Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"demo-fuzz\"\nversion = \"0.1.0\"\ndependencies = [\n \"demo\",\n]\n",
    );
    repo.file_with(
        "xtask.toml",
        concat!(
            "[flags.commit]\nshort = \"c\"\nhelp = \"Commit\"\n\n",
            "[groups.bump]\nhelp = \"Bump\"\ntasks = [\"rust-cargo-files-clean\", \"rust-bump-version\", \"fuzz-lock-update\", \"rust-commit-version\"]\nfail_fast = true\n\n",
            "[rust_preset]\ncommit_message = \"build: bump version to {version}\"\n\n",
            "[tasks.fuzz-lock-update]\nlabel = \"Update fuzz lock\"\ndeps = [\"rust-bump-version\"]\ncommand = [\"cargo\", \"update\", \"--offline\", \"--workspace\", \"--manifest-path\", \"fuzz/Cargo.toml\"]\n\n",
            "[tasks.rust-commit-version]\nlabel = \"Commit version\"\nwhen = \"commit\"\ndeps = [\"fuzz-lock-update\"]\nbuiltin = \"rust-commit-version\"\n",
        ),
    );
    repo.file_with("notes.txt", "initial\n");
    repo
}

#[cfg(unix)]
#[test]
fn failed_bump_commit_rerun_hint_commits_once_without_rebumping_or_taking_unrelated_staged_changes() {
    let repo = create_bump_retry_repository();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git should run");
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
        out
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial"]);

    // Stage an unrelated change that must remain staged and stay out of the version bump commit.
    repo.file_with("notes.txt", "unrelated staged edit\n");
    run_git(&["add", "notes.txt"]);

    // Reject the first commit attempt to simulate a transient signing or hook failure.
    let hook = repo.file_with(
        ".git/hooks/pre-commit",
        "#!/bin/sh\necho signing unavailable >&2\nexit 1\n",
    );
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod hook");

    let first_run = run_xtask(repo.path(), &["bump", "-c"]);
    assert!(!first_run.status.success(), "hook should make bump -c fail");
    let first_output = stdout(&first_run);
    assert!(
        repo.read("Cargo.toml").contains("version = \"0.1.1\""),
        "first run should have bumped to 0.1.1:\n{}",
        repo.read("Cargo.toml")
    );

    let rerun_command = first_output
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("Re-run: "))
        .unwrap_or_else(|| panic!("expected a Re-run hint in output:\n{first_output}"))
        .trim()
        .to_owned();
    assert!(
        !rerun_command.contains("rust-commit-version"),
        "commit failure retry hint must not re-run the bump dependency graph: {rerun_command}"
    );

    std::fs::remove_file(&hook).expect("remove rejecting hook");
    let xtask_bin_dir = Path::new(env!("CARGO_BIN_EXE_xtask")).parent().unwrap();
    let path_env = format!(
        "{}:{}",
        xtask_bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let retry = Command::new("sh")
        .args(["-c", &rerun_command])
        .current_dir(repo.path())
        .env("PATH", path_env)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("retry command should execute");
    assert!(
        retry.status.success(),
        "retry command `{rerun_command}` failed: {retry:?}"
    );

    assert!(
        repo.read("Cargo.toml").contains("version = \"0.1.1\""),
        "retrying the failed commit must not bump the version a second time:\n{}",
        repo.read("Cargo.toml")
    );
    assert!(
        repo.read("fuzz/Cargo.lock").contains("version = \"0.1.1\""),
        "fuzz lockfile should retain 0.1.1"
    );
    let subject = String::from_utf8_lossy(&run_git(&["log", "-1", "--pretty=%s"]).stdout)
        .trim()
        .to_owned();
    assert_eq!(subject, "build: bump version to 0.1.1");

    let staged = String::from_utf8_lossy(&run_git(&["diff", "--cached", "--name-only"]).stdout)
        .trim()
        .to_owned();
    assert_eq!(staged, "notes.txt", "unrelated staged work must remain staged");
}

/// Run `xtask clean` in `directory` with an explicit `CLI_TOOLS_CONFIG` path and isolated environment.
fn run_xtask_clean(directory: &Path, config_path: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["--color", "never", "clean"])
        .args(args)
        .current_dir(directory)
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CARGO_TARGET_DIR")
        .env("CLI_TOOLS_CONFIG", config_path)
        .env("HOME", directory)
        .output()
        .expect("xtask clean should start")
}

/// Write the cache and the `CMakeFiles` directory of a configured build of `source`.
fn configure_cmake(tree: &TempTree, build: &str, source: &Path) {
    tree.dir(&format!("{build}/CMakeFiles"));
    tree.file_with(
        &format!("{build}/CMakeCache.txt"),
        format!(
            "CMAKE_BUILD_TYPE:STRING=Release\nCMAKE_HOME_DIRECTORY:INTERNAL={}\n",
            source.to_string_lossy().replace('\\', "/")
        ),
    );
}

#[test]
fn clean_keeps_a_source_directory_with_a_stray_cmake_cache() {
    let tree = TempTree::with_entries(&[".git/"]);
    tree.file_with("sub/src/main.cpp", "int main() {}\n");
    tree.file_with("sub/native/CMakeLists.txt", "project(native)\n");
    configure_cmake(&tree, "sub", &tree.join("sub/native"));

    let output = run_xtask_clean(tree.path(), "", &["-f", "-p", "-a", "0"]);

    assert!(output.status.success(), "{}", stdout(&output));
    assert!(tree.join("sub/src/main.cpp").exists());
}

#[test]
fn clean_dryrun_reports_sizes_and_quiet_only_prints_warnings() {
    let tree = TempTree::with_entries(&[".git/"]);
    tree.file_with("Cargo.toml", "[package]\nname = 'demo'\nversion = '0.1.0'\n");
    tree.file_with("target/debug/artifact.bin", vec![b'x'; 4096]);

    // Default age filter (3 days) keeps freshly created build artifacts out of reclaimable totals.
    let default_age = run_xtask_clean(tree.path(), "", &["-d", "-p"]);
    let default_age_text = stdout(&default_age);
    assert!(default_age.status.success(), "{default_age_text}");
    assert!(
        default_age_text.contains("No cleanable caches matched"),
        "{default_age_text}"
    );
    assert!(
        default_age_text.contains("Age filter: older than 3 days"),
        "{default_age_text}"
    );

    let dryrun = run_xtask_clean(tree.path(), "", &["-d", "-p", "-a", "0", "-w", "2KB"]);
    let text = stdout(&dryrun);
    assert!(
        dryrun.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&dryrun.stderr)
    );
    assert!(text.contains("Project build directories:"), "{text}");
    assert!(text.contains("Dry run: no files were deleted."), "{text}");
    assert!(text.contains("Warning: Reclaimable cache size"), "{text}");
    assert!(tree.join("target/debug/artifact.bin").exists());

    let quiet_warn = run_xtask_clean(tree.path(), "", &["-d", "-p", "-a", "0", "-q", "-w", "2KB"]);
    let quiet_warn_text = stdout(&quiet_warn);
    assert!(quiet_warn.status.success());
    assert!(quiet_warn_text.starts_with("Warning:"), "{quiet_warn_text}");
    assert!(!quiet_warn_text.contains("Project build directories:"));

    let quiet_ok = run_xtask_clean(tree.path(), "", &["-d", "-p", "-a", "0", "-q", "-w", "10MB"]);
    assert!(quiet_ok.status.success());
    assert_eq!(stdout(&quiet_ok), "");
}

#[test]
fn clean_refuses_non_tty_without_force_and_deletes_with_force() {
    let tree = TempTree::with_entries(&[".git/"]);
    tree.file_with("Cargo.toml", "[package]\nname = 'demo'\nversion = '0.1.0'\n");
    tree.file_with("target/debug/artifact.bin", vec![b'x'; 2048]);

    let refused = run_xtask_clean(tree.path(), "", &["-p", "-a", "0"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--force"), "{stderr}");
    assert!(tree.join("target/debug/artifact.bin").exists());

    let cleaned = run_xtask_clean(tree.path(), "", &["-p", "-a", "0", "-f", "-w", "1KB"]);
    let text = stdout(&cleaned);
    assert!(
        cleaned.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(text.contains("Freed"), "{text}");
    assert!(
        !text.contains("Warning:"),
        "active cleanup must not emit redundant threshold warnings:\n{text}"
    );
    assert!(!tree.join("target").exists());
}

#[test]
fn clean_works_outside_any_repository_or_cargo_project() {
    let tree = TempTree::new();
    tree.file_with("rust-proj/Cargo.toml", "[package]\nname = 'r'\n");
    tree.file_with("rust-proj/target/release/bin", vec![b'r'; 2000]);
    tree.file_with("cpp-proj/CMakeLists.txt", "project(cpp)\n");
    configure_cmake(&tree, "cpp-proj/build", &tree.join("cpp-proj"));
    tree.file_with("cpp-proj/build/app.o", vec![b'c'; 1500]);

    let output = run_xtask_clean(tree.path(), "", &["-d", "-p", "-a", "0"]);
    let text = stdout(&output);
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("rust-proj/target"), "{text}");
    assert!(text.contains("cpp-proj/build"), "{text}");

    let delete = run_xtask_clean(tree.path(), "", &["-p", "-a", "0", "-f"]);
    assert!(delete.status.success());
    assert!(!tree.join("rust-proj/target").exists());
    assert!(!tree.join("cpp-proj/build").exists());
    assert!(tree.join("cpp-proj/CMakeLists.txt").exists());
}

#[test]
fn clean_reads_user_config_custom_paths_and_thresholds() {
    let tree = TempTree::new();
    let custom_dir = tree.join("custom-cache");
    tree.file_with("custom-cache/blob.dat", vec![b'z'; 3000]);
    let config_file = tree.file_with(
        "user-config.toml",
        format!(
            "[xtask.clean]\ndays = 0\nwarn_size = \"1KB\"\n[[xtask.clean.paths]]\nname = \"Extra Cache\"\npath = \"{}\"\n",
            cli_tools_common::path_to_slash_string(&custom_dir)
        ),
    );

    let output = run_xtask_clean(
        tree.path(),
        &config_file.to_string_lossy(),
        &["-d", "-g", "-t", "extra-cache"],
    );
    let text = stdout(&output);
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("Extra Cache"), "{text}");
    assert!(text.contains("Warning: Reclaimable cache size"), "{text}");
}

#[test]
fn cache_check_and_cache_clean_builtins_work_as_xtask_groups() {
    let tree = repository_with_tasks(
        r#"
[clean]
days = 0
warn_size = "1KB"
include_global = false

[[clean.paths]]
name = "Local Scratch"
path = "scratch-cache"
"#,
    );
    tree.file_with("scratch-cache/temp.bin", vec![b'a'; 4096]);

    let check = run_xtask(tree.path(), &["cache-check"]);
    let check_text = stdout(&check);
    assert!(
        check.status.success(),
        "{check_text}\n{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(check_text.contains("PASS  clean-cache-check"), "{check_text}");
    assert!(check_text.contains("Warning: Reclaimable cache size"), "{check_text}");
    assert!(tree.join("scratch-cache/temp.bin").exists());

    let dry_clean = run_xtask(tree.path(), &["--dryrun", "cache-clean"]);
    assert!(dry_clean.status.success());
    assert!(tree.join("scratch-cache/temp.bin").exists());

    let clean = run_xtask(tree.path(), &["cache-clean"]);
    let clean_text = stdout(&clean);
    assert!(
        clean.status.success(),
        "{clean_text}\n{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(clean_text.contains("PASS  clean-cache-clean"), "{clean_text}");
    assert!(clean_text.contains("Note:   Freed"), "{clean_text}");
    assert!(!tree.join("scratch-cache").exists());
}

#[test]
fn clean_explicit_path_leaves_cwd_repo_custom_paths_and_redirected_target_intact() {
    let tree = TempTree::with_entries(&["repo-a/.git/"]);
    tree.file_with("repo-a/Cargo.toml", "[package]\nname = 'a'\nversion = '0.1.0'\n");
    tree.file_with("repo-a/.cargo/config.toml", "[build]\ntarget-dir = 'repo-a-target'\n");
    tree.file_with("repo-a/repo-a-target/debug/bin", vec![b'a'; 1024]);
    tree.file("repo-a/repo-a-target/CACHEDIR.TAG");
    tree.file_with("repo-a/repo-a-cache/data.bin", vec![b'a'; 1024]);
    tree.file_with(
        "repo-a/xtask.toml",
        "[clean]\n[[clean.paths]]\nname = 'Repo A Cache'\npath = 'repo-a-cache'\n",
    );
    tree.file_with("repo-b/Cargo.toml", "[package]\nname = 'b'\nversion = '0.1.0'\n");
    tree.file_with("repo-b/target/debug/bin", vec![b'b'; 1024]);

    let repo_b = tree.join("repo-b").to_string_lossy().into_owned();
    let cleaned = run_xtask_clean(&tree.join("repo-a"), "", &["-f", "-a", "0", &repo_b]);
    let text = stdout(&cleaned);
    assert!(
        cleaned.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(!tree.join("repo-b/target").exists());
    assert!(tree.join("repo-a/repo-a-cache/data.bin").exists());
    assert!(tree.join("repo-a/repo-a-target/debug/bin").exists());
}

#[test]
fn clean_relative_cargo_target_dir_matches_cargo_metadata_and_preserves_workspace_sources() {
    let tree = TempTree::with_entries(&[".git/"]);
    tree.file_with("Cargo.toml", "[workspace]\nresolver = '3'\nmembers = ['crates/app']\n");
    tree.file_with(
        "crates/app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n",
    );
    tree.file_with("crates/app/src/main.rs", "fn main() {}\n");
    tree.file_with("crates/sentinel.txt", "source-tree-sentinel");

    let member_dir = tree.join("crates/app");

    // Verify what Cargo itself resolves for CARGO_TARGET_DIR=crates from the member directory.
    let metadata = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(&member_dir)
        .env("CARGO_TARGET_DIR", "crates")
        .output()
        .expect("cargo metadata should run");
    assert!(
        metadata.status.success(),
        "{}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let metadata_json: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
    let cargo_target = PathBuf::from(metadata_json["target_directory"].as_str().unwrap());
    assert_eq!(
        dunce::canonicalize(cargo_target.parent().unwrap()).unwrap(),
        dunce::canonicalize(&member_dir).unwrap()
    );
    assert_eq!(cargo_target.file_name().unwrap(), "crates");

    // When the member-relative target directory does not exist yet, preview must not select workspace `crates/`.
    let preview_missing = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["--color", "never", "clean", "-d", "-p", "-a", "0"])
        .current_dir(&member_dir)
        .env("CLI_TOOLS_CONFIG", "")
        .env("CARGO_TARGET_DIR", "crates")
        .output()
        .expect("xtask clean preview should run");
    let preview_missing_text = stdout(&preview_missing);
    assert!(preview_missing.status.success(), "{preview_missing_text}");
    assert!(
        preview_missing_text.contains("No cleanable caches found."),
        "workspace source directory must not be listed as cleanable:\n{preview_missing_text}"
    );

    // When the member-relative target exists, preview lists it and force-cleaning deletes only it.
    tree.file_with("crates/app/crates/debug/app", vec![b'x'; 1024]);
    tree.file("crates/app/crates/CACHEDIR.TAG");
    let preview_existing = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["--color", "never", "clean", "-d", "-p", "-a", "0"])
        .current_dir(&member_dir)
        .env("CLI_TOOLS_CONFIG", "")
        .env("CARGO_TARGET_DIR", "crates")
        .output()
        .expect("xtask clean preview should run");
    let preview_existing_text = stdout(&preview_existing);
    assert!(preview_existing.status.success(), "{preview_existing_text}");
    assert!(
        preview_existing_text.contains("crates/app/crates") || preview_existing_text.contains(r"crates\app\crates"),
        "expected member-relative target directory in preview:\n{preview_existing_text}"
    );
    let cleaned = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["--color", "never", "clean", "-f", "-p", "-a", "0"])
        .current_dir(&member_dir)
        .env("CLI_TOOLS_CONFIG", "")
        .env("CARGO_TARGET_DIR", "crates")
        .output()
        .expect("xtask clean should run");
    let cleaned_text = stdout(&cleaned);
    assert!(
        cleaned.status.success(),
        "{cleaned_text}\n{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(!tree.join("crates/app/crates").exists());
    assert_eq!(tree.read("crates/sentinel.txt"), "source-tree-sentinel");
    assert!(tree.join("crates/app/src/main.rs").exists());
}
