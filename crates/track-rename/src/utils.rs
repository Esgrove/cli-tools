//! Track collection, file name parsing, renaming, and other file system helpers.

use std::io::Write;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use colored::Colorize;
use rayon::prelude::*;

pub use cli_tools_common::{
    get_relative_path_from_current_working_directory, into_nfc, path_to_string, path_to_string_relative,
    resolve_input_path,
};

use cli_tools_common::{WalkOptions, collect_entries};

use crate::track::Track;

/// Recursively collect all supported audio tracks from given root path.
///
/// Hidden files, and hidden and system directories below the root such as `.Trash` or `$RECYCLE.BIN`, are skipped.
/// Symlinks are not followed, so a rename never acts on a link instead of the file.
/// Directories that cannot be read are reported and skipped.
#[must_use]
pub fn collect_tracks(root: &Path) -> Vec<Track> {
    let options = WalkOptions {
        recurse: true,
        max_depth: None,
        include_directories: false,
        skip_hidden_and_system: true,
    };
    let paths = collect_entries(root, &options, |error| {
        eprintln!("{}", format!("Failed to read directory entry: {error}").yellow());
    });
    paths.par_iter().filter_map(|path| Track::try_from_path(path)).collect()
}

/// Ask user to confirm action.
///
/// Note: everything except `n` or `N` is a yes.
///
/// # Panics
///
/// Panics if standard output cannot be flushed or standard input cannot be read.
#[must_use]
pub fn confirm() -> bool {
    print!("Proceed (y/n)? ");
    std::io::stdout().flush().expect("Failed to flush stdout");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).expect("Failed to read line");
    answer.trim().to_lowercase() != "n"
}

/// Check if the given path contains the subpath.
///
/// Checks if `subpath` is a part of `path`,
/// starting from the first matching path component in `path`.
/// Returns `true` if `subpath` exists within `path` and `false` otherwise.
///
/// # Examples
///
/// ```
/// # use std::path::Path;
/// # use track_rename::utils::contains_subpath;
/// let main_path = Path::new("/a/b/c/d");
/// let subpath = Path::new("b/c");
/// // `b/c` is a subpath of `/a/b/c/d`
/// assert!(contains_subpath(main_path, subpath));
///
/// let subpath = Path::new("c/d");
/// // `c/d` is a subpath of `/a/b/c/d`
/// assert!(contains_subpath(main_path, subpath));
///
/// let subpath = Path::new("x/y");
/// // `x/y` is not a subpath of `/a/b/c/d`
/// assert!(!contains_subpath(main_path, subpath));
///
/// let subpath = Path::new("b/c/x");
/// // `b/c/x` is not a subpath of `/a/b/c/d`
/// assert!(!contains_subpath(main_path, subpath));
///
/// let subpath = Path::new("/a/b/c/d/e");
/// // `/a/b/c/d/e` is longer than `/a/b/c/d`
/// assert!(!contains_subpath(main_path, subpath));
/// ```
#[must_use]
pub fn contains_subpath(path: &Path, subpath: &Path) -> bool {
    let main_components: Vec<_> = path.components().collect();
    let sub_components: Vec<_> = subpath.components().collect();

    // Sanity check
    if sub_components.len() > main_components.len() {
        return false;
    }

    // Find the start index of the first subpath component in the main path
    if let Some(first_sub_component) = sub_components.first() {
        for (index, main_component) in main_components.iter().enumerate() {
            if main_component == first_sub_component {
                // Check all the subcomponents match starting from this index
                if main_components.get(index..).is_some_and(|components| {
                    components
                        .iter()
                        .zip(sub_components.iter())
                        .all(|(main, sub)| main == sub)
                }) {
                    return true;
                }
            }
        }
    }
    false
}

/// Get file modified time as seconds since unix epoch.
///
/// # Errors
///
/// Returns an error if metadata or the modification time cannot be read,
/// or if the time predates the Unix epoch.
pub fn get_file_modified_time(path: &Path) -> anyhow::Result<u64> {
    let metadata = std::fs::metadata(path)?;
    let modified_time = metadata.modified()?;
    let duration = modified_time
        .duration_since(UNIX_EPOCH)
        .context("Failed to get duration since unix epoch")?;
    Ok(duration.as_secs())
}

/// Convert filename to artist and title tags.
/// Expects filename to be in format 'artist - title'.
#[must_use]
pub fn get_tags_from_filename(filename: &str) -> Option<(String, String)> {
    if !filename.contains(" - ") {
        eprintln!(
            "{}",
            format!("Can't parse full tag data from malformed filename: {filename}").yellow()
        );
        return if filename.is_empty() {
            None
        } else {
            Some((String::new(), filename.to_string()))
        };
    }
    let trimmed_filename = filename.trim_start_matches("Various Artists - ").trim();
    if let Some((artist_part, title_part)) = trimmed_filename.split_once(" - ") {
        let artist = into_nfc(artist_part.trim().to_string());
        let title = into_nfc(title_part.trim().to_string());
        Some((artist, title))
    } else {
        None
    }
}

