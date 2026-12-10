//! Integration tests for the `slb` formatter using fixture file pairs.
//!
//! Each `*.in.*` fixture under `tests/fixtures/` is formatted
//! and compared to the matching `*.out.*` file.
//! The expected output is formatted again to verify that formatting is idempotent.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use cli_tools_slb::{FileKind, FormatOptions, RuleSet, check, format};

/// A sentence long enough to need a break, with clause words that give the planner several choices.
const OVERLONG_SENTENCE: &str = "Some words here, more words there, and a few before first into were as against \
     which about against being the at while where most!";

/// Directory holding the fixture pairs.
fn fixture_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

/// Read a fixture file.
fn read_fixture(name: &str) -> String {
    let path = fixture_directory().join(name);
    fs::read_to_string(&path).expect("failed to read fixture file")
}

/// Every `*.in.*` fixture paired with the name of its expected output.
fn fixture_pairs() -> Vec<(String, String)> {
    let entries = fs::read_dir(fixture_directory()).expect("fixture directory should exist");
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let (stem, rest) = name.split_once(".in.")?;
            Some((name.clone(), format!("{stem}.out.{rest}")))
        })
        .collect()
}

/// Format the input fixture and compare with the expected output, then check idempotence.
fn assert_fixture(input_name: &str, output_name: &str) {
    let input = read_fixture(input_name);
    let expected = read_fixture(output_name);
    let kind = FileKind::from_path(Path::new(output_name)).expect("fixture should have a known kind");
    // The fixtures cover the opt-in trailing comment rule too, so every rule is on here.
    let options = FormatOptions {
        rules: RuleSet::ALL,
        ..FormatOptions::default()
    };

    let result = format(&input, kind, &options);
    let actual = result.fixed_text.unwrap_or_else(|| input.clone());
    assert_eq!(
        actual, expected,
        "formatted output of {input_name} differs from {output_name}"
    );

    let second = format(&expected, kind, &options);
    assert_eq!(second.fixed_text, None, "formatting {output_name} again changed it");
    assert!(
        second.violations.iter().all(|violation| !violation.fixable),
        "fixable violations remain in {output_name}: {:?}",
        second.violations
    );
}

#[test]
fn rust_doc_comments_fixture() {
    assert_fixture("rust_doc_comments.in.rs", "rust_doc_comments.out.rs");
}

#[test]
fn python_docstring_fixture() {
    assert_fixture("python_docstring.in.py", "python_docstring.out.py");
}

#[test]
fn csharp_verbatim_strings_fixture() {
    assert_fixture("csharp_verbatim_strings.in.cs", "csharp_verbatim_strings.out.cs");
}

#[test]
fn markdown_document_fixture() {
    assert_fixture("markdown_document.in.md", "markdown_document.out.md");
}

#[test]
fn c_block_comment_fixture() {
    assert_fixture("c_block_comment.in.cpp", "c_block_comment.out.cpp");
}

#[test]
fn yaml_comments_fixture() {
    assert_fixture("yaml_comments.in.yml", "yaml_comments.out.yml");
}

#[test]
fn typescript_comments_fixture() {
    assert_fixture("typescript_comments.in.ts", "typescript_comments.out.ts");
}

#[test]
fn go_comments_fixture() {
    assert_fixture("go_comments.in.go", "go_comments.out.go");
}

#[test]
fn shell_script_fixture() {
    assert_fixture("shell_script.in.sh", "shell_script.out.sh");
}

#[test]
fn sql_queries_fixture() {
    assert_fixture("sql_queries.in.sql", "sql_queries.out.sql");
}

#[test]
fn toml_config_fixture() {
    assert_fixture("toml_config.in.toml", "toml_config.out.toml");
}

#[test]
fn bracket_prose_fixture() {
    assert_fixture("bracket_prose.in.ts", "bracket_prose.out.ts");
}

#[test]
fn markdown_readme_fixture() {
    assert_fixture("markdown_readme.in.md", "markdown_readme.out.md");
}

#[test]
fn markdown_github_fixture() {
    assert_fixture("markdown_github.in.md", "markdown_github.out.md");
}

#[test]
fn markdown_emphasis_fixture() {
    assert_fixture("markdown_emphasis.in.md", "markdown_emphasis.out.md");
}

