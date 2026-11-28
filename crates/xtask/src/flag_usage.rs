//! The project flags that a set of tasks uses.
//!
//! A task uses the flags its `when` condition names, directly or through named `[conditions]`,
//! and the flags it lists in `flags` because its builtin or commands read them while running.
//! A flag whose `implies` turns on a used flag changes the same tasks, so it counts as used too.
//! The group and task help show only these flags,
//! and a run notes the flags given on the command line that none of its tasks use.

use std::collections::BTreeSet;

use crate::condition::Condition;
use crate::config::{TaskConfig, TaskFile};

/// The names of the project flags that `tasks` use.
pub fn flags_used_by<'a>(task_file: &TaskFile, tasks: impl IntoIterator<Item = &'a TaskConfig>) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    for task in tasks {
        if let Some(expression) = &task.when {
            collect_condition_flags(task_file, expression, &mut used, &mut BTreeSet::new());
        }
        used.extend(
            task.flags
                .iter()
                .filter(|flag| task_file.flags.contains_key(*flag))
                .cloned(),
        );
    }
    with_implying_flags(task_file, used)
}

/// Add the flags that `expression` names to `used`, following named conditions once each.
///
/// The task file is validated before use, so an expression that does not parse adds nothing.
fn collect_condition_flags(
    task_file: &TaskFile,
    expression: &str,
    used: &mut BTreeSet<String>,
    visited_conditions: &mut BTreeSet<String>,
) {
    let Ok(condition) = Condition::parse(expression) else {
        return;
    };
    for identifier in condition.identifiers() {
        if task_file.flags.contains_key(identifier) {
            used.insert(identifier.to_owned());
        } else if let Some(named) = task_file.conditions.get(identifier)
            && visited_conditions.insert(identifier.to_owned())
        {
            collect_condition_flags(task_file, named, used, visited_conditions);
        }
    }
}

/// `used` together with every flag whose `implies` chain reaches one of its flags.
fn with_implying_flags(task_file: &TaskFile, mut used: BTreeSet<String>) -> BTreeSet<String> {
    loop {
        let implying: Vec<String> = task_file
            .flags
            .iter()
            .filter(|(name, flag)| !used.contains(*name) && flag.implies.iter().any(|implied| used.contains(implied)))
            .map(|(name, _)| name.clone())
            .collect();
        if implying.is_empty() {
            return used;
        }
        used.extend(implying);
    }
}

#[cfg(test)]
mod test_flags_used_by {
    use super::*;

    const TASK_FILE: &str = r#"
        [flags.all]
        implies = ["web"]

        [flags.everything]
        implies = ["all"]

        [flags.web]

        [flags.commit]

        [flags.fast]

        [flags.unused]

        [conditions]
        browser = "web && !ci"
        full-browser = "browser || dryrun"

        [tasks.lint]
        label = "Lint"
        when = "!commit"
        command = ["true"]

        [tasks.web-tests]
        label = "Web tests"
        when = "full-browser"
        command = ["true"]

        [tasks.copy]
        label = "Copy"
        flags = ["fast"]
        command = ["true"]

        [tasks.build]
        label = "Build"
        when = "macos"
        command = ["true"]
    "#;

    fn used(ids: &[&str]) -> Vec<String> {
        let task_file = TaskFile::from_toml_str(TASK_FILE).unwrap();
        let tasks = task_file.tasks.iter().filter(|task| ids.contains(&task.id.as_str()));
        flags_used_by(&task_file, tasks).into_iter().collect()
    }

    #[test]
    fn flags_named_in_when() {
        assert_eq!(used(&["lint"]), ["commit"]);
    }

    #[test]
    fn flags_listed_in_flags() {
        assert_eq!(used(&["copy"]), ["fast"]);
    }

    #[test]
    fn flags_through_nested_named_conditions_and_implying_flags() {
        assert_eq!(used(&["web-tests"]), ["all", "everything", "web"]);
    }

    #[test]
    fn builtin_conditions_and_no_tasks_use_no_flags() {
        assert_eq!(used(&["build"]), [] as [String; 0]);
        assert_eq!(used(&[]), [] as [String; 0]);
    }

    #[test]
    fn union_over_several_tasks() {
        assert_eq!(used(&["lint", "copy"]), ["commit", "fast"]);
    }
}
