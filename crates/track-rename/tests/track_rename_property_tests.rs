//! Property tests for the track-rename formatting pipeline and the Serato crate file codec.
//!
//! Generated artist, title, album, and genre strings mix words, featured artists, mix names,
//! brackets, separators, file extensions, and characters that are not allowed in file names.
//! The properties check that formatting never panics, gives trimmed output,
//! and gives the same result when formatting its own output again,
//! that file names hold no forbidden characters and are valid on every platform,
//! that a formatted file name parses back to its artist and title,
//! that tags survive a write and read on every format, and that crate files survive a write and read.
//! Set `PROPTEST_CASES` to run more cases than the default.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use cli_tools_common::test_support::TempTree;
use cli_tools_common::{file_name_problem, windows_file_name_problem};
use proptest::prelude::*;

use track_rename::formatting::{format_album, format_filename, format_tags_for_artist_and_title};
use track_rename::genre::format_genre;
use track_rename::serato::SeratoCrate;
use track_rename::tags::{FileTags, write_tags};
use track_rename::track::Track;
use track_rename::utils::{get_tags_from_filename, into_nfc};

/// Fixtures whose tags the round trip property rewrites, one of each format.
const TAG_FIXTURES: [&str; 4] = [
    "tests/files/basic_tags/Basic Tags - Song - 16-44.aif",
    "tests/files/basic_tags/Basic Tags - Song - 16-44.flac",
    "tests/files/basic_tags/Basic Tags - Song - 16-44.m4a",
    "tests/files/basic_tags/Basic Tags - Song - 16-44.mp3",
];

/// Cases of the tag round trip property, which writes a file for each case.
const TAG_ROUND_TRIP_CASES: u32 = 32;

/// Fragments that exercise the individual formatting rules.
const FRAGMENTS: &[&str] = &[
    "Artist",
    "DJ Name",
    "the",
    "The",
    "Beatles, The",
    "and",
    "&",
    "feat.",
    "Feat",
    "ft.",
    "featuring",
    "Remix",
    "Extended Mix",
    "Original Mix",
    "Edit",
    "Clean",
    "Dirty",
    "Intro",
    "VIP",
    "Various Artists",
    "128",
    "128 BPM",
    "2024",
    "A.B.C.",
    "UPPERCASE TITLE",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    " - ",
    "-",
    " ",
    "  ",
    "/",
    " / ",
    ",",
    ".",
    "'",
    "\"",
    ":",
    "?",
    "*",
    "|",
    ".mp3",
    ".aif",
    "www.example.com",
    "é",
    "Ö",
    "\u{301}",
    "\u{a0}",
    "\t",
];

/// Strategy for a text built from formatting fragments.
fn fragment_text() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(FRAGMENTS), 0..10).prop_map(|parts| parts.concat())
}

/// Strategy for a text that starts with a word, so formatting never leaves it empty.
fn worded_text() -> impl Strategy<Value = String> {
    ("[A-Z][a-z]{1,8}", fragment_text()).prop_map(|(word, rest)| format!("{word} {rest}"))
}

/// Strategy for an absolute crate file track path, the only kind that a crate file stores.
fn track_path() -> impl Strategy<Value = PathBuf> {
    "(/[a-zA-Z0-9 ._()&'äöé-]{1,20}){1,5}".prop_map(PathBuf::from)
}

