//! Help for the task groups and tasks named on the command line, as in `xtask update -h`.
//!
//! Clap answers `-h` and `--help` with the help of the whole command, whatever names come before the flag.
//! When the rest of the command line names task groups or task IDs, the runner prints this help instead.
//! A group shows its tasks with their conditions and the prerequisites they pull in,
//! and a task shows its settings and the commands it runs.
//! Both end with the project flags the shown tasks use, since those flags change which tasks run and what they do.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;

use anyhow::{Result, bail};
use clap::CommandFactory;
use clap::builder::styling::Style;

use crate::cli::{Args, parse_args, project_flag_args};
use crate::config::{CommandStepConfig, TaskConfig, TaskFile, TaskFileLocation};
use crate::flag_usage::flags_used_by;
use crate::process::shell_quote;

/// Help template with the details before the project flags.
const TEMPLATE_WITH_FLAGS: &str = "{about-with-newline}\n{usage-heading} {usage}{after-help}\n\n{all-args}";

/// Help template for a task file without project flags.
const TEMPLATE_WITHOUT_FLAGS: &str = "{about-with-newline}\n{usage-heading} {usage}{after-help}";

/// The task groups and task IDs a help request names, or `None` for the help of the whole command.
///
/// `argv` is a command line that clap answered with help.
/// The names are the positional arguments of the same command line without its help flags,
/// so `xtask update -h` names `update`.
/// A subcommand, or a command line that does not parse without the help flags, asks for clap's own help.
#[must_use]
pub fn requested_names(
    argv: &[OsString],
    task_file: &TaskFile,
    location: Option<&TaskFileLocation>,
) -> Option<Vec<String>> {
    let parsed = parse_args(without_help_flags(argv), Some(task_file), location).ok()?;
    if parsed.args.command.is_some() {
        return None;
    }
    let names: Vec<String> = parsed
        .args
        .task_ids
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    (!names.is_empty()).then_some(names)
}

/// One help command for each name, a task group or a task ID, ready for clap to print.
///
/// # Errors
///
/// Returns an error if a name is neither a task group nor a task ID of `task_file`.
pub fn help_commands(task_file: &TaskFile, names: &[String]) -> Result<Vec<clap::Command>> {
    let header = *Args::command().get_styles().get_header();
    names
        .iter()
        .map(|name| {
            if task_file.groups.contains_key(name) {
                Ok(group_command(task_file, name, header))
            } else if let Some(task) = task_file.tasks.iter().find(|task| &task.id == name) {
                Ok(task_command(task_file, task, header))
            } else {
                let groups: Vec<&str> = task_file.known_groups().into_iter().collect();
                let tasks: Vec<&str> = task_file.tasks.iter().map(|task| task.id.as_str()).collect();
                bail!(
                    "Unknown task or group '{name}'. Groups: {}. Tasks: {}",
                    groups.join(", "),
                    tasks.join(", ")
                );
            }
        })
        .collect()
}

/// `argv` without `-h`, `--help`, and the `h` of grouped short flags such as `-ch`.
///
/// Option values and everything after `--` are kept as they are.
fn without_help_flags(argv: &[OsString]) -> Vec<OsString> {
    let command = Args::command();
    let options_with_values: Vec<&clap::Arg> = command
        .get_arguments()
        .filter(|argument| !argument.is_positional() && argument.get_action().takes_values())
        .collect();
    let long_with_value = |text: &str| {
        options_with_values
            .iter()
            .filter_map(|argument| argument.get_long())
            .any(|long| text.strip_prefix("--") == Some(long))
    };
    let short_with_value = |character: char| {
        options_with_values
            .iter()
            .any(|argument| argument.get_short() == Some(character))
    };

    let mut kept = Vec::with_capacity(argv.len());
    let mut arguments = argv.iter();
    if let Some(program) = arguments.next() {
        kept.push(program.clone());
    }
    let mut value_follows = false;
    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy();
        if std::mem::take(&mut value_follows) || !text.starts_with('-') {
            kept.push(argument.clone());
            continue;
        }
        if text == "--" {
            kept.push(argument.clone());
            kept.extend(arguments.cloned());
            break;
        }
        if text == "-h" || text == "--help" {
            continue;
        }
        if text.starts_with("--") {
            value_follows = long_with_value(&text);
            kept.push(argument.clone());
            continue;
        }
        let mut group = String::from("-");
        let mut characters = text.chars().skip(1);
        while let Some(character) = characters.next() {
            if short_with_value(character) {
                group.push(character);
                let value: String = characters.by_ref().collect();
                value_follows = value.is_empty();
                group.push_str(&value);
            } else if character != 'h' {
                group.push(character);
            }
        }
        if group.len() > 1 {
            kept.push(OsString::from(group));
        }
    }
    kept
}

