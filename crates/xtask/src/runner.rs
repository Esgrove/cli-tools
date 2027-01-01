//! Turn a validated task file into scheduled tasks and run them.
//!
//! Evaluates each task's `when` condition against the resolved flags,
//! expands `${NAME}` variables in command steps,
//! sets the `XTASK_*` environment for every command,
//! and collects the variables and notes tasks export through the `XTASK_ENV` and `XTASK_NOTES` files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use cli_tools_common::ColorEnv;
use jiff::Timestamp;

use crate::builtin::Builtin;
use crate::cli::RunOptions;
use crate::condition::Condition;
use crate::config::{CommandStepConfig, EnvProfile, RequiredCommandConfig, TaskConfig, TaskFile};
use crate::flag_usage::flags_used_by;
use crate::listing::{ListedTask, TaskListOrder, TaskListSection, print_task_lists};
use crate::platform::{Platform, PlatformSelector};
use crate::process::CommandSpec;
use crate::scheduler::{
    SharedState, TaskAction, TaskActionResult, TaskContext, TaskOutcome, TaskSpec, run_schedule, validate_graph,
};
use crate::selection::{Selection, filter_tasks};
use crate::ui::{Reporter, StylePalette, UiConfig};

/// Default log directory relative to the project root.
const DEFAULT_LOG_DIR: &str = "target/xtask-logs";

/// Everything needed to evaluate conditions for one run.
struct ConditionContext<'a> {
    flags: &'a BTreeMap<String, bool>,
    conditions: BTreeMap<String, Condition>,
    platform: Platform,
    dry_run: bool,
    is_ci: bool,
}

/// Paths of the files a command task writes exported variables and notes to.
struct ExportFiles {
    env: PathBuf,
    notes: PathBuf,
}

impl ConditionContext<'_> {
    /// Whether a task with the given `when` expression is enabled.
    fn is_enabled(&self, when: Option<&str>) -> Result<bool> {
        let Some(expression) = when else {
            return Ok(true);
        };
        let condition = Condition::parse(expression)?;
        self.evaluate(&condition, 0)
    }

    /// Evaluate a parsed condition tree with recursion depth tracking to guard against cycles.
    fn evaluate(&self, condition: &Condition, depth: usize) -> Result<bool> {
        if depth > self.conditions.len() {
            bail!("Conditions refer to each other in a cycle");
        }
        condition.evaluate(&mut |name| self.resolve(name, depth))
    }

    /// Resolve a single condition identifier against flags, named conditions, and built-ins.
    fn resolve(&self, name: &str, depth: usize) -> Result<bool> {
        if let Some(enabled) = self.flags.get(name) {
            return Ok(*enabled);
        }
        if let Some(condition) = self.conditions.get(name) {
            return self.evaluate(condition, depth.saturating_add(1));
        }
        if let Some(selector) = PlatformSelector::from_name(name) {
            return Ok(selector.matches(self.platform));
        }
        match name {
            "ci" => Ok(self.is_ci),
            "dryrun" => Ok(self.dry_run),
            other => bail!("Unknown condition '{other}'"),
        }
    }
}

impl ExportFiles {
    /// Export files stored next to the task's log file.
    fn for_log(log_path: &Path) -> Self {
        Self {
            env: log_path.with_extension("env"),
            notes: log_path.with_extension("notes"),
        }
    }

    /// Remove files left by an earlier run with the same log path.
    fn reset(&self) -> Result<()> {
        for path in [&self.env, &self.notes] {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).with_context(|| format!("Failed to remove {}", path.display())),
            }
        }
        Ok(())
    }

    /// Read the exported variables and notes into the shared state.
    ///
    /// Each `KEY=VALUE` line of the env file adds a value, so repeating a key makes a list variable.
    fn collect(&self, context: &TaskContext) -> Result<()> {
        if let Some(content) = read_optional(&self.env)? {
            let mut exported: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for line in content.lines().filter(|line| !line.trim().is_empty()) {
                let Some((key, value)) = line.split_once('=') else {
                    bail!(
                        "Invalid line in {}: expected KEY=VALUE, got '{line}'",
                        self.env.display()
                    );
                };
                exported
                    .entry(key.trim().to_owned())
                    .or_default()
                    .push(value.to_owned());
            }
            for (key, values) in exported {
                context.set_variable(key, values);
            }
        }
        if let Some(content) = read_optional(&self.notes)? {
            for line in content.lines().filter(|line| !line.trim().is_empty()) {
                context.add_note(line.to_owned());
            }
        }
        Ok(())
    }
}

/// Run the task file with the resolved options.
///
/// Returns whether no task failed and no explicitly requested task was blocked.
///
/// # Errors
///
/// Returns an error if conditions cannot be evaluated,
/// a task ID or scope is unknown, or the graph is invalid.
pub fn run(
    task_file: &TaskFile,
    root: &Path,
    options: &RunOptions,
    builtins: &BTreeMap<String, Arc<dyn Builtin>>,
    variables: BTreeMap<String, Vec<String>>,
) -> Result<bool> {
    let env = ColorEnv::from_process();
    let ui_config = UiConfig::from_options(options, &env);
    let palette = StylePalette::new(ui_config.colors_enabled);
    note_unused_flags(task_file, options, &palette)?;
    if options.list_tasks {
        print_task_lists(
            list_sections(task_file, root, options, builtins, Platform::current(), env.is_ci())?,
            &palette,
            options.verbose,
        );
        return Ok(true);
    }

    let tasks = plan(task_file, root, options, builtins, Platform::current(), env.is_ci())?;
    let selection_label = Selection::new(task_file, &options.groups, &options.task_ids, options.scope.as_deref())?
        .label(options.scope.as_deref());

    let run_id = next_run_id();
    let log_dir = root
        .join(task_file.settings.log_dir.as_deref().unwrap_or(DEFAULT_LOG_DIR))
        .join(run_id);
    let reporter = Arc::new(Reporter::from_config(ui_config));
    let context = TaskContext {
        repo_root: root.to_path_buf(),
        log_dir,
        dry_run: options.dry_run,
        verbose: options.verbose,
        fail_fast: options.fail_fast,
        flags: Arc::new(options.flags.clone()),
        task_id: None,
        reporter: Arc::clone(&reporter),
        shared: Arc::new(Mutex::new(SharedState {
            variables,
            ..SharedState::default()
        })),
    };

    let summary = run_schedule(tasks, &context, options.jobs, options.fail_fast, &selection_label)?;
    reporter.finish_and_print_summary(&summary, root, options.dry_run);
    let requested_task_blocked = summary
        .reports
        .iter()
        .any(|report| matches!(report.outcome, TaskOutcome::Blocked(_)) && options.task_ids.contains(&report.id));
    Ok(summary.is_success() && !requested_task_blocked)
}

