//! Recognition of line-oriented literals in shell scripts and Makefiles.
//!
//! These constructs protect lines that can look like comments but contribute to a runtime value.

use std::sync::LazyLock;

use regex::Regex;

/// Matches one complete, simply quoted or bare heredoc delimiter.
static RE_HEREDOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^<<(?P<indent>[-~]?)[ \t]*(?:'(?P<single>[^']*)'|"(?P<double>[^"\\$`]*)"|(?P<bare>[\w.:-]+))(?:$|[ \t;|&<>()])"#)
        .expect("Invalid heredoc regex")
});

/// A Make directive that opens a variable definition, optionally with assignment modifiers.
static RE_MAKE_DEFINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:override|export|private)[ \t]+)*define[ \t]+[^\s=:#]").expect("Invalid Make define regex")
});

/// A heredoc delimiter after removing its quotes, together with its indentation rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heredoc {
    word: String,
    indent: HeredocIndent,
}

/// Whitespace the language permits before a heredoc terminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeredocIndent {
    /// The delimiter must begin in column one.
    Exact,
    /// Strip leading tabs, as in shell `<<-`.
    Tabs,
    /// Strip leading whitespace, as in Ruby `<<-` and `<<~`.
    Whitespace,
}

impl Heredoc {
    /// Recognize a heredoc delimiter and select the indentation rule for the language.
    pub(super) fn parse(rest: &str, ruby: bool) -> Option<Self> {
        let parts = RE_HEREDOC.captures(rest)?;
        let indent = match (parts.name("indent")?.as_str(), ruby) {
            ("-" | "~", true) => HeredocIndent::Whitespace,
            ("-", false) => HeredocIndent::Tabs,
            ("", _) => HeredocIndent::Exact,
            _ => return None,
        };
        let word = parts
            .name("single")
            .or_else(|| parts.name("double"))
            .or_else(|| parts.name("bare"))?;
        Some(Self {
            word: word.as_str().to_owned(),
            indent,
        })
    }

    /// Whether a line is the actual terminator, respecting its whitespace exactly.
    pub(super) fn closes(&self, line: &str) -> bool {
        let candidate = match self.indent {
            HeredocIndent::Exact => line,
            HeredocIndent::Tabs => line.trim_start_matches('\t'),
            HeredocIndent::Whitespace => line.trim_start(),
        };
        candidate == self.word
    }
}

/// Whether shell code ends inside an arithmetic `((`, where `<<` is a shift and not a heredoc.
///
/// Only the line itself is considered, so arithmetic that started on an earlier line is not recognized.
pub fn inside_shell_arithmetic(code: &str) -> bool {
    let mut open_parentheses: usize = 0;
    let mut characters = code.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '(' if open_parentheses > 0 => open_parentheses += 1,
            '(' if characters.next_if_eq(&'(').is_some() => open_parentheses = 2,
            ')' => open_parentheses = open_parentheses.saturating_sub(1),
            _ => {}
        }
    }
    open_parentheses > 0
}

/// Whether a Make line is part of a definition and must stay verbatim.
///
/// GNU Make counts nested directives, but a tab-prefixed line is part of the value, not a directive.
pub fn inside_make_definition(line: &str, depth: &mut usize) -> bool {
    let already_inside = *depth > 0;
    if !line.starts_with('\t') {
        let trimmed = line.trim_start();
        if RE_MAKE_DEFINE.is_match(trimmed) {
            *depth += 1;
        } else if trimmed.strip_prefix("endef").is_some_and(|rest| {
            let rest = rest.trim_start();
            rest.is_empty() || rest.starts_with('#')
        }) {
            *depth = depth.saturating_sub(1);
        }
    }
    already_inside || *depth > 0
}

#[cfg(test)]
mod test_inside_shell_arithmetic {
    use super::*;

    #[test]
    fn counts_the_parentheses_inside_the_arithmetic() {
        for code in ["((", "$((1 ", "$((((1) + 2) ", "(( (1 + 2) "] {
            assert!(inside_shell_arithmetic(code), "{code}");
        }
        for code in ["", "(", "$(cat ", "( (", "$((1)) ", "$((((1) + 2) + 3))"] {
            assert!(!inside_shell_arithmetic(code), "{code}");
        }
    }
}

#[cfg(test)]
mod test_inside_make_definition {
    use super::*;

    #[test]
    fn tracks_define_body_and_endef_lines() {
        let mut depth = 0;
        assert!(!inside_make_definition("# normal comment", &mut depth));
        assert!(inside_make_definition("define FOO", &mut depth));
        assert_eq!(depth, 1);
        assert!(inside_make_definition("\tendef", &mut depth));
        assert_eq!(depth, 1);
        assert!(inside_make_definition("endef # closes FOO", &mut depth));
        assert_eq!(depth, 0);
        assert!(!inside_make_definition("# outside again", &mut depth));
    }
}
