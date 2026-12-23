//! The `xtask.toml` task file: discovery, schema, and validation.
//!
//! The task file is searched for in the current directory and its parents,
//! stopping at the root of the git repository the current directory is in.
//! It declares project flags, named conditions, scopes, task groups, environment profiles, and the task graph.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::clean::RepoCleanConfig;
use crate::condition::{BUILTIN_CONDITIONS, Condition};
use crate::platform::{PlatformSelector, join_selectors};

/// Default task file name searched for in the current directory and its parents.
pub const TASK_FILE_NAME: &str = "xtask.toml";

/// Short options used by the generic command line arguments, which task file flags cannot use.
pub const RESERVED_SHORT_FLAGS: &[char] = &['C', 'd', 'f', 'h', 'j', 'K', 'O', 'S', 'T', 'v', 'V'];

/// Long options used by the generic command line arguments, which task file flags cannot use.
pub const RESERVED_LONG_FLAGS: &[&str] = &[
    "color",
    "config",
    "dryrun",
    "fail-fast",
    "help",
    "jobs",
    "output",
    "scope",
    "tail-lines",
    "verbose",
    "version",
];

/// Names of the subcommands, which cannot be used as task IDs or group names.
const SUBCOMMANDS: &[&str] = &["clean", "completion", "list"];

/// Root structure deserialized from `xtask.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskFile {
    /// Runner settings.
    #[serde(default)]
    pub settings: Settings,
    /// Project specific boolean command line flags keyed by long name.
    #[serde(default)]
    pub flags: BTreeMap<String, FlagConfig>,
    /// Named boolean expressions usable in task `when` filters.
    #[serde(default)]
    pub conditions: BTreeMap<String, String>,
    /// Scopes that include other scopes for `--scope`.
    #[serde(default)]
    pub scopes: BTreeMap<String, ScopeConfig>,
    /// Task groups with their help text and settings, keyed by group name.
    #[serde(default)]
    pub groups: BTreeMap<String, GroupConfig>,
    /// Named sets of environment changes applied to tasks with `env_profile`.
    #[serde(default)]
    pub env_profiles: BTreeMap<String, EnvProfile>,
    /// Task definitions in task file order,
    /// from `[tasks.<id>]` tables keyed by task ID or from a `[[tasks]]` array.
    #[serde(default, deserialize_with = "deserialize_tasks")]
    pub tasks: Vec<TaskConfig>,
    /// Settings of the built-in Rust tasks merged into the task file of a Rust project.
    #[serde(default)]
    pub rust_preset: RustPresetConfig,
    /// Settings of the built-in cache checking and cleanup tasks and `xtask clean`.
    #[serde(default)]
    pub clean: RepoCleanConfig,
}

/// The `[settings]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Log directory relative to the project root (default: `target/xtask-logs`).
    pub log_dir: Option<String>,
    /// Default maximum number of concurrent tasks.
    pub jobs: Option<usize>,
    /// Command shown in the re-run hint of a failed task (default: `xtask`).
    pub rerun_prefix: Option<String>,
    /// Project specific runner the generic `xtask` binary hands the run over to,
    /// for example `["cargo", "run", "--quiet", "--package", "xtask", "--"]`.
    #[serde(default)]
    pub runner: Vec<String>,
    /// Group whose tasks a run without task IDs or group names includes besides the ungrouped tasks.
    pub default_group: Option<String>,
}

/// The `[rust_preset]` table.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustPresetConfig {
    /// Merge the built-in Rust tasks into the task file when the project root has a `Cargo.toml` (default: true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Commit message of the version bump, where `{version}` is replaced with the new version.
    pub commit_message: Option<String>,
    /// Commit message of the dependency update in the `update` group (default: "cargo update").
    pub update_commit_message: Option<String>,
}

/// One `[flags.<name>]` entry.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlagConfig {
    /// Optional single character short option.
    pub short: Option<char>,
    /// Help text shown in `--help`.
    #[serde(default)]
    pub help: String,
    /// Other flags turned on together with this one.
    #[serde(default)]
    pub implies: Vec<String>,
    /// Flags that must also be on when this one is.
    #[serde(default)]
    pub requires: Vec<String>,
    /// Platforms the flag is supported on (`macos`, `linux`, `windows`, or `unix` for both macOS and Linux),
    /// empty for all.
    #[serde(default)]
    pub platforms: Vec<PlatformSelector>,
}

/// One `[scopes.<name>]` entry.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeConfig {
    /// Other scopes whose tasks also belong to this scope.
    #[serde(default)]
    pub includes: Vec<String>,
}

/// One `[groups.<name>]` entry.
///
/// The group lists the IDs of the tasks it runs in `tasks`, and a task can be listed in several groups.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    /// Help text shown in the task group list of `--help`.
    #[serde(default)]
    pub help: String,
    /// Maximum number of concurrent tasks when this group is selected, unless `--jobs` is given.
    pub jobs: Option<usize>,
    /// Stop starting new tasks after the first failure when this group is selected.
    #[serde(default)]
    pub fail_fast: bool,
    /// IDs of the tasks this group runs.
    #[serde(default)]
    pub tasks: Vec<String>,
}

/// One `[env_profiles.<name>]` entry.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvProfile {
    /// Environment variables to set.
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    /// Environment variables to remove.
    #[serde(default)]
    pub remove: Vec<String>,
}

