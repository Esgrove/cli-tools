//! The Rust preset: the `check`, `bump`, and `update` task groups, their flags, their tasks, and the builtins they run.
//!
//! Every task of the preset is a builtin implemented in [`super::rust_actions`],
//! registered under the task ID, so a project runner can replace one by registering a builtin of the same name.
//! The `check` tasks run one after another like a chain of `&&` commands,
//! the `bump` tasks bump the version and optionally commit it,
//! and the `update` tasks upgrade the dependencies, run the `check` chain, and optionally commit the result.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use crate::builtin::Builtin;
use crate::config::{FlagConfig, GroupConfig, RustPresetConfig, Settings, TaskConfig, TaskFile, default_priority};
use crate::scheduler::TaskContext;

use super::rust_actions::{
    DEFAULT_COMMIT_MESSAGE, DEFAULT_UPDATE_COMMIT_MESSAGE, bump_version, check_cargo_files_clean, commit_cargo_files,
    run_cargo_steps, run_tests, upgrade_dependencies,
};

/// Group that formats, applies clippy fixes, builds, and tests, and the default group without a task file.
const CHECK_GROUP: &str = "check";

/// Group that bumps the version and optionally commits it.
const BUMP_GROUP: &str = "bump";

/// Group that upgrades the dependencies, runs the checks and tests, and optionally commits the result.
const UPDATE_GROUP: &str = "update";

/// Task formatting the workspace.
const FMT_TASK: &str = "rust-fmt";

/// Task applying clippy fixes and formatting the result.
const CLIPPY_FIX_TASK: &str = "rust-clippy-fix";

/// Task building the workspace.
const BUILD_TASK: &str = "rust-build";

/// Task running the workspace tests.
const TEST_TASK: &str = "rust-test";

/// Task failing when a `Cargo.toml` or `Cargo.lock` file has uncommitted changes.
const CLEAN_TASK: &str = "rust-cargo-files-clean";

/// Task bumping the version and updating the lock file.
const BUMP_TASK: &str = "rust-bump-version";

/// Task committing the `Cargo.toml` and `Cargo.lock` changes.
const COMMIT_TASK: &str = "rust-commit-version";

/// Task upgrading the dependency requirements including incompatible versions.
const UPGRADE_TASK: &str = "rust-cargo-upgrade";

/// Task updating the lock file.
const UPDATE_TASK: &str = "rust-cargo-update";

/// Task committing the dependency updates.
const COMMIT_DEPENDENCIES_TASK: &str = "rust-commit-dependencies";

/// Every task of the preset, each run by the builtin of the same name.
pub(super) const BUILTIN_NAMES: &[&str] = &[
    FMT_TASK,
    CLIPPY_FIX_TASK,
    BUILD_TASK,
    TEST_TASK,
    CLEAN_TASK,
    BUMP_TASK,
    COMMIT_TASK,
    UPGRADE_TASK,
    UPDATE_TASK,
    COMMIT_DEPENDENCIES_TASK,
];

/// Flag committing the version bump or the dependency updates.
const COMMIT_FLAG: &str = "commit";

/// Lock shared with the cargo tasks of a project, since they all use the same target directory.
const CARGO_TARGET_LOCK: &str = "cargo-target";

/// Cargo arguments of the formatting step.
const FMT_STEPS: &[&[&str]] = &[&["fmt", "--all"]];

/// Cargo arguments of the clippy fix step, formatting again since clippy fixes can leave code rustfmt would change.
const CLIPPY_FIX_STEPS: &[&[&str]] = &[
    &[
        "clippy",
        "--workspace",
        "--all-targets",
        "--no-deps",
        "--fix",
        "--allow-dirty",
        "--allow-no-vcs",
    ],
    &["fmt", "--all"],
];

/// Cargo arguments of the build step.
const BUILD_STEPS: &[&[&str]] = &[&["build", "--workspace"]];

/// Cargo arguments of the lock file update.
const UPDATE_STEPS: &[&[&str]] = &[&["update"]];

