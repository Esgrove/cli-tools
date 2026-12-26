//! String and comment syntax of every file kind the semantic line breaks formatter understands.
//!
//! Holds the quote characters, raw and triple quoted string forms, comment markers,
//! and regex literal support of each language,
//! which is what the scanner needs to tell a comment apart from a string.

use cli_tools_common::simd::ByteSet;

use super::file_kind::FileKind;
use super::scanner::{Backtick, SingleQuote};

/// Base syntax template shared by language definitions.
const BASE_STRING_SYNTAX: StringSyntax = StringSyntax {
    line_marker: "//",
    block_comment: Some(("/*", "*/")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuote::CharLiteral,
    backtick: Backtick::None,
    triple_quotes: false,
    python_expressions: false,
    rust_raw_strings: false,
    cpp_raw_strings: false,
    csharp_raw_strings: false,
    csharp_verbatim_strings: false,
    dart_strings: false,
    dollar_quotes: false,
    bracket_strings: false,
    backslash_escapes: true,
    single_quote_escapes: true,
    escaped_single_quote_prefixes: &[],
    backslash_escapes_in_code: false,
    doubled_quote_escape: false,
    multiline_strings: false,
    marker_needs_leading_space: false,
    heredoc: false,
    ruby_literals: false,
    block_scalars: false,
    jsx: false,
    supports_trailing_comments: true,
    trigger_set: ByteSet::new(b""),
    normal_set: ByteSet::new(b""),
    block_comment_set: None,
};

/// Base syntax template for `#`-comment languages without block comments.
const HASH_STRING_SYNTAX: StringSyntax = StringSyntax {
    line_marker: "#",
    block_comment: None,
    single_quote: SingleQuote::String,
    ..BASE_STRING_SYNTAX
};

/// String and comment syntax of a language for the trailing comment scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StringSyntax {
    /// Line comment marker.
    pub(super) line_marker: &'static str,
    /// Block comment delimiters.
    pub(super) block_comment: Option<(&'static str, &'static str)>,
    /// Whether block comments nest.
    pub(super) nested_block_comments: bool,
    /// Whether double quotes delimit strings.
    pub(super) double_quote: bool,
    /// Single quote behaviour.
    pub(super) single_quote: SingleQuote,
    /// Backtick behaviour.
    pub(super) backtick: Backtick,
    /// Whether triple quotes delimit multi-line strings.
    pub(super) triple_quotes: bool,
    /// Whether to track bracketed expressions to distinguish Python values from docstrings.
    pub(super) python_expressions: bool,
    /// Whether Rust style raw strings exist.
    pub(super) rust_raw_strings: bool,
    /// Whether C++11 raw strings (`R"delim(...)delim"`) exist.
    pub(super) cpp_raw_strings: bool,
    /// Whether C# raw string literals (`"""..."""`, `""""...""""`, etc.) exist.
    pub(super) csharp_raw_strings: bool,
    /// Whether C# verbatim strings (`@"..."`, `$@"..."`, `@$"..."`) exist.
    pub(super) csharp_verbatim_strings: bool,
    /// Whether Dart strings with `${...}` interpolation and raw `r'...'` strings exist.
    pub(super) dart_strings: bool,
    /// Whether SQL dollar-quoted strings (`$$...$$`, `$tag$...$tag$`) exist.
    pub(super) dollar_quotes: bool,
    /// Whether Lua/CMake bracket strings (`[[...]]`, `[=[...]=]`) exist.
    pub(super) bracket_strings: bool,
    /// Whether backslash escapes quotes inside double quoted strings.
    pub(super) backslash_escapes: bool,
    /// Whether backslash escapes quotes inside single quoted strings.
    pub(super) single_quote_escapes: bool,
    /// Characters that, right before a single quote, open a string where backslash escapes quotes,
    /// such as the shell `$'...'` and the SQL `E'...'`.
    /// A letter prefix only counts at the start of a word.
    pub(super) escaped_single_quote_prefixes: &'static [char],
    /// Whether backslash makes the next character ordinary text outside strings.
    pub(super) backslash_escapes_in_code: bool,
    /// Whether a doubled quote escapes itself inside a string.
    pub(super) doubled_quote_escape: bool,
    /// Whether plain double quoted strings may span lines.
    pub(super) multiline_strings: bool,
    /// Whether the comment marker only counts after whitespace.
    pub(super) marker_needs_leading_space: bool,
    /// Whether shell heredocs exist.
    pub(super) heredoc: bool,
    /// Whether Ruby percent literals and indented heredocs exist.
    pub(super) ruby_literals: bool,
    /// Whether YAML block scalars exist.
    pub(super) block_scalars: bool,
    /// Whether JSX and TSX elements can contain rendered text and embedded expressions.
    pub(super) jsx: bool,
    /// Whether trailing comment relocation is supported for this language.
    pub(super) supports_trailing_comments: bool,
    /// The trigger bytes as a precomputed set, see [`StringSyntax::trigger_bytes`].
    pub(super) trigger_set: ByteSet,
    /// Bytes that can change the state of the scanner in code,
    /// which are the trigger bytes, the letter that starts a raw string, and a backslash that escapes in code.
    pub(super) normal_set: ByteSet,
    /// Bytes that can close, or for nesting languages open, a block comment.
    pub(super) block_comment_set: Option<ByteSet>,
}

