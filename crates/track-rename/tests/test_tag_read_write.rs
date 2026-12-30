//! Fixture-based tag reading and writing integration tests.

use std::path::{Path, PathBuf};

use cli_tools_common::test_support::TempTree;
use track_rename::tags::{FileTags, tag_lines, write_tags};
use track_rename::track::Track;

/// A test fixture file identified by directory, base name and extension.
struct FixtureCase {
    fixture_directory: &'static str,
    base_name: &'static str,
    extension: &'static str,
}

/// The genre and year read back from a file.
struct GenreAndYear {
    genre: Option<String>,
    year: Option<u16>,
}

/// Return the path of the fixture file for the given case.
fn fixture_path(case: &FixtureCase) -> PathBuf {
    Path::new("tests/files")
        .join(case.fixture_directory)
        .join(format!("{}.{}", case.base_name, case.extension))
}

/// Copy the fixture file into a new temporary tree and return the tree with the path of the copy.
///
/// The copy is removed when the tree is dropped, also when an assertion fails.
fn make_temp_fixture_copy(case: &FixtureCase) -> (TempTree, PathBuf) {
    let source = fixture_path(case);
    let tree = TempTree::new();
    let temp_path = tree.join(&format!(
        "{}_{}.{}",
        case.fixture_directory, case.base_name, case.extension
    ));
    std::fs::copy(&source, &temp_path).expect("Failed to copy fixture");
    (tree, temp_path)
}

/// Count GEOB and APIC frames for ID3-backed tags.
fn count_binary_frames(file_tags: &FileTags) -> usize {
    file_tags.get_id3().map_or(0, |tag| {
        tag.into_iter()
            .filter(|frame| matches!(frame.id_str(), "GEOB" | "APIC"))
            .count()
    })
}

/// Read tags from a temporary copy of the fixture and compare them to the expected values.
fn assert_tags_match_fixture(
    case: &FixtureCase,
    artist: Option<&str>,
    title: Option<&str>,
    album: Option<&str>,
    genre: Option<&str>,
) {
    let source = fixture_path(case);
    assert!(source.exists(), "Test fixture not found: {}", source.display());

    let (_tree, temp_path) = make_temp_fixture_copy(case);
    let track = Track::try_from_path(&temp_path).expect("Failed to create Track from fixture");
    let tag = track.read_tags(false).expect("Failed to read fixture tags");

    assert_eq!(
        tag.artist().as_deref(),
        artist,
        "Artist mismatch for {}",
        source.display()
    );
    assert_eq!(tag.title().as_deref(), title, "Title mismatch for {}", source.display());
    assert_eq!(tag.album().as_deref(), album, "Album mismatch for {}", source.display());
    assert_eq!(tag.genre().as_deref(), genre, "Genre mismatch for {}", source.display());

    drop(tag);
    drop(track);
}