#[test]
fn dash_and_colon_fixture() {
    assert_fixture("dash_and_colon.in.rs", "dash_and_colon.out.rs");
}

#[test]
fn ruby_comments_fixture() {
    assert_fixture("ruby_comments.in.rb", "ruby_comments.out.rb");
}

#[test]
fn lua_comments_fixture() {
    assert_fixture("lua_comments.in.lua", "lua_comments.out.lua");
}

#[test]
fn dockerfile_fixture() {
    assert_fixture("container.in.dockerfile", "container.out.dockerfile");
}

#[test]
fn makefile_fixture() {
    assert_fixture("build_rules.in.mk", "build_rules.out.mk");
}

#[test]
fn cmake_comments_fixture() {
    assert_fixture("cmake_comments.in.cmake", "cmake_comments.out.cmake");
}

#[test]
fn cmake_lists_fixture() {
    assert_fixture("cmake_lists.in.cmake", "cmake_lists.out.cmake");
}

#[test]
fn jenkins_pipeline_fixture() {
    assert_fixture("jenkins_pipeline.in.jenkinsfile", "jenkins_pipeline.out.jenkinsfile");
}

#[test]
fn doc_tags_fixture() {
    assert_fixture("doc_tags.in.java", "doc_tags.out.java");
}

#[test]
fn comment_clauses_fixture() {
    assert_fixture("comment_clauses.in.c", "comment_clauses.out.c");
}

#[test]
fn markdown_balance_fixture() {
    assert_fixture("markdown_balance.in.md", "markdown_balance.out.md");
}

#[test]
fn shell_arguments_fixture() {
    assert_fixture("shell_arguments.in.sh", "shell_arguments.out.sh");
}

#[test]
fn sql_comment_block_fixture() {
    assert_fixture("sql_comment_block.in.sql", "sql_comment_block.out.sql");
}

#[test]
fn manual_reflow_comments_fixture() {
    assert_fixture("manual_reflow_comments.in.cpp", "manual_reflow_comments.out.cpp");
}

#[test]
fn manual_reflow_markdown_fixture() {
    assert_fixture("manual_reflow_markdown.in.md", "manual_reflow_markdown.out.md");
}

#[test]
fn manual_reflow_python_fixture() {
    assert_fixture("manual_reflow_python.in.py", "manual_reflow_python.out.py");
}

#[test]
fn clause_words_fixture() {
    assert_fixture("clause_words.in.md", "clause_words.out.md");
}

#[test]
fn dangling_words_fixture() {
    assert_fixture("dangling_words.in.md", "dangling_words.out.md");
}

#[test]
fn conjunctions_fixture() {
    assert_fixture("conjunctions.in.md", "conjunctions.out.md");
}

#[test]
fn abbreviations_fixture() {
    assert_fixture("abbreviations.in.md", "abbreviations.out.md");
}

#[test]
fn dashes_and_semicolons_fixture() {
    assert_fixture("dashes_and_semicolons.in.md", "dashes_and_semicolons.out.md");
}

#[test]
fn brackets_and_quotes_fixture() {
    assert_fixture("brackets_and_quotes.in.md", "brackets_and_quotes.out.md");
}

#[test]
fn inline_html_fixture() {
    assert_fixture("inline_html.in.md", "inline_html.out.md");
}

#[test]
fn code_like_lines_fixture() {
    assert_fixture("code_like_lines.in.md", "code_like_lines.out.md");
}

#[test]
fn directive_comments_fixture() {
    assert_fixture("directive_comments.in.ts", "directive_comments.out.ts");
}

#[test]
fn code_like_comments_fixture() {
    assert_fixture("code_like_comments.in.py", "code_like_comments.out.py");
}

#[test]
fn yaml_block_scalars_fixture() {
    assert_fixture("yaml_block_scalars.in.yml", "yaml_block_scalars.out.yml");
}

#[test]
fn markdown_structures_fixture() {
    assert_fixture("markdown_structures.in.md", "markdown_structures.out.md");
}

#[test]
fn python_literals_and_docstrings_fixture() {
    assert_fixture(
        "python_literals_and_docstrings.in.py",
        "python_literals_and_docstrings.out.py",
    );
}

