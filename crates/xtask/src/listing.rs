//! Printing the resolved tasks for `xtask list`.
//!
//! Tasks are listed in the order the scheduler prefers them,
//! lowest priority number first among the tasks whose prerequisites and `after` tasks come earlier,
//! with the task file order breaking ties.

use std::collections::BTreeSet;
use std::io::{self, Write};

use crate::scheduler::TaskSpec;

/// The resolved tasks of one listed selection.
pub struct TaskListSection {
    /// Selection title shown in the section header.
    pub title: String,
    /// Whether the section lists the default group, marked with "[default]" in the header.
    pub is_default: bool,
    /// Selected tasks with their prerequisites.
    pub tasks: Vec<TaskSpec>,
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
        let tasks = in_priority_order(section.tasks);
        let marker = if section.is_default { " [default]" } else { "" };
        let _ = writeln!(stdout, "{} ({}){marker}:", section.title, tasks.len());
        for task in &tasks {
            let _ = writeln!(stdout, "{}", task_line(task));
        }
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

/// The group name with its first letter in upper case, used as a section title.
pub fn group_title(group: &str) -> String {
    let mut characters = group.chars();
    characters
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().chain(characters).collect())
}

/// One indented list line with the task ID, priority, prerequisites, and locks.
fn task_line(task: &TaskSpec) -> String {
    let deps = if task.deps.is_empty() {
        "none".to_owned()
    } else {
        task.deps.join(", ")
    };
    let resources = if task.resources.is_empty() {
        "none".to_owned()
    } else {
        task.resources
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "  {:<28} prio={:<3} deps=[{deps}] locks=[{resources}]",
        task.id, task.priority
    )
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