/// Declarative definition of one task in `xtask.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskConfig {
    /// Unique identifier for this task, the table key in the `[tasks.<id>]` form.
    #[serde(default)]
    pub id: String,
    /// Human readable description shown in status lines.
    pub label: String,
    /// Scheduling priority (1 = highest, runs first; larger values run later; default: 5).
    #[serde(default = "default_priority")]
    pub priority: u32,
    /// Hard prerequisite task IDs (must be active and pass before this task starts).
    #[serde(default)]
    pub deps: Vec<String>,
    /// Soft ordering dependencies (waited on only when the referenced task is active).
    #[serde(default)]
    pub after: Vec<String>,
    /// Arbitrary exclusive resource lock names held while this task runs.
    #[serde(default)]
    pub locks: Vec<String>,
    /// Scope tags for `--scope`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Groups that list this task, empty for a task that runs when no group or task is named.
    ///
    /// Filled from the `tasks` lists of `[groups]` when the task file is parsed.
    #[serde(skip)]
    pub groups: Vec<String>,
    /// Condition expression that must hold for this task to be included (default: always).
    pub when: Option<String>,
    /// Platforms the task runs on (`macos`, `linux`, `windows`, or `unix` for both macOS and Linux), empty for all.
    ///
    /// On other platforms the task is left out like a task whose `when` condition is off.
    #[serde(default)]
    pub platforms: Vec<PlatformSelector>,
    /// Project flags the task reads while it runs, besides the ones its `when` names,
    /// for example a builtin calling `context.flag` or a command reading `XTASK_FLAG_<NAME>`.
    ///
    /// The help of the task and its groups shows these flags.
    #[serde(default)]
    pub flags: Vec<String>,
    /// Commands that must exist on `PATH` before executing.
    #[serde(default)]
    pub require_commands: Vec<RequiredCommandConfig>,
    /// Command whose absence from `PATH` skips the task with a warning instead of failing it,
    /// either `"tool"` or `{ name = "tool", hint = "..." }` with an installation hint for the warning.
    pub skip_if_missing: Option<RequiredCommandConfig>,
    /// Skip the task with a warning when the program of one of its command steps is not on `PATH`,
    /// for tools that not every developer has installed, such as `slb` or `rsorder`.
    ///
    /// Programs given as a path or through a `${NAME}` variable are not checked.
    #[serde(default)]
    pub optional: bool,
    /// Name of an `[env_profiles]` entry applied to every command step.
    pub env_profile: Option<String>,
    /// Extra environment variables set for every command step.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Extra summary lines printed when the task passes (for example, coverage report paths).
    #[serde(default)]
    pub notes: Vec<String>,
    /// Name of a builtin registered by a project specific runner (mutually exclusive with `command`/`commands`).
    pub builtin: Option<String>,
    /// Single command argv shorthand.
    pub command: Option<Vec<String>>,
    /// Ordered list of command steps executed sequentially inside this task.
    #[serde(default)]
    pub commands: Vec<CommandStepConfig>,
    /// Optional summary override for `--dryrun`.
    pub dry_run_summary: Option<String>,
}

/// One subprocess step inside a declarative task.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandStepConfig {
    /// Executable and arguments (`argv[0]` is the program).
    pub argv: Vec<String>,
    /// Optional working directory relative to the project root.
    pub cwd: Option<String>,
    /// Extra environment variables set for this step.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Command that combined stdout and stderr are piped through while keeping the step's exit status,
    /// for example `["xcbeautify"]`. Output is not piped when the command is missing.
    #[serde(default)]
    pub pipe_through: Vec<String>,
}

/// Task file location and the project root its relative paths resolve against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskFileLocation {
    /// Absolute path to the task file.
    pub path: PathBuf,
    /// Directory containing the task file.
    pub root: PathBuf,
}

/// Command entry of `require_commands` and `skip_if_missing`, either `"tool"` or `{ name = "tool", hint = "..." }`.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum RequiredCommandConfig {
    /// Bare command name using the default error message.
    Name(String),
    /// Command name paired with a custom installation hint.
    Detailed {
        /// Executable name on `PATH`.
        name: String,
        /// Custom message shown when the executable is absent, such as how to install it.
        hint: String,
    },
}

