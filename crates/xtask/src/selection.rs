//! Choosing the tasks of one run.
//!
//! Positional names are split into task groups and task IDs,
//! and the run takes the tasks of the selected groups that match the scope,
//! the explicitly named tasks, and the prerequisites of both.
//! Without names, the run takes the ungrouped tasks and the tasks of the default group.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use crate::config::{TaskConfig, TaskFile};
use crate::scheduler::TaskSpec;

/// Positional names split into the task groups and the task IDs they refer to.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SelectedNames {
    /// Names of known task groups, in the order given.
    pub groups: Vec<String>,
    /// Every other name, treated as a task ID.
    pub task_ids: Vec<String>,
}

/// What a run selects from the enabled tasks before adding prerequisites.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    /// Groups whose tasks are selected.
    pub groups: BTreeSet<String>,
    /// Whether tasks without any group are selected.
    pub include_ungrouped: bool,
    /// Explicitly named task IDs, selected whatever their groups and scopes.
    pub task_ids: Vec<String>,
    /// The selected scope and every scope it includes, or `None` to keep every scope.
    pub scopes: Option<BTreeSet<String>>,
    /// Every group the task file knows, listed when a name is unknown.
    pub known_groups: Vec<String>,
    /// The condition from `when` and `platforms` of every task that has one, keyed by task ID,
    /// named when a requested task is left out by its condition.
    pub task_conditions: BTreeMap<String, String>,
}

impl SelectedNames {
    /// Split positional names into known group names and task IDs.
    ///
    /// Names are trimmed and empty names dropped.
    #[must_use]
    pub fn from_names(task_file: &TaskFile, names: Vec<String>) -> Self {
        let known_groups = task_file.known_groups();
        let mut selected = Self::default();
        for name in names {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if known_groups.contains(name) {
                selected.groups.push(name.to_owned());
            } else {
                selected.task_ids.push(name.to_owned());
            }
        }
        selected
    }
}

impl Selection {
    /// Build the selection for the named groups, task IDs, and scope.
    ///
    /// Without groups and task IDs the ungrouped tasks and the default group are selected.
    ///
    /// # Errors
    ///
    /// Returns an error if the scope is unknown.
    pub fn new(task_file: &TaskFile, groups: &[String], task_ids: &[String], scope: Option<&str>) -> Result<Self> {
        let nothing_named = groups.is_empty() && task_ids.is_empty();
        let groups = if nothing_named {
            task_file.settings.default_group.iter().cloned().collect()
        } else {
            groups.iter().cloned().collect()
        };
        Ok(Self {
            groups,
            include_ungrouped: nothing_named,
            task_ids: task_ids.to_vec(),
            scopes: resolve_scope(task_file, scope)?,
            known_groups: task_file.known_groups().into_iter().map(str::to_owned).collect(),
            task_conditions: task_conditions(task_file),
        })
    }

    /// Build the selection of the tasks that belong to no group, filtered by the scope.
    ///
    /// # Errors
    ///
    /// Returns an error if the scope is unknown.
    pub fn ungrouped(task_file: &TaskFile, scope: Option<&str>) -> Result<Self> {
        Ok(Self {
            groups: BTreeSet::new(),
            include_ungrouped: true,
            task_ids: Vec::new(),
            scopes: resolve_scope(task_file, scope)?,
            known_groups: task_file.known_groups().into_iter().map(str::to_owned).collect(),
            task_conditions: task_conditions(task_file),
        })
    }

    /// Label describing the selection in the run header.
    ///
    /// This is the scope when one is given, otherwise the selected groups and task IDs, or "all" when there are none.
    #[must_use]
    pub fn label(&self, scope: Option<&str>) -> String {
        if let Some(scope) = scope {
            return scope.to_owned();
        }
        let names: Vec<&str> = self.groups.iter().chain(&self.task_ids).map(String::as_str).collect();
        if names.is_empty() {
            "all".to_owned()
        } else {
            names.join(", ")
        }
    }

