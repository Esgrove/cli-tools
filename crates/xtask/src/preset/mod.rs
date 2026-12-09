//! Built-in task presets that work in a project without writing their tasks into its task file.
//!
//! The Rust preset, defined in code in `rust.rs`, adds the `check`, `bump`, and `update` groups, their flags,
//! and their builtins to every project with a `Cargo.toml` next to its task file.
//! A Rust workspace without a task file runs the preset alone.
//! The project task file takes precedence: its flags, groups, and tasks replace preset ones with the same name,
//! and preset tasks that no group or task refers to any more are left out.

mod cargo_metadata;
mod clean;
mod rust;
mod rust_actions;
mod version_bump;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::builtin::Builtin;
use crate::config::{TaskConfig, TaskFile, TaskFileLocation};
use crate::process::{CommandSpec, run_capture};

/// Manifest file that marks the root of a Rust project.
const CARGO_MANIFEST: &str = "Cargo.toml";

/// The tasks of a run, from the project task file, the presets, or both.
pub struct ProjectTasks {
    /// The project task file, when one was found.
    pub location: Option<TaskFileLocation>,
    /// Directory the tasks run in, the task file directory or the Rust workspace root.
    pub root: PathBuf,
    /// The project task file with the presets merged in.
    pub task_file: TaskFile,
    /// Builtins of the merged presets.
    pub builtins: BTreeMap<String, Arc<dyn Builtin>>,
}

/// Merge the presets that apply to the project into its task file.
///
/// Without a task file, the Rust workspace containing `current_dir` runs the Rust preset alone.
/// Returns `None` when there is neither a task file nor a Rust workspace.
#[must_use]
pub fn apply_presets(
    location: Option<TaskFileLocation>,
    task_file: Option<TaskFile>,
    current_dir: &Path,
) -> Option<ProjectTasks> {
    if let (Some(location), Some(task_file)) = (location, task_file) {
        let root = location.root.clone();
        let uses_rust_preset = task_file.rust_preset.enabled && root.join(CARGO_MANIFEST).is_file();
        let uses_clean_preset = task_file.clean.enabled;
        let rust_config = task_file.rust_preset.clone();
        let clean_config = task_file.clean.clone();

        let mut merged = task_file;
        let mut builtins = BTreeMap::new();
        if uses_rust_preset {
            builtins.extend(rust::builtins(&rust_config));
            merged = merge(merged, rust::task_file());
        }
        if uses_clean_preset {
            builtins.extend(clean::builtins(&clean_config));
            merged = merge(merged, clean::task_file());
        }
        return Some(ProjectTasks {
            location: Some(location),
            root,
            task_file: merged,
            builtins,
        });
    }
    let root = find_cargo_workspace_root(current_dir)?;
    let mut task_file = rust::task_file();
    let mut builtins = rust::builtins(&task_file.rust_preset);
    builtins.extend(clean::builtins(&task_file.clean));
    task_file = merge(task_file, clean::task_file());
    Some(ProjectTasks {
        location: None,
        root,
        task_file,
        builtins,
    })
}

/// Whether `name` is a builtin that a preset provides, as opposed to one a project runner registers.
#[must_use]
pub fn is_preset_builtin(name: &str) -> bool {
    rust::BUILTIN_NAMES.contains(&name) || clean::BUILTIN_NAMES.contains(&name)
}

/// Root directory of the Cargo workspace that contains `directory`, from `cargo locate-project`.
///
/// Like the task file search, a workspace outside the git repository that contains `directory` is not used.
/// Returns `None` when `directory` is not inside a Cargo project or cargo is not installed.
fn find_cargo_workspace_root(directory: &Path) -> Option<PathBuf> {
    let spec =
        CommandSpec::new("cargo", directory).args(["locate-project", "--workspace", "--message-format", "plain"]);
    let output = run_capture(&spec).ok().filter(|output| output.success)?;
    let root = PathBuf::from(output.stdout.trim()).parent()?.to_path_buf();
    let repository_root = directory.ancestors().find(|ancestor| ancestor.join(".git").exists());
    match repository_root {
        Some(repository_root) if !root.starts_with(repository_root) => None,
        _ => Some(root),
    }
}