#[test]
fn cpp_raw_strings_and_doxygen_fixture() {
    assert_fixture(
        "cpp_raw_strings_and_doxygen.in.cpp",
        "cpp_raw_strings_and_doxygen.out.cpp",
    );
}

#[test]
fn every_fixture_pair_formats_to_its_expected_output() {
    let mut pairs = fixture_pairs();
    pairs.sort();
    assert!(
        pairs.len() >= 44,
        "expected every fixture pair to be found, got {pairs:?}"
    );
    for (input, output) in pairs {
        assert_fixture(&input, &output);
    }
}

#[test]
fn every_input_fixture_has_an_expected_output() {
    for (input, output) in fixture_pairs() {
        let expected = fixture_directory().join(&output);
        assert!(expected.exists(), "missing expected output for {input}");
    }
}

/// Format the text, format the result again, and check that nothing fixable remains.
fn assert_idempotent(text: &str, kind: FileKind, max_width: usize) {
    let options = FormatOptions {
        max_width,
        ..FormatOptions::default()
    };
    let first = format(text, kind, &options)
        .fixed_text
        .unwrap_or_else(|| text.to_string());
    let second = format(&first, kind, &options);

    assert_eq!(
        second.fixed_text.as_deref().unwrap_or(&first),
        first,
        "formatting twice at width {max_width} changed the result of\n{text}"
    );
    assert!(
        second.violations.iter().all(|violation| !violation.fixable),
        "fixable violations remain at width {max_width} in\n{first}\n{:?}",
        second.violations
    );
}

#[test]
fn fixing_an_overlong_markdown_line_is_idempotent() {
    for max_width in 40..=100 {
        assert_idempotent(&format!("{OVERLONG_SENTENCE}\n"), FileKind::Markdown, max_width);
    }
}

#[test]
fn fixing_an_overlong_comment_line_is_idempotent() {
    for max_width in 40..=100 {
        assert_idempotent(
            &format!("fn f() {{\n    // {OVERLONG_SENTENCE}\n}}\n"),
            FileKind::Rust,
            max_width,
        );
    }
}

#[test]
fn fixing_an_overlong_docstring_is_idempotent() {
    for max_width in 40..=100 {
        assert_idempotent(
            &format!("def f():\n    \"\"\"{OVERLONG_SENTENCE}\n    \"\"\"\n"),
            FileKind::Python,
            max_width,
        );
    }
}

/// Format the text with every rule, including moving trailing comments, and check that it stays unchanged.
fn assert_trailing_comment_kept(text: &str, kind: FileKind) {
    let options = FormatOptions {
        rules: RuleSet::ALL,
        ..FormatOptions::default()
    };

    let result = format(text, kind, &options);

    assert_eq!(result.fixed_text, None, "a line continuation was changed in\n{text}");
}

#[test]
fn trailing_comment_inside_a_shell_line_continuation_is_kept() {
    assert_trailing_comment_kept(
        "#!/bin/bash\ndocker run \\\n    --rm \\\n    --name foo # run the container\n",
        FileKind::Shell,
    );
}

#[test]
fn trailing_comment_inside_a_python_line_continuation_is_kept() {
    assert_trailing_comment_kept("total = a + \\\n    b  # sum\n", FileKind::Python);
}

#[test]
fn trailing_comment_inside_a_c_macro_is_kept() {
    assert_trailing_comment_kept(
        "#define FOO(a) \\\n    do_x(a); \\\n    do_y(a) // trailing in macro\n",
        FileKind::CLike,
    );
}

