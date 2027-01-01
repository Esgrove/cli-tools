//! Project manifests: the supported project types, and the project name and version that a manifest declares.
//!
//! Reads `Cargo.toml`, `pyproject.toml`, and `CMakeLists.txt`, from the working tree or from a commit,
//! so a Cargo version that a package inherits comes from the workspace manifest of the same commit.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Result;
use clap::ValueEnum;
use git2::Repository;
use regex::Regex;

/// Matches a complete `CMake` version with one to four numeric components.
static CMAKE_VERSION_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9]+(?:\.[0-9]+){0,3}\z").expect("Invalid regex"));

/// Supported project types for version tagging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProjectType {
    #[value(name = "cmake")]
    CMake,
    Python,
    Rust,
}

impl ProjectType {
    /// The manifest filename for this project type.
    pub const fn manifest_filename(self) -> &'static str {
        match self {
            Self::CMake => "CMakeLists.txt",
            Self::Python => "pyproject.toml",
            Self::Rust => "Cargo.toml",
        }
    }
}

impl fmt::Display for ProjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CMake => write!(f, "CMake"),
            Self::Python => write!(f, "Python"),
            Self::Rust => write!(f, "Rust"),
        }
    }
}

/// Detect the project type based on which manifest file exists in the directory.
///
/// # Errors
/// Returns an error if the directory has no supported manifest.
pub fn detect_project_type(path: &Path) -> Result<ProjectType> {
    if path.join("Cargo.toml").exists() {
        Ok(ProjectType::Rust)
    } else if path.join("CMakeLists.txt").exists() {
        Ok(ProjectType::CMake)
    } else if path.join("pyproject.toml").exists() {
        Ok(ProjectType::Python)
    } else {
        anyhow::bail!("No supported project manifest found (Cargo.toml, CMakeLists.txt, or pyproject.toml)")
    }
}

/// Parse the package or project name from manifest content.
pub fn parse_project_name(content: &str, project_type: ProjectType) -> Option<String> {
    match project_type {
        ProjectType::CMake => cmake_project_calls(content)
            .into_iter()
            .find_map(|arguments| arguments.into_iter().next().filter(|name| !name.is_empty())),
        ProjectType::Python => {
            let toml_value: toml::Value = toml::from_str(content).ok()?;
            toml_value
                .get("project")
                .or_else(|| toml_value.get("tool")?.get("poetry"))?
                .get("name")?
                .as_str()
                .map(ToString::to_string)
        }
        ProjectType::Rust => {
            let toml_value: toml::Value = toml::from_str(content).ok()?;
            toml_value
                .get("package")?
                .get("name")?
                .as_str()
                .map(ToString::to_string)
        }
    }
}

/// Find the manifest in a commit tree.
///
/// Returns the entry and whether it was found at the project path.
/// When the project lives in a subdirectory and its manifest is missing from the commit,
/// the manifest at the repository root is used instead if `allow_root_fallback` is set.
pub fn find_manifest_entry(
    tree: &git2::Tree<'_>,
    manifest_path: &Path,
    allow_root_fallback: bool,
) -> Option<(git2::TreeEntry<'static>, bool)> {
    if let Ok(entry) = tree.get_path(manifest_path) {
        return Some((entry, true));
    }
    let file_name = manifest_path.file_name()?;
    let in_subdirectory = manifest_path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty());
    if !allow_root_fallback || !in_subdirectory {
        return None;
    }
    tree.get_path(Path::new(file_name)).ok().map(|entry| (entry, false))
}

/// Parse the version from the manifest and resolve Cargo workspace inheritance from the same commit.
pub fn parse_version(
    content: &str,
    project_type: ProjectType,
    repo: &Repository,
    tree: &git2::Tree<'_>,
    manifest_path: &Path,
) -> Option<String> {
    match project_type {
        ProjectType::CMake => parse_cmake_version(content),
        ProjectType::Python => parse_pyproject_toml_version(content),
        ProjectType::Rust => parse_cargo_toml_version(content, |explicit_workspace| {
            workspace_manifest_in_tree(repo, tree, manifest_path, explicit_workspace)
        }),
    }
}

