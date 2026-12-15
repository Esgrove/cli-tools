//! Printing the resolved tasks for `xtask list`.
//!
//! Grouped tasks are listed in the order the scheduler prefers them,
//! lowest priority number first among the tasks whose prerequisites and `after` tasks come earlier,
//! with the task file order breaking ties.
//! Ungrouped tasks are listed alphabetically by task ID.
//! By default each task shows its ID and label,
//! and `--verbose` adds its conditions, prerequisites, ordering, and locks.
//! Tasks that the flags or the platform turn off through their conditions are listed in place,
//! dimmed when ANSI colors are active and marked `(off)` when colors are disabled.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, Write};

use crate::config::TaskConfig;
use crate::scheduler::TaskSpec;
use crate::ui::{StylePalette, task_count};

/// The resolved tasks of one listed selection.
pub struct TaskListSection {
    /// Selection title shown in the section header.
    pub title: String,
    /// Whether the section lists the default group, marked with "default" in the header.
    pub is_default: bool,
    /// Order in which the section's tasks are listed.
    pub order: TaskListOrder,
    /// Selected tasks with their prerequisites, and the tasks the selection takes but their conditions turn off.
    pub tasks: Vec<ListedTask>,
    /// The condition from `when` and `platforms` of the listed tasks that have one, keyed by task ID.
    pub conditions: BTreeMap<String, String>,
}

/// One task line of a listed section.
pub struct ListedTask {
    /// Task ID.
    pub id: String,
    /// Human readable label.
    pub label: String,
    /// Scheduling priority, lower runs first.
    pub priority: u32,
    /// Prerequisite task IDs.
    pub deps: Vec<String>,
    /// Task IDs that run first when both are selected.
    pub after: Vec<String>,
    /// Locks the task holds while it runs.
    pub locks: Vec<String>,
    /// Whether the task runs with the current flags, false when its condition turns it off.
    pub enabled: bool,
}

/// Order in which the tasks of a listed section are printed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TaskListOrder {
    /// Scheduler preference: lowest priority first after prerequisites and `after` tasks.
    #[default]
    Priority,
    /// Alphabetical by task ID.
    Alphabetical,
}

impl ListedTask {
    /// An enabled task from its planned scheduler spec.
    #[must_use]
    pub fn from_spec(task: &TaskSpec) -> Self {
        Self {
            id: task.id.clone(),
            label: task.label.clone(),
            priority: task.priority,
            deps: task.deps.clone(),
            after: task.after.clone(),
            locks: task.resources.clone(),
            enabled: true,
        }
    }

    /// A task that its condition turns off, from its task file entry.
    #[must_use]
    pub fn disabled_from_config(task: &TaskConfig) -> Self {
        Self {
            id: task.id.clone(),
            label: task.label.clone(),
            priority: task.priority,
            deps: task.deps.clone(),
            after: task.after.clone(),
            locks: task.locks.clone(),
            enabled: false,
        }
    }
}

/// Print each section separated by blank lines.
pub fn print_task_lists(sections: Vec<TaskListSection>, palette: &StylePalette, verbose: bool) {
    let mut stdout = io::stdout().lock();
    if sections.is_empty() {
        let _ = writeln!(stdout, "No tasks for the current flags and scope.");
        return;
    }
    for (index, section) in sections.into_iter().enumerate() {
        if index > 0 {
            let _ = writeln!(stdout);
        }
        let _ = write!(stdout, "{}", render_section(section, palette, verbose));
    }
}

/// Order the tasks so that every task comes after its prerequisites and `after` tasks,
/// picking the lowest priority number among the ready tasks and the earliest task on ties.
///
/// Prerequisites and `after` tasks missing from the list do not hold a task back.
/// The graph is validated before listing,
/// so a cycle cannot occur, but one would only fall back to the remaining tasks in their current order.
pub fn in_priority_order(mut pending: Vec<ListedTask>) -> Vec<ListedTask> {
    let listed: BTreeSet<String> = pending.iter().map(|task| task.id.clone()).collect();
    let mut ordered = Vec::with_capacity(pending.len());
    let mut placed: BTreeSet<String> = BTreeSet::new();
    while !pending.is_empty() {
        let next = pending
            .iter()
            .enumerate()
            .filter(|(_, task)| {
                task.deps
                    .iter()
                    .chain(&task.after)
                    .all(|id| placed.contains(id) || !listed.contains(id))
            })
            .min_by_key(|(index, task)| (task.priority, *index))
            .map_or(0, |(index, _)| index);
        let task = pending.remove(next);
        placed.insert(task.id.clone());
        ordered.push(task);
    }
    ordered
}