/// Write new tags to a temporary copy of the fixture and verify they are read back unchanged,
/// with all binary frames preserved.
fn assert_roundtrip_for_fixture(case: &FixtureCase) {
    let source = fixture_path(case);
    assert!(source.exists(), "Test fixture not found: {}", source.display());

    let (_tree, temp_path) = make_temp_fixture_copy(case);
    let mut track = Track::try_from_path(&temp_path).expect("Failed to create Track from fixture");
    let mut file_tags = track.read_tags(false).expect("Failed to read fixture tags");
    let binary_frame_count = count_binary_frames(&file_tags);

    let artist = format!("{} {} Artist", case.fixture_directory, case.extension);
    let title = format!("{} {} Title", case.fixture_directory, case.extension);
    let album = format!("{} {} Album", case.fixture_directory, case.extension);
    let genre = format!("{} {} Genre", case.fixture_directory, case.extension);

    track.tags.formatted_artist.clone_from(&artist);
    track.tags.formatted_title.clone_from(&title);
    track.tags.formatted_album.clone_from(&album);
    track.tags.formatted_genre.clone_from(&genre);

    write_tags(&track, &mut file_tags).expect("Failed to write updated tags");

    let reread_track = Track::try_from_path(&temp_path).expect("Failed to recreate Track from updated fixture");
    let reread_tags = reread_track.read_tags(false).expect("Failed to re-read updated tags");

    assert_eq!(
        reread_tags.artist().as_deref(),
        Some(artist.as_str()),
        "Artist mismatch for {}",
        source.display()
    );
    assert_eq!(
        reread_tags.title().as_deref(),
        Some(title.as_str()),
        "Title mismatch for {}",
        source.display()
    );
    assert_eq!(
        reread_tags.album().as_deref(),
        Some(album.as_str()),
        "Album mismatch for {}",
        source.display()
    );
    assert_eq!(
        reread_tags.genre().as_deref(),
        Some(genre.as_str()),
        "Genre mismatch for {}",
        source.display()
    );
    assert_eq!(
        count_binary_frames(&reread_tags),
        binary_frame_count,
        "Binary frame count mismatch for {}",
        source.display()
    );

    drop(reread_tags);
    drop(reread_track);
    drop(file_tags);
    drop(track);
}

#[test]
fn test_missing_title_is_read_from_each_format() {
    for case in [
        FixtureCase {
            fixture_directory: "missing_title",
            base_name: "Missing Title - Song - 16-44",
            extension: "mp3",
        },
        FixtureCase {
            fixture_directory: "missing_title",
            base_name: "Missing Title - Song - 16-44",
            extension: "aif",
        },
        FixtureCase {
            fixture_directory: "missing_title",
            base_name: "Missing Title - Song - 16-44",
            extension: "flac",
        },
        FixtureCase {
            fixture_directory: "missing_title",
            base_name: "Missing Title - Song - 16-44",
            extension: "m4a",
        },
    ] {
        assert_tags_match_fixture(
            &case,
            Some("Missing Title"),
            None,
            Some("Missing Title"),
            Some("Electronic"),
        );
    }
}

#[test]
fn test_basic_tags_are_read_from_each_format() {
    for case in [
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "mp3",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "aif",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "flac",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "m4a",
        },
    ] {
        assert_tags_match_fixture(&case, Some("Basic Tags"), Some("Song - 16-44"), None, None);
    }
}

#[test]
fn test_extended_tags_are_read_from_each_format() {
    for case in [
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "mp3",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "aif",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "flac",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "m4a",
        },
    ] {
        assert_tags_match_fixture(
            &case,
            Some("Extended Tags"),
            Some("Song - 16-44"),
            Some("Extended Tags"),
            Some("Electronic"),
        );
    }
}

#[test]
fn test_no_tags_are_read_from_each_format() {
    for case in [
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "mp3",
        },
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "aif",
        },
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "flac",
        },
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "m4a",
        },
    ] {
        assert_tags_match_fixture(&case, None, None, None, None);
    }
}

#[test]
fn test_mp3_roundtrip_writes_all_tag_fields_for_all_fixture_sets() {
    for case in [
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "mp3",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "mp3",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "mp3",
        },
    ] {
        assert_roundtrip_for_fixture(&case);
    }
}

#[test]
fn test_aif_roundtrip_writes_all_tag_fields_for_all_fixture_sets() {
    for case in [
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "aif",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "aif",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "aif",
        },
    ] {
        assert_roundtrip_for_fixture(&case);
    }
}

#[test]
fn test_flac_roundtrip_writes_all_tag_fields_for_all_fixture_sets() {
    for case in [
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "flac",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "flac",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "flac",
        },
    ] {
        assert_roundtrip_for_fixture(&case);
    }
}

#[test]
fn test_m4a_roundtrip_writes_all_tag_fields_for_all_fixture_sets() {
    for case in [
        FixtureCase {
            fixture_directory: "no_tags",
            base_name: "No Tags - Song - 16-44",
            extension: "m4a",
        },
        FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension: "m4a",
        },
        FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension: "m4a",
        },
    ] {
        assert_roundtrip_for_fixture(&case);
    }
}