/// The bump and commit flags.
const FLAGS: &[PresetFlag] = &[
    PresetFlag {
        name: "major",
        short: 'm',
        help: "Bump the major version in the bump group",
    },
    PresetFlag {
        name: "minor",
        short: 'n',
        help: "Bump the minor version in the bump group",
    },
    PresetFlag {
        name: "patch",
        short: 'p',
        help: "Bump the patch version in the bump group, the default",
    },
    PresetFlag {
        name: COMMIT_FLAG,
        short: 'c',
        help: "Commit the Cargo.toml and Cargo.lock changes of the bump and update groups once every step passes",
    },
];

/// One preset flag.
struct PresetFlag {
    /// Long option name.
    name: &'static str,
    /// Short option.
    short: char,
    /// Help text shown in `--help`.
    help: &'static str,
}

/// The preset task file, with the `check` group as the default group.
pub(super) fn task_file() -> TaskFile {
    let mut task_file = TaskFile {
        settings: Settings {
            default_group: Some(CHECK_GROUP.to_owned()),
            ..Settings::default()
        },
        flags: flags(),
        groups: groups(),
        tasks: tasks(),
        ..TaskFile::default()
    };
    task_file.assign_task_groups();
    task_file
}

/// The builtins running the preset tasks, configured by the `[rust_preset]` table.
pub(super) fn builtins(config: &RustPresetConfig) -> BTreeMap<String, Arc<dyn Builtin>> {
    let commit_message = config
        .commit_message
        .clone()
        .unwrap_or_else(|| DEFAULT_COMMIT_MESSAGE.to_owned());
    let update_commit_message = config
        .update_commit_message
        .clone()
        .unwrap_or_else(|| DEFAULT_UPDATE_COMMIT_MESSAGE.to_owned());
    let mut builtins: BTreeMap<String, Arc<dyn Builtin>> = BTreeMap::new();
    builtins.insert(FMT_TASK.to_owned(), cargo_steps(FMT_STEPS));
    builtins.insert(CLIPPY_FIX_TASK.to_owned(), cargo_steps(CLIPPY_FIX_STEPS));
    builtins.insert(BUILD_TASK.to_owned(), cargo_steps(BUILD_STEPS));
    builtins.insert(TEST_TASK.to_owned(), Arc::new(run_tests));
    builtins.insert(CLEAN_TASK.to_owned(), Arc::new(check_cargo_files_clean));
    builtins.insert(BUMP_TASK.to_owned(), Arc::new(bump_version));
    builtins.insert(
        COMMIT_TASK.to_owned(),
        Arc::new(move |context: &TaskContext, log_path: &Path| commit_cargo_files(context, log_path, &commit_message)),
    );
    builtins.insert(UPGRADE_TASK.to_owned(), Arc::new(upgrade_dependencies));
    builtins.insert(UPDATE_TASK.to_owned(), cargo_steps(UPDATE_STEPS));
    builtins.insert(
        COMMIT_DEPENDENCIES_TASK.to_owned(),
        Arc::new(move |context: &TaskContext, log_path: &Path| {
            commit_cargo_files(context, log_path, &update_commit_message)
        }),
    );
    builtins
}

/// The bump and commit flags.
fn flags() -> BTreeMap<String, FlagConfig> {
    FLAGS
        .iter()
        .map(|flag| {
            let config = FlagConfig {
                short: Some(flag.short),
                help: flag.help.to_owned(),
                ..FlagConfig::default()
            };
            (flag.name.to_owned(), config)
        })
        .collect()
}

/// The `check`, `bump`, and `update` groups, all stopping at the first failure.
fn groups() -> BTreeMap<String, GroupConfig> {
    let group = |help: &str, tasks: &[&str]| GroupConfig {
        help: help.to_owned(),
        fail_fast: true,
        tasks: strings(tasks),
        ..GroupConfig::default()
    };
    BTreeMap::from([
        (
            CHECK_GROUP.to_owned(),
            group(
                "Format, apply clippy fixes, format again, build, and run the tests with nextest when it is installed",
                &[FMT_TASK, CLIPPY_FIX_TASK, BUILD_TASK, TEST_TASK],
            ),
        ),
        (
            BUMP_GROUP.to_owned(),
            group(
                "Bump the version, patch by default, and update the lock file",
                &[CLEAN_TASK, BUMP_TASK, COMMIT_TASK],
            ),
        ),
        (
            UPDATE_GROUP.to_owned(),
            group(
                "Upgrade the dependencies including incompatible versions, update the lock file, \
                 and run the checks and tests",
                &[
                    CLEAN_TASK,
                    UPGRADE_TASK,
                    UPDATE_TASK,
                    FMT_TASK,
                    CLIPPY_FIX_TASK,
                    BUILD_TASK,
                    TEST_TASK,
                    COMMIT_DEPENDENCIES_TASK,
                ],
            ),
        ),
    ])
}