/// Get the project name from the manifest file.
pub fn get_project_name(path: &Path, project_type: ProjectType) -> Option<String> {
    let manifest_path = path.join(project_type.manifest_filename());
    let content = std::fs::read_to_string(manifest_path).ok()?;
    parse_project_name(&content, project_type)
}

/// Match a `CMake` bracket opener (`[[`, `[=[`, `[==[`, ...) at the start of `text`,
/// returning `(consumed_bytes, equals_count)`.
fn cmake_bracket_open(text: &str) -> Option<(usize, usize)> {
    let rest = text.strip_prefix('[')?;
    let equals = rest.bytes().take_while(|&byte| byte == b'=').count();
    if rest.as_bytes().get(equals) == Some(&b'[') {
        Some((equals + 2, equals))
    } else {
        None
    }
}

/// Advance `index` past a `#` line comment or `#[[...]]` bracket comment starting at `index`.
fn skip_cmake_comment(content: &str, index: usize) -> usize {
    let after_hash = content.get(index + 1..).unwrap_or_default();
    if let Some((open_len, equals)) = cmake_bracket_open(after_hash) {
        let closing = format!("]{}]", "=".repeat(equals));
        let after_open = index + 1 + open_len;
        if let Some(end_rel) = content.get(after_open..).and_then(|text| text.find(&closing)) {
            return after_open + end_rel + closing.len();
        }
        return content.len();
    }
    let bytes = content.as_bytes();
    let mut cursor = index + 1;
    while cursor < bytes.len() && bytes.get(cursor) != Some(&b'\n') {
        cursor += 1;
    }
    cursor
}

/// Read a `CMake` quoted argument starting at the opening `"` and return `(value, next_index)`.
fn read_cmake_quoted_argument(content: &str, start: usize) -> (String, usize) {
    let mut index = start + 1;
    let mut value = String::new();
    let mut escaped = false;
    while let Some(character) = content.get(index..).and_then(|text| text.chars().next()) {
        index += character.len_utf8();
        if escaped {
            value.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            break;
        } else {
            value.push(character);
        }
    }
    (value, index)
}

/// Read a `CMake` bracket argument (`[[...]]`, `[=[...]=]`, ...) if one starts at `start`.
fn read_cmake_bracket_argument(content: &str, start: usize) -> Option<(String, usize)> {
    let rest = content.get(start..)?;
    let (open_len, equals) = cmake_bracket_open(rest)?;
    let closing = format!("]{}]", "=".repeat(equals));
    let after_open = start + open_len;
    content
        .get(after_open..)
        .and_then(|text| text.find(&closing))
        .map_or_else(
            || {
                let body = content.get(after_open..).unwrap_or_default();
                Some((body.to_owned(), content.len()))
            },
            |end_rel| {
                let body = content.get(after_open..after_open + end_rel).unwrap_or_default();
                let body = body
                    .strip_prefix("\r\n")
                    .or_else(|| body.strip_prefix('\n'))
                    .unwrap_or(body);
                Some((body.to_owned(), after_open + end_rel + closing.len()))
            },
        )
}

/// Read a balanced `CMake` command argument list starting right after `(`, returning `(arguments, next_index, closed)`.
fn read_cmake_command_arguments(content: &str, start: usize, collect: bool) -> (Vec<String>, usize, bool) {
    let mut arguments = Vec::new();
    let mut index = start;
    let mut depth = 1usize;

    while let Some(character) = content.get(index..).and_then(|text| text.chars().next()) {
        match character {
            c if c.is_whitespace() => index += c.len_utf8(),
            '#' => index = skip_cmake_comment(content, index),
            '(' => {
                depth += 1;
                index += 1;
            }
            ')' => {
                depth -= 1;
                index += 1;
                if depth == 0 {
                    return (arguments, index, true);
                }
            }
            '"' => {
                let (value, next) = read_cmake_quoted_argument(content, index);
                if collect && depth == 1 {
                    arguments.push(value);
                }
                index = next;
            }
            '[' if read_cmake_bracket_argument(content, index).is_some() => {
                if let Some((value, next)) = read_cmake_bracket_argument(content, index) {
                    if collect && depth == 1 {
                        arguments.push(value);
                    }
                    index = next;
                }
            }
            _ => {
                let arg_start = index;
                let mut escaped = false;
                while let Some(next_char) = content.get(index..).and_then(|text| text.chars().next()) {
                    if escaped {
                        escaped = false;
                        index += next_char.len_utf8();
                    } else if next_char == '\\' {
                        escaped = true;
                        index += 1;
                    } else if next_char.is_whitespace() || matches!(next_char, '(' | ')' | '#' | '"') {
                        break;
                    } else {
                        index += next_char.len_utf8();
                    }
                }
                if collect
                    && depth == 1
                    && let Some(token) = content.get(arg_start..index)
                {
                    arguments.push(token.to_owned());
                }
            }
        }
    }

    (arguments, index, false)
}