/// Write a txt log file for failed tracks to current working directory.
///
/// # Errors
///
/// Returns an error if the log cannot be created, written, or canonicalized.
pub fn write_log_for_failed_files(paths: &[String]) -> anyhow::Result<()> {
    let filepath = Path::new("track-rename-failed.txt");
    let mut file = std::fs::File::create(filepath).context("Failed to create output file")?;
    for path in paths {
        writeln!(file, "{path}")?;
    }
    println!("Logged failed files to: {}", dunce::canonicalize(filepath)?.display());
    Ok(())
}

#[cfg(test)]
mod test_filename_and_tags {
    use super::*;

    #[test]
    fn parses_standard_format() {
        let filename = "Artist - Title";
        assert_eq!(
            get_tags_from_filename(filename),
            Some(("Artist".to_string(), "Title".to_string()))
        );
    }

    #[test]
    fn returns_empty_artist_for_no_delimiter() {
        let filename = "Songtitle (Remix)";
        assert_eq!(
            get_tags_from_filename(filename),
            Some((String::new(), "Songtitle (Remix)".into()))
        );
    }

    #[test]
    fn preserves_additional_delimiters_in_title() {
        let filename = "Various Artists - Dave & Maurissa  - Look At The Stars (Dave's Starshine Club Mix)";
        assert_eq!(
            get_tags_from_filename(filename),
            Some((
                "Dave & Maurissa".to_string(),
                "Look At The Stars (Dave's Starshine Club Mix)".to_string()
            ))
        );
    }

    #[test]
    fn returns_none_for_empty_filename() {
        let filename = "";
        assert_eq!(get_tags_from_filename(filename), None);
    }

    #[test]
    fn strips_various_artists_prefix() {
        let filename = "Various Artists - DJ Snake - Turn Down for What";
        assert_eq!(
            get_tags_from_filename(filename),
            Some(("DJ Snake".to_string(), "Turn Down for What".to_string()))
        );
    }
}

#[cfg(test)]
mod test_string_and_path_helpers {
    use super::*;
    use std::path::Path;

    #[test]
    fn file_name_tags_are_composed() {
        assert_eq!(
            get_tags_from_filename("Cafe\u{301} Artist - a\u{308}"),
            Some(("Café Artist".to_string(), "ä".to_string()))
        );
    }

    #[test]
    fn empty_subpath_returns_false() {
        assert!(!contains_subpath(Path::new("/a/b"), Path::new("")));
    }

    #[test]
    fn single_component_match() {
        assert!(contains_subpath(Path::new("/a/b/c"), Path::new("b")));
    }

    #[test]
    fn full_path_equals_subpath() {
        assert!(contains_subpath(Path::new("a/b"), Path::new("a/b")));
    }

    #[test]
    fn subpath_longer_than_path_returns_false() {
        assert!(!contains_subpath(Path::new("a/b"), Path::new("a/b/c/d/e")));
    }

    #[test]
    fn no_match_at_all() {
        assert!(!contains_subpath(Path::new("/a/b/c"), Path::new("x/y")));
    }

    #[test]
    fn match_not_contiguous_returns_false() {
        assert!(!contains_subpath(Path::new("a/b/c/d"), Path::new("a/c")));
    }
}

#[cfg(test)]
mod test_file_operations {
    use super::*;
    use crate::track::Track;
    use cli_tools_common::test_support::TempTree;

    #[test]
    fn collect_tracks_finds_all_supported_fixtures() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files");
        let tracks = collect_tracks(&root);
        assert_eq!(
            tracks.len(),
            16,
            "Expected mp3, aif, flac and m4a files in four fixture directories"
        );
        assert!(
            tracks
                .iter()
                .all(|track| track.path.extension().is_some_and(|extension| extension != "crate"))
        );
    }

    #[test]
    fn collect_tracks_skips_hidden_and_system_directories() {
        let tree = TempTree::new();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/basic_tags/Basic Tags - Song - 16-44.mp3");
        for relative in [
            "Music/Visible/song.mp3",
            "Music/.hidden.mp3",
            "Music/.Trash/song.mp3",
            "Music/Visible/.cache/song.mp3",
            "Music/$RECYCLE.BIN/song.mp3",
        ] {
            std::fs::copy(&fixture, tree.file(relative)).unwrap();
        }

        let tracks = collect_tracks(&tree.join("Music"));

        let paths: Vec<_> = tracks.iter().map(|track| track.path.clone()).collect();
        assert_eq!(paths, vec![tree.join("Music/Visible/song.mp3")]);
    }

    #[test]
    fn collect_tracks_from_a_hidden_root_finds_its_tracks() {
        let tree = TempTree::new();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/basic_tags/Basic Tags - Song - 16-44.mp3");
        std::fs::copy(&fixture, tree.file(".Music/song.mp3")).unwrap();

        assert_eq!(collect_tracks(&tree.join(".Music")).len(), 1);
    }

    #[test]
    fn collect_tracks_on_empty_directory_returns_nothing() {
        let tree = TempTree::new();
        assert_eq!(collect_tracks(tree.path()), [] as [Track; 0]);
    }

    #[test]
    fn modified_time_is_after_epoch() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let modified = get_file_modified_time(&path).expect("should read modified time");
        assert!(modified > 0);
        assert!(get_file_modified_time(Path::new("does/not/exist.mp3")).is_err());
    }
}