#[test]
fn test_m4a_write_keeps_other_atoms() {
    let case = FixtureCase {
        fixture_directory: "extended_tags",
        base_name: "Extended Tags - Song - 16-44",
        extension: "m4a",
    };
    let (_tree, temp_path) = make_temp_fixture_copy(&case);
    let mut track = Track::try_from_path(&temp_path).expect("Failed to create Track from fixture");
    let mut file_tags = track.read_tags(false).expect("Failed to read fixture tags");
    let other_lines = |tags: &FileTags| {
        tag_lines(tags)
            .into_iter()
            .filter(|line| !["©ART", "©nam", "©alb", "©gen"].iter().any(|key| line.starts_with(key)))
            .collect::<Vec<_>>()
    };
    let original = other_lines(&file_tags);
    assert!(original.iter().any(|line| line == "©wrt: Esgrove"));

    track.tags.formatted_artist = String::from("New Artist");
    track.tags.formatted_title = String::from("New Title");
    write_tags(&track, &mut file_tags).expect("Failed to write updated tags");

    let reread = Track::try_from_path(&temp_path)
        .expect("Failed to recreate Track")
        .read_tags(false)
        .expect("Failed to re-read updated tags");
    assert_eq!(reread.artist().as_deref(), Some("New Artist"));
    assert_eq!(reread.title().as_deref(), Some("New Title"));
    assert_eq!(reread.version_label(), "MP4/iTunes");
    assert_eq!(other_lines(&reread), original);
}

/// Write a raw genre into a copy of the fixture, format and write its tags as trackrename does,
/// and return the genre and year read back from the file.
fn format_written_genre(case: &FixtureCase, raw_genre: &str) -> GenreAndYear {
    let (_tree, temp_path) = make_temp_fixture_copy(case);
    let mut track = Track::try_from_path(&temp_path).expect("Failed to create Track from fixture");
    let mut file_tags = track.read_tags(false).expect("Failed to read fixture tags");
    track.format_tags(&file_tags);
    track.tags.formatted_genre = raw_genre.to_string();
    write_tags(&track, &mut file_tags).expect("Failed to write tags");

    let mut track = Track::try_from_path(&temp_path).expect("Failed to create Track from fixture");
    let mut file_tags = track.read_tags(false).expect("Failed to read fixture tags");
    track.format_tags(&file_tags);
    write_tags(&track, &mut file_tags).expect("Failed to write tags");

    let reread = Track::try_from_path(&temp_path)
        .expect("Failed to create Track from fixture")
        .read_tags(false)
        .expect("Failed to read fixture tags");
    GenreAndYear {
        genre: reread.genre().map(std::borrow::Cow::into_owned),
        year: reread.year(),
    }
}

#[test]
fn test_charts_genre_becomes_pop_and_sets_the_missing_year() {
    for extension in ["mp3", "aif", "flac", "m4a"] {
        let case = FixtureCase {
            fixture_directory: "basic_tags",
            base_name: "Basic Tags - Song - 16-44",
            extension,
        };
        let result = format_written_genre(&case, "2017 charts");
        assert_eq!(result.genre.as_deref(), Some("Pop"), "{extension}");
        assert_eq!(result.year, Some(2017), "{extension}");
    }
}

#[test]
fn test_charts_genre_keeps_an_existing_year() {
    for extension in ["mp3", "aif", "flac", "m4a"] {
        let case = FixtureCase {
            fixture_directory: "extended_tags",
            base_name: "Extended Tags - Song - 16-44",
            extension,
        };
        let result = format_written_genre(&case, "2017 charts");
        assert_eq!(result.genre.as_deref(), Some("Pop"), "{extension}");
        assert_eq!(result.year, Some(2024), "{extension}");
    }
}