/// Scan `CMakeLists.txt` lexically and return the arguments of every real top-level `project(...)` command.
///
/// Comments, quoted arguments, and bracket arguments of other commands are skipped as literals,
/// so text resembling `project(...)` inside strings or comments is never mistaken for a command.
fn cmake_project_calls(content: &str) -> Vec<Vec<String>> {
    let mut calls = Vec::new();
    let mut index = 0;

    while let Some(character) = content.get(index..).and_then(|text| text.chars().next()) {
        if character.is_whitespace() {
            index += character.len_utf8();
        } else if character == '#' {
            index = skip_cmake_comment(content, index);
        } else if character == '"' {
            let (_, next) = read_cmake_quoted_argument(content, index);
            index = next;
        } else if character == '['
            && let Some((_, next)) = read_cmake_bracket_argument(content, index)
        {
            index = next;
        } else if character.is_ascii_alphabetic() || character == '_' {
            let ident_start = index;
            while let Some(next_char) = content.get(index..).and_then(|text| text.chars().next()) {
                if next_char.is_ascii_alphanumeric() || next_char == '_' {
                    index += next_char.len_utf8();
                } else {
                    break;
                }
            }
            let ident = content.get(ident_start..index).unwrap_or_default();
            while let Some(next_char) = content.get(index..).and_then(|text| text.chars().next()) {
                if matches!(next_char, ' ' | '\t') {
                    index += 1;
                } else {
                    break;
                }
            }
            if content.get(index..).is_some_and(|rest| rest.starts_with('(')) {
                let is_project = ident.eq_ignore_ascii_case("project");
                let (arguments, next, closed) = read_cmake_command_arguments(content, index + 1, is_project);
                index = next;
                if is_project && closed {
                    calls.push(arguments);
                }
            }
        } else {
            index += character.len_utf8();
        }
    }

    calls
}

/// Read the Cargo package version, resolving workspace inheritance if requested.
fn parse_cargo_toml_version(
    content: &str,
    find_workspace: impl FnOnce(Option<&str>) -> Option<toml::Value>,
) -> Option<String> {
    let manifest: toml::Value = toml::from_str(content).ok()?;
    let Some(package) = manifest.get("package") else {
        return workspace_package_version(&manifest);
    };
    let version = package.get("version")?;
    if let Some(version) = version.as_str() {
        return Some(version.to_owned());
    }
    if version.get("workspace")?.as_bool() != Some(true) {
        return None;
    }
    if manifest.get("workspace").is_some() {
        return workspace_package_version(&manifest);
    }
    let explicit_workspace = match package.get("workspace") {
        Some(path) => Some(path.as_str()?),
        None => None,
    };
    workspace_package_version(&find_workspace(explicit_workspace)?)
}

/// Read `[workspace.package].version` for a virtual workspace or an inheriting package.
fn workspace_package_version(manifest: &toml::Value) -> Option<String> {
    manifest
        .get("workspace")?
        .get("package")?
        .get("version")?
        .as_str()
        .map(str::to_owned)
}