impl TaskFile {
    /// Load and parse a task file from disk.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or contains invalid TOML or unknown fields.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
        Self::from_toml_str(&raw).with_context(|| format!("Invalid task file {}", path.display()))
    }

    /// Parse a task file from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid TOML or unknown fields.
    ///
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let mut task_file: Self = toml::from_str(raw)?;
        task_file.assign_task_groups();
        Ok(task_file)
    }

    /// Check flags, conditions, groups, environment profiles, and tasks for consistency.
    ///
    /// `builtins` lists the builtin names the running binary provides.
    ///
    /// # Errors
    ///
    /// Returns an error describing the first problem found.
    pub fn validate(&self, builtins: &BTreeSet<String>) -> Result<()> {
        if self.settings.jobs == Some(0) {
            bail!("settings.jobs must be at least 1");
        }
        if self
            .settings
            .runner
            .first()
            .is_some_and(|program| program.trim().is_empty())
        {
            bail!("settings.runner program name cannot be empty");
        }
        self.validate_flags()?;
        let conditions = self.parsed_conditions()?;
        Self::validate_condition_cycles(&conditions)?;
        for task in &self.tasks {
            self.validate_task(task, builtins)?;
        }
        self.validate_task_graph()?;
        self.validate_groups()?;
        self.clean.validate()?;
        Ok(())
    }

    /// Parse every named condition, checking that it only refers to known identifiers.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid expression, an unknown identifier, or a name clashing with a flag.
    pub fn parsed_conditions(&self) -> Result<BTreeMap<String, Condition>> {
        let mut parsed = BTreeMap::new();
        for (name, expression) in &self.conditions {
            if self.flags.contains_key(name) || BUILTIN_CONDITIONS.contains(&name.as_str()) {
                bail!("Condition '{name}' has the same name as a flag or a built-in condition");
            }
            let condition =
                Condition::parse(expression).with_context(|| format!("Invalid expression for condition '{name}'"))?;
            self.check_identifiers(&condition, &format!("condition '{name}'"))?;
            parsed.insert(name.clone(), condition);
        }
        Ok(parsed)
    }

    /// Every scope name that is declared in `[scopes]` or used by a task.
    #[must_use]
    pub fn known_scopes(&self) -> BTreeSet<&str> {
        self.scopes
            .iter()
            .flat_map(|(name, scope)| std::iter::once(name.as_str()).chain(scope.includes.iter().map(String::as_str)))
            .chain(
                self.tasks
                    .iter()
                    .flat_map(|task| task.scopes.iter().map(String::as_str)),
            )
            .collect()
    }

    /// Every group name declared in `[groups]`.
    #[must_use]
    pub fn known_groups(&self) -> BTreeSet<&str> {
        self.groups.keys().map(String::as_str).collect()
    }

    /// Settings of the named group, the defaults for an unknown group.
    #[must_use]
    pub fn group(&self, name: &str) -> GroupConfig {
        self.groups.get(name).cloned().unwrap_or_default()
    }

    /// The scope itself plus every scope it includes, directly or through other scopes.
    #[must_use]
    pub fn expand_scope(&self, scope: &str) -> BTreeSet<String> {
        let mut expanded = BTreeSet::new();
        let mut pending = vec![scope.to_owned()];
        while let Some(name) = pending.pop() {
            if expanded.insert(name.clone())
                && let Some(config) = self.scopes.get(&name)
            {
                pending.extend(config.includes.iter().cloned());
            }
        }
        expanded
    }

    /// Record on each task the groups whose `tasks` list names it, in group name order.
    pub(crate) fn assign_task_groups(&mut self) {
        for task in &mut self.tasks {
            task.groups.clear();
        }
        for (name, group) in &self.groups {
            for task in self.tasks.iter_mut().filter(|task| group.tasks.contains(&task.id)) {
                task.groups.push(name.clone());
            }
        }
    }

    /// Validate project flag names, short options, and cross-references.
    fn validate_flags(&self) -> Result<()> {
        let mut shorts = BTreeMap::new();
        for (name, flag) in &self.flags {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
                || name.starts_with('-')
            {
                bail!("Flag name '{name}' must contain only letters, digits, and dashes");
            }
            if RESERVED_LONG_FLAGS.contains(&name.as_str()) {
                bail!("Flag '--{name}' is reserved by xtask");
            }
            if BUILTIN_CONDITIONS.contains(&name.as_str()) {
                bail!("Flag '{name}' has the same name as a built-in condition");
            }
            if let Some(short) = flag.short {
                if !short.is_ascii_alphanumeric() {
                    bail!("Short option '{short}' of flag '{name}' must be a letter or digit");
                }
                if RESERVED_SHORT_FLAGS.contains(&short) {
                    bail!("Short option '-{short}' of flag '{name}' is reserved by xtask");
                }
                if let Some(other) = shorts.insert(short, name) {
                    bail!("Flags '{other}' and '{name}' both use the short option '-{short}'");
                }
            }
            for referenced in flag.implies.iter().chain(&flag.requires) {
                if !self.flags.contains_key(referenced) {
                    bail!("Flag '{name}' refers to unknown flag '{referenced}'");
                }
            }
        }
        Ok(())
    }

    /// Validate a single task definition, its dependencies, conditions, and commands.
    fn validate_task(&self, task: &TaskConfig, builtins: &BTreeSet<String>) -> Result<()> {
        if SUBCOMMANDS.contains(&task.id.as_str()) {
            bail!(
                "Task ID '{}' is reserved for the xtask subcommand of the same name",
                task.id
            );
        }
        if task.id.is_empty() || task.id.starts_with('-') {
            bail!("Task ID '{}' must not be empty or start with a dash", task.id);
        }
        // The ID names the task's log file, so it has to be a plain cross-platform file name.
        if task.id.contains(['/', '\\', '<', '>', ':', '"', '|', '?', '*']) || task.id == "." || task.id == ".." {
            bail!(
                "Task ID '{}' must not contain path separators or invalid filename characters, or be '.' or '..'",
                task.id
            );
        }
        if let Some(expression) = &task.when {
            let condition =
                Condition::parse(expression).with_context(|| format!("Invalid 'when' for task '{}'", task.id))?;
            self.check_identifiers(&condition, &format!("task '{}'", task.id))?;
        }
        if let Some(flag) = task.flags.iter().find(|flag| !self.flags.contains_key(*flag)) {
            bail!("Task '{}' lists unknown flag '{flag}' in flags", task.id);
        }
        if let Some(profile) = &task.env_profile
            && !self.env_profiles.contains_key(profile)
        {
            bail!("Task '{}' uses unknown env_profile '{profile}'", task.id);
        }
        if let Some(builtin) = &task.builtin
            && !builtins.contains(builtin)
        {
            if builtins.iter().all(|name| crate::preset::is_preset_builtin(name)) {
                bail!(
                    "Task '{}' uses builtin '{builtin}', which needs the project's own runner. \
                     Set 'runner' in [settings] or run the project's xtask binary.",
                    task.id
                );
            }
            bail!(
                "Task '{}' uses unknown builtin '{builtin}'. Available: {}",
                task.id,
                builtins.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let steps = task.resolved_steps()?;
        if task.optional && steps.is_empty() {
            bail!(
                "Task '{}' sets 'optional', which checks the command programs, but runs a builtin. \
                 Use 'skip_if_missing' to name the command the builtin needs.",
                task.id
            );
        }
        Ok(())
    }

    /// Validate that task IDs are unique, `deps`/`after` reference declared tasks, and no cycle exists.
    fn validate_task_graph(&self) -> Result<()> {
        fn visit<'a>(
            id: &'a str,
            by_id: &BTreeMap<&'a str, &'a TaskConfig>,
            visiting: &mut Vec<&'a str>,
            done: &mut BTreeSet<&'a str>,
        ) -> Result<()> {
            if done.contains(id) {
                return Ok(());
            }
            if visiting.contains(&id) {
                bail!(
                    "Task dependency graph contains a cycle: {} -> {id}",
                    visiting.join(" -> ")
                );
            }
            if let Some(task) = by_id.get(id) {
                visiting.push(id);
                for predecessor in &task.deps {
                    visit(predecessor.as_str(), by_id, visiting, done)?;
                }
                visiting.pop();
            }
            done.insert(id);
            Ok(())
        }

        let mut by_id: BTreeMap<&str, &TaskConfig> = BTreeMap::new();
        for task in &self.tasks {
            if by_id.insert(task.id.as_str(), task).is_some() {
                bail!("Duplicate task ID '{}'", task.id);
            }
        }
        for task in &self.tasks {
            for dep in &task.deps {
                if !by_id.contains_key(dep.as_str()) {
                    bail!("Task '{}' depends on unknown task '{dep}'", task.id);
                }
            }
            for predecessor in &task.after {
                if !by_id.contains_key(predecessor.as_str()) {
                    bail!("Task '{}' orders after unknown task '{predecessor}'", task.id);
                }
            }
        }

        let mut done = BTreeSet::new();
        for task in &self.tasks {
            visit(task.id.as_str(), &by_id, &mut Vec::new(), &mut done)?;
        }
        Ok(())
    }

    /// Check group names, their settings, and `default_group`.
    ///
    /// Group names share the positional arguments with task IDs, so they cannot match a task ID or a subcommand.
    fn validate_groups(&self) -> Result<()> {
        let task_ids: BTreeSet<&str> = self.tasks.iter().map(|task| task.id.as_str()).collect();
        for name in self.known_groups() {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
                || name.starts_with('-')
            {
                bail!("Group name '{name}' must contain only letters, digits, and dashes, and not start with a dash");
            }
            if SUBCOMMANDS.contains(&name) {
                bail!("Group name '{name}' is reserved for the xtask subcommand of the same name");
            }
            if task_ids.contains(name) {
                bail!("Group '{name}' has the same name as a task. Group names and task IDs must differ.");
            }
        }
        for (name, group) in &self.groups {
            if group.jobs == Some(0) {
                bail!("groups.{name}.jobs must be at least 1");
            }
            for id in &group.tasks {
                if !task_ids.contains(id.as_str()) {
                    bail!("Group '{name}' lists unknown task '{id}'");
                }
            }
        }
        if let Some(default_group) = &self.settings.default_group
            && !self.known_groups().contains(default_group.as_str())
        {
            bail!("settings.default_group '{default_group}' is not a known group");
        }
        Ok(())
    }

    /// Verify every identifier in `condition` resolves to a flag, named condition, or built-in condition.
    fn check_identifiers(&self, condition: &Condition, owner: &str) -> Result<()> {
        for identifier in condition.identifiers() {
            let known = self.flags.contains_key(identifier)
                || self.conditions.contains_key(identifier)
                || BUILTIN_CONDITIONS.contains(&identifier);
            if !known {
                bail!(
                    "Unknown identifier '{identifier}' in {owner}. \
                     Use a flag, a named condition, or one of: {}",
                    BUILTIN_CONDITIONS.join(", ")
                );
            }
        }
        Ok(())
    }

    /// Check that named conditions do not reference each other in a cycle.
    fn validate_condition_cycles(conditions: &BTreeMap<String, Condition>) -> Result<()> {
        fn visit<'a>(
            name: &'a str,
            conditions: &'a BTreeMap<String, Condition>,
            visiting: &mut Vec<&'a str>,
            done: &mut BTreeSet<&'a str>,
        ) -> Result<()> {
            if done.contains(name) {
                return Ok(());
            }
            if visiting.contains(&name) {
                bail!(
                    "Conditions refer to each other in a cycle: {} -> {name}",
                    visiting.join(" -> ")
                );
            }
            if let Some(condition) = conditions.get(name) {
                visiting.push(name);
                for identifier in condition.identifiers() {
                    visit(identifier, conditions, visiting, done)?;
                }
                visiting.pop();
            }
            done.insert(name);
            Ok(())
        }

        let mut done = BTreeSet::new();
        for name in conditions.keys() {
            visit(name, conditions, &mut Vec::new(), &mut done)?;
        }
        Ok(())
    }
}