/// The tasks a run would execute, in task file order, after applying conditions, groups, the scope, and task IDs.
///
/// # Errors
///
/// Returns an error if conditions cannot be evaluated, a task ID, group, or scope is unknown,
/// or the selected dependency graph is invalid.
pub fn plan(
    task_file: &TaskFile,
    root: &Path,
    options: &RunOptions,
    builtins: &BTreeMap<String, Arc<dyn Builtin>>,
    platform: Platform,
    is_ci: bool,
) -> Result<Vec<TaskSpec>> {
    let condition_context = ConditionContext {
        flags: &options.flags,
        conditions: task_file.parsed_conditions()?,
        platform,
        dry_run: options.dry_run,
        is_ci,
    };
    let selection = Selection::new(task_file, &options.groups, &options.task_ids, options.scope.as_deref())?;
    plan_selection(task_file, root, &condition_context, builtins, &selection)
}

/// Environment variable name for a project flag, for example `XTASK_FLAG_SIGN_IN` for `sign-in`.
#[must_use]
pub fn flag_env_name(flag: &str) -> String {
    format!("XTASK_FLAG_{}", flag.to_ascii_uppercase().replace('-', "_"))
}

/// The sections `xtask list` prints.
///
/// Named groups and task IDs make one section.
/// Without names there is a section for every group, the default group first,
/// followed by the tasks that belong to no group, and sections without tasks are left out.
///
/// # Errors
///
/// Returns an error if conditions cannot be evaluated, a task ID or scope is unknown,
/// or the dependency graph of a section is invalid.
fn list_sections(
    task_file: &TaskFile,
    root: &Path,
    options: &RunOptions,
    builtins: &BTreeMap<String, Arc<dyn Builtin>>,
    platform: Platform,
    is_ci: bool,
) -> Result<Vec<TaskListSection>> {
    let scope = options.scope.as_deref();
    if !options.groups.is_empty() || !options.task_ids.is_empty() {
        let mut title = options
            .groups
            .iter()
            .chain(&options.task_ids)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(scope) = scope {
            title.push_str(" in scope ");
            title.push_str(scope);
        }
        let is_default = options.task_ids.is_empty()
            && options.groups.len() == 1
            && task_file.settings.default_group.as_ref() == options.groups.first();
        let selection = Selection::new(task_file, &options.groups, &options.task_ids, scope)?;
        let tasks = plan(task_file, root, options, builtins, platform, is_ci)?;
        return Ok(vec![list_section(
            task_file,
            &selection,
            title,
            is_default,
            TaskListOrder::Priority,
            &tasks,
        )]);
    }

    let condition_context = ConditionContext {
        flags: &options.flags,
        conditions: task_file.parsed_conditions()?,
        platform,
        dry_run: options.dry_run,
        is_ci,
    };
    let default_group = task_file.settings.default_group.as_deref();
    let mut groups: Vec<&str> = task_file.known_groups().into_iter().collect();
    groups.sort_by_key(|group| Some(*group) != default_group);

    let mut sections = Vec::new();
    for group in groups {
        let selection = Selection::new(task_file, &[group.to_owned()], &[], scope)?;
        let tasks = plan_selection(task_file, root, &condition_context, builtins, &selection)
            .with_context(|| format!("Failed to resolve the tasks of group '{group}'"))?;
        let is_default = Some(group) == default_group;
        sections.push(list_section(
            task_file,
            &selection,
            group.to_owned(),
            is_default,
            TaskListOrder::Priority,
            &tasks,
        ));
    }
    let ungrouped = Selection::ungrouped(task_file, scope)?;
    let tasks = plan_selection(task_file, root, &condition_context, builtins, &ungrouped)
        .context("Failed to resolve the tasks without a group")?;
    sections.push(list_section(
        task_file,
        &ungrouped,
        "Ungrouped tasks".to_owned(),
        false,
        TaskListOrder::Alphabetical,
        &tasks,
    ));
    sections.retain(|section| !section.tasks.is_empty());
    Ok(sections)
}

/// One `xtask list` section with the planned `tasks` of `selection`,
/// the tasks the selection takes but their conditions turn off, and the conditions of its tasks.
fn list_section(
    task_file: &TaskFile,
    selection: &Selection,
    title: String,
    is_default: bool,
    order: TaskListOrder,
    tasks: &[TaskSpec],
) -> TaskListSection {
    let planned: BTreeSet<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
    let candidates = selection.candidate_tasks(task_file);
    let disabled = candidates
        .iter()
        .filter(|task| task.condition().is_some() && !planned.contains(task.id.as_str()))
        .map(|task| ListedTask::disabled_from_config(task));
    let mut listed: Vec<ListedTask> = tasks.iter().map(ListedTask::from_spec).chain(disabled).collect();
    // Task file order breaks priority ties, so a disabled task keeps its place among the planned ones.
    let file_order: BTreeMap<&str, usize> = task_file
        .tasks
        .iter()
        .enumerate()
        .map(|(index, task)| (task.id.as_str(), index))
        .collect();
    listed.sort_by_key(|task| file_order.get(task.id.as_str()).copied().unwrap_or(usize::MAX));
    let conditions = candidates
        .iter()
        .filter_map(|task| task.condition().map(|condition| (task.id.clone(), condition)))
        .collect();
    TaskListSection {
        title,
        is_default,
        order,
        tasks: listed,
        conditions,
    }
}

/// Print a note to stderr for every flag given on the command line that the selected tasks do not use.
///
/// A flag counts as used when any task the selection could take uses it,
/// also a task its own condition leaves out, since the flag may be what turns that task on.
/// `xtask list` without names lists every group, so there every task counts.
///
/// # Errors
///
/// Returns an error if the scope is unknown.
fn note_unused_flags(task_file: &TaskFile, options: &RunOptions, palette: &StylePalette) -> Result<()> {
    if options.given_flags.is_empty() {
        return Ok(());
    }
    let lists_every_group = options.list_tasks && options.groups.is_empty() && options.task_ids.is_empty();
    let used = if lists_every_group {
        flags_used_by(task_file, &task_file.tasks)
    } else {
        let selection = Selection::new(task_file, &options.groups, &options.task_ids, options.scope.as_deref())?;
        flags_used_by(task_file, selection.candidate_tasks(task_file))
    };
    for flag in options.given_flags.iter().filter(|flag| !used.contains(*flag)) {
        let note = format!("Note: --{flag} does not change the selected tasks");
        eprintln!("{}", palette.slow.apply_to(note));
    }
    Ok(())
}