#[test]
fn line_spliced_c_trailing_comment_is_kept_while_later_ordinary_comment_moves() {
    let options = FormatOptions {
        rules: RuleSet::ALL,
        ..FormatOptions::default()
    };

    let spliced_only = "int a = 1; // note \\\nint b = 2;\n";
    let spliced_result = format(spliced_only, FileKind::CLike, &options);
    assert_eq!(
        spliced_result.fixed_text, None,
        "a line-spliced trailing comment must not be moved"
    );
    assert_eq!(spliced_result.violations.len(), 1);
    assert!(!spliced_result.violations[0].fixable);

    let with_following_comment = "int a = 1; // note \\\nint b = 2;\nint c = 3; // ordinary note\n";
    let mixed_result = format(with_following_comment, FileKind::CLike, &options);
    let fixed = mixed_result
        .fixed_text
        .as_deref()
        .expect("the ordinary trailing comment should still move");
    assert_eq!(
        fixed,
        "int a = 1; // note \\\nint b = 2;\n// ordinary note\nint c = 3;\n"
    );

    // When a C preprocessor is available, confirm the formatted code emits the same declarations.
    if let Ok(before) = std::process::Command::new("clang")
        .args(["-E", "-P", "-x", "c", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(with_following_comment.as_bytes())?;
            }
            child.wait_with_output()
        })
        && before.status.success()
    {
        let after = std::process::Command::new("clang")
            .args(["-E", "-P", "-x", "c", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(fixed.as_bytes())?;
                }
                child.wait_with_output()
            })
            .expect("clang should preprocess formatted source");
        assert!(after.status.success());
        assert_eq!(
            String::from_utf8_lossy(&before.stdout).trim(),
            String::from_utf8_lossy(&after.stdout).trim(),
            "preprocessor output must match before and after formatting"
        );
    }
}

#[test]
fn a_parenthesized_triple_quoted_string_keeps_its_value() {
    let text = "y = (\n    \"\"\"\n    This long string literal is a value that the program uses, and it is also not a docstring at all.\n    \"\"\"\n)\n";
    let options = FormatOptions {
        max_width: 60,
        ..FormatOptions::default()
    };

    let result = format(text, FileKind::Python, &options);

    assert_eq!(result.fixed_text, None, "the string literal was changed");
}

#[test]
fn a_byte_order_mark_does_not_hide_an_opening_fence() {
    let text = "\u{feff}```text\nThis code line is long enough to be split, and it has a comma, which gives a break point.\n```\n";
    let options = FormatOptions {
        max_width: 60,
        ..FormatOptions::default()
    };

    let result = format(text, FileKind::Markdown, &options);

    assert_eq!(result.fixed_text, None, "code inside the fence was changed");
}

#[test]
fn a_byte_order_mark_is_kept_and_the_first_comment_is_checked() {
    let text = "\u{feff}// This comment line is long enough to be split, and it has a comma, which gives a break point.\nfn main() {}\n";
    let options = FormatOptions {
        max_width: 60,
        ..FormatOptions::default()
    };

    let result = format(text, FileKind::Rust, &options);

    let fixed = result.fixed_text.expect("the long comment should be fixed");
    assert!(fixed.starts_with("\u{feff}// "), "{fixed:?}");
    assert!(
        fixed
            .lines()
            .all(|line| line.trim_start_matches('\u{feff}').chars().count() <= 66),
        "{fixed}"
    );
}

#[test]
fn a_fence_indented_four_or_more_spaces_does_not_close_a_code_block() {
    let text = "  ```text\n  First code line that is long enough to be split, and it has a comma, which gives a break.\n     ```\n  Second code line that is long enough to be split, and it has a comma, which gives a break.\n  ```\n\nProse after the block.\n";
    let options = FormatOptions {
        max_width: 60,
        ..FormatOptions::default()
    };

    let result = format(text, FileKind::Markdown, &options);

    assert_eq!(result.fixed_text, None, "code inside the fence was changed");
}

#[test]
fn reflowing_keeps_the_line_endings_of_untouched_lines() {
    let text = "one\ntwo\nthree\r\n\nThis prose line is long enough to be split, and it has a comma, which gives a break.\n\nfour\nfive\n";
    let options = FormatOptions {
        max_width: 60,
        ..FormatOptions::default()
    };

    let fixed = format(text, FileKind::Markdown, &options)
        .fixed_text
        .expect("the long line should be split");

    assert!(fixed.starts_with("one\ntwo\nthree\r\n\n"), "{fixed:?}");
    assert!(fixed.ends_with("\n\nfour\nfive\n"), "{fixed:?}");
    assert_eq!(fixed.matches("\r\n").count(), 1, "{fixed:?}");
}

#[test]
fn a_line_the_fix_changes_is_reported_as_fixable() {
    let text = "Term with link [a link text that is long](https://example.com/a/very/long/url/that/should/not/break/anything/at/all) and This is a fairly long sentence that goes on and on, and it keeps going with more clauses, so that it surely exceeds the configured width of the line.\n";
    for max_width in 40..=60 {
        let options = FormatOptions {
            max_width,
            ..FormatOptions::default()
        };

        let result = format(text, FileKind::Markdown, &options);

        assert!(result.fixed_text.is_some(), "width {max_width}");
        assert!(
            result.violations.iter().any(|violation| violation.fixable),
            "width {max_width}: {:?}",
            result.violations
        );
    }
}