/// Merge `preset` into `project`, giving the project precedence on every name both use.
///
/// A preset flag whose short option a project flag already uses keeps only its long option.
/// A preset group is left out when the project has a group or task with its name,
/// or when it lists a preset task left out for having the name of a project group.
/// A project task replaces the preset task with the same ID, also in the preset groups.
/// Preset tasks that no remaining group, project task, or kept preset task refers to are left out,
/// so they never join a run as ungrouped tasks.
/// A kept preset task drops the flags it reads that were left out for clashing with a project condition.
/// The project settings are kept, except that a project without tasks of its own
/// and without `default_group` takes the preset default group, so a plain run still runs something.
fn merge(mut project: TaskFile, preset: TaskFile) -> TaskFile {
    if project.tasks.is_empty() && project.settings.default_group.is_none() {
        project
            .settings
            .default_group
            .clone_from(&preset.settings.default_group);
    }
    let project_task_ids: BTreeSet<String> = project.tasks.iter().map(|task| task.id.clone()).collect();
    let project_group_names: BTreeSet<String> = project.groups.keys().cloned().collect();
    let project_shorts: BTreeSet<char> = project.flags.values().filter_map(|flag| flag.short).collect();

    for (name, mut flag) in preset.flags {
        if project.flags.contains_key(&name) || project.conditions.contains_key(&name) {
            continue;
        }
        if flag.short.is_some_and(|short| project_shorts.contains(&short)) {
            flag.short = None;
        }
        project.flags.insert(name, flag);
    }
    for (name, condition) in preset.conditions {
        if !project.flags.contains_key(&name) {
            project.conditions.entry(name).or_insert(condition);
        }
    }
    for (name, scope) in preset.scopes {
        project.scopes.entry(name).or_insert(scope);
    }
    for (name, profile) in preset.env_profiles {
        project.env_profiles.entry(name).or_insert(profile);
    }

    let preset_tasks: Vec<_> = preset
        .tasks
        .into_iter()
        .filter(|task| !project_task_ids.contains(&task.id))
        .collect();
    let preset_groups: Vec<_> = preset
        .groups
        .into_iter()
        .filter(|(name, group)| {
            !project_group_names.contains(name)
                && !project_task_ids.contains(name)
                && !group.tasks.iter().any(|id| project_group_names.contains(id))
        })
        .collect();

    let preset_by_id: BTreeMap<&str, _> = preset_tasks
        .iter()
        .filter(|task| !project_group_names.contains(&task.id))
        .map(|task| (task.id.as_str(), task))
        .collect();
    let mut pending: Vec<&str> = preset_groups
        .iter()
        .flat_map(|(_, group)| group.tasks.iter())
        .chain(project.groups.values().flat_map(|group| group.tasks.iter()))
        .chain(
            project
                .tasks
                .iter()
                .flat_map(|task| task.deps.iter().chain(&task.after)),
        )
        .map(String::as_str)
        .collect();
    let mut referenced = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if let Some(task) = preset_by_id.get(id)
            && referenced.insert(id.to_owned())
        {
            pending.extend(task.deps.iter().chain(&task.after).map(String::as_str));
        }
    }

    project.groups.extend(preset_groups);
    let kept_preset_tasks: Vec<TaskConfig> = preset_tasks
        .into_iter()
        .filter(|task| referenced.contains(&task.id))
        .map(|mut task| {
            task.flags.retain(|flag| project.flags.contains_key(flag));
            task
        })
        .collect();
    project.tasks.extend(kept_preset_tasks);
    project.assign_task_groups();
    project
}

#[cfg(test)]
mod test_merge {
    use anyhow::Result;

    use super::*;

    fn merged(project: &str) -> TaskFile {
        merge(TaskFile::from_toml_str(project).unwrap(), rust::task_file())
    }

    fn task_ids(task_file: &TaskFile) -> Vec<&str> {
        task_file.tasks.iter().map(|task| task.id.as_str()).collect()
    }