/// The help of a task group: its tasks, the prerequisites they pull in, and the group settings.
///
/// The group's own tasks come first in the order the group lists them,
/// followed by the prerequisites from other groups in task file order.
fn group_command(task_file: &TaskFile, name: &str, header: Style) -> clap::Command {
    let group = task_file.group(name);
    let members: BTreeSet<&str> = group.tasks.iter().map(String::as_str).collect();
    let included = with_prerequisites(task_file, &members);
    let mut tasks: Vec<&TaskConfig> = group
        .tasks
        .iter()
        .filter_map(|id| task_file.tasks.iter().find(|task| &task.id == id))
        .collect();
    tasks.extend(
        task_file
            .tasks
            .iter()
            .filter(|task| included.contains(task.id.as_str()) && !members.contains(task.id.as_str())),
    );
    let width = tasks.iter().map(|task| task.id.len()).max().unwrap_or_default();

    let mut details = heading("Tasks:", header);
    for task in &tasks {
        let mut notes = Vec::new();
        if let Some(when) = &task.when {
            notes.push(format!("when {when}"));
        }
        if !members.contains(task.id.as_str()) {
            notes.push("prerequisite".to_owned());
        }
        let mut line = format!("  {:<width$}  {}", task.id, task.label);
        if !notes.is_empty() {
            let _ = write!(line, " ({})", notes.join(", "));
        }
        details.push_str(line.trim_end());
        details.push('\n');
    }

    let mut settings = Vec::new();
    if task_file.settings.default_group.as_deref() == Some(name) {
        settings.push("Runs when no task or group is named".to_owned());
    }
    if let Some(jobs) = group.jobs {
        settings.push(format!("Runs at most {jobs} tasks at once"));
    }
    if group.fail_fast {
        settings.push("Stops starting new tasks after the first failure".to_owned());
    }
    if !settings.is_empty() {
        details.push('\n');
        details.push_str(&heading("Notes:", header));
        for setting in settings {
            let _ = writeln!(details, "  {setting}");
        }
    }

    let about = if group.help.is_empty() {
        format!("The {name} task group")
    } else {
        group.help
    };
    let used_flags = flags_used_by(task_file, tasks.iter().copied());
    help_command(task_file, name, about, &details, &used_flags)
}

/// The help of one task: its settings and the commands or builtin it runs.
fn task_command(task_file: &TaskFile, task: &TaskConfig, header: Style) -> clap::Command {
    let mut settings: Vec<(&str, String)> = Vec::new();
    if let Some(when) = &task.when {
        settings.push(("Runs when", when.clone()));
    }
    let groups = if task.groups.is_empty() {
        "none, runs when no task or group is named".to_owned()
    } else {
        task.groups.join(", ")
    };
    settings.push(("Groups", groups));
    let lists = [
        ("Needs", &task.deps),
        ("After", &task.after),
        ("Locks", &task.locks),
        ("Scopes", &task.scopes),
    ];
    for (label, values) in lists {
        if !values.is_empty() {
            settings.push((label, values.join(", ")));
        }
    }
    settings.push(("Priority", task.priority.to_string()));
    if !task.require_commands.is_empty() {
        let names: Vec<&str> = task
            .require_commands
            .iter()
            .map(|command| command.as_parts().0)
            .collect();
        settings.push(("Requires", names.join(", ")));
    }
    if let Some(command) = &task.skip_if_missing {
        settings.push(("Skipped without", command.clone()));
    }
    if let Some(profile) = &task.env_profile {
        settings.push(("Environment", profile.clone()));
    }
    let width = settings.iter().map(|(label, _)| label.len()).max().unwrap_or_default() + 1;

    let mut details = heading("Details:", header);
    for (label, value) in settings {
        let _ = writeln!(details, "  {:<width$}  {value}", format!("{label}:"));
    }
    details.push('\n');
    if let Some(builtin) = &task.builtin {
        details.push_str(&heading("Builtin:", header));
        match &task.dry_run_summary {
            Some(summary) => {
                let _ = writeln!(details, "  {builtin}  {summary}");
            }
            None => {
                let _ = writeln!(details, "  {builtin}");
            }
        }
    } else {
        details.push_str(&heading("Commands:", header));
        let steps = task.commands.iter().cloned();
        let command = task.command.iter().map(|argv| CommandStepConfig {
            argv: argv.clone(),
            ..CommandStepConfig::default()
        });
        for step in command.chain(steps) {
            let _ = writeln!(details, "  {}", step_line(&step));
        }
    }
    let used_flags = flags_used_by(task_file, [task]);
    help_command(task_file, &task.id, task.label.clone(), &details, &used_flags)
}