/// The enabled tasks that `selection` takes, with their prerequisites, in task file order.
///
/// # Errors
///
/// Returns an error if a task named by ID is unknown, runs on other platforms only, or is turned off by its `when`,
/// if conditions cannot be evaluated, or if the selected dependency graph is invalid.
fn plan_selection(
    task_file: &TaskFile,
    root: &Path,
    condition_context: &ConditionContext,
    builtins: &BTreeMap<String, Arc<dyn Builtin>>,
    selection: &Selection,
) -> Result<Vec<TaskSpec>> {
    let platform = condition_context.platform;
    for task in task_file
        .tasks
        .iter()
        .filter(|task| selection.task_ids.contains(&task.id))
    {
        if let Some(mismatch) = task.platform_mismatch(platform) {
            bail!("Task '{}' {mismatch}", task.id);
        }
    }
    let enabled_tasks = build_tasks(task_file, condition_context, root, builtins)?;
    let mut selected = filter_tasks(enabled_tasks, selection)?;
    resolve_selected_dependencies(task_file, platform, &mut selected)?;
    validate_graph(&selected)?;
    Ok(selected)
}

/// Generate a unique log directory name across rapid or concurrent runs.
fn next_run_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stamp = Timestamp::now().strftime("%Y%m%dT%H%M%SZ");
    format!("{stamp}-{}-{sequence}", std::process::id())
}

/// Build the enabled tasks from the task file.
fn build_tasks(
    task_file: &TaskFile,
    conditions: &ConditionContext<'_>,
    root: &Path,
    builtins: &BTreeMap<String, Arc<dyn Builtin>>,
) -> Result<Vec<TaskSpec>> {
    let mut specs = Vec::new();
    for task in &task_file.tasks {
        let is_enabled = conditions
            .is_enabled(task.condition().as_deref())
            .with_context(|| format!("Failed to evaluate the 'when' and 'platforms' of task '{}'", task.id))?;
        if !is_enabled {
            continue;
        }
        let steps = task.resolved_steps()?;
        let action = build_action(task, steps.clone(), task_file, conditions.flags, root, builtins)?;
        let dry_run_summary = task.dry_run_summary.clone().unwrap_or_else(|| {
            task.builtin
                .as_ref()
                .map_or_else(|| summarize_steps(&steps), |name| format!("builtin {name}"))
        });

        specs.push(TaskSpec {
            id: task.id.clone(),
            label: task.label.clone(),
            priority: task.priority,
            deps: task.deps.clone(),
            after: task.after.clone(),
            resources: task.locks.clone(),
            scopes: task.scopes.clone(),
            groups: task.groups.clone(),
            dry_run_summary,
            action,
        });
    }
    Ok(specs)
}

/// Reject invalid dependencies in the selected closure and drop ordering outside it.
fn resolve_selected_dependencies(task_file: &TaskFile, platform: Platform, selected: &mut [TaskSpec]) -> Result<()> {
    let declared: BTreeMap<&str, &TaskConfig> = task_file.tasks.iter().map(|task| (task.id.as_str(), task)).collect();
    let selected_ids: BTreeSet<String> = selected.iter().map(|task| task.id.clone()).collect();
    for task in selected {
        for dependency in &task.deps {
            if selected_ids.contains(dependency) {
                continue;
            }
            if let Some(prerequisite) = declared.get(dependency.as_str()) {
                if let Some(mismatch) = prerequisite.platform_mismatch(platform) {
                    bail!(
                        "Task '{id}' depends on '{dependency}', which {mismatch}. \
                         Limit '{id}' to the same 'platforms', \
                         or use 'after' for an ordering that only applies when both tasks run.",
                        id = task.id
                    );
                }
                bail!(
                    "Task '{}' depends on '{dependency}', which is not enabled for the current flags. \
                     Use 'after' for an ordering that only applies when both tasks run.",
                    task.id
                );
            }
        }
        for predecessor in &task.after {
            if !declared.contains_key(predecessor.as_str()) {
                bail!("Task '{}' orders after unknown task '{predecessor}'.", task.id);
            }
        }
        task.after
            .retain(|id| selected_ids.contains(id) && !task.deps.contains(id));
    }
    Ok(())
}

/// Build the action closure for a builtin or command task.
fn build_action(
    task: &TaskConfig,
    steps: Vec<CommandStepConfig>,
    task_file: &TaskFile,
    flags: &BTreeMap<String, bool>,
    root: &Path,
    builtins: &BTreeMap<String, Arc<dyn Builtin>>,
) -> Result<TaskAction> {
    let profile = match &task.env_profile {
        Some(name) => task_file
            .env_profiles
            .get(name)
            .cloned()
            .with_context(|| format!("Task '{}' uses unknown env_profile '{name}'", task.id))?,
        None => EnvProfile::default(),
    };
    let optional_commands = task.optional_commands(&steps);
    let check_steps = steps.clone();
    let check_profile = profile.clone();
    let check_env = task.env.clone();
    let check_root = root.to_path_buf();
    let action: TaskAction = if let Some(name) = &task.builtin {
        let Some(builtin) = builtins.get(name) else {
            bail!("Task '{}' uses unknown builtin '{name}'", task.id);
        };
        let builtin = Arc::clone(builtin);
        Box::new(move |context, log_path| builtin.run(context, log_path))
    } else {
        build_command_action(task, steps, profile, flags, root)
    };
    let require_commands = task.require_commands.clone();
    Ok(Box::new(move |context, log_path| {
        if !context.dry_run {
            if let Some(missing) = optional_commands.iter().find(|command| {
                !task_command_exists(
                    command.as_parts().0,
                    &check_steps,
                    &check_profile,
                    &check_env,
                    &check_root,
                    context,
                )
            }) {
                return skip_for_missing_command(context, log_path, missing);
            }
            for requirement in &require_commands {
                let (name, hint) = requirement.as_parts();
                if !task_command_exists(name, &check_steps, &check_profile, &check_env, &check_root, context) {
                    if let Some(message) = hint {
                        bail!("{message}");
                    }
                    bail!("Required command '{name}' not found.");
                }
            }
        }
        action(context, log_path)
    }))
}