    /// The tasks of `task_file` the selection takes whatever their `when` conditions, with their prerequisites.
    ///
    /// These are the tasks the flags of a run can change, in task file order.
    #[must_use]
    pub fn candidate_tasks<'a>(&self, task_file: &'a TaskFile) -> Vec<&'a TaskConfig> {
        let selected: BTreeSet<&str> = task_file
            .tasks
            .iter()
            .filter(|task| self.selects_tags(&task.groups, &task.scopes) || self.task_ids.contains(&task.id))
            .map(|task| task.id.as_str())
            .collect();
        let included = with_prerequisites(task_file, &selected);
        task_file
            .tasks
            .iter()
            .filter(|task| included.contains(task.id.as_str()))
            .collect()
    }

    /// Whether `task` is selected through its groups and scopes.
    fn selects(&self, task: &TaskSpec) -> bool {
        self.selects_tags(&task.groups, &task.scopes)
    }

    /// Whether a task in `groups` tagged with `scopes` is selected.
    fn selects_tags(&self, groups: &[String], scopes: &[String]) -> bool {
        let in_group = if groups.is_empty() {
            self.include_ungrouped
        } else {
            groups.iter().any(|group| self.groups.contains(group))
        };
        in_group
            && self
                .scopes
                .as_ref()
                .is_none_or(|selected| scopes.iter().any(|scope| selected.contains(scope)))
    }
}

/// Keep the selected tasks and their transitive prerequisites, in their original order.
///
/// # Errors
///
/// Returns an error if a task ID is not one of the enabled tasks,
/// naming the condition of a task that its `when` leaves out.
pub fn filter_tasks(tasks: Vec<TaskSpec>, selection: &Selection) -> Result<Vec<TaskSpec>> {
    let by_id: BTreeMap<String, Vec<String>> = tasks.iter().map(|task| (task.id.clone(), task.deps.clone())).collect();

    let mut keep = BTreeSet::new();
    for id in &selection.task_ids {
        if !by_id.contains_key(id) {
            if let Some(condition) = selection.task_conditions.get(id) {
                bail!("Task '{id}' does not run with the current flags, it runs when: {condition}");
            }
            let available: Vec<&str> = by_id.keys().map(String::as_str).collect();
            let groups = if selection.known_groups.is_empty() {
                String::new()
            } else {
                format!("Groups: {}. ", selection.known_groups.join(", "))
            };
            bail!(
                "Unknown task or group '{id}'. {groups}Tasks for the current flags: {}",
                available.join(", ")
            );
        }
        collect_with_deps(id, &by_id, &mut keep);
    }
    for task in &tasks {
        if selection.selects(task) {
            collect_with_deps(&task.id, &by_id, &mut keep);
        }
    }

    Ok(tasks.into_iter().filter(|task| keep.contains(&task.id)).collect())
}

/// The tasks in `members` and every task they need through `deps`, directly or indirectly.
pub fn with_prerequisites<'a>(task_file: &'a TaskFile, members: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
    let mut included: BTreeSet<&str> = BTreeSet::new();
    let mut pending: Vec<&str> = members.iter().copied().collect();
    while let Some(id) = pending.pop() {
        let Some(task) = task_file.tasks.iter().find(|task| task.id == id) else {
            continue;
        };
        if included.insert(task.id.as_str()) {
            pending.extend(task.deps.iter().map(String::as_str));
        }
    }
    included
}

/// The condition from `when` and `platforms` of every task in `task_file` that has one, keyed by task ID.
fn task_conditions(task_file: &TaskFile) -> BTreeMap<String, String> {
    task_file
        .tasks
        .iter()
        .filter_map(|task| task.condition().map(|condition| (task.id.clone(), condition)))
        .collect()
}