proptest! {
    #[test]
    fn tag_formatting_is_trimmed(artist in fragment_text(), title in fragment_text()) {
        let (formatted_artist, formatted_title) = format_tags_for_artist_and_title(&artist, &title);
        prop_assert_eq!(formatted_artist.trim(), formatted_artist.as_str());
        prop_assert_eq!(formatted_title.trim(), formatted_title.as_str());
    }

    #[test]
    fn tag_formatting_is_idempotent(artist in fragment_text(), title in fragment_text()) {
        let formatted = format_tags_for_artist_and_title(&artist, &title);
        prop_assert_eq!(format_tags_for_artist_and_title(&formatted.0, &formatted.1), formatted);
    }

    #[test]
    fn tag_formatting_never_panics_on_any_text(artist in any::<String>(), title in any::<String>()) {
        let _ = format_tags_for_artist_and_title(&artist, &title);
    }

    #[test]
    fn file_names_have_no_forbidden_characters(artist in fragment_text(), title in fragment_text()) {
        let (file_artist, file_title) = format_filename(&artist, &title);
        for part in [&file_artist, &file_title] {
            prop_assert!(!part.contains(['\\', '/', '<', '>', '|', ':', '*', '?', '"']), "{part:?}");
            prop_assert!(!part.contains("  "), "{part:?}");
            prop_assert_eq!(part.trim(), part.as_str());
        }
        prop_assert_eq!(format_filename(&file_artist, &file_title), (file_artist, file_title));
    }

    #[test]
    fn album_formatting_is_trimmed(album in fragment_text()) {
        let formatted = format_album(&album);
        prop_assert_eq!(formatted.trim(), formatted.as_str());
    }

    #[test]
    fn album_formatting_is_idempotent(album in fragment_text()) {
        let formatted = format_album(&album);
        prop_assert_eq!(format_album(&formatted), formatted);
    }

    #[test]
    fn genre_formatting_is_idempotent(genre in fragment_text()) {
        let formatted = format_genre(&genre);
        prop_assert_eq!(format_genre(&formatted), formatted);
    }

    #[test]
    fn crate_files_survive_write_and_read(
        version in "[ -~]{0,40}",
        columns in prop::collection::vec(("[a-z]{1,10}", "[0-9]{1,4}"), 0..8),
        tracks in prop::collection::vec(track_path(), 0..20),
    ) {
        let serato_crate = SeratoCrate { name: String::from("Crate"), version, columns, tracks };
        let parsed = SeratoCrate::from_bytes(String::from("Crate"), &serato_crate.to_bytes());
        prop_assert_eq!(parsed.ok(), Some(serato_crate));
    }

    #[test]
    fn crate_parsing_never_panics(data in prop::collection::vec(any::<u8>(), 0..512)) {
        let _ = SeratoCrate::from_bytes(String::from("Crate"), &data);
    }
}

proptest! {
    // About one in sixteen generated names has an artist with " - ", which the parse back test skips,
    // so large case counts need more rejects than the default allows.
    #![proptest_config(ProptestConfig {
        max_global_rejects: 100_000,
        ..ProptestConfig::default()
    })]

    #[test]
    fn formatted_file_names_are_valid_on_every_platform(artist in fragment_text(), title in fragment_text()) {
        let (formatted_artist, formatted_title) = format_tags_for_artist_and_title(&artist, &title);
        let (file_artist, file_title) = format_filename(&formatted_artist, &formatted_title);
        let stem = match (file_artist.is_empty(), file_title.is_empty()) {
            (true, true) => return Ok(()),
            (true, false) => file_title,
            (false, true) => file_artist,
            (false, false) => format!("{file_artist} - {file_title}"),
        };
        let name = format!("{stem}.mp3");
        prop_assert_eq!(file_name_problem(&name), None, "{:?}", name);
        prop_assert_eq!(windows_file_name_problem(&name), None, "{:?}", name);
    }

    #[test]
    fn formatted_file_name_parses_back_to_its_artist_and_title(artist in worded_text(), title in worded_text()) {
        let (formatted_artist, formatted_title) = format_tags_for_artist_and_title(&artist, &title);
        let (file_artist, file_title) = format_filename(&formatted_artist, &formatted_title);
        prop_assume!(!file_artist.is_empty() && !file_title.is_empty());
        prop_assume!(!file_artist.contains(" - ") && !file_artist.starts_with("Various Artists"));

        let parsed = get_tags_from_filename(&format!("{file_artist} - {file_title}"));

        prop_assert_eq!(parsed, Some((into_nfc(file_artist), into_nfc(file_title))));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(TAG_ROUND_TRIP_CASES))]

    #[test]
    fn written_tags_read_back_on_every_format(
        fixture in prop::sample::select(&TAG_FIXTURES[..]),
        artist in worded_text(),
        title in worded_text(),
    ) {
        let (formatted_artist, formatted_title) = format_tags_for_artist_and_title(&artist, &title);
        let tree = TempTree::new();
        let extension = Path::new(fixture).extension().unwrap().to_string_lossy();
        let path = tree.join(&format!("track.{extension}"));
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture), &path).unwrap();

        let mut track = Track::try_from_path(&path).unwrap();
        let mut tags = FileTags::read(&track, false).unwrap();
        track.tags.formatted_artist.clone_from(&formatted_artist);
        track.tags.formatted_title.clone_from(&formatted_title);
        track.tags.formatted_album = tags.album().map_or_default(Cow::into_owned);
        track.tags.formatted_genre = tags.genre().map_or_default(Cow::into_owned);
        write_tags(&track, &mut tags).unwrap();

        let reread = FileTags::read(&Track::try_from_path(&path).unwrap(), false).unwrap();
        // An empty value removes its field, so it reads back as missing.
        prop_assert_eq!(reread.artist().map(Cow::into_owned), (!formatted_artist.is_empty()).then_some(formatted_artist));
        prop_assert_eq!(reread.title().map(Cow::into_owned), (!formatted_title.is_empty()).then_some(formatted_title));
    }
}