/// Find the explicitly configured workspace or the nearest ancestor workspace in the commit tree.
fn workspace_manifest_in_tree(
    repo: &Repository,
    tree: &git2::Tree<'_>,
    manifest_path: &Path,
    explicit_workspace: Option<&str>,
) -> Option<toml::Value> {
    let file_name = manifest_path.file_name()?;
    let package_directory = manifest_path.parent()?;
    let read_workspace = |directory: &Path| {
        let entry = tree.get_path(&directory.join(file_name)).ok()?;
        let blob = entry.to_object(repo).ok()?.into_blob().ok()?;
        let content = std::str::from_utf8(blob.content()).ok()?;
        let manifest: toml::Value = toml::from_str(content).ok()?;
        manifest.get("workspace")?.as_table()?;
        Some(manifest)
    };
    if let Some(explicit_workspace) = explicit_workspace {
        let directory = resolve_workspace_path(package_directory, Path::new(explicit_workspace))?;
        return read_workspace(&directory);
    }
    package_directory.ancestors().skip(1).find_map(read_workspace)
}

/// Resolve a relative Cargo workspace path without consulting the working tree.
///
/// Absolute paths and paths escaping the repository cannot be read from a commit tree.
fn resolve_workspace_path(package_directory: &Path, explicit_workspace: &Path) -> Option<PathBuf> {
    let mut directory = package_directory.to_path_buf();
    for component in explicit_workspace.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => directory.push(name),
            std::path::Component::ParentDir if directory.pop() => {}
            _ => return None,
        }
    }
    Some(directory)
}

/// Parse the literal `VERSION` argument from a `CMake` `project()` declaration.
fn parse_cmake_version(content: &str) -> Option<String> {
    cmake_project_calls(content)
        .into_iter()
        .find_map(|arguments| cmake_project_version(&arguments))
}

/// Find the version among the project arguments without treating other option values as keywords.
fn cmake_project_version(project_arguments: &[String]) -> Option<String> {
    let mut arguments = project_arguments.iter().map(String::as_str).skip(1);
    while let Some(argument) = arguments.next() {
        if argument.eq_ignore_ascii_case("VERSION") {
            let version = arguments.next()?;
            return CMAKE_VERSION_REGEX.is_match(version).then(|| version.to_owned());
        }
        if ["COMPAT_VERSION", "DESCRIPTION", "HOMEPAGE_URL", "SPDX_LICENSE"]
            .iter()
            .any(|keyword| argument.eq_ignore_ascii_case(keyword))
        {
            arguments.next();
        }
    }
    None
}

