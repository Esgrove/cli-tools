//! Fuzz the track-rename tag, album, genre, and file name formatters.
//!
//! The input is split at the first newline into an artist and a title, decoded lossily.
//! Formatting must not panic, must give trimmed output that formatting again leaves unchanged,
//! and the file name parts must hold no characters that file systems reject.

#![no_main]

use libfuzzer_sys::fuzz_target;
use track_rename::formatting::{format_album, format_filename, format_tags_for_artist_and_title};
use track_rename::genre::format_genre;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let (artist, title) = text.split_once('\n').unwrap_or(("", &text));

    let (formatted_artist, formatted_title) = format_tags_for_artist_and_title(artist, title);
    assert_eq!(
        formatted_artist.trim(),
        formatted_artist,
        "{artist:?} became {formatted_artist:?}"
    );
    assert_eq!(
        formatted_title.trim(),
        formatted_title,
        "{title:?} became {formatted_title:?}"
    );
    assert_eq!(
        format_tags_for_artist_and_title(&formatted_artist, &formatted_title),
        (formatted_artist.clone(), formatted_title.clone()),
        "{artist:?} and {title:?} did not reach a stable result"
    );

    let (file_artist, file_title) = format_filename(&formatted_artist, &formatted_title);
    for part in [&file_artist, &file_title] {
        assert!(
            !part.contains(['\\', '/', '<', '>', '|', ':', '*', '?', '"']),
            "{text:?} gave the file name part {part:?}"
        );
    }

    let album = format_album(&text);
    assert_eq!(album.trim(), album, "{text:?} became the album {album:?}");
    assert_eq!(format_album(&album), album, "{text:?} did not reach a stable album");
    let genre = format_genre(&text);
    assert_eq!(format_genre(&genre), genre, "{text:?} did not reach a stable genre");
});