    fn validate(task_file: &TaskFile) -> Result<()> {
        let builtins = rust::BUILTIN_NAMES.iter().map(|&name| name.to_owned()).collect();
        task_file.validate(&builtins)
    }

    #[test]
    fn preset_alone_is_valid_and_defaults_to_the_check_group() {
        let preset = rust::task_file();
        validate(&preset).unwrap();
        assert_eq!(preset.settings.default_group.as_deref(), Some("check"));
        assert_eq!(
            preset.known_groups().into_iter().collect::<Vec<_>>(),
            ["bump", "check", "update"]
        );
    }

    #[test]
    fn adds_preset_groups_flags_and_tasks_after_the_project_tasks() {
        let task_file = merged(
            r#"
            [tasks.lint]
            label = "Lint"
            command = ["true"]
            "#,
        );
        validate(&task_file).unwrap();
        assert_eq!(task_ids(&task_file)[0], "lint");
        assert!(task_ids(&task_file).contains(&"rust-test"));
        assert!(task_file.flags.contains_key("commit"));
        assert!(task_file.groups.contains_key("bump"));
        assert!(task_file.settings.default_group.is_none());
        let lint = &task_file.tasks[0];
        assert!(lint.groups.is_empty(), "project tasks stay ungrouped");
    }

    #[test]
    fn project_without_tasks_takes_the_preset_default_group() {
        let task_file = merged("[rust_preset]\ncommit_message = \"Release {version}\"\n");
        validate(&task_file).unwrap();
        assert_eq!(task_file.settings.default_group.as_deref(), Some("check"));

        let with_default = merged(
            r#"
            [settings]
            default_group = "bump"
            "#,
        );
        assert_eq!(with_default.settings.default_group.as_deref(), Some("bump"));
    }

    #[test]
    fn project_group_replaces_preset_group_and_drops_its_unreferenced_tasks() {
        let task_file = merged(
            r#"
            [groups.bump]
            tasks = ["bump-version"]

            [tasks.bump-version]
            label = "Bump"
            command = ["true"]
            "#,
        );
        validate(&task_file).unwrap();
        assert_eq!(task_file.groups["bump"].tasks, ["bump-version"]);
        let ids = task_ids(&task_file);
        assert!(!ids.contains(&"rust-bump-version"));
        assert!(!ids.contains(&"rust-commit-version"));
        assert!(ids.contains(&"rust-fmt"));
    }

    #[test]
    fn project_task_replaces_preset_task_inside_the_preset_group() {
        let task_file = merged(
            r#"
            [tasks.rust-test]
            label = "Project tests"
            command = ["make", "test"]
            "#,
        );
        validate(&task_file).unwrap();
        let tests: Vec<_> = task_file.tasks.iter().filter(|task| task.id == "rust-test").collect();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].label, "Project tests");
        assert_eq!(tests[0].groups, ["check", "update"]);
    }

    #[test]
    fn project_groups_can_use_preset_tasks() {
        let task_file = merged(
            r#"
            [groups.release]
            tasks = ["rust-bump-version", "publish"]

            [groups.bump]
            tasks = ["publish"]

            [tasks.publish]
            label = "Publish"
            deps = ["rust-bump-version"]
            command = ["cargo", "publish"]
            "#,
        );
        validate(&task_file).unwrap();
        let ids = task_ids(&task_file);
        assert!(ids.contains(&"rust-bump-version"));
        assert!(
            ids.contains(&"rust-cargo-files-clean"),
            "kept through the after ordering"
        );
        assert!(!ids.contains(&"rust-commit-version"));
    }

    #[test]
    fn project_flags_win_and_clashing_short_options_are_dropped() {
        let task_file = merged(
            r#"
            [flags.coverage]
            short = "c"

            [flags.major]
            help = "Project major"
            "#,
        );
        validate(&task_file).unwrap();
        assert_eq!(task_file.flags["coverage"].short, Some('c'));
        assert_eq!(task_file.flags["commit"].short, None);
        assert_eq!(task_file.flags["major"].help, "Project major");
        assert_eq!(task_file.flags["major"].short, None);
    }

    #[test]
    fn preset_task_drops_flags_left_out_for_a_project_condition() {
        let task_file = merged(
            r#"
            [conditions]
            major = "macos"
            "#,
        );
        validate(&task_file).unwrap();
        let bump = task_file
            .tasks
            .iter()
            .find(|task| task.id == "rust-bump-version")
            .unwrap();
        assert_eq!(bump.flags, ["minor", "patch"]);
    }

    #[test]
    fn preset_group_named_like_a_project_task_is_left_out() {
        let task_file = merged(
            r#"
            [tasks.check]
            label = "Project check"
            command = ["true"]
            "#,
        );
        validate(&task_file).unwrap();
        assert!(!task_file.groups.contains_key("check"));
        let fmt = task_file.tasks.iter().find(|task| task.id == "rust-fmt").unwrap();
        assert_eq!(fmt.groups, ["update"], "the check tasks stay only for the update group");
        assert!(task_file.groups.contains_key("bump"));
    }

    #[test]
    fn preset_task_named_like_a_project_group_is_left_out_with_its_group() {
        let task_file = merged(
            r#"
            [groups.rust-test]
            tasks = ["unit"]

            [tasks.unit]
            label = "Unit"
            command = ["true"]
            "#,
        );
        validate(&task_file).unwrap();
        assert!(!task_file.groups.contains_key("check"));
        assert!(!task_ids(&task_file).contains(&"rust-test"));
    }
}

