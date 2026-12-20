//! Coloured terminal printing and CI-aware color helpers.
//!
//! Each `print_*` function prints one message in a fixed colour or style,
//! and the matching exported macro formats its arguments before calling the function.
//! `print_error`, `print_warning`, `print_note`, and `print_yellow` write to stderr,
//! and the others write to stdout.
//!
//! [`ColorEnv`] and [`ColorStyle`] resolve standard terminal and CI environment variables
//! (`NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, `GITHUB_ACTIONS`, `TERM=dumb`, and TTY state)
//! consistently across `cli-tools` binaries and `cli-tools-xtask` runners.

use std::io::{self, IsTerminal as _};

use colored::{ColoredString, Colorize};

/// Snapshot of terminal and CI environment variables used to decide whether ANSI colors are enabled.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ColorEnv {
    /// Value of `NO_COLOR`, if set.
    pub no_color: Option<String>,
    /// Value of `CLICOLOR_FORCE`, if set.
    pub clicolor_force: Option<String>,
    /// Value of `CLICOLOR`, if set.
    pub clicolor: Option<String>,
    /// Value of `CI`, if set.
    pub ci: Option<String>,
    /// Value of `GITHUB_ACTIONS`, if set.
    pub github_actions: Option<String>,
    /// Value of `TERM`, if set.
    pub term: Option<String>,
    /// Whether standard output is an interactive terminal.
    pub stdout_is_tty: bool,
    /// Whether standard error is an interactive terminal.
    pub stderr_is_tty: bool,
}

/// Semantic terminal styling helper powered by `colored`.
///
/// Use [`ColorStyle::stdout`] or [`ColorStyle::stderr`] for interactive/CI terminal output,
/// and [`ColorStyle::plain`] for log files or plain-text tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorStyle {
    enabled: bool,
}

impl ColorEnv {
    /// Capture environment variables and terminal status from the current process.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            no_color: std::env::var("NO_COLOR").ok(),
            clicolor_force: std::env::var("CLICOLOR_FORCE").ok(),
            clicolor: std::env::var("CLICOLOR").ok(),
            ci: std::env::var("CI").ok(),
            github_actions: std::env::var("GITHUB_ACTIONS").ok(),
            term: std::env::var("TERM").ok(),
            stdout_is_tty: io::stdout().is_terminal(),
            stderr_is_tty: io::stderr().is_terminal(),
        }
    }

    /// Return whether `CI` is set to a truthy value.
    #[must_use]
    pub fn is_ci(&self) -> bool {
        self.ci
            .as_deref()
            .is_some_and(|val| !val.is_empty() && val != "0" && !val.eq_ignore_ascii_case("false"))
    }

    /// Return whether `NO_COLOR` is set to a non-empty value.
    #[must_use]
    pub fn has_no_color(&self) -> bool {
        self.no_color.as_deref().is_some_and(|val| !val.is_empty())
    }

    /// Return whether `CLICOLOR_FORCE` enables forced ANSI color output.
    #[must_use]
    pub fn has_force_color(&self) -> bool {
        self.clicolor_force
            .as_deref()
            .is_some_and(|val| !val.is_empty() && val != "0" && !val.eq_ignore_ascii_case("false"))
    }

    /// Return whether `GITHUB_ACTIONS` is set to `"true"`.
    #[must_use]
    pub fn is_github_actions(&self) -> bool {
        self.github_actions
            .as_deref()
            .is_some_and(|val| val.eq_ignore_ascii_case("true"))
    }

    /// Return whether `TERM` is `"dumb"`.
    #[must_use]
    pub fn is_dumb_term(&self) -> bool {
        self.term.as_deref().is_some_and(|val| val.eq_ignore_ascii_case("dumb"))
    }

    /// Resolve whether ANSI colors should be emitted for a stream whose TTY status is `is_tty`.
    ///
    /// Precedence:
    /// 1. Non-empty `NO_COLOR` disables color.
    /// 2. Truthy `CLICOLOR_FORCE` enables color.
    /// 3. `TERM=dumb` or `CLICOLOR=0` disables color.
    /// 4. `GITHUB_ACTIONS=true` enables color even without a TTY.
    /// 5. Otherwise follows `is_tty`.
    #[must_use]
    pub fn colors_enabled(&self, is_tty: bool) -> bool {
        if self.has_no_color() {
            return false;
        }
        if self.has_force_color() {
            return true;
        }
        if self.is_dumb_term() || self.clicolor.as_deref() == Some("0") {
            return false;
        }
        if self.is_github_actions() {
            return true;
        }
        is_tty
    }

    /// Resolve whether ANSI colors should be emitted on standard output.
    #[must_use]
    pub fn stdout_colors_enabled(&self) -> bool {
        self.colors_enabled(self.stdout_is_tty)
    }

    /// Resolve whether ANSI colors should be emitted on standard error.
    #[must_use]
    pub fn stderr_colors_enabled(&self) -> bool {
        self.colors_enabled(self.stderr_is_tty)
    }
}