impl Default for RustPresetConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            commit_message: None,
            update_commit_message: None,
        }
    }
}

impl TaskConfig {
    /// Return all command steps for this task (normalizing `command` vs `commands`).
    ///
    /// # Errors
    ///
    /// Returns an error if both `builtin` and commands are set,
    /// or neither is set, or any step has empty `argv`.
    pub fn resolved_steps(&self) -> Result<Vec<CommandStepConfig>> {
        let mut steps = self.commands.clone();
        if let Some(argv) = &self.command {
            steps.insert(
                0,
                CommandStepConfig {
                    argv: argv.clone(),
                    ..CommandStepConfig::default()
                },
            );
        }

        if self.builtin.is_some() && !steps.is_empty() {
            bail!("Task '{}' cannot set both 'builtin' and 'command'/'commands'", self.id);
        }
        if self.builtin.is_none() && steps.is_empty() {
            bail!("Task '{}' must set either 'builtin', 'command', or 'commands'", self.id);
        }
        for step in &steps {
            if step.argv.is_empty() {
                bail!("Task '{}' has a command step with empty argv", self.id);
            }
        }
        Ok(steps)
    }

    /// The condition that decides whether the task is included,
    /// its `platforms` joined with "||" and combined with its `when` expression through "&&".
    ///
    /// Platform names are built-in conditions, so the result is a regular condition expression.
    /// `None` means the task always runs.
    #[must_use]
    pub fn condition(&self) -> Option<String> {
        let platforms = match self.platforms.as_slice() {
            [] => None,
            [platform] => Some(platform.to_string()),
            platforms => Some(format!("({})", join_selectors(platforms, " || "))),
        };
        match (platforms, &self.when) {
            (None, None) => None,
            (Some(platforms), None) => Some(platforms),
            (None, Some(when)) => Some(when.clone()),
            (Some(platforms), Some(when)) if when.contains(['&', '|']) => Some(format!("{platforms} && ({when})")),
            (Some(platforms), Some(when)) => Some(format!("{platforms} && {when}")),
        }
    }

    /// The commands whose absence skips the task with a warning:
    /// its `skip_if_missing` command, followed by the programs of `steps` when the task is `optional`.
    ///
    /// Programs given as a path or through a `${NAME}` variable are left out,
    /// since they belong to the project or are only known once the earlier tasks have run.
    #[must_use]
    pub fn optional_commands(&self, steps: &[CommandStepConfig]) -> Vec<RequiredCommandConfig> {
        let mut commands: Vec<RequiredCommandConfig> = self.skip_if_missing.iter().cloned().collect();
        if self.optional {
            for program in steps.iter().filter_map(|step| step.argv.first()) {
                let is_plain_name = !program.contains(['/', '\\', '$']);
                let already_listed = commands.iter().any(|command| command.as_parts().0 == program);
                if is_plain_name && !already_listed {
                    commands.push(RequiredCommandConfig::Name(program.clone()));
                }
            }
        }
        commands
    }
}

