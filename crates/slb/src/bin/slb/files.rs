//! File discovery and filtering for `slb`.
//!
//! Walks the given input paths, skips ignored and excluded directories and unsupported file types,
//! and applies the extension filter to build the list of files to process.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use ignore::WalkBuilder;

use cli_tools_common::print_yellow;
use cli_tools_slb::FileKind;

use crate::config::Config;

/// Collect the files to process from the given paths, walking directories recursively.
///
/// The file kind is decided during the walk and carried with the path,
/// so it does not have to be worked out from the name a second time.
///
/// # Errors
/// Returns an error if any input path cannot be resolved.
pub fn collect_files(paths: &[PathBuf], config: &Config) -> Result<Vec<(PathBuf, FileKind)>> {
    let roots: Vec<PathBuf> = if paths.is_empty() {
        vec![cli_tools_common::resolve_input_path(None)?]
    } else {
        paths
            .iter()
            .map(|path| cli_tools_common::resolve_input_path(Some(path)))
            .collect::<Result<Vec<_>>>()?
    };

    // Parse exclude patterns into non-empty component sequences once before walking.
    let exclude_patterns: Arc<Vec<Vec<String>>> = Arc::new(parse_exclude_patterns(&config.exclude));
    let mut files = Vec::new();
    for root in roots {
        if root.is_file() {
            if let Some(kind) = config.kind.or_else(|| FileKind::from_path(&root)) {
                files.push((root, kind));
            } else {
                print_yellow!(
                    "Skipping unsupported file type: {}",
                    cli_tools_common::path_to_string_relative(&root)
                );
            }
            continue;
        }
        // The standard filters are off so the hidden and system directory skip stays here,
        // where it can exempt the root and let an explicitly given directory such as ".github" through.
        // Gitignore rules only apply inside a git repository,
        // so the exclude list stays as the safety net everywhere else.
        let filter_excludes = Arc::clone(&exclude_patterns);
        let root_for_filter = root.clone();
        let repo_root_for_filter = config.repo_root.clone();
        let walker = WalkBuilder::new(&root)
            .standard_filters(false)
            .git_ignore(config.use_gitignore)
            .git_global(config.use_gitignore)
            .git_exclude(config.use_gitignore)
            .ignore(config.use_gitignore)
            .parents(config.use_gitignore)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if cli_tools_common::should_skip_path(entry.path()) {
                    // Keep well-known supported shell dotfiles (such as `.zshrc` or `.bashrc`),
                    // while skipping hidden directories and other hidden files.
                    let is_supported_dotfile = entry.file_type().is_some_and(|ft| ft.is_file())
                        && entry.file_name().to_str().is_some_and(|name| {
                            matches!(
                                name,
                                ".bashrc" | ".zshrc" | ".zshenv" | ".zprofile" | ".profile" | ".bash_profile"
                            )
                        });
                    if !is_supported_dotfile {
                        return false;
                    }
                }
                let relative = entry
                    .path()
                    .strip_prefix(&root_for_filter)
                    .unwrap_or_else(|_| entry.path());
                if is_excluded(relative, &filter_excludes) {
                    return false;
                }
                if let Some(repo_root) = &repo_root_for_filter
                    && let Ok(repo_relative) = entry.path().strip_prefix(repo_root)
                    && is_excluded(repo_relative, &filter_excludes)
                {
                    return false;
                }
                true
            })
            .build();
        for entry in walker.filter_map(Result::ok) {
            if !entry.file_type().is_some_and(|file_type| file_type.is_file()) {
                continue;
            }
            let path = entry.into_path();
            let Some(kind) = config.kind.or_else(|| FileKind::from_path(&path)) else {
                continue;
            };
            if matches_extensions(&path, config) {
                files.push((path, kind));
            }
        }
    }
    files.sort_by(|(left, _), (right, _)| left.cmp(right));
    files.dedup_by(|(left, _), (right, _)| left == right);
    Ok(files)
}