/// The header line and the task lines of one section, with the disabled tasks dimmed.
fn render_section(section: TaskListSection, palette: &StylePalette, verbose: bool) -> String {
    let tasks = match section.order {
        TaskListOrder::Priority => in_priority_order(section.tasks),
        TaskListOrder::Alphabetical => {
            let mut tasks = section.tasks;
            tasks.sort_by(|left, right| left.id.cmp(&right.id));
            tasks
        }
    };
    let enabled = tasks.iter().filter(|task| task.enabled).count();
    let disabled = tasks.len() - enabled;
    let default_marker = if section.is_default { ", default" } else { "" };
    let off_marker = if disabled > 0 {
        format!(", {disabled} off")
    } else {
        String::new()
    };
    let mut rendered = format!(
        "{} ({}{off_marker}{default_marker}):\n",
        section.title,
        task_count(enabled)
    );
    let width = tasks.iter().map(|task| task.id.len()).max().unwrap_or_default();
    for task in &tasks {
        let condition = section.conditions.get(&task.id).map(String::as_str);
        let line = task_line(task, condition, width, verbose, palette.colors_enabled);
        if task.enabled {
            let _ = writeln!(rendered, "{line}");
        } else {
            let _ = writeln!(rendered, "{}", palette.dim.apply_to(line));
        }
    }
    rendered
}

/// One indented list line with the task ID padded to `width` and its label.
///
/// When `verbose` is true, appends parenthetical metadata for conditions, prerequisites, ordering, and locks.
/// Disabled tasks append `(off)` only when ANSI colors are disabled (`!colors_enabled`).
fn task_line(task: &ListedTask, condition: Option<&str>, width: usize, verbose: bool, colors_enabled: bool) -> String {
    let mut line = format!("  {:<width$}  {}", task.id, task.label).trim_end().to_owned();
    let show_off_text = !task.enabled && !colors_enabled;
    if verbose {
        let mut details = Vec::new();
        let condition = condition.map(|condition| format!("when {condition}"));
        match (show_off_text, condition) {
            (true, Some(condition)) => details.push(format!("off, {condition}")),
            (true, None) => details.push("off".to_owned()),
            (false, Some(condition)) => details.push(condition),
            (false, None) => {}
        }
        let lists = [("needs", &task.deps), ("after", &task.after), ("locks", &task.locks)];
        for (name, values) in lists {
            if !values.is_empty() {
                details.push(format!("{name} {}", values.join(", ")));
            }
        }
        if !details.is_empty() {
            let _ = write!(line, " ({})", details.join("; "));
        }
    } else if show_off_text {
        line.push_str(" (off)");
    }
    line
}

#[cfg(test)]
mod test_priority_order {
    use super::*;

    fn task(id: &str, priority: u32, deps: &[&str], after: &[&str]) -> ListedTask {
        ListedTask {
            id: id.to_owned(),
            label: id.to_owned(),
            priority,
            deps: deps.iter().map(|dep| (*dep).to_owned()).collect(),
            after: after.iter().map(|id| (*id).to_owned()).collect(),
            locks: Vec::new(),
            enabled: true,
        }
    }

    fn ids(tasks: Vec<ListedTask>) -> Vec<String> {
        in_priority_order(tasks).into_iter().map(|task| task.id).collect()
    }

    #[test]
    fn sorts_by_priority_keeping_file_order_on_ties() {
        let tasks = vec![
            task("fmt", 1, &[], &[]),
            task("clippy", 2, &[], &[]),
            task("tests", 3, &[], &[]),
            task("fuzz", 1, &[], &[]),
        ];
        assert_eq!(ids(tasks), ["fmt", "fuzz", "clippy", "tests"]);
    }

    #[test]
    fn prerequisites_come_first_whatever_their_priority() {
        let tasks = vec![
            task("copy", 1, &["build"], &[]),
            task("build", 5, &[], &[]),
            task("lint", 3, &[], &[]),
        ];
        assert_eq!(ids(tasks), ["lint", "build", "copy"]);
    }