impl TaskFileLocation {
    /// Location for an explicit task file path, relative to `current_dir` when not absolute.
    ///
    /// # Errors
    ///
    /// Returns an error if the file does not exist.
    pub fn from_path(path: &Path, current_dir: &Path) -> Result<Self> {
        let joined = current_dir.join(path);
        if !joined.is_file() {
            bail!("Task file {} does not exist", joined.display());
        }
        let absolute = dunce::canonicalize(&joined).unwrap_or(joined);
        let root = absolute
            .parent()
            .map_or_else(|| current_dir.to_path_buf(), Path::to_path_buf);
        Ok(Self { path: absolute, root })
    }
}

impl RequiredCommandConfig {
    /// Return the executable name and optional custom error hint.
    #[must_use]
    pub const fn as_parts(&self) -> (&str, Option<&str>) {
        match self {
            Self::Name(name) => (name.as_str(), None),
            Self::Detailed { name, hint } => (name.as_str(), Some(hint.as_str())),
        }
    }
}

/// Find `xtask.toml` in `start` or its parents, stopping at the git repository root.
///
/// Outside a git repository only `start` itself is checked.
/// A `.git` directory or file (as in worktrees and submodules) marks the repository root.
#[must_use]
pub fn find_task_file(start: &Path) -> Option<TaskFileLocation> {
    let inside_repository = start.ancestors().any(|directory| directory.join(".git").exists());
    for directory in start.ancestors() {
        let candidate = directory.join(TASK_FILE_NAME);
        if candidate.is_file() {
            return Some(TaskFileLocation {
                path: candidate,
                root: directory.to_path_buf(),
            });
        }
        if !inside_repository || directory.join(".git").exists() {
            break;
        }
    }
    None
}

/// Default task scheduling priority when omitted from `xtask.toml`.
pub const fn default_priority() -> u32 {
    5
}

/// Whether the `platforms` entry `platform` covers the operating system `os`,
/// a name from [`crate::runner::current_os`], where `unix` covers macOS and Linux.
#[must_use]
pub fn platform_matches(platform: &str, os: &str) -> bool {
    platform == os || (platform == "unix" && os != "windows")
}

/// Read `tasks` from either `[tasks.<id>]` tables keyed by task ID or a `[[tasks]]` array of tables.
///
/// The keyed form keeps the task file order, since the TOML parser preserves table order.
fn deserialize_tasks<'de, D>(deserializer: D) -> std::result::Result<Vec<TaskConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    /// Visitor accepting both the keyed table and the array form.
    struct TasksVisitor;

    impl<'de> serde::de::Visitor<'de> for TasksVisitor {
        type Value = Vec<TaskConfig>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("[tasks.<id>] tables or a [[tasks]] array")
        }

        fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut tasks = Vec::new();
            while let Some(task) = sequence.next_element::<TaskConfig>()? {
                tasks.push(task);
            }
            Ok(tasks)
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut tasks = Vec::new();
            while let Some(id) = map.next_key::<String>()? {
                let mut task: TaskConfig = map.next_value()?;
                if !task.id.is_empty() && task.id != id {
                    return Err(serde::de::Error::custom(format!(
                        "task 'tasks.{id}' sets a different id '{}'",
                        task.id
                    )));
                }
                task.id = id;
                tasks.push(task);
            }
            Ok(tasks)
        }
    }

    deserializer.deserialize_any(TasksVisitor)
}