#[cfg(test)]
mod test_apply_presets {
    use super::*;

    fn location(root: &Path) -> TaskFileLocation {
        TaskFileLocation {
            path: root.join("xtask.toml"),
            root: root.to_path_buf(),
        }
    }

    #[test]
    fn merges_the_rust_preset_next_to_a_cargo_manifest() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(CARGO_MANIFEST), "").unwrap();
        let project = apply_presets(Some(location(temp.path())), Some(TaskFile::default()), temp.path()).unwrap();
        assert!(project.task_file.groups.contains_key("check"));
        assert!(project.builtins.contains_key("rust-test"));
        assert!(project.location.is_some());
    }

    #[test]
    fn merges_only_the_clean_preset_without_a_cargo_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let project = apply_presets(Some(location(temp.path())), Some(TaskFile::default()), temp.path()).unwrap();
        assert_eq!(
            project.task_file.known_groups().into_iter().collect::<Vec<_>>(),
            ["cache-check", "cache-clean"]
        );
        assert!(project.builtins.contains_key("cache-check"));
        assert!(project.builtins.contains_key("cache-clean"));
        assert!(!project.builtins.contains_key("rust-test"));
    }

    #[test]
    fn task_file_can_turn_the_rust_and_clean_presets_off() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(CARGO_MANIFEST), "").unwrap();
        let task_file = TaskFile::from_toml_str("[rust_preset]\nenabled = false\n[clean]\nenabled = false\n").unwrap();
        let project = apply_presets(Some(location(temp.path())), Some(task_file), temp.path()).unwrap();
        assert!(project.task_file.groups.is_empty());
        assert!(project.builtins.is_empty());
    }

    #[test]
    fn runs_the_preset_alone_in_a_cargo_workspace_without_a_task_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        std::fs::write(
            root.join(CARGO_MANIFEST),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

        let project = apply_presets(None, None, &root.join("src/nested")).unwrap();
        assert_eq!(project.root, root);
        assert!(project.location.is_none());
        assert_eq!(project.task_file.settings.default_group.as_deref(), Some("check"));
    }

    #[test]
    fn ignores_a_cargo_workspace_above_the_git_repository() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        std::fs::write(
            root.join(CARGO_MANIFEST),
            "[workspace]\nmembers = []\nresolver = \"3\"\n",
        )
        .unwrap();
        let repository = root.join("repository");
        std::fs::create_dir_all(repository.join(".git")).unwrap();
        assert!(apply_presets(None, None, &repository).is_none());
    }

    #[test]
    fn finds_nothing_outside_a_cargo_workspace_without_a_task_file() {
        let temp = tempfile::tempdir().unwrap();
        assert!(apply_presets(None, None, temp.path()).is_none());
    }
}
