//! Yes or no questions on the terminal.

use std::io::{self, Write};

/// Prompt the user for confirmation with a yes or no question.
///
/// Returns `true` if the user answers "y" or "yes".
/// Returns `false` if the user answers anything else or if stdin reaches EOF.
/// The default value is used when the user presses Enter without input.
///
/// # Errors
/// Returns an error if reading from stdin fails.
pub fn get_user_confirmation(message: &str, default: bool) -> std::io::Result<bool> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    print!("{message} {hint} ");
    io::stdout().flush()?;
    read_confirmation(io::stdin().lock(), default)
}

/// Read one answer from the reader and decide what it means.
///
/// End of input returns `false` so closed stdin never auto-confirms a prompt.
/// An empty line takes the default, "y" and "yes" are yes, and anything else is no.
/// Taking the reader as an argument keeps the decision testable.
fn read_confirmation(mut reader: impl io::BufRead, default: bool) -> std::io::Result<bool> {
    let mut input = String::new();
    if reader.read_line(&mut input)? == 0 {
        return Ok(false);
    }

    let trimmed = input.trim().to_lowercase();
    if trimmed.is_empty() {
        Ok(default)
    } else {
        Ok(trimmed == "y" || trimmed == "yes")
    }
}

#[cfg(test)]
mod test_read_confirmation {
    use super::*;

    #[test]
    fn an_empty_answer_takes_the_default() {
        assert!(read_confirmation(&b"\n"[..], true).expect("should read"));
        assert!(!read_confirmation(&b"\n"[..], false).expect("should read"));
        assert!(read_confirmation(&b"   \n"[..], true).expect("should read"));
    }

    #[test]
    fn yes_answers_are_accepted_in_any_case() {
        for answer in ["y\n", "Y\n", "yes\n", "YES\n", " Yes \n"] {
            assert!(
                read_confirmation(answer.as_bytes(), false).expect("should read"),
                "{answer:?} should mean yes"
            );
        }
    }

    #[test]
    fn anything_else_means_no_even_when_the_default_is_yes() {
        for answer in ["n\n", "no\n", "nope\n", "maybe\n", "1\n"] {
            assert!(
                !read_confirmation(answer.as_bytes(), true).expect("should read"),
                "{answer:?} should mean no"
            );
        }
    }

    #[test]
    fn a_closed_input_returns_false_regardless_of_default() {
        assert!(!read_confirmation(&b""[..], true).expect("should read"));
        assert!(!read_confirmation(&b""[..], false).expect("should read"));
    }
}