impl StringSyntax {
    /// The syntax with its byte sets computed from the other fields.
    const fn with_byte_sets(self) -> Self {
        let triggers = self.trigger_bytes();
        let mut normal = triggers;
        let raw = if self.rust_raw_strings {
            b'r'
        } else if self.cpp_raw_strings {
            b'R'
        } else if self.backslash_escapes_in_code {
            b'\\'
        } else {
            b'/'
        };
        if let Some(last) = normal.last_mut() {
            *last = raw;
        }
        let block_comment_set = match self.block_comment {
            Some((open, close)) => {
                let close = first_byte_or_slash(close);
                let open = if self.nested_block_comments {
                    first_byte_or_slash(open)
                } else {
                    close
                };
                Some(ByteSet::new(&[close, open]))
            }
            None => None,
        };
        Self {
            trigger_set: ByteSet::new(&triggers),
            normal_set: ByteSet::new(&normal),
            block_comment_set,
            ..self
        }
    }
    /// Bytes that can start a comment, string, heredoc, or regex literal in code.
    ///
    /// A line in code without any of them is code to its end, so the scanner can skip it.
    /// Bytes a language does not use are replaced with a slash, which is always part of the set.
    pub(super) const fn trigger_bytes(&self) -> [u8; 15] {
        let block_open = match self.block_comment {
            Some((open, _)) => first_byte_or_slash(open),
            None => b'/',
        };
        [
            first_byte_or_slash(self.line_marker),
            block_open,
            b'"',
            b'\'',
            if matches!(self.backtick, Backtick::None) {
                b'/'
            } else {
                b'`'
            },
            if self.heredoc || self.jsx { b'<' } else { b'/' },
            if self.dollar_quotes || self.csharp_verbatim_strings {
                b'$'
            } else {
                b'/'
            },
            if self.bracket_strings || self.python_expressions {
                b'['
            } else {
                b'/'
            },
            if self.python_expressions { b']' } else { b'/' },
            if self.python_expressions { b'(' } else { b'/' },
            if self.python_expressions { b')' } else { b'/' },
            if self.python_expressions { b'{' } else { b'/' },
            if self.python_expressions { b'}' } else { b'/' },
            if self.ruby_literals {
                b'%'
            } else if self.csharp_verbatim_strings {
                b'@'
            } else {
                b'/'
            },
            b'/',
        ]
    }
}

/// First byte of the text, or a slash for empty text.
pub(super) const fn first_byte_or_slash(text: &str) -> u8 {
    match text.as_bytes().first() {
        Some(byte) => *byte,
        None => b'/',
    }
}