/// The help command for `name`, with the details and the project flags of `task_file` named in `used_flags`.
fn help_command(
    task_file: &TaskFile,
    name: &str,
    about: String,
    details: &str,
    used_flags: &BTreeSet<String>,
) -> clap::Command {
    let flags: Vec<clap::Arg> = project_flag_args(task_file)
        .into_iter()
        .filter(|argument| used_flags.contains(argument.get_id().as_str()))
        .collect();
    let template = if flags.is_empty() {
        TEMPLATE_WITHOUT_FLAGS
    } else {
        TEMPLATE_WITH_FLAGS
    };
    clap::Command::new("xtask")
        .about(about)
        .override_usage(format!("xtask [OPTIONS] {name}"))
        .disable_help_flag(true)
        .disable_version_flag(true)
        .args(flags)
        .after_help(details.trim_end().to_owned())
        .help_template(template)
}

/// The tasks in `members` and every task they need through `deps`, directly or indirectly.
fn with_prerequisites<'a>(task_file: &'a TaskFile, members: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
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

/// A command step as a shell-like line, with its pipe and working directory.
fn step_line(step: &CommandStepConfig) -> String {
    let mut parts: Vec<String> = step
        .env
        .iter()
        .map(|(key, value)| format!("{key}={}", shell_quote(value)))
        .collect();
    parts.extend(step.argv.iter().map(|argument| shell_quote(argument)));
    if !step.pipe_through.is_empty() {
        let pipe: Vec<String> = step.pipe_through.iter().map(|argument| shell_quote(argument)).collect();
        parts.push(format!("2>&1 | {}", pipe.join(" ")));
    }
    let mut line = parts.join(" ");
    if let Some(cwd) = &step.cwd {
        let _ = write!(line, "  (in {cwd})");
    }
    line
}

/// A section heading line in the help header style.
pub fn heading(text: &str, header: Style) -> String {
    format!("{header}{text}{header:#}\n")
}

#[cfg(test)]
mod test_help_flag_removal {
    use super::*;

    fn stripped(arguments: &[&str]) -> Vec<String> {
        let argv: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        without_help_flags(&argv)
            .into_iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn removes_short_and_long_help_flags() {
        assert_eq!(stripped(&["xtask", "update", "-h"]), ["xtask", "update"]);
        assert_eq!(stripped(&["xtask", "--help", "update"]), ["xtask", "update"]);
    }

    #[test]
    fn removes_help_from_grouped_short_flags() {
        assert_eq!(stripped(&["xtask", "-ch", "bump"]), ["xtask", "-c", "bump"]);
        assert_eq!(stripped(&["xtask", "-hd", "bump"]), ["xtask", "-d", "bump"]);
    }

    #[test]
    fn keeps_option_values_and_arguments_after_double_dash() {
        assert_eq!(
            stripped(&["xtask", "-S", "-h", "-h", "test"]),
            ["xtask", "-S", "-h", "test"]
        );
        assert_eq!(stripped(&["xtask", "-Sh", "-h", "test"]), ["xtask", "-Sh", "test"]);
        assert_eq!(
            stripped(&["xtask", "--scope", "-h", "test", "-h"]),
            ["xtask", "--scope", "-h", "test"]
        );
        assert_eq!(stripped(&["xtask", "-h", "--", "-h"]), ["xtask", "--", "-h"]);
    }
}

#[cfg(test)]
mod test_named_help {
    use super::*;

    const TASK_FILE: &str = r#"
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

        [flags.fast]
        short = "q"
        help = "Copy quickly"

        [conditions]
        browser = "web && !ci"

        [groups.test]
        help = "Run the tests"
        jobs = 2
        fail_fast = true
        tasks = ["unit-tests", "lint"]

        [groups.install]
        tasks = ["copy"]

        [groups.web]
        tasks = ["web-tests"]

        [tasks.build]
        label = "Build"
        command = ["cargo", "build"]

        [tasks.lint]
        label = "Lint"
        when = "!commit"
        locks = ["target"]
        command = ["cargo", "clippy"]

        [tasks.unit-tests]
        label = "Unit tests"
        deps = ["build"]
        commands = [
            { argv = ["cargo", "test", "--", "two words"], cwd = "sub" },
            { argv = ["xcodebuild"], pipe_through = ["xcbeautify"] },
        ]

        [tasks.copy]
        label = "Copy"
        deps = ["build"]
        flags = ["fast"]
        builtin = "copy-files"

        [tasks.web-tests]
        label = "Web tests"
        when = "browser"
        command = ["npm", "test"]
    "#;