/// Build a command task action that runs its steps and collects their exports.
fn build_command_action(
    task: &TaskConfig,
    steps: Vec<CommandStepConfig>,
    profile: EnvProfile,
    flags: &BTreeMap<String, bool>,
    root: &Path,
) -> TaskAction {
    let task_env = task.env.clone();
    let notes = task.notes.clone();
    let flag_env: Vec<(String, String)> = flags
        .iter()
        .map(|(name, enabled)| (flag_env_name(name), if *enabled { "1" } else { "0" }.to_owned()))
        .collect();
    let root = root.to_path_buf();

    Box::new(move |context, log_path| {
        if context.dry_run {
            for step in &steps {
                let _ = materialize_step(step, context, &root, &profile, &task_env)?;
            }
            return Ok(TaskActionResult::DryRun);
        }

        let exports = ExportFiles::for_log(log_path);
        exports.reset()?;
        for step in &steps {
            let mut spec = materialize_step(step, context, &root, &profile, &task_env)?;
            spec = spec
                .env("XTASK_ENV", exports.env.to_string_lossy())
                .env("XTASK_NOTES", exports.notes.to_string_lossy());
            for (key, value) in &flag_env {
                spec = spec.env(key, value);
            }
            context.run_logged(&spec, log_path)?;
            exports.collect(context)?;
            exports.reset()?;
        }

        for note in &notes {
            context.add_note(note.clone());
        }
        Ok(TaskActionResult::Passed)
    })
}

/// Whether `name` exists in the task's working directory and environment or any matching step's overrides.
fn task_command_exists(
    name: &str,
    steps: &[CommandStepConfig],
    profile: &EnvProfile,
    task_env: &BTreeMap<String, String>,
    root: &Path,
    context: &TaskContext,
) -> bool {
    let mut base_probe = CommandSpec::new(name, root);
    for key in &profile.remove {
        base_probe = base_probe.env_remove(key);
    }
    for (key, value) in profile.set.iter().chain(task_env) {
        let resolved = expand_variables(value, context).unwrap_or_else(|_| value.clone());
        base_probe = base_probe.env(key, resolved);
    }
    if base_probe.command_exists(name) {
        return true;
    }
    steps
        .iter()
        .filter(|step| step.argv.first().is_none_or(|program| program == name))
        .filter_map(|step| materialize_step(step, context, root, profile, task_env).ok())
        .any(|spec| spec.command_exists(name))
}

/// Skip the task because `missing` is not on `PATH`,
/// recording a warning with its installation hint for the end of the run.
fn skip_for_missing_command(
    context: &TaskContext,
    log_path: &Path,
    missing: &RequiredCommandConfig,
) -> Result<TaskActionResult> {
    let (name, hint) = missing.as_parts();
    let reason = format!("{name} not found");
    let task_id = context.task_id.as_deref().unwrap_or("task");
    let warning = hint.map_or_else(
        || format!("Skipped {task_id}, {reason}"),
        |hint| format!("Skipped {task_id}, {reason}. {hint}"),
    );
    context.log_note(log_path, &warning)?;
    context.add_warning(warning);
    Ok(TaskActionResult::Skipped(reason))
}

/// Build the command for one step with expanded variables and the task environment.
fn materialize_step(
    step: &CommandStepConfig,
    context: &TaskContext,
    root: &Path,
    profile: &EnvProfile,
    task_env: &BTreeMap<String, String>,
) -> Result<CommandSpec> {
    let mut argv = Vec::with_capacity(step.argv.len());
    for argument in &step.argv {
        if let Some(name) = whole_variable_reference(argument) {
            argv.extend(lookup_variable(name, context)?);
        } else {
            argv.push(expand_variables(argument, context)?);
        }
    }
    let Some((program, rest)) = argv.split_first() else {
        bail!("Command step has empty argv");
    };
    let cwd = match step.cwd.as_deref() {
        Some(relative) => root.join(expand_variables(relative, context)?),
        None => root.to_path_buf(),
    };

    let mut spec = CommandSpec::new(program, cwd).args(rest.iter().cloned());
    for key in &profile.remove {
        spec = spec.env_remove(key);
    }
    for (key, value) in profile.set.iter().chain(task_env).chain(&step.env) {
        spec = spec.env(key, expand_variables(value, context)?);
    }
    spec = spec
        .env("XTASK_ROOT", root.to_string_lossy())
        .env("XTASK_LOG_DIR", context.log_dir.to_string_lossy())
        .env("XTASK_TASK_ID", context.task_id.clone().unwrap_or_default())
        .env("XTASK_DRYRUN", if context.dry_run { "1" } else { "0" });
    if !step.pipe_through.is_empty() {
        let mut expanded_pipe = Vec::with_capacity(step.pipe_through.len());
        for argument in &step.pipe_through {
            if let Some(name) = whole_variable_reference(argument) {
                expanded_pipe.extend(lookup_variable(name, context)?);
            } else {
                expanded_pipe.push(expand_variables(argument, context)?);
            }
        }
        spec = spec.with_pipe_through(expanded_pipe);
    }
    Ok(spec)
}

/// The variable name when the whole argument is a single `${NAME}` reference.
fn whole_variable_reference(argument: &str) -> Option<&str> {
    argument
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .filter(|name| !name.is_empty() && name.chars().all(is_variable_character))
}

/// Replace every `${NAME}` in `raw`, joining list values with spaces.
fn expand_variables(raw: &str, context: &TaskContext) -> Result<String> {
    let mut output = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        let (before, after) = rest.split_at(start);
        output.push_str(before);
        let reference = after.get(2..).unwrap_or_default();
        let Some(end) = reference.find('}') else {
            bail!("Unclosed variable reference in '{raw}'");
        };
        let name = reference.get(..end).unwrap_or_default();
        if name.is_empty() || !name.chars().all(is_variable_character) {
            bail!("Invalid variable name '{name}' in '{raw}'");
        }
        output.push_str(&lookup_variable(name, context)?.join(" "));
        rest = reference.get(end.saturating_add(1)..).unwrap_or_default();
    }
    output.push_str(rest);
    Ok(output)
}

/// Values of a variable from the shared state, falling back to the process environment.
fn lookup_variable(name: &str, context: &TaskContext) -> Result<Vec<String>> {
    if let Some(values) = context.variable(name) {
        return Ok(values);
    }
    if let Ok(value) = std::env::var(name) {
        return Ok(vec![value]);
    }
    bail!(
        "Variable ${{{name}}} is not set. Add the task that exports it as a dependency, \
         or set it in the environment."
    )
}

/// Return whether `character` is allowed in a `${NAME}` variable reference.
const fn is_variable_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

/// Read a file that may not exist.
fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

/// One line summary of the command steps for `--dryrun` and `list`.
fn summarize_steps(steps: &[CommandStepConfig]) -> String {
    steps
        .iter()
        .map(|step| {
            let line = step.argv.join(" ");
            if step.pipe_through.is_empty() {
                line
            } else {
                format!("{line} 2>&1 | {}", step.pipe_through.join(" "))
            }
        })
        .collect::<Vec<_>>()
        .join(" && ")
}

#[cfg(test)]
mod test_helpers {
    use super::*;

