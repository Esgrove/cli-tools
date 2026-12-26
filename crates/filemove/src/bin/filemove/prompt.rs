//! Asking on the terminal what to do with a file whose target exists.

use std::io::{self, BufRead, Write};

use cli_tools_common::format_size;
use colored::Colorize;
use indicatif::MultiProgress;

use cli_tools_filemove::{Conflict, ConflictAnswer, ConflictPolicy, ConflictResolver, JobControl};

/// Asks between the progress bars.
pub struct PromptResolver<'a> {
    /// Hidden while the question is open.
    bars: MultiProgress,
    /// Ends the questions once the job stops.
    control: &'a JobControl,
}

impl<'a> PromptResolver<'a> {
    /// Create the resolver of a job.
    pub const fn new(bars: MultiProgress, control: &'a JobControl) -> Self {
        Self { bars, control }
    }
}

impl ConflictResolver for PromptResolver<'_> {
    fn resolve(&self, conflict: &Conflict) -> Option<ConflictAnswer> {
        const SKIP_ALL: ConflictAnswer = ConflictAnswer {
            policy: ConflictPolicy::Skip,
            apply_to_all: true,
        };
        if self.control.stop_mode().is_some() {
            return None;
        }
        let answer = self.bars.suspend(|| {
            // Without a terminal behind it the input ends at once, and nothing is replaced unasked.
            ask(conflict, &mut io::stdin().lock(), &mut io::stdout().lock()).unwrap_or(SKIP_ALL)
        });
        // An answer that comes after Ctrl+C is not trusted, since the keys may have been meant for the prompt.
        self.control.stop_mode().is_none().then_some(answer)
    }
}

/// Ask until there is an answer, or return `None` when the input ended.
fn ask(conflict: &Conflict, input: &mut impl BufRead, output: &mut impl Write) -> Option<ConflictAnswer> {
    let age = match (conflict.source.modified, conflict.target.modified) {
        (Some(source), Some(target)) if target < source => "older",
        (Some(source), Some(target)) if target > source => "newer",
        (Some(_), Some(_)) => "equally old",
        _ => "existing",
    };
    writeln!(
        output,
        "{} {} already exists\n  The {age} target has {}, the source has {}",
        "Conflict".yellow().bold(),
        conflict.target.path.display(),
        format_size(conflict.target.size),
        format_size(conflict.source.size)
    )
    .ok()?;
    loop {
        write!(
            output,
            "[s]kip, [o]verwrite, or [r]ename? An uppercase letter applies to all: "
        )
        .ok()?;
        output.flush().ok()?;
        let mut line = String::new();
        if input.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if let Some(answer) = parse_answer(line.trim()) {
            return Some(answer);
        }
    }
}

/// Read an answer such as "o", or "O" for all files.
fn parse_answer(answer: &str) -> Option<ConflictAnswer> {
    let policy = match answer.to_ascii_lowercase().as_str() {
        "s" | "skip" => ConflictPolicy::Skip,
        "o" | "overwrite" => ConflictPolicy::Overwrite,
        "r" | "rename" => ConflictPolicy::Rename,
        _ => return None,
    };
    Some(ConflictAnswer {
        policy,
        apply_to_all: answer.starts_with(|character: char| character.is_ascii_uppercase()),
    })
}

#[cfg(test)]
mod test_prompt {
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use cli_tools_filemove::ConflictFile;

    use super::*;

    fn conflict() -> Conflict {
        let file = |name: &str, seconds| ConflictFile {
            path: PathBuf::from(name),
            size: 1,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
        };
        Conflict {
            source: file("source.txt", 2),
            target: file("target.txt", 1),
        }
    }

    /// Ask with the given input, and return the answer and everything that was printed.
    fn ask_with(input: &str) -> (Option<ConflictAnswer>, String) {
        let mut output = Vec::new();
        let answer = ask(&conflict(), &mut input.as_bytes(), &mut output);
        (answer, String::from_utf8(output).unwrap())
    }

    #[test]
    fn letters_and_words_answer_for_one_or_for_all() {
        for (input, policy, apply_to_all) in [
            ("s\n", ConflictPolicy::Skip, false),
            ("O\r\n", ConflictPolicy::Overwrite, true),
            ("Rename\n", ConflictPolicy::Rename, true),
            (" overwrite \n", ConflictPolicy::Overwrite, false),
        ] {
            let (answer, _) = ask_with(input);
            assert_eq!(answer, Some(ConflictAnswer { policy, apply_to_all }), "{input:?}");
        }
    }

    #[test]
    fn the_question_repeats_until_it_is_answered() {
        let (answer, output) = ask_with("what\n\nr\n");
        assert_eq!(answer.unwrap().policy, ConflictPolicy::Rename);
        assert_eq!(output.matches("[s]kip").count(), 3);
        assert!(output.contains("target.txt"));
        assert!(output.contains("older target"));
    }

    #[test]
    fn the_end_of_the_input_is_no_answer() {
        assert_eq!(ask_with("").0, None);
        assert_eq!(ask_with("maybe\n").0, None);
    }
}