/// Prefer a static PEP 621 version, then try the Poetry version if it is missing or not a string.
fn parse_pyproject_toml_version(content: &str) -> Option<String> {
    let toml_value: toml::Value = toml::from_str(content).ok()?;
    toml_value
        .get("project")
        .and_then(|project| project.get("version"))
        .and_then(toml::Value::as_str)
        .or_else(|| toml_value.get("tool")?.get("poetry")?.get("version")?.as_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod test_project_type {
    use super::*;

    #[test]
    fn exposes_manifest_filenames_and_display_names() {
        assert_eq!(ProjectType::Rust.manifest_filename(), "Cargo.toml");
        assert_eq!(ProjectType::CMake.manifest_filename(), "CMakeLists.txt");
        assert_eq!(ProjectType::Python.manifest_filename(), "pyproject.toml");
        assert_eq!(ProjectType::Rust.to_string(), "Rust");
        assert_eq!(ProjectType::CMake.to_string(), "CMake");
        assert_eq!(ProjectType::Python.to_string(), "Python");
    }
}

#[cfg(test)]
mod test_version_parsing {
    use super::*;

    #[test]
    fn parses_cargo_package_version() {
        let content = "[package]\nname = \"demo\"\nversion = \"1.2.3\"";
        let parsed: toml::Value = toml::from_str(content).expect("valid Cargo TOML should parse");
        assert!(parsed.get("package").is_some());
        assert_eq!(parse_cargo_toml_version(content, |_| None).as_deref(), Some("1.2.3"));
    }

    #[test]
    fn parses_cargo_workspace_package_version() {
        let content = "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.3.0\"";
        assert_eq!(parse_cargo_toml_version(content, |_| None).as_deref(), Some("0.3.0"));
    }

    #[test]
    fn cargo_parser_rejects_invalid_or_missing_versions() {
        assert_eq!(parse_cargo_toml_version("invalid = [", |_| None), None);
        assert_eq!(parse_cargo_toml_version("[workspace]", |_| None), None);
        assert_eq!(parse_cargo_toml_version("[package]\nversion = 123", |_| None), None);
    }

    #[test]
    fn parses_python_project_version() {
        let content = "[project]\nname = \"demo\"\nversion = \"2.0.1\"";
        assert_eq!(parse_pyproject_toml_version(content), Some("2.0.1".to_string()));
    }

    #[test]
    fn python_parser_rejects_invalid_or_missing_versions() {
        assert_eq!(parse_pyproject_toml_version("invalid = ["), None);
        assert_eq!(parse_pyproject_toml_version("[project]\nname = \"demo\""), None);
        assert_eq!(parse_pyproject_toml_version("[project]\nversion = 123"), None);
    }

    #[test]
    fn parses_cmake_versions_case_insensitively_across_lines() {
        assert_eq!(
            parse_cmake_version("project(Demo VERSION 3.4)"),
            Some("3.4".to_string())
        );
        assert_eq!(
            parse_cmake_version("PROJECT(\n  Demo\n  VERSION 3.4.5.6\n)"),
            Some("3.4.5.6".to_string())
        );
        assert_eq!(
            parse_cmake_version("project(Demo VERSION 3.4.5)").as_deref(),
            Some("3.4.5")
        );
    }

    #[test]
    fn cmake_parser_requires_project_version() {
        assert_eq!(parse_cmake_version("project(Demo)"), None);
        assert_eq!(parse_cmake_version("set(VERSION 1.2.3)"), None);
    }

    /// A compatibility version is not a project version, regardless of argument order.
    #[test]
    fn cmake_uses_version_instead_of_compat_version() {
        assert_eq!(
            parse_cmake_version("project(Demo VERSION 2.4.0 COMPAT_VERSION 1.0)").as_deref(),
            Some("2.4.0")
        );
        assert_eq!(
            parse_cmake_version("project(Demo COMPAT_VERSION 1.0 VERSION 2.4.0)").as_deref(),
            Some("2.4.0")
        );
        assert_eq!(parse_cmake_version("project(Demo COMPAT_VERSION 1.0)"), None);
    }

    /// A project version is one numeric argument, not text inside a description or a numeric prefix.
    #[test]
    fn cmake_requires_a_complete_literal_version_argument() {
        assert_eq!(
            parse_cmake_version(r#"project(Demo DESCRIPTION "VERSION 9.0" VERSION "2")"#).as_deref(),
            Some("2")
        );
        assert_eq!(parse_cmake_version("project(Demo VERSION 1.2.3.4.5)"), None);
        assert_eq!(parse_cmake_version("project(Demo VERSION 1.2beta)"), None);
    }

    /// A static PEP 621 version takes precedence over conflicting Poetry metadata.
    #[test]
    fn python_prefers_a_static_project_version_to_poetry() {
        let content = "[project]\nname = \"demo\"\nversion = \"2.0\"\n[tool.poetry]\nversion = \"9.0\"\n";
        assert_eq!(parse_pyproject_toml_version(content).as_deref(), Some("2.0"));
    }

    /// Poetry can supply the version even if another section provides the project metadata.
    #[test]
    fn python_falls_back_to_poetry_when_project_version_is_dynamic() {
        let content = "[project]\nname = \"demo\"\ndynamic = [\"version\"]\n[tool.poetry]\nversion = \"1.0\"\n";
        assert_eq!(parse_pyproject_toml_version(content).as_deref(), Some("1.0"));
    }

    #[test]
    fn cmake_ignores_commented_project_lines_and_prefixed_calls() {
        let content = "\
# project(OldApp VERSION 0.1.0)
my_project(Helper VERSION 0.2.0)
project(RealApp VERSION 1.2.3)
";
        assert_eq!(parse_cmake_version(content).as_deref(), Some("1.2.3"));
        assert_eq!(
            parse_project_name(content, ProjectType::CMake).as_deref(),
            Some("RealApp")
        );
    }

    #[test]
    fn cmake_ignores_quoted_and_bracket_project_calls_for_name_and_version() {
        let with_real = "\
set(example \"escaped \\\" quote project(FakeA VERSION 9.9.9)\")
set(doc [=[project(FakeB VERSION 8.8.8)]=])
PrOjEcT(RealApp DESCRIPTION \"has (parens) and \\\"quotes\\\"\" VERSION 1.2.3)
";
        assert_eq!(parse_cmake_version(with_real).as_deref(), Some("1.2.3"));
        assert_eq!(
            parse_project_name(with_real, ProjectType::CMake).as_deref(),
            Some("RealApp")
        );

        let fake_only = "\
set(example \"project(FakeA VERSION 9.9.9)\")
set(doc [[project(FakeB VERSION 8.8.8)]])
";
        assert_eq!(parse_cmake_version(fake_only), None);
        assert_eq!(parse_project_name(fake_only, ProjectType::CMake), None);
    }

    #[test]
    fn poetry_pyproject_version_is_parsed() {
        let content = "[tool.poetry]\nname = \"demo\"\nversion = \"2.3.4\"\n";
        assert_eq!(parse_pyproject_toml_version(content).as_deref(), Some("2.3.4"));
    }
}

#[cfg(test)]
mod test_project_detection {
    use super::*;

    #[test]
    fn detects_each_supported_manifest() -> anyhow::Result<()> {
        let rust_directory = tempfile::TempDir::new()?;
        std::fs::write(rust_directory.path().join("Cargo.toml"), "[package]")?;
        assert_eq!(detect_project_type(rust_directory.path())?, ProjectType::Rust);

        let cmake_directory = tempfile::TempDir::new()?;
        std::fs::write(cmake_directory.path().join("CMakeLists.txt"), "project(Demo)")?;
        assert_eq!(detect_project_type(cmake_directory.path())?, ProjectType::CMake);

        let python_directory = tempfile::TempDir::new()?;
        std::fs::write(python_directory.path().join("pyproject.toml"), "[project]")?;
        assert_eq!(detect_project_type(python_directory.path())?, ProjectType::Python);
        Ok(())
    }

    #[test]
    fn manifest_precedence_is_rust_then_cmake_then_python() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        std::fs::write(temp_directory.path().join("pyproject.toml"), "[project]")?;
        std::fs::write(temp_directory.path().join("CMakeLists.txt"), "project(Demo)")?;
        assert_eq!(detect_project_type(temp_directory.path())?, ProjectType::CMake);

        std::fs::write(temp_directory.path().join("Cargo.toml"), "[package]")?;
        assert_eq!(detect_project_type(temp_directory.path())?, ProjectType::Rust);
        Ok(())
    }

    #[test]
    fn unsupported_directory_returns_contextual_error() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let error = detect_project_type(temp_directory.path()).expect_err("missing manifest should fail");
        assert!(error.to_string().contains("No supported project manifest found"));
    }
}

#[cfg(test)]
mod test_project_names {
    use super::*;

    #[test]
    fn reads_names_from_all_supported_manifests() -> anyhow::Result<()> {
        let rust_directory = tempfile::TempDir::new()?;
        std::fs::write(
            rust_directory.path().join("Cargo.toml"),
            "[package]\nname = \"rust-demo\"\nversion = \"1.0.0\"",
        )?;
        assert_eq!(
            get_project_name(rust_directory.path(), ProjectType::Rust),
            Some("rust-demo".to_string())
        );

        let python_directory = tempfile::TempDir::new()?;
        std::fs::write(
            python_directory.path().join("pyproject.toml"),
            "[project]\nname = \"python-demo\"\nversion = \"1.0.0\"",
        )?;
        assert_eq!(
            get_project_name(python_directory.path(), ProjectType::Python),
            Some("python-demo".to_string())
        );

        let cmake_directory = tempfile::TempDir::new()?;
        std::fs::write(
            cmake_directory.path().join("CMakeLists.txt"),
            "project(\"CMakeDemo\" VERSION 1.0)",
        )?;
        assert_eq!(
            get_project_name(cmake_directory.path(), ProjectType::CMake),
            Some("CMakeDemo".to_string())
        );
        Ok(())
    }

    #[test]
    fn missing_or_malformed_manifest_has_no_name() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        assert_eq!(get_project_name(temp_directory.path(), ProjectType::Rust), None);
        std::fs::write(temp_directory.path().join("Cargo.toml"), "invalid = [")?;
        assert_eq!(get_project_name(temp_directory.path(), ProjectType::Rust), None);
        Ok(())
    }
}