    pub fn context_with_variables(variables: &[(&str, &[&str])]) -> TaskContext {
        let shared = SharedState {
            variables: variables
                .iter()
                .map(|(name, values)| {
                    (
                        (*name).to_owned(),
                        values.iter().map(|value| (*value).to_owned()).collect(),
                    )
                })
                .collect(),
            ..SharedState::default()
        };
        TaskContext {
            repo_root: PathBuf::from("/project"),
            log_dir: PathBuf::from("/project/target/xtask-logs/run"),
            dry_run: false,
            verbose: false,
            fail_fast: false,
            flags: Arc::new(BTreeMap::new()),
            task_id: Some("task".to_owned()),
            reporter: Arc::new(Reporter::silent()),
            shared: Arc::new(Mutex::new(shared)),
        }
    }
}

#[cfg(test)]
mod test_variable_expansion {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn expands_inline_and_list_variables() {
        let context = context_with_variables(&[("SERIAL", &["emulator-5554"]), ("TARGETS", &["a.js", "b.js"])]);
        let step = CommandStepConfig {
            argv: vec![
                "tool".to_owned(),
                "--serial=${SERIAL}".to_owned(),
                "${TARGETS}".to_owned(),
            ],
            ..CommandStepConfig::default()
        };
        let spec = materialize_step(
            &step,
            &context,
            Path::new("/project"),
            &EnvProfile::default(),
            &BTreeMap::new(),
        )
        .expect("should materialize");
        assert_eq!(spec.program, "tool");
        assert_eq!(spec.args, ["--serial=emulator-5554", "a.js", "b.js"]);
    }

    #[test]
    fn falls_back_to_environment_and_reports_missing_variables() {
        let context = context_with_variables(&[]);
        let path = std::env::var("PATH").expect("PATH should be set");
        assert_eq!(expand_variables("${PATH}", &context).expect("should expand"), path);
        let error = expand_variables("x ${CLI_TOOLS_XTASK_MISSING}", &context).expect_err("should fail");
        assert!(error.to_string().contains("CLI_TOOLS_XTASK_MISSING"));
        assert!(expand_variables("${unclosed", &context).is_err());
        assert!(expand_variables("${bad-name}", &context).is_err());
        assert_eq!(
            expand_variables("no variables", &context).expect("should expand"),
            "no variables"
        );
    }

    #[test]
    fn applies_profile_task_and_step_environment_in_order() {
        let context = context_with_variables(&[("VALUE", &["from-variable"])]);
        let profile = EnvProfile {
            set: BTreeMap::from([
                ("A".to_owned(), "profile".to_owned()),
                ("B".to_owned(), "profile".to_owned()),
            ]),
            remove: vec!["DATABASE_URL".to_owned()],
        };
        let task_env = BTreeMap::from([("B".to_owned(), "task".to_owned())]);
        let step = CommandStepConfig {
            argv: vec!["tool".to_owned()],
            cwd: Some("web".to_owned()),
            env: BTreeMap::from([("C".to_owned(), "${VALUE}".to_owned())]),
            pipe_through: vec!["xcbeautify".to_owned()],
        };
        let spec =
            materialize_step(&step, &context, Path::new("/project"), &profile, &task_env).expect("should materialize");
        assert_eq!(spec.cwd, Path::new("/project/web"));
        assert_eq!(spec.env_set.get("A").map(String::as_str), Some("profile"));
        assert_eq!(spec.env_set.get("B").map(String::as_str), Some("task"));
        assert_eq!(spec.env_set.get("C").map(String::as_str), Some("from-variable"));
        assert_eq!(spec.env_set.get("XTASK_TASK_ID").map(String::as_str), Some("task"));
        assert_eq!(spec.env_remove, ["DATABASE_URL"]);
        assert_eq!(spec.pipe_through, ["xcbeautify"]);
    }

    #[test]
    fn summarizes_steps_with_pipes() {
        let steps = vec![
            CommandStepConfig {
                argv: vec!["make".to_owned(), "build".to_owned()],
                ..CommandStepConfig::default()
            },
            CommandStepConfig {
                argv: vec!["xcodebuild".to_owned(), "test".to_owned()],
                pipe_through: vec!["xcbeautify".to_owned()],
                ..CommandStepConfig::default()
            },
        ];
        assert_eq!(
            summarize_steps(&steps),
            "make build && xcodebuild test 2>&1 | xcbeautify"
        );
    }

    #[test]
    fn names_flag_environment_variables() {
        assert_eq!(flag_env_name("sign-in"), "XTASK_FLAG_SIGN_IN");
        assert_eq!(flag_env_name("all"), "XTASK_FLAG_ALL");
    }

    #[test]
    fn rapid_run_ids_are_distinct() {
        assert_ne!(next_run_id(), next_run_id());
    }
}

#[cfg(test)]
mod test_exports {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn collects_variables_and_notes_from_export_files() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let exports = ExportFiles::for_log(&temp.path().join("prepare.log"));
        std::fs::write(&exports.env, "SERIAL=emulator-5554\nTARGET=a\nTARGET=b\n\n").expect("should write");
        std::fs::write(&exports.notes, "Coverage: target/cov/index.html\n").expect("should write");

        let context = context_with_variables(&[]);
        exports.collect(&context).expect("should collect");
        assert_eq!(context.variable("SERIAL"), Some(vec!["emulator-5554".to_owned()]));
        assert_eq!(context.variable("TARGET"), Some(vec!["a".to_owned(), "b".to_owned()]));
        let notes = context.shared.lock().expect("lock").notes.clone();
        assert_eq!(notes, ["Coverage: target/cov/index.html"]);

        exports.reset().expect("should reset");
        assert!(!exports.env.exists() && !exports.notes.exists());
        exports.reset().expect("reset of missing files should succeed");
    }

    #[test]
    fn rejects_malformed_export_lines() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let exports = ExportFiles::for_log(&temp.path().join("task.log"));
        std::fs::write(&exports.env, "not a pair\n").expect("should write");
        assert!(exports.collect(&context_with_variables(&[])).is_err());
    }
}

#[cfg(test)]
mod test_builtin_command_checks {
    use std::sync::atomic::{AtomicBool, Ordering};

    use cli_tools_common::test_support::TempTree;

    use super::test_helpers::*;
    use super::*;