    #[test]
    fn after_tasks_come_first() {
        let tasks = vec![task("fmt", 1, &[], &["update"]), task("update", 5, &[], &[])];
        assert_eq!(ids(tasks), ["update", "fmt"]);
    }

    #[test]
    fn unlisted_prerequisites_do_not_hold_a_task_back() {
        let tasks = vec![
            task("commit", 5, &["bump"], &["missing"]),
            task("bump", 5, &[], &[]),
            task("late", 9, &[], &[]),
        ];
        assert_eq!(ids(tasks), ["bump", "commit", "late"]);
    }

    #[test]
    fn empty_list_stays_empty() {
        assert_eq!(ids(Vec::new()), [] as [std::string::String; 0]);
    }
}

#[cfg(test)]
mod test_section_rendering {
    use super::*;

    fn task(id: &str, label: &str, deps: &[&str], after: &[&str], locks: &[&str]) -> ListedTask {
        let strings = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
        ListedTask {
            id: id.to_owned(),
            label: label.to_owned(),
            priority: 5,
            deps: strings(deps),
            after: strings(after),
            locks: strings(locks),
            enabled: true,
        }
    }

    fn disabled(task: ListedTask) -> ListedTask {
        ListedTask { enabled: false, ..task }
    }

    fn conditions(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(id, condition)| ((*id).to_owned(), (*condition).to_owned()))
            .collect()
    }

    fn plain(section: TaskListSection) -> String {
        render_section(section, &StylePalette::new(false), false)
    }

    fn plain_verbose(section: TaskListSection) -> String {
        render_section(section, &StylePalette::new(false), true)
    }

    #[test]
    fn omits_metadata_suffix_by_default() {
        let section = TaskListSection {
            title: "update".to_owned(),
            is_default: true,
            order: TaskListOrder::Priority,
            tasks: vec![
                task("cargo-upgrade", "Upgrade", &[], &[], &["cargo-target"]),
                task("fmt", "Format", &[], &["cargo-upgrade"], &[]),
                task(
                    "cargo-clippy",
                    "Clippy",
                    &["cargo-upgrade"],
                    &["fmt"],
                    &["cargo-target"],
                ),
            ],
            conditions: conditions(&[("cargo-clippy", "!no-lint")]),
        };
        assert_eq!(
            plain(section),
            "update (3 tasks, default):\n\
             \x20 cargo-upgrade  Upgrade\n\
             \x20 fmt            Format\n\
             \x20 cargo-clippy   Clippy\n"
        );
    }

    #[test]
    fn verbose_shows_the_label_and_only_the_details_a_task_has() {
        let section = TaskListSection {
            title: "update".to_owned(),
            is_default: true,
            order: TaskListOrder::Priority,
            tasks: vec![
                task("cargo-upgrade", "Upgrade", &[], &[], &["cargo-target"]),
                task("fmt", "Format", &[], &["cargo-upgrade"], &[]),
                task(
                    "cargo-clippy",
                    "Clippy",
                    &["cargo-upgrade"],
                    &["fmt"],
                    &["cargo-target"],
                ),
            ],
            conditions: conditions(&[("cargo-clippy", "!no-lint")]),
        };
        assert_eq!(
            plain_verbose(section),
            "update (3 tasks, default):\n\
             \x20 cargo-upgrade  Upgrade (locks cargo-target)\n\
             \x20 fmt            Format (after cargo-upgrade)\n\
             \x20 cargo-clippy   Clippy (when !no-lint; needs cargo-upgrade; after fmt; locks cargo-target)\n"
        );
    }

    #[test]
    fn counts_one_task_in_the_singular() {
        let section = TaskListSection {
            title: "install".to_owned(),
            is_default: false,
            order: TaskListOrder::Priority,
            tasks: vec![task("copy", "Copy", &[], &[], &[])],
            conditions: BTreeMap::new(),
        };
        assert_eq!(plain(section), "install (1 task):\n  copy  Copy\n");
    }

    #[test]
    fn lists_the_tasks_their_conditions_turn_off_in_place() {
        let section = TaskListSection {
            title: "bump".to_owned(),
            is_default: false,
            order: TaskListOrder::Priority,
            tasks: vec![
                disabled(task("clean", "Clean", &[], &[], &[])),
                task("bump", "Bump", &[], &["clean"], &[]),
                disabled(task("commit", "Commit", &["bump"], &[], &[])),
            ],
            conditions: conditions(&[("clean", "commit"), ("commit", "commit")]),
        };
        assert_eq!(
            plain(section),
            "bump (1 task, 2 off):\n\
             \x20 clean   Clean (off)\n\
             \x20 bump    Bump\n\
             \x20 commit  Commit (off)\n"
        );
    }

    #[test]
    fn verbose_lists_disabled_task_metadata_with_off_when_colors_disabled() {
        let section = TaskListSection {
            title: "bump".to_owned(),
            is_default: false,
            order: TaskListOrder::Priority,
            tasks: vec![
                disabled(task("clean", "Clean", &[], &[], &[])),
                task("bump", "Bump", &[], &["clean"], &[]),
                disabled(task("commit", "Commit", &["bump"], &[], &[])),
            ],
            conditions: conditions(&[("clean", "commit"), ("commit", "commit")]),
        };
        assert_eq!(
            plain_verbose(section),
            "bump (1 task, 2 off):\n\
             \x20 clean   Clean (off, when commit)\n\
             \x20 bump    Bump (after clean)\n\
             \x20 commit  Commit (off, when commit; needs bump)\n"
        );
    }

    #[test]
    fn disabled_task_waits_for_its_enabled_prerequisite() {
        let mut commit = disabled(task("commit", "Commit", &["bump"], &[], &[]));
        commit.priority = 1;
        let section = TaskListSection {
            title: "bump".to_owned(),
            is_default: true,
            order: TaskListOrder::Priority,
            tasks: vec![commit, task("bump", "Bump", &[], &[], &[])],
            conditions: BTreeMap::new(),
        };
        assert_eq!(
            plain(section),
            "bump (1 task, 1 off, default):\n\
             \x20 bump    Bump\n\
             \x20 commit  Commit (off)\n"
        );
    }

    #[test]
    fn dims_disabled_tasks_without_off_suffix_when_colors_on() {
        let section = TaskListSection {
            title: "bump".to_owned(),
            is_default: false,
            order: TaskListOrder::Priority,
            tasks: vec![
                task("bump", "Bump", &[], &[], &[]),
                disabled(task("commit", "Commit", &["bump"], &[], &[])),
            ],
            conditions: conditions(&[("commit", "commit")]),
        };
        let rendered = render_section(section, &StylePalette::new(true), false);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[1], "  bump    Bump");
        assert!(lines[2].starts_with("\x1b[2m"), "{:?}", lines[2]);
        assert!(lines[2].contains("commit  Commit"));
        assert!(!lines[2].contains("(off)"), "{:?}", lines[2]);
        assert!(!lines[2].contains("when "), "{:?}", lines[2]);
    }

    #[test]
    fn verbose_dims_disabled_tasks_without_off_word_when_colors_on() {
        let section = TaskListSection {
            title: "bump".to_owned(),
            is_default: false,
            order: TaskListOrder::Priority,
            tasks: vec![
                task("bump", "Bump", &[], &[], &[]),
                disabled(task("commit", "Commit", &["bump"], &[], &[])),
            ],
            conditions: conditions(&[("commit", "commit")]),
        };
        let rendered = render_section(section, &StylePalette::new(true), true);
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(lines[2].starts_with("\x1b[2m"), "{:?}", lines[2]);
        assert!(lines[2].contains("Commit (when commit; needs bump)"), "{:?}", lines[2]);
        assert!(!lines[2].contains("off"), "{:?}", lines[2]);
    }

    #[test]
    fn alphabetical_order_sorts_by_task_id_ignoring_priority() {
        let mut zebra = task("zebra", "Zebra", &[], &[], &[]);
        zebra.priority = 1;
        let mut alpha = task("alpha", "Alpha", &["zebra"], &[], &[]);
        alpha.priority = 9;
        let mut middle = task("middle", "Middle", &[], &[], &[]);
        middle.priority = 5;
        let section = TaskListSection {
            title: "Ungrouped tasks".to_owned(),
            is_default: false,
            order: TaskListOrder::Alphabetical,
            tasks: vec![zebra, middle, alpha],
            conditions: BTreeMap::new(),
        };
        assert_eq!(
            plain(section),
            "Ungrouped tasks (3 tasks):\n\
             \x20 alpha   Alpha\n\
             \x20 middle  Middle\n\
             \x20 zebra   Zebra\n"
        );
    }
}