/// The preset tasks in run order.
fn tasks() -> Vec<TaskConfig> {
    let locked = |task: TaskConfig| TaskConfig {
        locks: strings(&[CARGO_TARGET_LOCK]),
        ..task
    };
    vec![
        // In the update group the checks start once the dependencies are updated.
        locked(TaskConfig {
            after: strings(&[UPDATE_TASK]),
            ..task(FMT_TASK, "Format", &steps_summary(FMT_STEPS))
        }),
        locked(TaskConfig {
            deps: strings(&[FMT_TASK]),
            ..task(CLIPPY_FIX_TASK, "Apply clippy fixes", &steps_summary(CLIPPY_FIX_STEPS))
        }),
        locked(TaskConfig {
            deps: strings(&[CLIPPY_FIX_TASK]),
            ..task(BUILD_TASK, "Build", &steps_summary(BUILD_STEPS))
        }),
        locked(TaskConfig {
            deps: strings(&[BUILD_TASK]),
            ..task(
                TEST_TASK,
                "Tests",
                "cargo nextest run --workspace and cargo test --workspace --doc, \
                 or cargo test --workspace without cargo-nextest",
            )
        }),
        // Changing manifests with uncommitted changes would put those changes in the commit.
        TaskConfig {
            when: Some(COMMIT_FLAG.to_owned()),
            priority: 1,
            ..task(
                CLEAN_TASK,
                "No uncommitted Cargo.toml or Cargo.lock changes",
                "git status --porcelain -- **/Cargo.toml **/Cargo.lock",
            )
        },
        locked(TaskConfig {
            after: strings(&[CLEAN_TASK]),
            flags: FLAGS
                .iter()
                .map(|flag| flag.name)
                .filter(|name| *name != COMMIT_FLAG)
                .map(ToOwned::to_owned)
                .collect(),
            ..task(
                BUMP_TASK,
                "Bump the version and update the lock file",
                "Bump the versions in Cargo.toml files and cargo update --workspace",
            )
        }),
        TaskConfig {
            when: Some(COMMIT_FLAG.to_owned()),
            deps: strings(&[BUMP_TASK]),
            ..task(
                COMMIT_TASK,
                "Commit the version bump",
                "git commit -- **/Cargo.toml **/Cargo.lock",
            )
        },
        locked(TaskConfig {
            after: strings(&[CLEAN_TASK]),
            ..task(
                UPGRADE_TASK,
                "Upgrade the dependencies including incompatible versions",
                "cargo upgrade --incompatible, skipped without cargo-upgrade",
            )
        }),
        // Ordering instead of a prerequisite, so the lock file update still runs when the upgrade is skipped.
        locked(TaskConfig {
            after: strings(&[UPGRADE_TASK]),
            ..task(UPDATE_TASK, "Update the lock file", &steps_summary(UPDATE_STEPS))
        }),
        TaskConfig {
            when: Some(COMMIT_FLAG.to_owned()),
            deps: strings(&[UPDATE_TASK]),
            after: strings(&[TEST_TASK]),
            ..task(
                COMMIT_DEPENDENCIES_TASK,
                "Commit the dependency updates",
                "git commit -- **/Cargo.toml **/Cargo.lock",
            )
        },
    ]
}

/// A task run by the builtin named like the task, with the default settings.
fn task(id: &str, label: &str, dry_run_summary: &str) -> TaskConfig {
    TaskConfig {
        id: id.to_owned(),
        label: label.to_owned(),
        priority: default_priority(),
        deps: Vec::new(),
        after: Vec::new(),
        locks: Vec::new(),
        scopes: Vec::new(),
        groups: Vec::new(),
        when: None,
        platforms: Vec::new(),
        flags: Vec::new(),
        require_commands: Vec::new(),
        skip_if_missing: None,
        optional: false,
        env_profile: None,
        env: BTreeMap::new(),
        notes: Vec::new(),
        builtin: Some(id.to_owned()),
        command: None,
        commands: Vec::new(),
        dry_run_summary: Some(dry_run_summary.to_owned()),
    }
}