impl ColorStyle {
    /// Construct a [`ColorStyle`] with color explicitly enabled or disabled.
    #[must_use]
    pub const fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// Construct a [`ColorStyle`] auto-detected for standard output.
    #[must_use]
    pub fn stdout() -> Self {
        Self {
            enabled: colors_enabled_for_stdout(),
        }
    }

    /// Construct a [`ColorStyle`] auto-detected for standard error.
    #[must_use]
    pub fn stderr() -> Self {
        Self {
            enabled: colors_enabled_for_stderr(),
        }
    }

    /// Construct a plain (uncolored) [`ColorStyle`] for log files and plain-text tests.
    #[must_use]
    pub const fn plain() -> Self {
        Self { enabled: false }
    }

    /// Return whether color styling is enabled.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        self.enabled
    }

    /// Style `text` in bold when color is enabled.
    #[must_use]
    pub fn bold(self, text: &str) -> ColoredString {
        if self.enabled { text.bold() } else { text.normal() }
    }

    /// Style `text` dimmed when color is enabled.
    #[must_use]
    pub fn dimmed(self, text: &str) -> ColoredString {
        if self.enabled { text.dimmed() } else { text.normal() }
    }

    /// Style `text` in red when color is enabled.
    #[must_use]
    pub fn red(self, text: &str) -> ColoredString {
        if self.enabled { text.red() } else { text.normal() }
    }

    /// Style `text` in bold red when color is enabled.
    #[must_use]
    pub fn red_bold(self, text: &str) -> ColoredString {
        if self.enabled { text.red().bold() } else { text.normal() }
    }

    /// Style `text` in green when color is enabled.
    #[must_use]
    pub fn green(self, text: &str) -> ColoredString {
        if self.enabled { text.green() } else { text.normal() }
    }

    /// Style `text` in bold green when color is enabled.
    #[must_use]
    pub fn green_bold(self, text: &str) -> ColoredString {
        if self.enabled {
            text.green().bold()
        } else {
            text.normal()
        }
    }

    /// Style `text` in yellow when color is enabled.
    #[must_use]
    pub fn yellow(self, text: &str) -> ColoredString {
        if self.enabled { text.yellow() } else { text.normal() }
    }

    /// Style `text` in bold yellow when color is enabled.
    #[must_use]
    pub fn yellow_bold(self, text: &str) -> ColoredString {
        if self.enabled {
            text.yellow().bold()
        } else {
            text.normal()
        }
    }

    /// Style `text` in cyan when color is enabled.
    #[must_use]
    pub fn cyan(self, text: &str) -> ColoredString {
        if self.enabled { text.cyan() } else { text.normal() }
    }

    /// Style `text` in bold cyan when color is enabled.
    #[must_use]
    pub fn cyan_bold(self, text: &str) -> ColoredString {
        if self.enabled {
            text.cyan().bold()
        } else {
            text.normal()
        }
    }

    /// Style `text` in magenta when color is enabled.
    #[must_use]
    pub fn magenta(self, text: &str) -> ColoredString {
        if self.enabled { text.magenta() } else { text.normal() }
    }

    /// Style `text` in bold magenta when color is enabled.
    #[must_use]
    pub fn magenta_bold(self, text: &str) -> ColoredString {
        if self.enabled {
            text.magenta().bold()
        } else {
            text.normal()
        }
    }

    /// Format a `WARNING: <message>` line in yellow when color is enabled.
    #[must_use]
    pub fn warning_line(self, message: &str) -> String {
        format!("{} {}", self.yellow_bold("WARNING:"), self.yellow(message))
    }

    /// Format a `Note: <message>` line in yellow when color is enabled.
    #[must_use]
    pub fn note_line(self, message: &str) -> String {
        format!("{} {}", self.yellow_bold("Note:"), self.yellow(message))
    }
}