    /// Run one builtin and return its outcome and whether its action was invoked.
    fn run_builtin(command_checks: &str, dry_run: bool) -> (TaskOutcome, bool) {
        let tree = TempTree::new();
        let raw = format!("[[tasks]]\nid = 'setup'\nlabel = 'Setup'\nbuiltin = 'record-call'\n{command_checks}");
        let task_file = TaskFile::load(&tree.file_with("xtask.toml", &raw)).unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let action_called = Arc::clone(&called);
        let builtin: Arc<dyn Builtin> = Arc::new(move |context: &TaskContext, _: &Path| {
            action_called.store(true, Ordering::SeqCst);
            Ok(if context.dry_run {
                TaskActionResult::DryRun
            } else {
                TaskActionResult::Passed
            })
        });
        let options = RunOptions {
            dry_run,
            ..RunOptions::default()
        };
        let tasks = plan(
            &task_file,
            tree.path(),
            &options,
            &BTreeMap::from([("record-call".to_owned(), builtin)]),
            Platform::current(),
            false,
        )
        .unwrap();
        let mut context = context_with_variables(&[]);
        context.repo_root = tree.path().to_path_buf();
        context.log_dir = tree.join("target/logs");
        context.dry_run = dry_run;
        let summary = run_schedule(tasks, &context, 1, false, "all").unwrap();
        (summary.reports[0].outcome.clone(), called.load(Ordering::SeqCst))
    }

    /// A missing required command fails the task with its configured installation hint.
    #[test]
    fn missing_required_command_prevents_builtin_execution() {
        let (outcome, called) = run_builtin(
            "require_commands = [{ name = 'cli-tools-xtask-test-missing-required-8pkw', hint = 'Install the testing tool' }]",
            false,
        );
        assert_eq!(outcome, TaskOutcome::Failed("Install the testing tool".to_owned()));
        assert!(!called);
    }

    /// A missing optional command skips the builtin before checking required commands.
    #[test]
    fn missing_optional_command_prevents_builtin_execution() {
        let (outcome, called) = run_builtin(
            "skip_if_missing = 'cli-tools-xtask-test-missing-optional-8pkw'\n\
             require_commands = ['cli-tools-xtask-test-missing-required-8pkw']",
            false,
        );
        assert_eq!(
            outcome,
            TaskOutcome::Skipped("cli-tools-xtask-test-missing-optional-8pkw not found".to_owned())
        );
        assert!(!called);
    }

    /// Dry runs still invoke the builtin so it can export placeholders without external tools.
    #[test]
    fn dry_run_ignores_builtin_command_checks() {
        let (outcome, called) = run_builtin(
            "skip_if_missing = 'cli-tools-xtask-test-missing-optional-8pkw'\n\
             require_commands = ['cli-tools-xtask-test-missing-required-8pkw']",
            true,
        );
        assert_eq!(outcome, TaskOutcome::DryRun);
        assert!(called);
    }
}

#[cfg(test)]
mod test_platform_tasks {
    use super::*;

    const TASK_FILE: &str = "[flags.all]\n\
                             [tasks.everywhere]\nlabel = 'Everywhere'\ncommand = ['true']\n\
                             [tasks.mac]\nlabel = 'Mac'\nplatforms = ['macos']\ncommand = ['true']\n\
                             [tasks.linux]\nlabel = 'Linux'\nplatforms = ['linux']\ncommand = ['true']\n\
                             [tasks.windows]\nlabel = 'Windows'\nplatforms = ['windows']\ncommand = ['true']\n\
                             [tasks.unix]\nlabel = 'Unix'\nplatforms = ['unix']\ncommand = ['true']\n\
                             [tasks.desktop]\nlabel = 'Desktop'\nplatforms = ['macos', 'windows']\ncommand = ['true']\n\
                             [tasks.unix-all]\nlabel = 'Unix all'\nplatforms = ['unix']\nwhen = 'all'\ncommand = ['true']\n";

    /// IDs of the tasks a run would plan on `platform`, with the `all` flag set to `all`.
    fn planned_ids(platform: Platform, all: bool) -> Vec<String> {
        let task_file = TaskFile::from_toml_str(TASK_FILE).unwrap();
        let options = RunOptions {
            flags: BTreeMap::from([("all".to_owned(), all)]),
            ..RunOptions::default()
        };
        plan(&task_file, Path::new("."), &options, &BTreeMap::new(), platform, false)
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect()
    }

    #[test]
    fn plans_only_the_tasks_of_the_platform() {
        assert_eq!(
            planned_ids(Platform::MacOs, false),
            ["everywhere", "mac", "unix", "desktop"]
        );
        assert_eq!(planned_ids(Platform::Linux, false), ["everywhere", "linux", "unix"]);
        assert_eq!(
            planned_ids(Platform::Windows, false),
            ["everywhere", "windows", "desktop"]
        );
        assert_eq!(planned_ids(Platform::Unsupported, false), ["everywhere"]);
    }

    #[test]
    fn platforms_and_when_must_both_hold() {
        assert_eq!(
            planned_ids(Platform::MacOs, true),
            ["everywhere", "mac", "unix", "desktop", "unix-all"]
        );
        assert_eq!(
            planned_ids(Platform::Linux, true),
            ["everywhere", "linux", "unix", "unix-all"]
        );
        assert_eq!(
            planned_ids(Platform::Windows, true),
            ["everywhere", "windows", "desktop"]
        );
        assert_eq!(planned_ids(Platform::Unsupported, true), ["everywhere"]);
    }

    #[test]
    fn built_in_platform_conditions_match_like_platforms() {
        let conditions = |platform: Platform| {
            let flags = BTreeMap::new();
            let context = ConditionContext {
                flags: &flags,
                conditions: BTreeMap::new(),
                platform,
                dry_run: false,
                is_ci: false,
            };
            ["macos", "linux", "windows", "unix"].map(|name| context.is_enabled(Some(name)).unwrap())
        };
        assert_eq!(conditions(Platform::MacOs), [true, false, false, true]);
        assert_eq!(conditions(Platform::Linux), [false, true, false, true]);
        assert_eq!(conditions(Platform::Windows), [false, false, true, false]);
        assert_eq!(conditions(Platform::Unsupported), [false; 4]);
    }
}

#[cfg(test)]
mod test_platform_errors {
    use super::*;

    const TASK_FILE: &str = "[flags.all]\n\
                             [groups.apple]\ntasks = ['mac']\n\
                             [tasks.mac]\nlabel = 'Mac'\nplatforms = ['macos']\ncommand = ['true']\n\
                             [tasks.unix-all]\nlabel = 'Unix all'\nplatforms = ['macos', 'linux']\nwhen = 'all'\ncommand = ['true']\n\
                             [tasks.needs-mac]\nlabel = 'Needs mac'\ndeps = ['mac']\ncommand = ['true']\n\
                             [tasks.needs-all]\nlabel = 'Needs all'\ndeps = ['unix-all']\ncommand = ['true']\n\
                             [tasks.after-mac]\nlabel = 'After mac'\nafter = ['mac']\ncommand = ['true']\n";