#[test]
fn markdown_parentheticals_and_long_links_fix_cleanly_in_one_pass() {
    let input = concat!(
        "This document summarizes the transport architecture proposal\n",
        "[Transport Proxy Architecture Guide](docs/proxy-design-v2.pdf), dated 17 November 2026.\n",
        "\n",
        "- Plan-only check of an already built image digest:\n",
        "  `./deploy.sh --plan-only --image-digest sha256:<64-hex>` (default mode; never pushes images).\n",
        "   1. Apply the deployment configuration for both staging environments:\n",
        "      (both environments target the dev service and read `SERVICE_ADMIN_AUTH_TOKEN_VAL` from Secret Store `latest` at container revision startup).\n",
        "- `session_ttl_secs`: `3600` (optional; `null` requires `allow_unbounded_session_ttl: true`).\n",
        "- Run the worker daemon behind a single endpoint\n",
        "  (`Direct` v1, `ProxyChannel`, and a private loopback `worker-cli proxy --local-worker` behind the daemon's single public port),\n",
        "  forwarding client sessions transparently.\n",
        "- Stream framing details\n",
        "  (authenticated/encrypted `mux` stream with `TCP_NODELAY`, 32 KiB blocks, 448 KiB buffer bound, and half-close propagation)\n",
    );
    let expected = concat!(
        "This document summarizes the transport architecture proposal\n",
        "[Transport Proxy Architecture Guide](docs/proxy-design-v2.pdf), dated 17 November 2026.\n",
        "\n",
        "- Plan-only check of an already built image digest:\n",
        "  `./deploy.sh --plan-only --image-digest sha256:<64-hex>` (default mode, never pushes images).\n",
        "   1. Apply the deployment configuration for both staging environments:\n",
        "      (both environments target the dev service\n",
        "      and read `SERVICE_ADMIN_AUTH_TOKEN_VAL` from Secret Store `latest` at container revision startup).\n",
        "- `session_ttl_secs`: `3600` (optional, `null` requires `allow_unbounded_session_ttl: true`).\n",
        "- Run the worker daemon behind a single endpoint\n",
        "  (`Direct` v1, `ProxyChannel`,\n",
        "  and a private loopback `worker-cli proxy --local-worker` behind the daemon's single public port),\n",
        "  forwarding client sessions transparently.\n",
        "- Stream framing details\n",
        "  (authenticated/encrypted `mux` stream with `TCP_NODELAY`,\n",
        "  32 KiB blocks, 448 KiB buffer bound, and half-close propagation)\n",
    );
    let options = FormatOptions::default();

    let first = format(input, FileKind::Markdown, &options);
    assert_eq!(first.fixed_text.as_deref(), Some(expected));
    assert!(
        first.violations.iter().all(|violation| violation.fixable),
        "every violation should be fixable: {:?}",
        first.violations
    );

    let second = format(expected, FileKind::Markdown, &options);
    assert_eq!(second.fixed_text, None, "formatting again should be a no-op");
    assert!(
        second.violations.is_empty(),
        "no violations should remain after formatting: {:?}",
        second.violations
    );
}