/// Return whether ANSI colors should be enabled for standard output in the current process environment.
#[must_use]
pub fn colors_enabled_for_stdout() -> bool {
    ColorEnv::from_process().stdout_colors_enabled()
}

/// Return whether ANSI colors should be enabled for standard error in the current process environment.
#[must_use]
pub fn colors_enabled_for_stderr() -> bool {
    ColorEnv::from_process().stderr_colors_enabled()
}

/// Configure `colored`'s global color override from [`ColorEnv::from_process`].
///
/// Call once near CLI startup so `colored` honors `GITHUB_ACTIONS=true`, `TERM=dumb`,
/// `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, and TTY detection consistently.
pub fn init_colors() {
    colored::control::set_override(colors_enabled_for_stdout());
}

/// Print an error message prefixed with "Error: " in red to stderr.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_error("something went wrong");
/// ```
#[inline]
pub fn print_error(message: &str) {
    eprintln!("{}", format!("Error: {message}").red());
}

#[macro_export]
macro_rules! print_error {
    ($($arg:tt)*) => {
        $crate::print_error(&format!($($arg)*))
    };
}

/// Print a warning message prefixed with "WARNING: " in yellow to stderr.
#[inline]
pub fn print_warning(message: &str) {
    eprintln!("{}", ColorStyle::stderr().warning_line(message));
}

#[macro_export]
macro_rules! print_warning {
    ($($arg:tt)*) => {
        $crate::print_warning(&format!($($arg)*))
    };
}

/// Print a note prefixed with "Note: " in yellow to stderr.
#[inline]
pub fn print_note(message: &str) {
    eprintln!("{}", ColorStyle::stderr().note_line(message));
}

#[macro_export]
macro_rules! print_note {
    ($($arg:tt)*) => {
        $crate::print_note(&format!($($arg)*))
    };
}

/// Print a message in yellow to stderr.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_yellow("this might be a problem");
/// ```
#[inline]
pub fn print_yellow(message: &str) {
    eprintln!("{}", message.yellow());
}

#[macro_export]
macro_rules! print_yellow {
    ($($arg:tt)*) => {
        $crate::print_yellow(&format!($($arg)*))
    };
}

/// Print a message in green to stdout.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_green("operation completed");
/// ```
#[inline]
pub fn print_green(message: &str) {
    println!("{}", message.green());
}

#[macro_export]
macro_rules! print_green {
    ($($arg:tt)*) => {
        $crate::print_green(&format!($($arg)*))
    };
}

/// Print a message in magenta to stdout.
#[inline]
pub fn print_magenta(message: &str) {
    println!("{}", message.magenta());
}

#[macro_export]
macro_rules! print_magenta {
    ($($arg:tt)*) => {
        $crate::print_magenta(&format!($($arg)*))
    };
}

/// Print a message in bold magenta to stdout.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_magenta_bold("highlighted info");
/// ```
#[inline]
pub fn print_magenta_bold(message: &str) {
    println!("{}", message.magenta().bold());
}

#[macro_export]
macro_rules! print_magenta_bold {
    ($($arg:tt)*) => {
        $crate::print_magenta_bold(&format!($($arg)*))
    };
}

/// Print a message in cyan to stdout.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_cyan("indexing files...");
/// ```
#[inline]
pub fn print_cyan(message: &str) {
    println!("{}", message.cyan());
}

#[macro_export]
macro_rules! print_cyan {
    ($($arg:tt)*) => {
        $crate::print_cyan(&format!($($arg)*))
    };
}

/// Print a message in bold yellow to stdout.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_yellow_bold("important notice");
/// ```
#[inline]
pub fn print_yellow_bold(message: &str) {
    println!("{}", message.yellow().bold());
}

#[macro_export]
macro_rules! print_yellow_bold {
    ($($arg:tt)*) => {
        $crate::print_yellow_bold(&format!($($arg)*))
    };
}

/// Print a message in bold red to stdout.
///
/// # Examples
///
/// ```
/// cli_tools_common::print_red_bold("critical error");
/// ```
#[inline]
pub fn print_red_bold(message: &str) {
    println!("{}", message.red().bold());
}

#[macro_export]
macro_rules! print_red_bold {
    ($($arg:tt)*) => {
        $crate::print_red_bold(&format!($($arg)*))
    };
}

/// Print a message in bold to stdout.
#[inline]
pub fn print_bold(message: &str) {
    println!("{}", message.bold());
}

