//! Library support for formatting, renaming, and inspecting audio track metadata.

/// Audio file format detection and display.
pub mod file_format;
/// Artist, title, album, and filename formatting helpers.
pub mod formatting;
/// Genre normalization utilities and lookup tables.
pub mod genre;
/// Reading an `ID3v2` tag one frame at a time, so a malformed frame removes only itself.
pub mod id3_frames;
/// Repairing `ID3v2` frames whose content is clearly wrong.
mod id3_repair;
/// Placing an encoded `ID3v2` tag in an MP3 or AIFF file.
pub mod id3_write;
/// Rename diffs and divider lines printed to the terminal.
pub mod output;
/// Serato metadata parsing and crate file support.
pub mod serato;
/// Persistent state storage for processed tracks.
pub mod state;
/// Ordered literal and regex replacement rules with a prefilter.
pub mod substitutions;
/// Tag reading, writing, and display helpers.
pub mod tags;
/// Track model and file operations.
pub mod track;
/// Miscellaneous filesystem and string helpers.
pub mod utils;
