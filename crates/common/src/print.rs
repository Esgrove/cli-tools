//! Coloured terminal printing.
//!
//! Each function prints one message in a fixed colour or style,
//! and the matching exported macro formats its arguments before calling the function.
//! `print_error` and `print_yellow` write to stderr, and the others to stdout.

use colored::Colorize;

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
}