/// String syntax for languages the trailing comment scanner supports.
#[expect(
    clippy::too_many_lines,
    reason = "single table mapping every file kind to its string syntax"
)]
pub(super) const fn string_syntax(kind: FileKind) -> Option<StringSyntax> {
    let base = BASE_STRING_SYNTAX;
    let hash = HASH_STRING_SYNTAX;
    let syntax = match kind {
        FileKind::Rust => StringSyntax {
            nested_block_comments: true,
            rust_raw_strings: true,
            multiline_strings: true,
            ..base
        },
        FileKind::CLike => StringSyntax {
            triple_quotes: true,
            cpp_raw_strings: true,
            ..base
        },
        FileKind::CSharp => StringSyntax {
            csharp_raw_strings: true,
            csharp_verbatim_strings: true,
            ..base
        },
        FileKind::JavaScript => StringSyntax {
            single_quote: SingleQuote::String,
            backtick: Backtick::Template,
            ..base
        },
        FileKind::Jsx => StringSyntax {
            single_quote: SingleQuote::String,
            backtick: Backtick::Template,
            jsx: true,
            ..base
        },
        FileKind::Go => StringSyntax {
            backtick: Backtick::RawString,
            ..base
        },
        FileKind::Groovy => StringSyntax {
            single_quote: SingleQuote::String,
            triple_quotes: true,
            ..base
        },
        FileKind::Dart => StringSyntax {
            nested_block_comments: true,
            single_quote: SingleQuote::String,
            triple_quotes: true,
            dart_strings: true,
            ..base
        },
        FileKind::Python => StringSyntax {
            triple_quotes: true,
            python_expressions: true,
            ..hash
        },
        FileKind::Shell => StringSyntax {
            single_quote_escapes: false,
            escaped_single_quote_prefixes: &['$'],
            backslash_escapes_in_code: true,
            // A backtick command substitution may hold a hash, so it is read as an opaque span.
            backtick: Backtick::RawString,
            multiline_strings: true,
            marker_needs_leading_space: true,
            heredoc: true,
            ..hash
        },
        FileKind::Toml => StringSyntax {
            single_quote_escapes: false,
            triple_quotes: true,
            ..hash
        },
        FileKind::Yaml => StringSyntax {
            single_quote_escapes: false,
            doubled_quote_escape: true,
            multiline_strings: true,
            marker_needs_leading_space: true,
            block_scalars: true,
            ..hash
        },
        FileKind::Sql => StringSyntax {
            line_marker: "--",
            single_quote: SingleQuote::String,
            backslash_escapes: false,
            single_quote_escapes: false,
            escaped_single_quote_prefixes: &['E', 'e'],
            doubled_quote_escape: true,
            multiline_strings: true,
            dollar_quotes: true,
            supports_trailing_comments: false,
            ..base
        },
        FileKind::Lua => StringSyntax {
            line_marker: "--",
            block_comment: Some(("--[[", "]]")),
            single_quote: SingleQuote::String,
            bracket_strings: true,
            supports_trailing_comments: false,
            ..base
        },
        FileKind::Ruby => StringSyntax {
            multiline_strings: true,
            heredoc: true,
            ruby_literals: true,
            supports_trailing_comments: false,
            ..hash
        },
        FileKind::Dockerfile => StringSyntax {
            backslash_escapes_in_code: true,
            multiline_strings: true,
            heredoc: true,
            supports_trailing_comments: false,
            ..hash
        },
        FileKind::CMake => StringSyntax {
            single_quote: SingleQuote::CharLiteral,
            multiline_strings: true,
            bracket_strings: true,
            supports_trailing_comments: false,
            ..hash
        },
        FileKind::Makefile | FileKind::Markdown => return None,
    };
    Some(syntax.with_byte_sets())
}

#[cfg(test)]
mod test_string_syntax_table {
    use super::*;

    #[test]
    fn language_syntax_flags_match_language_rules() {
        let rust = string_syntax(FileKind::Rust).unwrap();
        assert!(rust.rust_raw_strings);
        assert!(rust.nested_block_comments);
        assert!(rust.block_comment_set.unwrap().contains(b'/'));

        let csharp = string_syntax(FileKind::CSharp).unwrap();
        assert!(!csharp.triple_quotes);
        assert!(csharp.csharp_raw_strings);
        assert!(csharp.csharp_verbatim_strings);

        let yaml = string_syntax(FileKind::Yaml).unwrap();
        assert!(!yaml.single_quote_escapes);
        assert!(yaml.doubled_quote_escape);

        let sql = string_syntax(FileKind::Sql).unwrap();
        assert_eq!(sql.line_marker, "--");
        assert!(!sql.backslash_escapes);
        assert!(sql.doubled_quote_escape);
        assert!(!sql.supports_trailing_comments);

        let lua = string_syntax(FileKind::Lua).unwrap();
        assert_eq!(lua.line_marker, "--");
        assert_eq!(lua.single_quote, SingleQuote::String);
        assert!(lua.bracket_strings);
        assert!(!lua.supports_trailing_comments);

        let cmake = string_syntax(FileKind::CMake).unwrap();
        assert_eq!(cmake.single_quote, SingleQuote::CharLiteral);
        assert!(cmake.bracket_strings);
    }
}