/// Serde default for boolean settings that are on unless turned off.
const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod test_task_file_validation {
    use super::*;

    fn validate(raw: &str) -> Result<()> {
        TaskFile::from_toml_str(raw)?.validate(&BTreeSet::new())
    }

    #[test]
    fn accepts_complete_example() {
        let raw = r#"
            [settings]
            log_dir = "target/test-logs"
            rerun_prefix = "./test.sh"

            [flags.all]
            short = "a"
            help = "Run everything"
            implies = ["web"]

            [flags.web]
            short = "w"

            [flags.show-ui]
            requires = ["all"]
            platforms = ["macos"]

            [conditions]
            full-web = "web && !dryrun"

            [scopes.mobile]
            includes = ["ios", "android"]

            [env_profiles.isolated]
            set = { SQLX_OFFLINE = "true" }
            remove = ["DATABASE_URL"]

            [[tasks]]
            id = "fmt"
            label = "Formatting"
            when = "all || full-web"
            scopes = ["rust"]
            env_profile = "isolated"
            command = ["cargo", "fmt", "--check"]
        "#;
        validate(raw).expect("example should validate");
    }

    #[test]
    fn rejects_unknown_fields_and_old_schema_keys() {
        let raw = r#"
            [[tasks]]
            id = "a"
            label = "A"
            when_any = ["checks"]
            command = ["true"]
        "#;
        assert!(TaskFile::from_toml_str(raw).is_err());
    }

    #[test]
    fn rejects_reserved_and_duplicate_short_options() {
        assert!(validate("[flags.dry]\nshort = \"d\"").is_err());
        assert!(validate("[flags.a]\nshort = \"x\"\n[flags.b]\nshort = \"x\"").is_err());
        assert!(validate("[flags.jobs]").is_err());
        assert!(validate("[flags.macos]").is_err());
    }

    #[test]
    fn rejects_unknown_references() {
        assert!(validate("[flags.a]\nimplies = [\"b\"]").is_err());
        assert!(validate("[flags.a]\nplatforms = [\"beos\"]").is_err());
        assert!(validate("[conditions]\nx = \"missing\"").is_err());
        assert!(validate("[conditions]\nx = \"y\"\ny = \"x\"").is_err());
        let unknown_when = "[[tasks]]\nid = \"a\"\nlabel = \"A\"\nwhen = \"nope\"\ncommand = [\"true\"]";
        assert!(validate(unknown_when).is_err());
        let unknown_profile = "[[tasks]]\nid = \"a\"\nlabel = \"A\"\nenv_profile = \"x\"\ncommand = [\"true\"]";
        assert!(validate(unknown_profile).is_err());
        let unknown_flag = "[[tasks]]\nid = \"a\"\nlabel = \"A\"\nflags = [\"nope\"]\ncommand = [\"true\"]";
        assert!(validate(unknown_flag).is_err());
        let known_flag = format!("[flags.nope]\n{unknown_flag}");
        assert!(validate(&known_flag).is_ok());
    }

    #[test]
    fn rejects_builtins_without_a_project_runner() {
        let raw = "[[tasks]]\nid = \"a\"\nlabel = \"A\"\nbuiltin = \"prepare\"";
        let error = validate(raw).expect_err("builtin should need a runner");
        assert!(error.to_string().contains("project's own runner"));
        let builtins = BTreeSet::from(["prepare".to_owned()]);
        TaskFile::from_toml_str(raw)
            .expect("should parse")
            .validate(&builtins)
            .expect("registered builtin should validate");
    }

    #[test]
    fn rejects_reserved_task_id_and_invalid_steps() {
        assert!(validate("[[tasks]]\nid = \"completion\"\nlabel = \"C\"\ncommand = [\"true\"]").is_err());
        assert!(validate("[[tasks]]\nid = \"list\"\nlabel = \"L\"\ncommand = [\"true\"]").is_err());
        assert!(validate("[[tasks]]\nid = \"a\"\nlabel = \"A\"").is_err());
        assert!(validate("[[tasks]]\nid = \"a\"\nlabel = \"A\"\ncommand = []").is_err());
    }

    #[test]
    fn rejects_task_ids_that_are_not_plain_file_names() {
        for id in ["ns/sub", "ns\\\\sub", ".", ".."] {
            let raw = format!("[[tasks]]\nid = \"{id}\"\nlabel = \"L\"\ncommand = [\"true\"]");
            assert!(validate(&raw).is_err(), "{id}");
        }
        assert!(validate("[[tasks]]\nid = \"a.b-c_d\"\nlabel = \"L\"\ncommand = [\"true\"]").is_ok());
    }

    #[test]
    fn expands_nested_scopes() {
        let file = TaskFile::from_toml_str(
            "[scopes.all-mobile]\nincludes = [\"mobile\"]\n[scopes.mobile]\nincludes = [\"ios\", \"android\"]",
        )
        .expect("should parse");
        let expanded = file.expand_scope("all-mobile");
        assert_eq!(
            expanded.iter().map(String::as_str).collect::<Vec<_>>(),
            ["all-mobile", "android", "ios", "mobile"]
        );
    }
}

#[cfg(test)]
mod test_task_platforms {
    use super::*;

    /// The condition of the only task of a task file with the given `platforms` and `when` lines.
    fn condition(settings: &str) -> Option<String> {
        let raw = format!("[tasks.build]\nlabel = 'Build'\ncommand = ['make']\n{settings}");
        TaskFile::from_toml_str(&raw).unwrap().tasks[0].condition()
    }

    #[test]
    fn task_without_platforms_or_when_always_runs() {
        assert_eq!(condition(""), None);
    }

    #[test]
    fn single_platform_is_the_condition() {
        assert_eq!(condition("platforms = ['unix']").as_deref(), Some("unix"));
    }

    #[test]
    fn several_platforms_are_alternatives() {
        assert_eq!(
            condition("platforms = ['macos', 'windows']").as_deref(),
            Some("(macos || windows)")
        );
    }

    #[test]
    fn platforms_combine_with_when() {
        assert_eq!(
            condition("platforms = ['linux']\nwhen = 'all'").as_deref(),
            Some("linux && all")
        );
        assert_eq!(
            condition("platforms = ['macos', 'linux']\nwhen = 'all || ci'").as_deref(),
            Some("(macos || linux) && (all || ci)")
        );
    }

    #[test]
    fn when_alone_is_kept_as_written() {
        assert_eq!(condition("when = 'all && !ci'").as_deref(), Some("all && !ci"));
    }

    #[test]
    fn combined_condition_parses() {
        let combined = condition("platforms = ['macos', 'unix']\nwhen = '!ci || dryrun'").unwrap();
        Condition::parse(&combined).unwrap();
    }

    #[test]
    fn unix_matches_macos_and_linux_only() {
        assert!(platform_matches("unix", "macos"));
        assert!(platform_matches("unix", "linux"));
        assert!(!platform_matches("unix", "windows"));
        assert!(platform_matches("windows", "windows"));
        assert!(!platform_matches("macos", "linux"));
    }

    #[test]
    fn parses_task_platforms() {
        let parse = |platforms: &str| {
            TaskFile::from_toml_str(&format!(
                "[tasks.build]\nlabel = 'Build'\ncommand = ['make']\nplatforms = {platforms}"
            ))
        };
        let task_file = parse("['macos', 'linux', 'windows', 'unix']").unwrap();
        task_file.validate(&BTreeSet::new()).unwrap();
        assert_eq!(
            task_file.tasks[0].platforms,
            [
                PlatformSelector::MacOs,
                PlatformSelector::Linux,
                PlatformSelector::Windows,
                PlatformSelector::Unix
            ]
        );
    }

    /// The TOML error quotes the line of the unknown name, so it shows which entry to fix.
    #[test]
    fn unknown_platform_error_shows_the_line_and_the_supported_names() {
        for table in ["tasks.build", "flags.tmux"] {
            let raw = format!("[{table}]\nplatforms = ['beos']\n");
            let error = TaskFile::from_toml_str(&raw).unwrap_err().to_string();
            assert!(error.contains("line 2"), "{error}");
            assert!(error.contains("platforms = ['beos']"), "{error}");
            assert!(
                error.contains("unknown variant `beos`, expected one of `macos`, `linux`, `windows`, `unix`"),
                "{error}"
            );
        }
    }