/// Parse exclude patterns into normalized, non-empty path component sequences.
fn parse_exclude_patterns(patterns: &[String]) -> Vec<Vec<String>> {
    patterns
        .iter()
        .map(|pattern| {
            pattern
                .replace('\\', "/")
                .split('/')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|parts| !parts.is_empty())
        .collect()
}

/// Whether a root-relative path contains any excluded component sequence on component boundaries.
fn is_excluded(relative_path: &Path, exclude_patterns: &[Vec<String>]) -> bool {
    if exclude_patterns.is_empty() {
        return false;
    }
    let components: Vec<String> = relative_path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    exclude_patterns.iter().any(|pattern| {
        if let [single] = pattern.as_slice() {
            components.iter().any(|component| component == single)
        } else {
            components
                .windows(pattern.len())
                .any(|window| window == pattern.as_slice())
        }
    })
}

/// Whether the file passes the extension filter.
fn matches_extensions(path: &Path, config: &Config) -> bool {
    if config.extensions.is_empty() {
        return true;
    }
    let extension = path
        .extension()
        .map_or_default(|extension| extension.to_string_lossy().to_ascii_lowercase());
    let file_name = path
        .file_name()
        .map_or_default(|name| name.to_string_lossy().to_ascii_lowercase());
    config.extensions.iter().any(|allowed| {
        *allowed == extension
            || *allowed == file_name
            || (*allowed == "cmake" && file_name.eq_ignore_ascii_case("CMakeLists.txt"))
            || (matches!(allowed.as_str(), "groovy" | "jenkinsfile") && FileKind::is_jenkinsfile(path))
    })
}

#[cfg(test)]
mod test_helpers {
    use clap::Parser;
    use tempfile::TempDir;

    use super::*;
    use crate::Args;

    /// Whether the path is excluded, working out the normalized component patterns the way the walk does.
    pub fn excluded(path: &Path, config: &Config) -> bool {
        let patterns = super::parse_exclude_patterns(&config.exclude);
        super::is_excluded(path, &patterns)
    }

    /// Build a config from command line arguments as the binary would.
    pub fn config(arguments: &[&str]) -> Config {
        let args = Args::try_parse_from(arguments).expect("arguments should parse");
        Config::from_args(&args).expect("config should build")
    }

    /// Build a config with the exclude and extension lists replaced.
    pub fn config_with(exclude: Vec<&str>, extensions: Vec<&str>) -> Config {
        let mut config = config(&["slb"]);
        config.exclude = exclude.into_iter().map(String::from).collect();
        config.extensions = extensions.into_iter().map(String::from).collect();
        config
    }

    /// Create a temporary directory with a visible name, so the walker does not skip it as hidden.
    pub fn temporary_directory() -> TempDir {
        tempfile::Builder::new()
            .prefix("slb_test")
            .tempdir()
            .expect("temporary directory should be created")
    }

    /// Write a file inside the directory, creating parent directories as needed.
    pub fn write(directory: &TempDir, relative: &str, content: &str) -> PathBuf {
        let path = directory.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent directories should be created");
        }
        std::fs::write(&path, content).expect("file should be written");
        path
    }

    /// File names of the collected files, sorted.
    pub fn collected_names(files: &[(PathBuf, FileKind)]) -> Vec<String> {
        let mut names: Vec<String> = files
            .iter()
            .map(|(path, _)| path.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

#[cfg(test)]
mod test_file_filters {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn exclude_matches_whole_components_only() {
        let config = config_with(vec!["build"], vec![]);
        assert!(excluded(Path::new("project/build/out.rs"), &config));
        assert!(!excluded(Path::new("project/src/builder.rs"), &config));
    }

    #[test]
    fn exclude_with_separator_matches_path_substring() {
        let config = config_with(vec!["docs/generated"], vec![]);
        assert!(excluded(Path::new("repo/docs/generated/api.md"), &config));
        assert!(!excluded(Path::new("repo/docs/manual/api.md"), &config));
    }

    #[test]
    fn extension_filter_accepts_matching_files() {
        let config = config_with(vec![], vec!["rs", "dockerfile"]);
        assert!(matches_extensions(Path::new("src/main.RS"), &config));
        assert!(matches_extensions(Path::new("Dockerfile"), &config));
        assert!(!matches_extensions(Path::new("README.md"), &config));
        assert!(matches_extensions(Path::new("x.md"), &config_with(vec![], vec![])));
        assert!(matches_extensions(
            Path::new("CMakeLists.txt"),
            &config_with(vec![], vec!["cmake"])
        ));
        assert!(matches_extensions(
            Path::new("modules/helpers.cmake"),
            &config_with(vec![], vec!["cmake"])
        ));
    }

    #[test]
    fn a_groovy_or_jenkinsfile_filter_accepts_every_jenkins_pipeline_name() {
        for filter in ["groovy", "jenkinsfile"] {
            let config = config_with(vec![], vec![filter]);
            for name in ["Jenkinsfile", "ci/Jenkinsfile.release", "deploy.jenkinsfile"] {
                assert!(matches_extensions(Path::new(name), &config), "{filter} {name}");
            }
            assert!(!matches_extensions(Path::new("Jenkinsfile.md"), &config), "{filter}");
            assert!(!matches_extensions(Path::new("build.gradle"), &config), "{filter}");
        }
        assert!(matches_extensions(
            Path::new("vars/deploy.groovy"),
            &config_with(vec![], vec!["groovy"])
        ));
        assert!(!matches_extensions(
            Path::new("vars/deploy.groovy"),
            &config_with(vec![], vec!["jenkinsfile"])
        ));
    }
}

#[cfg(test)]
mod test_collect_files {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn walks_a_directory_and_keeps_only_supported_files() {
        let directory = temporary_directory();
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, "README.md", "Text.\n");
        write(&directory, "data.bin", "binary\n");
        write(&directory, "nested/deep/main.rs", "// comment\n");
        write(&directory, "CMakeLists.txt", "# comment\n");
        write(&directory, "cmake/helpers.cmake", "# comment\n");
        write(&directory, "Jenkinsfile", "// comment\n");

        let files = collect_files(&[directory.path().to_path_buf()], &config_with(vec![], vec![]))
            .expect("collecting should succeed");

        assert_eq!(
            collected_names(&files),
            vec![
                "CMakeLists.txt",
                "Jenkinsfile",
                "README.md",
                "helpers.cmake",
                "lib.rs",
                "main.rs"
            ]
        );
    }

    #[test]
    fn the_extension_filter_limits_the_collected_files() {
        let directory = temporary_directory();
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, "README.md", "Text.\n");

        let files = collect_files(&[directory.path().to_path_buf()], &config_with(vec![], vec!["md"]))
            .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["README.md"]);
    }

    #[test]
    fn excluded_directories_are_not_walked() {
        let directory = temporary_directory();
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, "target/debug/build.rs", "// comment\n");
        write(&directory, "node_modules/package/index.js", "// comment\n");

        let files = collect_files(
            &[directory.path().to_path_buf()],
            &config_with(vec!["target", "node_modules"], vec![]),
        )
        .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["lib.rs"]);
    }

    #[test]
    fn excludes_apply_relative_to_root_and_on_component_boundaries() {
        let directory = temporary_directory();
        // Root lives under an ancestor named "build", which is in excludes.
        let project_root = directory.path().join("build").join("project");
        std::fs::create_dir_all(project_root.join("src/gen")).expect("create gen");
        std::fs::write(project_root.join("src/general.rs"), "// keep\n").expect("write general");
        std::fs::write(project_root.join("src/gen/skip.rs"), "// skip\n").expect("write gen");

        let files = collect_files(&[project_root], &config_with(vec!["build", "src/gen", "/"], vec![]))
            .expect("collecting should succeed");

        assert_eq!(
            collected_names(&files),
            vec!["general.rs"],
            "ancestor 'build', '/' exclude, and 'src/gen' prefix must not exclude src/general.rs"
        );
    }

    #[test]
    fn gitignored_files_are_not_walked() {
        let directory = temporary_directory();
        write(&directory, ".gitignore", "generated/\n");
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, "generated/api.rs", "// comment\n");
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(directory.path())
            .status()
            .expect("git init should run");

        let files = collect_files(&[directory.path().to_path_buf()], &config_with(vec![], vec![]))
            .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["lib.rs"]);
    }

    #[test]
    fn gitignored_files_are_walked_with_the_ignore_rules_off() {
        let directory = temporary_directory();
        write(&directory, ".gitignore", "generated/\n");
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, "generated/api.rs", "// comment\n");
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(directory.path())
            .status()
            .expect("git init should run");

        let mut config = config_with(vec![], vec![]);
        config.use_gitignore = false;

        let files = collect_files(&[directory.path().to_path_buf()], &config).expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["api.rs", "lib.rs"]);
    }

    #[test]
    fn a_gitignore_outside_a_repository_is_not_applied() {
        let directory = temporary_directory();
        write(&directory, ".gitignore", "generated/\n");
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, "generated/api.rs", "// comment\n");

        let files = collect_files(&[directory.path().to_path_buf()], &config_with(vec![], vec![]))
            .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["api.rs", "lib.rs"]);
    }

    #[test]
    fn hidden_files_inside_a_directory_are_skipped() {
        let directory = temporary_directory();
        write(&directory, "lib.rs", "// comment\n");
        write(&directory, ".hidden.rs", "// comment\n");
        write(&directory, ".hidden/inner.rs", "// comment\n");

        let files = collect_files(&[directory.path().to_path_buf()], &config_with(vec![], vec![]))
            .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["lib.rs"]);
    }

    #[test]
    fn an_explicitly_given_hidden_directory_is_walked() {
        let directory = temporary_directory();
        let hidden = write(&directory, ".github/workflows/ci.yml", "# comment\n");

        let files = collect_files(
            &[hidden.parent().expect("file should have a parent").to_path_buf()],
            &config_with(vec![], vec![]),
        )
        .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["ci.yml"]);
    }

    #[test]
    fn a_single_file_path_is_collected_directly() {
        let directory = temporary_directory();
        let path = write(&directory, "lib.rs", "// comment\n");

        let files = collect_files(std::slice::from_ref(&path), &config_with(vec![], vec![]))
            .expect("collecting should succeed");

        assert_eq!(files.len(), 1);
        assert!(files.first().is_some_and(|(path, _)| path.ends_with("lib.rs")));
    }

    #[test]
    fn a_single_file_with_an_unsupported_type_is_reported_and_skipped() {
        let directory = temporary_directory();
        let path = write(&directory, "archive.zip", "content\n");

        let files = collect_files(&[path], &config_with(vec![], vec![])).expect("collecting should succeed");

        assert_eq!(files, [] as [(PathBuf, FileKind); 0]);
    }

    #[test]
    fn a_forced_kind_accepts_any_file_name() {
        let directory = temporary_directory();
        let path = write(&directory, "notes.unknown", "# comment\n");
        let mut config = config_with(vec![], vec![]);
        config.kind = Some(FileKind::Shell);

        let files = collect_files(&[path], &config).expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["notes.unknown"]);
    }

    #[test]
    fn duplicate_paths_are_collected_once() {
        let directory = temporary_directory();
        let path = write(&directory, "lib.rs", "// comment\n");

        let files = collect_files(
            &[directory.path().to_path_buf(), path.clone(), path],
            &config_with(vec![], vec![]),
        )
        .expect("collecting should succeed");

        assert_eq!(files.len(), 1);
    }

    #[test]
    fn several_directories_are_collected_in_sorted_order() {
        let first = temporary_directory();
        let second = temporary_directory();
        write(&first, "a.rs", "// comment\n");
        write(&second, "b.rs", "// comment\n");

        let files = collect_files(
            &[first.path().to_path_buf(), second.path().to_path_buf()],
            &config_with(vec![], vec![]),
        )
        .expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["a.rs", "b.rs"]);
    }

    #[test]
    fn no_path_falls_back_to_the_current_directory() {
        let files = collect_files(&[], &config_with(vec!["target"], vec!["toml"])).expect("collecting should succeed");

        assert!(
            files.iter().any(|(path, _)| path.ends_with("Cargo.toml")),
            "the working directory should be walked: {files:?}"
        );
    }

    #[test]
    fn repo_relative_excludes_apply_when_walking_a_subdirectory() {
        let directory = temporary_directory();
        write(&directory, "crates/slb/src/lib.rs", "// keep\n");
        write(&directory, "crates/slb/tests/fixtures/example.rs", "// skip\n");
        let canonical_root =
            cli_tools_common::resolve_input_path(Some(directory.path())).expect("temporary directory should resolve");
        let mut config = config_with(vec!["crates/slb/tests/fixtures"], vec![]);
        config.repo_root = Some(canonical_root);

        let files = collect_files(&[directory.path().join("crates/slb")], &config).expect("collecting should succeed");

        assert_eq!(collected_names(&files), vec!["lib.rs"]);
    }

    #[test]
    fn a_missing_path_is_an_error() {
        let directory = temporary_directory();
        assert!(collect_files(&[directory.path().join("missing")], &config_with(vec![], vec![])).is_err());
    }
}