/// A builtin running the given cargo argument lists in turn.
fn cargo_steps(steps: &'static [&'static [&'static str]]) -> Arc<dyn Builtin> {
    Arc::new(move |context: &TaskContext, log_path: &Path| run_cargo_steps(context, log_path, steps))
}

/// The cargo commands of `steps` joined with `&&`, for the dry run output.
fn steps_summary(steps: &[&[&str]]) -> String {
    steps
        .iter()
        .map(|arguments| format!("cargo {}", arguments.join(" ")))
        .collect::<Vec<_>>()
        .join(" && ")
}

/// Owned copies of `values`.
fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|&value| value.to_owned()).collect()
}

#[cfg(test)]
mod test_rust_preset {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn task_file_is_valid_with_its_builtins() {
        let builtins: BTreeSet<String> = builtins(&RustPresetConfig::default()).into_keys().collect();
        task_file().validate(&builtins).unwrap();
    }

    #[test]
    fn every_task_has_a_builtin_of_the_same_name() {
        let builtins = builtins(&RustPresetConfig::default());
        let task_file = task_file();
        let task_ids: Vec<&str> = task_file.tasks.iter().map(|task| task.id.as_str()).collect();
        assert_eq!(task_ids, BUILTIN_NAMES);
        for id in task_ids {
            assert!(builtins.contains_key(id), "missing builtin for {id}");
        }
        assert_eq!(builtins.len(), BUILTIN_NAMES.len());
    }

    #[test]
    fn tasks_know_their_groups() {
        let task_file = task_file();
        let groups_of = |id: &str| {
            let task = task_file.tasks.iter().find(|task| task.id == id).unwrap();
            task.groups.iter().map(String::as_str).collect::<BTreeSet<&str>>()
        };
        let check_and_update = BTreeSet::from([CHECK_GROUP, UPDATE_GROUP]);
        for id in [FMT_TASK, CLIPPY_FIX_TASK, BUILD_TASK, TEST_TASK] {
            assert_eq!(groups_of(id), check_and_update, "{id}");
        }
        assert_eq!(groups_of(CLEAN_TASK), BTreeSet::from([BUMP_GROUP, UPDATE_GROUP]));
        for id in [BUMP_TASK, COMMIT_TASK] {
            assert_eq!(groups_of(id), BTreeSet::from([BUMP_GROUP]), "{id}");
        }
        for id in [UPGRADE_TASK, UPDATE_TASK, COMMIT_DEPENDENCIES_TASK] {
            assert_eq!(groups_of(id), BTreeSet::from([UPDATE_GROUP]), "{id}");
        }
        assert_eq!(task_file.settings.default_group.as_deref(), Some(CHECK_GROUP));
    }

    #[test]
    fn update_runs_the_lock_file_update_even_when_the_upgrade_is_skipped() {
        let task_file = task_file();
        let find = |id: &str| task_file.tasks.iter().find(|task| task.id == id).unwrap();
        let update = find(UPDATE_TASK);
        assert!(update.deps.is_empty(), "a skipped upgrade must not block the update");
        assert_eq!(update.after, [UPGRADE_TASK]);
        assert_eq!(find(FMT_TASK).after, [UPDATE_TASK]);
        let commit = find(COMMIT_DEPENDENCIES_TASK);
        assert_eq!(commit.when.as_deref(), Some(COMMIT_FLAG));
        assert_eq!(commit.deps, [UPDATE_TASK]);
        assert_eq!(commit.after, [TEST_TASK]);
        assert_eq!(
            task_file.groups[UPDATE_GROUP].tasks.last().map(String::as_str),
            Some(COMMIT_DEPENDENCIES_TASK)
        );
    }

    #[test]
    fn bump_task_declares_the_flags_its_builtin_reads() {
        let task_file = task_file();
        let bump = task_file.tasks.iter().find(|task| task.id == BUMP_TASK).unwrap();
        assert_eq!(bump.flags, ["major", "minor", "patch"]);
    }

    #[test]
    fn summarizes_cargo_steps() {
        assert_eq!(
            steps_summary(CLIPPY_FIX_STEPS),
            "cargo clippy --workspace --all-targets --no-deps --fix --allow-dirty --allow-no-vcs && cargo fmt --all"
        );
    }
}