    /// IDs of the tasks that naming `task_id` plans on `platform` without any flags, or the error message.
    fn plan_task(task_id: &str, platform: Platform) -> std::result::Result<Vec<String>, String> {
        let task_file = TaskFile::from_toml_str(TASK_FILE).unwrap();
        let options = RunOptions {
            flags: BTreeMap::from([("all".to_owned(), false)]),
            task_ids: vec![task_id.to_owned()],
            ..RunOptions::default()
        };
        plan(&task_file, Path::new("."), &options, &BTreeMap::new(), platform, false)
            .map(|tasks| tasks.into_iter().map(|task| task.id).collect())
            .map_err(|error| error.to_string())
    }

    #[test]
    fn named_task_of_another_platform_names_both_platforms() {
        assert_eq!(plan_task("mac", Platform::MacOs).unwrap(), ["mac"]);
        assert_eq!(
            plan_task("mac", Platform::Windows).unwrap_err(),
            "Task 'mac' only runs on macos, not on windows"
        );
        assert_eq!(
            plan_task("mac", Platform::Unsupported).unwrap_err(),
            "Task 'mac' only runs on macos, not on an unsupported platform"
        );
    }

    #[test]
    fn platform_is_reported_before_the_when_condition() {
        assert_eq!(
            plan_task("unix-all", Platform::Windows).unwrap_err(),
            "Task 'unix-all' only runs on macos, linux, not on windows"
        );
        assert_eq!(
            plan_task("unix-all", Platform::Linux).unwrap_err(),
            "Task 'unix-all' does not run with the current flags, it runs when: (macos || linux) && all"
        );
    }

    #[test]
    fn dependency_on_a_task_of_another_platform_names_both_platforms() {
        assert_eq!(plan_task("needs-mac", Platform::MacOs).unwrap(), ["mac", "needs-mac"]);
        assert_eq!(
            plan_task("needs-mac", Platform::Linux).unwrap_err(),
            "Task 'needs-mac' depends on 'mac', which only runs on macos, not on linux. \
             Limit 'needs-mac' to the same 'platforms', \
             or use 'after' for an ordering that only applies when both tasks run."
        );
    }

    #[test]
    fn dependency_turned_off_by_its_when_condition_names_the_flags() {
        let error = plan_task("needs-all", Platform::Linux).unwrap_err();
        assert!(
            error.contains("'unix-all', which is not enabled for the current flags"),
            "{error}"
        );
        let error = plan_task("needs-all", Platform::Windows).unwrap_err();
        assert!(error.contains("only runs on macos, linux, not on windows"), "{error}");
    }

    #[test]
    fn ordering_after_a_task_of_another_platform_is_dropped() {
        assert_eq!(plan_task("after-mac", Platform::Windows).unwrap(), ["after-mac"]);
    }

    #[test]
    fn group_leaves_out_the_tasks_of_another_platform() {
        let task_file = TaskFile::from_toml_str(TASK_FILE).unwrap();
        let options = RunOptions {
            flags: BTreeMap::from([("all".to_owned(), false)]),
            groups: vec!["apple".to_owned()],
            ..RunOptions::default()
        };
        let planned = |platform: Platform| {
            plan(&task_file, Path::new("."), &options, &BTreeMap::new(), platform, false)
                .unwrap()
                .len()
        };
        assert_eq!(planned(Platform::MacOs), 1);
        assert_eq!(planned(Platform::Windows), 0);
    }
}

#[cfg(test)]
mod test_optional_tasks {
    use cli_tools_common::test_support::TempTree;

    use super::test_helpers::*;
    use super::*;
    use crate::scheduler::RunSummary;

    const MISSING_TOOL: &str = "cli-tools-xtask-test-missing-optional-8pkw";

    /// Run every task of `raw` one at a time and return the summary.
    fn run_task_file(raw: &str) -> RunSummary {
        let tree = TempTree::new();
        let task_file = TaskFile::load(&tree.file_with("xtask.toml", raw)).unwrap();
        let tasks = plan(
            &task_file,
            tree.path(),
            &RunOptions::default(),
            &BTreeMap::new(),
            Platform::current(),
            false,
        )
        .unwrap();
        let mut context = context_with_variables(&[]);
        context.repo_root = tree.path().to_path_buf();
        context.log_dir = tree.join("target/logs");
        std::fs::create_dir_all(&context.log_dir).unwrap();
        run_schedule(tasks, &context, 1, false, "all").unwrap()
    }

    #[test]
    fn optional_task_with_missing_program_is_skipped_with_a_warning() {
        let summary = run_task_file(&format!(
            "[tasks.prose]\nlabel = 'Prose'\noptional = true\ncommand = ['{MISSING_TOOL}', '--check']"
        ));
        assert_eq!(
            summary.reports[0].outcome,
            TaskOutcome::Skipped(format!("{MISSING_TOOL} not found"))
        );
        assert_eq!(summary.warnings, [format!("Skipped prose, {MISSING_TOOL} not found")]);
        assert!(summary.is_success());
    }

    #[test]
    fn missing_program_of_a_later_step_skips_the_whole_task() {
        let summary = run_task_file(&format!(
            "[tasks.checks]\n\
             label = 'Checks'\n\
             optional = true\n\
             commands = [{{ argv = ['cargo', '--version'] }}, {{ argv = ['{MISSING_TOOL}'] }}]"
        ));
        assert_eq!(
            summary.reports[0].outcome,
            TaskOutcome::Skipped(format!("{MISSING_TOOL} not found"))
        );
    }

    #[test]
    fn skip_if_missing_hint_is_part_of_the_warning() {
        let summary = run_task_file(&format!(
            "[tasks.order]\n\
             label = 'Item order'\n\
             skip_if_missing = {{ name = '{MISSING_TOOL}', hint = 'Install it with: cargo install --locked rsorder' }}\n\
             command = ['cargo', '--version']"
        ));
        assert_eq!(
            summary.warnings,
            [format!(
                "Skipped order, {MISSING_TOOL} not found. Install it with: cargo install --locked rsorder"
            )]
        );
    }

    #[test]
    fn optional_task_with_installed_programs_runs() {
        let summary =
            run_task_file("[tasks.version]\nlabel = 'Version'\noptional = true\ncommand = ['cargo', '--version']");
        assert_eq!(summary.reports[0].outcome, TaskOutcome::Passed);
        assert_eq!(summary.warnings, [] as [std::string::String; 0]);
    }

    #[test]
    fn missing_program_of_a_required_task_still_fails() {
        let summary = run_task_file(&format!("[tasks.prose]\nlabel = 'Prose'\ncommand = ['{MISSING_TOOL}']"));
        assert!(summary.reports[0].outcome.is_failure());
        assert_eq!(summary.warnings, [] as [std::string::String; 0]);
    }
}