/// Validate the requested scope and return it together with every scope it includes.
fn resolve_scope(task_file: &TaskFile, scope: Option<&str>) -> Result<Option<BTreeSet<String>>> {
    let Some(scope) = scope.filter(|scope| *scope != "all") else {
        return Ok(None);
    };
    let known = task_file.known_scopes();
    if !known.contains(scope) {
        let available: Vec<&str> = std::iter::once("all").chain(known.iter().map(AsRef::as_ref)).collect();
        bail!("Unknown scope '{scope}'. Available: {}", available.join(", "));
    }
    Ok(Some(task_file.expand_scope(scope)))
}

/// Recursively collect `id` and all of its transitive dependencies into `keep`.
fn collect_with_deps(id: &str, by_id: &BTreeMap<String, Vec<String>>, keep: &mut BTreeSet<String>) {
    if !keep.insert(id.to_owned()) {
        return;
    }
    if let Some(deps) = by_id.get(id) {
        for dep in deps {
            collect_with_deps(dep, by_id, keep);
        }
    }
}

#[cfg(test)]
mod test_task_selection {
    use super::*;
    use crate::scheduler::TaskActionResult;

    const TASK_FILE: &str = r#"
        [settings]
        default_group = "test"

        [scopes.checks]
        includes = ["rust"]

        [groups.test]
        tasks = ["unit-tests", "web-tests"]

        [groups.release]
        tasks = ["build"]

        [groups.install]
        tasks = ["copy"]

        [flags.publish]

        [tasks.ungrouped]
        label = "Ungrouped"
        scopes = ["rust"]
        command = ["true"]

        [tasks.unit-tests]
        label = "Unit tests"
        scopes = ["rust"]
        command = ["true"]

        [tasks.web-tests]
        label = "Web tests"
        scopes = ["web"]
        command = ["true"]

        [tasks.build]
        label = "Build"
        command = ["true"]

        [tasks.copy]
        label = "Copy"
        deps = ["build"]
        command = ["true"]

        [tasks.upload]
        label = "Upload"
        when = "publish"
        command = ["true"]
    "#;

    fn task(id: &str, deps: &[&str], scopes: &[&str], groups: &[&str]) -> TaskSpec {
        TaskSpec {
            id: id.to_owned(),
            label: id.to_owned(),
            priority: 5,
            deps: deps.iter().map(|dep| (*dep).to_owned()).collect(),
            after: Vec::new(),
            resources: Vec::new(),
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            groups: groups.iter().map(|group| (*group).to_owned()).collect(),
            dry_run_summary: id.to_owned(),
            action: Box::new(|_, _| Ok(TaskActionResult::Passed)),
        }
    }

    fn tasks() -> Vec<TaskSpec> {
        vec![
            task("ungrouped", &[], &["rust"], &[]),
            task("unit-tests", &[], &["rust"], &["test"]),
            task("web-tests", &[], &["web"], &["test"]),
            task("build", &[], &[], &["release"]),
            task("copy", &["build"], &[], &["install"]),
        ]
    }

    fn selected_ids(task_file: &str, names: &[&str], scope: Option<&str>) -> Result<Vec<String>> {
        let task_file = TaskFile::from_toml_str(task_file).unwrap();
        let names = SelectedNames::from_names(&task_file, names.iter().map(|name| (*name).to_owned()).collect());
        let selection = Selection::new(&task_file, &names.groups, &names.task_ids, scope)?;
        Ok(filter_tasks(tasks(), &selection)?
            .into_iter()
            .map(|task| task.id)
            .collect())
    }

    #[test]
    fn without_groups_selects_every_task() {
        let ungrouped = "[[tasks]]\nid = \"a\"\nlabel = \"A\"\ncommand = [\"true\"]";
        let task_file = TaskFile::from_toml_str(ungrouped).unwrap();
        let selection = Selection::new(&task_file, &[], &[], None).unwrap();
        let tasks = vec![task("a", &[], &[], &[]), task("b", &["a"], &[], &[])];
        let ids: Vec<String> = filter_tasks(tasks, &selection)
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(selection.label(None), "all");
    }

