//! Property tests for the track-rename formatting pipeline and the Serato crate file codec.
//!
//! Generated artist, title, album, and genre strings mix words, featured artists, mix names,
//! brackets, separators, file extensions, and characters that are not allowed in file names.
//! The properties check that formatting never panics and gives trimmed output,
//! that file names hold no forbidden characters, and that crate files survive a write and read.
//! The idempotence properties are ignored until the formatter rules converge,
//! run them with `cargo test --test track_rename_property_tests -- --ignored`.
//! Set `PROPTEST_CASES` to run more cases than the default.

use std::path::PathBuf;

use proptest::prelude::*;

use track_rename::formatting::{format_album, format_filename, format_tags_for_artist_and_title};
use track_rename::genre::format_genre;
use track_rename::serato::SeratoCrate;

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
    #[ignore = "formatting is not idempotent yet, for example the title \"Artist{Artist}Artist\""]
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
    #[ignore = "album formatting is not idempotent yet, for example \"Artist\u{a0})\""]
    fn album_formatting_is_idempotent(album in fragment_text()) {
        let formatted = format_album(&album);
        prop_assert_eq!(format_album(&formatted), formatted);
    }

    #[test]
    #[ignore = "genre formatting is not idempotent yet, for example \"( / \""]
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