    fn task_file() -> TaskFile {
        TaskFile::from_toml_str(TASK_FILE).unwrap()
    }

    fn rendered(name: &str) -> String {
        let mut commands = help_commands(&task_file(), &[name.to_owned()]).unwrap();
        commands.remove(0).render_help().to_string()
    }

    fn names(arguments: &[&str]) -> Option<Vec<String>> {
        let argv: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        requested_names(&argv, &task_file(), None)
    }

    #[test]
    fn group_help_lists_tasks_in_group_order_then_prerequisites() {
        assert_eq!(
            rendered("test"),
            "Run the tests\n\n\
             Usage: xtask [OPTIONS] test\n\n\
             Tasks:\n\
             \x20 unit-tests  Unit tests\n\
             \x20 lint        Lint (when !commit)\n\
             \x20 build       Build (prerequisite)\n\n\
             Notes:\n\
             \x20 Runs when no task or group is named\n\
             \x20 Runs at most 2 tasks at once\n\
             \x20 Stops starting new tasks after the first failure\n\n\
             Project flags:\n\
             \x20 -c, --commit  Commit the changes\n"
        );
    }

    #[test]
    fn group_without_help_text_gets_a_description() {
        let help = rendered("install");
        assert!(help.starts_with("The install task group\n"), "{help}");
        assert!(help.contains("  build  Build (prerequisite)"), "{help}");
        assert!(!help.contains("Notes:"), "{help}");
    }

    #[test]
    fn task_help_shows_details_and_commands() {
        let help = rendered("unit-tests");
        assert!(help.contains("Details:\n  Groups:"), "{help}");
        assert!(!help.contains("Settings:"), "{help}");
        assert!(
            help.starts_with("Unit tests\n\nUsage: xtask [OPTIONS] unit-tests\n"),
            "{help}"
        );
        assert!(help.contains("  Groups:    test\n"), "{help}");
        assert!(help.contains("  Needs:     build\n"), "{help}");
        assert!(help.contains("  Priority:  5\n"), "{help}");
        assert!(
            help.contains("Commands:\n  cargo test -- 'two words'  (in sub)\n"),
            "{help}"
        );
        assert!(help.contains("  xcodebuild 2>&1 | xcbeautify\n"), "{help}");
    }

    #[test]
    fn task_help_shows_conditions_locks_and_builtins() {
        let lint = rendered("lint");
        assert!(lint.contains("  Runs when:  !commit\n"), "{lint}");
        assert!(lint.contains("  Locks:      target\n"), "{lint}");

        let build = rendered("build");
        assert!(
            build.contains("  Groups:    none, runs when no task or group is named\n"),
            "{build}"
        );

        let copy = rendered("copy");
        assert!(copy.contains("Builtin:\n  copy-files\n"), "{copy}");
    }

    #[test]
    fn help_shows_only_the_flags_the_tasks_use() {
        let install = rendered("install");
        assert!(
            install.contains("Project flags:\n  -q, --fast  Copy quickly\n"),
            "{install}"
        );
        assert!(!install.contains("--commit"), "{install}");

        let build = rendered("build");
        assert!(!build.contains("Project flags:"), "{build}");

        let lint = rendered("lint");
        assert!(lint.contains("-c, --commit"), "{lint}");
        assert!(!lint.contains("--web"), "{lint}");
    }

    #[test]
    fn help_shows_flags_used_through_conditions_and_implying_flags() {
        let web = rendered("web");
        assert!(web.contains("-a, --all"), "{web}");
        assert!(web.contains("-w, --web"), "{web}");
        assert!(!web.contains("--commit"), "{web}");
        assert!(!web.contains("--fast"), "{web}");
    }

    #[test]
    fn unknown_name_is_an_error() {
        let error = help_commands(&task_file(), &["deploy".to_owned()]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Unknown task or group 'deploy'. Groups: install, test, web. Tasks: build, lint, unit-tests, copy, web-tests"
        );
    }

    #[test]
    fn requested_names_are_the_positional_arguments() {
        assert_eq!(names(&["xtask", "test", "-c", "-h", "lint"]).unwrap(), ["test", "lint"]);
        assert_eq!(names(&["xtask", "-ch", "install"]).unwrap(), ["install"]);
    }

    #[test]
    fn requests_without_names_or_with_a_subcommand_use_the_command_help() {
        assert_eq!(names(&["xtask", "-h"]), None);
        assert_eq!(names(&["xtask", "-c", "--help"]), None);
        assert_eq!(names(&["xtask", "list", "test", "-h"]), None);
        assert_eq!(names(&["xtask", "--jobs", "0", "test", "-h"]), None);
    }
}