    #[test]
    fn plain_run_selects_ungrouped_tasks_and_the_default_group() {
        assert_eq!(
            selected_ids(TASK_FILE, &[], None).unwrap(),
            ["ungrouped", "unit-tests", "web-tests"]
        );
    }

    #[test]
    fn named_group_excludes_other_groups_and_pulls_in_prerequisites() {
        assert_eq!(selected_ids(TASK_FILE, &["install"], None).unwrap(), ["build", "copy"]);
        assert_eq!(
            selected_ids(TASK_FILE, &["test"], None).unwrap(),
            ["unit-tests", "web-tests"]
        );
    }

    #[test]
    fn groups_and_task_ids_combine() {
        assert_eq!(
            selected_ids(TASK_FILE, &["install", "ungrouped"], None).unwrap(),
            ["ungrouped", "build", "copy"]
        );
    }

    #[test]
    fn task_ids_pull_in_transitive_prerequisites_only() {
        let task_file = TaskFile::default();
        let selection = Selection::new(&task_file, &[], &["c".to_owned()], None).unwrap();
        let tasks = vec![
            task("a", &[], &[], &[]),
            task("b", &["a"], &[], &[]),
            task("c", &["b"], &[], &[]),
            task("d", &[], &[], &[]),
        ];
        let ids: Vec<String> = filter_tasks(tasks, &selection)
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn scope_filters_within_the_selected_groups() {
        assert_eq!(
            selected_ids(TASK_FILE, &[], Some("checks")).unwrap(),
            ["ungrouped", "unit-tests"]
        );
        assert_eq!(selected_ids(TASK_FILE, &["test"], Some("web")).unwrap(), ["web-tests"]);
    }

    #[test]
    fn unknown_name_lists_groups_and_tasks() {
        let error = selected_ids(TASK_FILE, &["deploy"], None).unwrap_err().to_string();
        assert!(
            error.starts_with("Unknown task or group 'deploy'. Groups: install, release, test. "),
            "{error}"
        );
        assert!(error.contains("Tasks for the current flags: build, copy"), "{error}");
    }

    #[test]
    fn task_left_out_by_its_condition_names_the_condition() {
        let error = selected_ids(TASK_FILE, &["upload"], None).unwrap_err().to_string();
        assert_eq!(
            error,
            "Task 'upload' does not run with the current flags, it runs when: publish"
        );
    }

    #[test]
    fn unknown_scope_lists_the_known_scopes() {
        let error = selected_ids(TASK_FILE, &[], Some("nope")).unwrap_err().to_string();
        assert_eq!(error, "Unknown scope 'nope'. Available: all, checks, rust, web");

        let without_scopes = "[[tasks]]\nid = \"a\"\nlabel = \"A\"\ncommand = [\"true\"]";
        let error = selected_ids(without_scopes, &[], Some("nope")).unwrap_err().to_string();
        assert_eq!(error, "Unknown scope 'nope'. Available: all");
    }

    #[test]
    fn labels_the_selection() {
        let task_file = TaskFile::from_toml_str(TASK_FILE).unwrap();
        let plain = Selection::new(&task_file, &[], &[], None).unwrap();
        assert_eq!(plain.label(None), "test");
        assert_eq!(plain.label(Some("checks")), "checks");
        let named = Selection::new(&task_file, &["install".to_owned()], &["ungrouped".to_owned()], None).unwrap();
        assert_eq!(named.label(None), "install, ungrouped");
    }

    #[test]
    fn resolves_scopes_with_includes() {
        let task_file = TaskFile::from_toml_str(TASK_FILE).unwrap();
        assert!(resolve_scope(&task_file, None).unwrap().is_none());
        assert!(resolve_scope(&task_file, Some("all")).unwrap().is_none());
        let checks = resolve_scope(&task_file, Some("checks")).unwrap().unwrap();
        assert!(checks.contains("rust"));
        let error = resolve_scope(&task_file, Some("backend")).unwrap_err();
        assert!(
            error.to_string().contains("Available: all, checks, rust, web"),
            "{error}"
        );
    }
}