#[macro_export]
macro_rules! print_bold {
    ($($arg:tt)*) => {
        $crate::print_bold(&format!($($arg)*))
    };
}

/// Print a message dimmed to stdout.
#[inline]
pub fn print_dimmed(message: &str) {
    println!("{}", message.dimmed());
}

#[macro_export]
macro_rules! print_dimmed {
    ($($arg:tt)*) => {
        $crate::print_dimmed(&format!($($arg)*))
    };
}

#[cfg(test)]
mod print_function_tests {
    use super::*;

    #[test]
    fn print_error_does_not_panic() {
        print_error("test error message");
    }

    #[test]
    fn print_yellow_does_not_panic() {
        print_yellow("test warning message");
    }

    #[test]
    fn print_green_does_not_panic() {
        print_green("test green message");
    }

    #[test]
    fn print_magenta_does_not_panic() {
        print_magenta("test magenta message");
    }

    #[test]
    fn print_magenta_bold_does_not_panic() {
        print_magenta_bold("test magenta bold message");
    }

    #[test]
    fn print_cyan_does_not_panic() {
        print_cyan("test cyan message");
    }

    #[test]
    fn print_bold_does_not_panic() {
        print_bold("test bold message");
    }

    #[test]
    fn print_dimmed_does_not_panic() {
        print_dimmed("test dimmed message");
    }

    #[test]
    fn print_warning_and_note_do_not_panic() {
        print_warning("test warning");
        print_note("test note");
    }

    #[test]
    fn color_env_respects_no_color_force_ci_and_dumb_term() {
        let tty = ColorEnv {
            stdout_is_tty: true,
            stderr_is_tty: true,
            ..ColorEnv::default()
        };
        assert!(tty.stdout_colors_enabled());
        assert!(tty.stderr_colors_enabled());

        let non_tty = ColorEnv::default();
        assert!(!non_tty.stdout_colors_enabled());

        let no_color = ColorEnv {
            no_color: Some("1".to_owned()),
            clicolor_force: Some("1".to_owned()),
            github_actions: Some("true".to_owned()),
            stdout_is_tty: true,
            ..ColorEnv::default()
        };
        assert!(!no_color.stdout_colors_enabled());

        let empty_no_color = ColorEnv {
            no_color: Some(String::new()),
            stdout_is_tty: true,
            ..ColorEnv::default()
        };
        assert!(empty_no_color.stdout_colors_enabled());

        let forced = ColorEnv {
            clicolor_force: Some("1".to_owned()),
            ..ColorEnv::default()
        };
        assert!(forced.stdout_colors_enabled());

        let gh_actions = ColorEnv {
            ci: Some("true".to_owned()),
            github_actions: Some("true".to_owned()),
            ..ColorEnv::default()
        };
        assert!(gh_actions.is_ci());
        assert!(gh_actions.stdout_colors_enabled());

        let generic_ci = ColorEnv {
            ci: Some("true".to_owned()),
            ..ColorEnv::default()
        };
        assert!(generic_ci.is_ci());
        assert!(!generic_ci.stdout_colors_enabled());

        let dumb = ColorEnv {
            term: Some("dumb".to_owned()),
            stdout_is_tty: true,
            ..ColorEnv::default()
        };
        assert!(!dumb.stdout_colors_enabled());

        let clicolor_zero = ColorEnv {
            clicolor: Some("0".to_owned()),
            stdout_is_tty: true,
            ..ColorEnv::default()
        };
        assert!(!clicolor_zero.stdout_colors_enabled());
    }

    #[test]
    fn color_style_plain_never_emits_ansi_codes() {
        colored::control::set_override(true);
        let plain = ColorStyle::plain();
        assert_eq!(plain.warning_line("schema changed"), "WARNING: schema changed");
        assert_eq!(plain.note_line("check /version"), "Note: check /version");
        assert_eq!(plain.red_bold("FAIL").to_string(), "FAIL");
        assert_eq!(plain.green_bold("OK").to_string(), "OK");
        assert_eq!(plain.cyan_bold("Heading").to_string(), "Heading");
        assert_eq!(plain.magenta_bold("[dryrun]").to_string(), "[dryrun]");

        let styled = ColorStyle::new(true);
        assert!(styled.warning_line("schema changed").contains("\x1b["));
        assert!(styled.cyan_bold("Heading").to_string().contains("\x1b["));
        colored::control::unset_override();
    }
}