    #[test]
    fn accepts_unix_flag_platform() {
        TaskFile::from_toml_str("[flags.tmux]\nplatforms = ['unix']")
            .unwrap()
            .validate(&BTreeSet::new())
            .unwrap();
    }
}

#[cfg(test)]
mod test_optional_commands {
    use super::*;

    /// Names of the commands whose absence skips the only task of `raw`.
    fn optional_names(raw: &str) -> Vec<String> {
        let file = TaskFile::from_toml_str(raw).unwrap();
        let task = &file.tasks[0];
        task.optional_commands(&task.resolved_steps().unwrap())
            .iter()
            .map(|command| command.as_parts().0.to_owned())
            .collect()
    }

    #[test]
    fn task_without_optional_settings_has_no_optional_commands() {
        assert_eq!(
            optional_names("[tasks.lint]\nlabel = 'Lint'\ncommand = ['slb']"),
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn optional_task_checks_every_step_program_once() {
        let raw = "[tasks.prose]\n\
                   label = 'Prose and order'\n\
                   optional = true\n\
                   command = ['slb', '--quiet']\n\
                   commands = [{ argv = ['rsorder', 'crates'] }, { argv = ['slb', 'docs'] }]";
        assert_eq!(optional_names(raw), ["slb", "rsorder"]);
    }

    #[test]
    fn optional_task_leaves_out_paths_and_variables() {
        let raw = "[tasks.scripts]\n\
                   label = 'Scripts'\n\
                   optional = true\n\
                   commands = [\n\
                       { argv = ['./lint.sh'] },\n\
                       { argv = ['scripts/check.sh'] },\n\
                       { argv = ['scripts\\\\check.bat'] },\n\
                       { argv = ['${TOOL}'] },\n\
                       { argv = ['shellcheck', 'lint.sh'] },\n\
                   ]";
        assert_eq!(optional_names(raw), ["shellcheck"]);
    }

    #[test]
    fn skip_if_missing_comes_first_and_keeps_its_hint() {
        let raw = "[tasks.order]\n\
                   label = 'Item order'\n\
                   optional = true\n\
                   skip_if_missing = { name = 'rsorder', hint = 'Install it with: cargo install --locked rsorder' }\n\
                   commands = [{ argv = ['rsorder', 'crates'] }, { argv = ['slb'] }]";
        let file = TaskFile::from_toml_str(raw).unwrap();
        let task = &file.tasks[0];
        let commands = task.optional_commands(&task.resolved_steps().unwrap());
        let parts: Vec<(&str, Option<&str>)> = commands.iter().map(RequiredCommandConfig::as_parts).collect();
        assert_eq!(
            parts,
            [
                ("rsorder", Some("Install it with: cargo install --locked rsorder")),
                ("slb", None)
            ]
        );
    }

    #[test]
    fn skip_if_missing_accepts_a_plain_name() {
        let raw = "[tasks.lint]\nlabel = 'Lint'\nskip_if_missing = 'slb'\ncommand = ['bash', 'lint.sh']";
        assert_eq!(optional_names(raw), ["slb"]);
    }

    #[test]
    fn rejects_optional_builtin_task() {
        let file =
            TaskFile::from_toml_str("[tasks.setup]\nlabel = 'Setup'\noptional = true\nbuiltin = 'setup'").unwrap();
        let error = file
            .validate(&BTreeSet::from(["setup".to_owned()]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("sets 'optional'"), "{error}");
    }

    #[test]
    fn accepts_optional_builtin_task_through_skip_if_missing() {
        let file =
            TaskFile::from_toml_str("[tasks.setup]\nlabel = 'Setup'\nskip_if_missing = 'xcodegen'\nbuiltin = 'setup'")
                .unwrap();
        file.validate(&BTreeSet::from(["setup".to_owned()])).unwrap();
    }
}

#[cfg(test)]
mod test_task_file_discovery {
    use super::*;

    fn write_task_file(directory: &Path) {
        std::fs::write(directory.join(TASK_FILE_NAME), "").expect("should write task file");
    }

    #[test]
    fn finds_file_in_parent_directory_inside_repository() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let root = temp.path();
        std::fs::create_dir(root.join(".git")).expect("should create .git");
        write_task_file(root);
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).expect("should create nested dirs");

        let location = find_task_file(&nested).expect("should find task file");
        assert_eq!(location.root, root);
        assert_eq!(location.path, root.join(TASK_FILE_NAME));
    }

    #[test]
    fn prefers_nearest_file() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let root = temp.path();
        std::fs::create_dir(root.join(".git")).expect("should create .git");
        write_task_file(root);
        let nested = root.join("sub");
        std::fs::create_dir(&nested).expect("should create sub");
        write_task_file(&nested);

        assert_eq!(find_task_file(&nested).expect("should find").root, nested);
    }

    #[test]
    fn stops_at_repository_root() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        write_task_file(temp.path());
        let repository = temp.path().join("repo");
        let nested = repository.join("src");
        std::fs::create_dir_all(&nested).expect("should create dirs");
        std::fs::write(repository.join(".git"), "gitdir: elsewhere").expect("should write .git file");

        assert!(find_task_file(&nested).is_none());
    }

    #[test]
    fn checks_only_start_outside_repository() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        write_task_file(temp.path());
        let nested = temp.path().join("child");
        std::fs::create_dir(&nested).expect("should create child");

        assert!(find_task_file(&nested).is_none());
        assert_eq!(find_task_file(temp.path()).expect("should find").root, temp.path());
    }

    #[test]
    fn rejects_zero_jobs_and_empty_runner_program() {
        let zero_jobs = TaskFile::from_toml_str("[settings]\njobs = 0\n").expect("parse");
        assert!(zero_jobs.validate(&BTreeSet::new()).is_err());

        let empty_runner = TaskFile::from_toml_str("[settings]\nrunner = [\"   \"]\n").expect("parse");
        assert!(empty_runner.validate(&BTreeSet::new()).is_err());
    }

    #[test]
    fn explicit_path_resolves_relative_to_current_dir() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let directory = dunce::canonicalize(temp.path()).expect("should canonicalize");
        let file = directory.join("custom.toml");
        std::fs::write(&file, "").expect("should write");

        let location = TaskFileLocation::from_path(Path::new("custom.toml"), &directory).expect("should resolve");
        assert_eq!(location.path, file);
        assert_eq!(location.root, directory);
        assert!(TaskFileLocation::from_path(Path::new("missing.toml"), &directory).is_err());
    }
}