#[cfg(test)]
mod test_skipped_tasks {
    use cli_tools_common::test_support::TempTree;

    use super::test_helpers::*;
    use super::*;

    /// A task ordered after a skipped task still runs, even when the run stops at the first failure,
    /// which is what lets the lock file update run when `cargo upgrade` is missing.
    #[test]
    fn skipped_task_does_not_hold_back_a_task_ordered_after_it() {
        let tree = TempTree::new();
        let raw = "[groups.update]\n\
                   tasks = ['upgrade', 'update']\n\
                   fail_fast = true\n\
                   [tasks.upgrade]\n\
                   label = 'Upgrade'\n\
                   builtin = 'skip'\n\
                   [tasks.update]\n\
                   label = 'Update'\n\
                   after = ['upgrade']\n\
                   builtin = 'pass'\n";
        let task_file = TaskFile::load(&tree.file_with("xtask.toml", raw)).unwrap();
        let skip: Arc<dyn Builtin> =
            Arc::new(|_: &TaskContext, _: &Path| Ok(TaskActionResult::Skipped("cargo-upgrade not found".to_owned())));
        let pass: Arc<dyn Builtin> = Arc::new(|_: &TaskContext, _: &Path| Ok(TaskActionResult::Passed));
        let builtins = BTreeMap::from([("skip".to_owned(), skip), ("pass".to_owned(), pass)]);
        let options = RunOptions {
            groups: vec!["update".to_owned()],
            ..RunOptions::default()
        };
        let tasks = plan(&task_file, tree.path(), &options, &builtins, Platform::current(), false).unwrap();
        let mut context = context_with_variables(&[]);
        context.repo_root = tree.path().to_path_buf();
        context.log_dir = tree.join("target/logs");
        let summary = run_schedule(tasks, &context, 1, true, "update").unwrap();
        let outcomes: BTreeMap<&str, &TaskOutcome> = summary
            .reports
            .iter()
            .map(|report| (report.id.as_str(), &report.outcome))
            .collect();
        assert_eq!(
            outcomes["upgrade"],
            &TaskOutcome::Skipped("cargo-upgrade not found".to_owned())
        );
        assert_eq!(outcomes["update"], &TaskOutcome::Passed);
        assert!(summary.is_success());
    }
}

#[cfg(test)]
mod test_conditions_and_scopes {
    use super::*;

    const TASK_FILE: &str = r#"
        [flags.all]
        implies = ["web"]
        [flags.web]
        [flags.sign-in]
        [flags.ios]
        [flags.android]

        [conditions]
        sign-in-ios = "ios || (sign-in && !android && macos)"

        [scopes.mobile]
        includes = ["ios", "android"]

        [[tasks]]
        id = "always"
        label = "Always"
        scopes = ["rust"]
        command = ["true"]

        [[tasks]]
        id = "web-tests"
        label = "Web"
        when = "web"
        scopes = ["web"]
        command = ["true"]
        after = ["always"]

        [[tasks]]
        id = "ios-sign-in"
        label = "iOS sign-in"
        when = "sign-in-ios"
        scopes = ["ios"]
        command = ["true"]
        after = ["web-tests"]
    "#;

    fn enabled_ids(flags: &[&str], dry_run: bool) -> Vec<String> {
        let task_file = TaskFile::from_toml_str(TASK_FILE).expect("should parse");
        task_file.validate(&BTreeSet::new()).expect("should validate");
        let given = flags.iter().map(|flag| ((*flag).to_owned(), true)).collect();
        let resolved = crate::cli::resolve_flags(&task_file, &given, Platform::current()).expect("should resolve");
        let context = ConditionContext {
            flags: &resolved,
            conditions: task_file.parsed_conditions().expect("should parse conditions"),
            platform: Platform::current(),
            dry_run,
            is_ci: false,
        };
        build_tasks(&task_file, &context, Path::new("/project"), &BTreeMap::new())
            .expect("should build")
            .into_iter()
            .map(|task| task.id)
            .collect()
    }

    #[test]
    fn enables_tasks_from_flags_implied_flags_and_named_conditions() {
        assert_eq!(enabled_ids(&[], false), ["always"]);
        assert_eq!(enabled_ids(&["all"], false), ["always", "web-tests"]);
        assert_eq!(enabled_ids(&["ios"], false), ["always", "ios-sign-in"]);
        let sign_in_only = enabled_ids(&["sign-in"], false);
        assert_eq!(
            sign_in_only.contains(&"ios-sign-in".to_owned()),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn soft_dependencies_only_apply_to_active_tasks() {
        let task_file = TaskFile::from_toml_str(TASK_FILE).expect("should parse");
        let given = BTreeMap::from([("ios".to_owned(), true)]);
        let flags = crate::cli::resolve_flags(&task_file, &given, Platform::current()).expect("should resolve");
        let context = ConditionContext {
            flags: &flags,
            conditions: task_file.parsed_conditions().expect("should parse conditions"),
            platform: Platform::current(),
            dry_run: false,
            is_ci: false,
        };
        let mut tasks =
            build_tasks(&task_file, &context, Path::new("/project"), &BTreeMap::new()).expect("should build");
        resolve_selected_dependencies(&task_file, Platform::current(), &mut tasks).expect("should resolve");
        let ios = tasks
            .iter()
            .find(|task| task.id == "ios-sign-in")
            .expect("ios task should be enabled");
        assert!(
            ios.after.is_empty(),
            "web-tests is inactive, so the soft dependency is dropped"
        );
    }

    #[test]
    fn explains_hard_dependency_on_disabled_task() {
        let raw = format!(
            "{TASK_FILE}\n[[tasks]]\nid = \"needs-web\"\nlabel = \"Needs web\"\ndeps = [\"web-tests\"]\ncommand = [\"true\"]\n"
        );
        let task_file = TaskFile::from_toml_str(&raw).expect("should parse");
        let flags =
            crate::cli::resolve_flags(&task_file, &BTreeMap::new(), Platform::current()).expect("should resolve");
        let context = ConditionContext {
            flags: &flags,
            conditions: task_file.parsed_conditions().expect("should parse conditions"),
            platform: Platform::current(),
            dry_run: false,
            is_ci: false,
        };
        let mut tasks =
            build_tasks(&task_file, &context, Path::new("/project"), &BTreeMap::new()).expect("should build");
        let error = resolve_selected_dependencies(&task_file, Platform::current(), &mut tasks)
            .expect_err("a hard dependency on a disabled task should fail");
        assert!(error.to_string().contains("'web-tests', which is not enabled"));
    }
}