#[test]
fn markdown_raw_html_blocks_stay_verbatim_across_blank_lines_until_matching_close() {
    let options = FormatOptions::default();

    let document = concat!(
        "<textarea>\n",
        "first line\n",
        "\n",
        "one thought; another thought\n",
        "</textarea>\n",
        "\n",
        "<script>\n",
        "const message = `hello\n",
        "\n",
        "one thought; another thought`;\n",
        "</script>\n",
        "\n",
        "<style>\n",
        "/* note\n",
        "\n",
        "one thought; another thought */\n",
        "</style>\n",
        "\n",
        "<pre>\n",
        "block one\n",
        "\n",
        "one thought; another thought\n",
        "</pre>\n",
        "\n",
        "Prose after raw blocks; reflows normally.\n",
    );
    let expected = concat!(
        "<textarea>\n",
        "first line\n",
        "\n",
        "one thought; another thought\n",
        "</textarea>\n",
        "\n",
        "<script>\n",
        "const message = `hello\n",
        "\n",
        "one thought; another thought`;\n",
        "</script>\n",
        "\n",
        "<style>\n",
        "/* note\n",
        "\n",
        "one thought; another thought */\n",
        "</style>\n",
        "\n",
        "<pre>\n",
        "block one\n",
        "\n",
        "one thought; another thought\n",
        "</pre>\n",
        "\n",
        "Prose after raw blocks.\n",
        "Reflows normally.\n",
    );

    let first = format(document, FileKind::Markdown, &options);
    assert_eq!(first.fixed_text.as_deref(), Some(expected));
    let second = format(expected, FileKind::Markdown, &options);
    assert_eq!(second.fixed_text, None);
    assert!(second.violations.is_empty(), "{:?}", second.violations);

    // Unterminated raw block preserves the remainder of the document.
    let unterminated = "<textarea>\nfirst\n\none thought; another thought\n";
    let unterminated_result = format(unterminated, FileKind::Markdown, &options);
    assert_eq!(unterminated_result.fixed_text, None);
    assert_eq!(unterminated_result.violations, Vec::new());
}

#[test]
fn csharp_raw_string_matches_opening_quote_count_and_resumes_after_close() {
    let options = FormatOptions {
        rules: RuleSet::ALL,
        ..FormatOptions::with_width(80)
    };
    let source = concat!(
        "var snippet = \"\"\"\"\n",
        "    \"\"\"\n",
        "    // inside literal; must stay verbatim.\n",
        "    path\\\n",
        "    \"\"\"\";\n",
        "var single = \"\"\"\"prefix \"\"\" // stay; verbatim \"\"\"\"; // Move above.\n",
        "// Comment after close; format normally.\n",
    );
    let expected = concat!(
        "var snippet = \"\"\"\"\n",
        "    \"\"\"\n",
        "    // inside literal; must stay verbatim.\n",
        "    path\\\n",
        "    \"\"\"\";\n",
        "// Move above.\n",
        "var single = \"\"\"\"prefix \"\"\" // stay; verbatim \"\"\"\";\n",
        "// Comment after close.\n",
        "// Format normally.\n",
    );

    let first = format(source, FileKind::CSharp, &options);
    assert_eq!(first.fixed_text.as_deref(), Some(expected));
    let second = format(expected, FileKind::CSharp, &options);
    assert_eq!(second.fixed_text, None);
    assert_eq!(second.violations, Vec::new());
    assert_eq!(check(expected, FileKind::CSharp, &options).violations, Vec::new());
}

#[test]
fn ruby_data_after_end_marker_is_preserved_verbatim() {
    let options = FormatOptions {
        rules: RuleSet::ALL,
        ..FormatOptions::with_width(80)
    };
    let source = concat!(
        "# Comment before data; should format.\n",
        "heredoc = <<~TEXT\n",
        "__END__\n",
        "TEXT\n",
        "string = \"line one\n",
        "__END__\n",
        "line three\"\n",
        "# Comment after embedded markers; should still format.\n",
        "print DATA.read\n",
        "__END__\n",
        "# Data line with semicolon; must stay verbatim.\n",
        "\n",
        "# Another data line that is long enough to reflow if treated as prose; keep every byte exact.\n",
    );
    let expected = concat!(
        "# Comment before data.\n",
        "# Should format.\n",
        "heredoc = <<~TEXT\n",
        "__END__\n",
        "TEXT\n",
        "string = \"line one\n",
        "__END__\n",
        "line three\"\n",
        "# Comment after embedded markers.\n",
        "# Should still format.\n",
        "print DATA.read\n",
        "__END__\n",
        "# Data line with semicolon; must stay verbatim.\n",
        "\n",
        "# Another data line that is long enough to reflow if treated as prose; keep every byte exact.\n",
    );

    let first = format(source, FileKind::Ruby, &options);
    assert_eq!(first.fixed_text.as_deref(), Some(expected));
    let second = format(expected, FileKind::Ruby, &options);
    assert_eq!(second.fixed_text, None);
    assert_eq!(second.violations, Vec::new());
    assert_eq!(check(expected, FileKind::Ruby, &options).violations, Vec::new());
}