#[cfg(test)]
mod test_task_groups {
    use super::*;

    fn validate(raw: &str) -> Result<()> {
        TaskFile::from_toml_str(raw)?.validate(&BTreeSet::new())
    }

    #[test]
    fn groups_list_their_tasks_and_share_tasks() {
        let raw = r#"
            [settings]
            default_group = "test"

            [groups.test]
            tasks = ["fmt", "build"]

            [groups.install]
            help = "Install the binaries"
            jobs = 2
            fail_fast = true
            tasks = ["build", "copy"]

            [tasks.fmt]
            label = "Formatting"
            command = ["true"]

            [tasks.build]
            label = "Build"
            command = ["true"]

            [tasks.copy]
            label = "Copy"
            deps = ["build"]
            command = ["true"]

            [tasks.lint]
            label = "Lint"
            command = ["true"]
        "#;
        let task_file = TaskFile::from_toml_str(raw).unwrap();
        task_file.validate(&BTreeSet::new()).unwrap();
        let groups: Vec<(&str, Vec<&str>)> = task_file
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task.groups.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            groups,
            [
                ("fmt", vec!["test"]),
                ("build", vec!["install", "test"]),
                ("copy", vec!["install"]),
                ("lint", vec![]),
            ]
        );
        assert_eq!(
            task_file.known_groups().into_iter().collect::<Vec<_>>(),
            ["install", "test"]
        );
        assert_eq!(task_file.group("install").jobs, Some(2));
        assert_eq!(task_file.group("test").jobs, None);
    }

    #[test]
    fn array_form_tasks_join_groups_too() {
        let raw = "[groups.test]\ntasks = [\"a\"]\n[[tasks]]\nid = \"a\"\nlabel = \"A\"\ncommand = [\"true\"]";
        let task_file = TaskFile::from_toml_str(raw).unwrap();
        task_file.validate(&BTreeSet::new()).unwrap();
        assert_eq!(task_file.tasks[0].groups, ["test"]);
    }

    #[test]
    fn rejects_unknown_task_in_group_and_mismatched_keyed_id() {
        let error = validate("[groups.test]\ntasks = [\"missing\"]").unwrap_err();
        assert!(
            error.to_string().contains("Group 'test' lists unknown task 'missing'"),
            "{error}"
        );
        let mismatch = "[tasks.a]\nid = \"b\"\nlabel = \"A\"\ncommand = [\"true\"]";
        assert!(TaskFile::from_toml_str(mismatch).is_err());
        let matching = "[tasks.a]\nid = \"a\"\nlabel = \"A\"\ncommand = [\"true\"]";
        assert!(validate(matching).is_ok());
    }

    #[test]
    fn rejects_unknown_fields_and_groups_key_in_keyed_tasks() {
        assert!(TaskFile::from_toml_str("[tasks.a]\nlabel = \"A\"\nwhen_any = [\"x\"]\ncommand = [\"true\"]").is_err());
        assert!(TaskFile::from_toml_str("[tasks.a]\nlabel = \"A\"\ngroups = [\"x\"]\ncommand = [\"true\"]").is_err());
    }

    #[test]
    fn rejects_group_named_like_a_task_or_subcommand() {
        let clash = "[groups.fmt]\n[tasks.fmt]\nlabel = \"F\"\ncommand = [\"true\"]";
        let error = validate(clash).unwrap_err();
        assert!(error.to_string().contains("same name as a task"), "{error}");
        assert!(validate("[groups.list]").is_err());
        assert!(validate("[groups.completion]").is_err());
    }

    #[test]
    fn rejects_invalid_group_names() {
        for name in ["-install", "in stall", "a/b", ""] {
            let raw = format!("[groups.\"{name}\"]");
            assert!(validate(&raw).is_err(), "{name}");
        }
        assert!(validate("[groups.install-all]").is_ok());
    }

    #[test]
    fn rejects_unknown_default_group_zero_jobs_and_unknown_keys() {
        assert!(validate("[settings]\ndefault_group = \"test\"").is_err());
        assert!(validate("[settings]\ndefault_group = \"test\"\n[groups.test]").is_ok());
        assert!(validate("[groups.test]\njobs = 0").is_err());
        assert!(TaskFile::from_toml_str("[groups.test]\nparallel = true").is_err());
    }

    #[test]
    fn validates_flag_names_task_ids_and_dependency_cycles() {
        assert!(validate("[flags.\"-bad\"]").is_err());
        assert!(validate("[flags.\"bad_name\"]").is_err());
        assert!(validate("[tasks.\"-bad\"]\nlabel = \"Bad\"\ncommand = [\"true\"]").is_err());
        assert!(validate("[tasks.\"\"]\nlabel = \"Empty\"\ncommand = [\"true\"]").is_err());

        let cycle = concat!(
            "[tasks.first]\n",
            "label = \"First\"\n",
            "deps = [\"second\"]\n",
            "command = [\"true\"]\n",
            "[tasks.second]\n",
            "label = \"Second\"\n",
            "deps = [\"first\"]\n",
            "command = [\"true\"]\n",
        );
        let error = validate(cycle).unwrap_err();
        assert!(error.to_string().contains("cycle"), "{error}");

        assert!(validate("[conditions]\nci = \"macos\"\n").is_err());
        assert!(validate("[flags.all]\n[conditions]\nall = \"ci\"\n").is_err());
        let task_file = TaskFile::from_toml_str("[conditions]\nfoo = \"ci\"\n").unwrap();
        assert!(task_file.parsed_conditions().is_ok());
    }
}
