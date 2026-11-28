//! Printing the resolved tasks for `xtask list`.
//!
//! Tasks are listed in the order the scheduler prefers them,
//! lowest priority number first among the tasks whose prerequisites and `after` tasks come earlier,
//! with the task file order breaking ties.
//! Each task shows its label and the conditions, prerequisites, ordering, and locks it has,
//! and each section ends with the tasks that the flags or the platform leave out through their conditions.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, Write};

use crate::scheduler::TaskSpec;
use crate::ui::task_count;

/// The resolved tasks of one listed selection.
pub struct TaskListSection {
    /// Selection title shown in the section header.
    pub title: String,
    /// Whether the section lists the default group, marked with "default" in the header.
    pub is_default: bool,
    /// Selected tasks with their prerequisites.
    pub tasks: Vec<TaskSpec>,
    /// The `when` condition of the listed and left out tasks that have one, keyed by task ID.
    pub conditions: BTreeMap<String, String>,
    /// IDs of the tasks the selection takes but their conditions leave out, in task file order.
    pub left_out: Vec<String>,
}

/// Print each section in priority order, separated by blank lines.
pub fn print_task_lists(sections: Vec<TaskListSection>) {
    let mut stdout = io::stdout().lock();
    if sections.is_empty() {
        let _ = writeln!(stdout, "No tasks for the current flags and scope.");
        return;
    }
    for (index, section) in sections.into_iter().enumerate() {
        if index > 0 {
            let _ = writeln!(stdout);
        }
        let _ = write!(stdout, "{}", render_section(section));
    }
}

/// Order the tasks so that every task comes after its prerequisites and `after` tasks,
/// picking the lowest priority number among the ready tasks and the earliest task on ties.
///
/// The graph is validated before listing,
/// so a cycle cannot occur, but one would only fall back to the remaining tasks in their current order.
pub fn in_priority_order(mut pending: Vec<TaskSpec>) -> Vec<TaskSpec> {
    let mut ordered = Vec::with_capacity(pending.len());
    let mut placed: BTreeSet<String> = BTreeSet::new();
    while !pending.is_empty() {
        let next = pending
            .iter()
            .enumerate()
            .filter(|(_, task)| task.deps.iter().chain(&task.after).all(|id| placed.contains(id)))
            .min_by_key(|(index, task)| (task.priority, *index))
            .map_or(0, |(index, _)| index);
        let task = pending.remove(next);
        placed.insert(task.id.clone());
        ordered.push(task);
    }
    ordered
}

/// The header line, the task lines, and the left out tasks of one section.
fn render_section(section: TaskListSection) -> String {
    let tasks = in_priority_order(section.tasks);
    let default_marker = if section.is_default { ", default" } else { "" };
    let mut rendered = format!("{} ({}{default_marker}):\n", section.title, task_count(tasks.len()));
    let width = tasks.iter().map(|task| task.id.len()).max().unwrap_or_default();
    for task in &tasks {
        let condition = section.conditions.get(&task.id).map(String::as_str);
        let _ = writeln!(rendered, "{}", task_line(task, condition, width));
    }
    if !section.left_out.is_empty() {
        let left_out: Vec<String> = section
            .left_out
            .iter()
            .map(|id| {
                section
                    .conditions
                    .get(id)
                    .map_or_else(|| id.clone(), |condition| format!("{id} (when {condition})"))
            })
            .collect();
        let _ = writeln!(rendered, "  Left out by their conditions: {}", left_out.join(", "));
    }
    rendered
}

/// One indented list line with the task ID padded to `width`, the label,
/// and the condition, prerequisites, ordering, and locks the task has.
fn task_line(task: &TaskSpec, condition: Option<&str>, width: usize) -> String {
    let mut details = Vec::new();
    if let Some(condition) = condition {
        details.push(format!("when {condition}"));
    }
    let lists = [
        ("needs", &task.deps),
        ("after", &task.after),
        ("locks", &task.resources),
    ];
    for (name, values) in lists {
        if !values.is_empty() {
            details.push(format!("{name} {}", values.join(", ")));
        }
    }
    let mut line = format!("  {:<width$}  {}", task.id, task.label);
    if !details.is_empty() {
        let _ = write!(line, " ({})", details.join("; "));
    }
    line.trim_end().to_owned()
}

#[cfg(test)]
mod test_priority_order {
    use super::*;
    use crate::scheduler::TaskActionResult;

    fn task(id: &str, priority: u32, deps: &[&str], after: &[&str]) -> TaskSpec {
        TaskSpec {
            id: id.to_owned(),
            label: id.to_owned(),
            priority,
            deps: deps.iter().map(|dep| (*dep).to_owned()).collect(),
            after: after.iter().map(|id| (*id).to_owned()).collect(),
            resources: Vec::new(),
            scopes: Vec::new(),
            groups: Vec::new(),
            dry_run_summary: String::new(),
            action: Box::new(|_, _| Ok(TaskActionResult::Passed)),
        }
    }

    fn ids(tasks: Vec<TaskSpec>) -> Vec<String> {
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
    fn empty_list_stays_empty() {
        assert_eq!(ids(Vec::new()), [] as [std::string::String; 0]);
    }
}

#[cfg(test)]
mod test_section_rendering {
    use super::*;
    use crate::scheduler::TaskActionResult;

    fn task(id: &str, label: &str, deps: &[&str], after: &[&str], locks: &[&str]) -> TaskSpec {
        let strings = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
        TaskSpec {
            id: id.to_owned(),
            label: label.to_owned(),
            priority: 5,
            deps: strings(deps),
            after: strings(after),
            resources: strings(locks),
            scopes: Vec::new(),
            groups: Vec::new(),
            dry_run_summary: String::new(),
            action: Box::new(|_, _| Ok(TaskActionResult::Passed)),
        }
    }

    fn conditions(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(id, condition)| ((*id).to_owned(), (*condition).to_owned()))
            .collect()
    }

    #[test]
    fn shows_the_label_and_only_the_details_a_task_has() {
        let section = TaskListSection {
            title: "update".to_owned(),
            is_default: true,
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
            left_out: Vec::new(),
        };
        assert_eq!(
            render_section(section),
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
            tasks: vec![task("copy", "Copy", &[], &[], &[])],
            conditions: BTreeMap::new(),
            left_out: Vec::new(),
        };
        assert_eq!(render_section(section), "install (1 task):\n  copy  Copy\n");
    }

    #[test]
    fn lists_the_tasks_their_conditions_leave_out() {
        let section = TaskListSection {
            title: "update".to_owned(),
            is_default: false,
            tasks: vec![task("upgrade", "Upgrade", &[], &[], &[])],
            conditions: conditions(&[("commit", "commit"), ("upload", "publish && !ci")]),
            left_out: vec!["commit".to_owned(), "upload".to_owned()],
        };
        assert_eq!(
            render_section(section),
            "update (1 task):\n\
             \x20 upgrade  Upgrade\n\
             \x20 Left out by their conditions: commit (when commit), upload (when publish && !ci)\n"
        );
    }
}
