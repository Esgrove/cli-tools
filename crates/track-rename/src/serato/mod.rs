//! Serato metadata of audio tracks: tag printing and crate files.
//!
//! The tag parsers live in `cli-tools-serato`, which this module re-exports.
//! This module reads the Serato data from the `GEOB` frames of an `ID3v2` tag
//! and from the native `SERATO_*` Vorbis comments of a FLAC file,
//! and renders the parsed data for the terminal with colors and a drawn waveform overview.
//! `serato_crate` reads and writes Serato `.crate` files.

/// Serato crate file reading and writing helpers.
pub mod serato_crate;

use std::fmt::Write as _;

use cli_tools_common::print_error;
use colored::{ColoredString, Colorize};
use crossterm::terminal;
use lofty::config::ParsingMode;
use lofty::id3::v2::{Frame, GeneralEncapsulatedObject, Id3v2Tag};
use lofty::ogg::tag::VorbisComments;

pub use cli_tools_serato::colouring::{OverviewColour, column_colours};
pub use cli_tools_serato::{
    AnalysisVersion, AutoTags, BAND_COUNT, BeatGrid, BpmLock, Color, Cue, Loop, Markers, Overview, SeratoData,
    SeratoTag, Slice, format_position_timestamp,
};

pub use crate::serato::serato_crate::SeratoCrate;
use crate::tags::FileTags;

/// Number of rows in the rendered terminal waveform, each showing two raster cells.
const WAVEFORM_HEIGHT: usize = BAND_COUNT / 2;

/// Terminal width used when the output is not a terminal.
const DEFAULT_TERMINAL_WIDTH: u16 = 120;

/// Lowest palette index drawn as foreground. Index 0 is black and 1 is the background.
const FIRST_FOREGROUND_INDEX: u8 = 2;

/// Highest palette index drawn as foreground. The indices above the 6x6x6 color cube are unverified.
const LAST_FOREGROUND_INDEX: u8 = 215;

/// Parse the Serato data of a file's tags.
///
/// MP3 and AIFF files keep it in `GEOB` frames, and FLAC files in native `SERATO_*` Vorbis comments.
/// Returns `None` when the tags have no Serato data, which is always the case for M4A files.
#[must_use]
pub fn parse_serato_data(file_tags: &FileTags) -> Option<SeratoData> {
    let objects = match file_tags {
        FileTags::Id3(tag) => geob_objects(tag),
        FileTags::Vorbis(comments) => native_objects(comments),
        FileTags::Mp4(_) => return None,
    };
    SeratoData::parse(
        objects
            .iter()
            .map(|(description, data)| (description.as_str(), data.as_slice())),
    )
}

/// Parse and print Serato tag data if any is present.
///
/// Tags that could not be parsed are printed as errors after the parsed data.
pub fn print_serato_tags(file_tags: &FileTags) {
    if let Some(serato_data) = parse_serato_data(file_tags) {
        let terminal_width = terminal::size().map_or(DEFAULT_TERMINAL_WIDTH, |(width, _)| width);
        print!("{}", format_serato_data(&serato_data, terminal_width));
        for error in &serato_data.errors {
            print_error(error);
        }
    }
}

/// Format the parsed Serato data for the terminal, drawing the overview at most `terminal_width` columns wide.
#[must_use]
pub fn format_serato_data(serato_data: &SeratoData, terminal_width: u16) -> String {
    let mut output = String::new();
    let _ = writeln!(output, "{}", "Serato tags:".cyan().bold());
    write_optional(&mut output, SeratoTag::Autotags, serato_data.autotags.as_ref());
    write_optional(&mut output, SeratoTag::Analysis, serato_data.analysis.as_ref());
    write_optional(&mut output, SeratoTag::BeatGrid, serato_data.beatgrid.as_ref());
    match &serato_data.overview {
        Some(overview) => {
            let _ = write!(
                output,
                "{}:\n{}",
                SeratoTag::Overview,
                draw_overview(overview, usize::from(terminal_width))
            );
        }
        None => {
            let _ = writeln!(output, "{}: None", SeratoTag::Overview);
        }
    }
    if serato_data.markers.is_empty() {
        let _ = writeln!(output, "{}: None", SeratoTag::Markers);
    } else {
        let _ = writeln!(output, "{}:", SeratoTag::Markers);
        for marker in &serato_data.markers {
            let _ = writeln!(output, "  {}", format_marker(marker));
        }
    }
    output
}

/// Format one Markers2 entry, with cue points, loops, and the track color in their own colors.
#[must_use]
pub fn format_marker(marker: &Markers) -> String {
    match marker {
        Markers::BpmLock(bpm_lock) => bpm_lock.to_string(),
        Markers::Color(color) => format!("Color: {}", colorize(&color.to_string(), *color)),
        Markers::Cue(cue) => format_cue(cue),
        Markers::Loop(saved_loop) => format_loop(saved_loop),
    }
}

/// Draw the overview raster as a waveform at most `maximum_width` columns wide.
///
/// Each cell is a palette index, not a level, so the shape comes from the foreground cells
/// and each column takes the decoded palette color of the slices it covers.
/// Every text row shows two cells with half blocks, top to bottom.
#[must_use]
pub fn draw_overview(overview: &Overview, maximum_width: usize) -> String {
    let slices = overview.slices();
    let width = maximum_width.min(slices.len());
    if width == 0 {
        return String::new();
    }
    let colours = column_colours(overview, 0.0, 1.0, width);
    let masks: Vec<[bool; BAND_COUNT]> = (0..width)
        .map(|column| {
            let first = column * slices.len() / width;
            let last = ((column + 1) * slices.len() / width).max(first + 1);
            foreground_mask(slices.get(first..last).unwrap_or_default())
        })
        .collect();

    let mut waveform = String::new();
    for row in 0..WAVEFORM_HEIGHT {
        for (mask, colour) in masks.iter().zip(&colours) {
            let top = mask.get(2 * row).copied().unwrap_or(false);
            let bottom = mask.get(2 * row + 1).copied().unwrap_or(false);
            let symbol = match (top, bottom) {
                (true, true) => "█",
                (true, false) => "▀",
                (false, true) => "▄",
                (false, false) => " ",
            };
            match colour {
                Some(colour) => {
                    let [red, green, blue] = colour_components(*colour);
                    let _ = write!(waveform, "{}", symbol.truecolor(red, green, blue));
                }
                None => waveform.push_str(symbol),
            }
        }
        waveform.push('\n');
    }
    waveform
}

/// Decode the description and payload of every `GEOB` frame of an `ID3v2` tag, in tag order.
///
/// A frame whose object fields are malformed is skipped, so it cannot hide the other frames.
fn geob_objects(tag: &Id3v2Tag) -> Vec<(String, Vec<u8>)> {
    tag.into_iter()
        .filter_map(|frame| {
            let Frame::Binary(binary) = frame else {
                return None;
            };
            if frame.id_str() != "GEOB" {
                return None;
            }
            let object = GeneralEncapsulatedObject::parse(&binary.data, ParsingMode::Strict, frame.flags()).ok()?;
            Some((object.descriptor.unwrap_or_default(), object.data))
        })
        .collect()
}

/// Decode the native `SERATO_*` Vorbis comments of a FLAC file into frame descriptions and payloads.
///
/// A value that is not a valid wrapper is passed on empty, so its tag reads as invalid rather than absent.
fn native_objects(comments: &VorbisComments) -> Vec<(String, Vec<u8>)> {
    comments
        .items()
        .filter_map(|(key, value)| {
            let description = cli_tools_serato::native::native_field_description(key)?;
            Some((
                String::from(description),
                cli_tools_serato::native::decode_native_value(value, description).unwrap_or_default(),
            ))
        })
        .collect()
}

/// Format a cue point with its name in the cue color.
fn format_cue(cue: &Cue) -> String {
    let name = if cue.name.is_empty() {
        format_position_timestamp(cue.position)
    } else {
        cue.name.clone()
    };
    let seconds = f64::from(cue.position) / 1000.0;
    format!(
        "Cue {}: {:<12} {seconds:>7.3}s",
        u16::from(cue.index) + 1,
        colorize(&name, cue.color)
    )
}

/// Format a saved loop with its title in the loop color.
fn format_loop(saved_loop: &Loop) -> String {
    let name = if saved_loop.name.is_empty() {
        let sign = if saved_loop.start_position < 0 { "-" } else { "" };
        format!(
            "{sign}{}",
            format_position_timestamp(saved_loop.start_position.unsigned_abs())
        )
    } else {
        saved_loop.name.clone()
    };
    let title = colorize(&format!("Loop {}", u16::from(saved_loop.index) + 1), saved_loop.color);
    format!(
        "{title}: {name} [{:.2}s - {:.2}s] {}",
        f64::from(saved_loop.start_position) / 1000.0,
        f64::from(saved_loop.end_position) / 1000.0,
        if saved_loop.locked { "locked" } else { "unlocked" }
    )
}

/// Color text with a Serato marker color.
fn colorize(text: &str, color: Color) -> ColoredString {
    text.truecolor(color.red, color.green, color.blue)
}

/// Return which raster rows have a foreground cell in any of the slices.
fn foreground_mask(slices: &[Slice]) -> [bool; BAND_COUNT] {
    std::array::from_fn(|row| {
        slices.iter().any(|slice| {
            slice
                .get(row)
                .is_some_and(|index| (FIRST_FOREGROUND_INDEX..=LAST_FOREGROUND_INDEX).contains(index))
        })
    })
}

/// Return the 8-bit RGB components of an overview colour.
fn colour_components(colour: OverviewColour) -> [u8; 3] {
    let [_, red, green, blue] = colour.to_rgb_u32().to_be_bytes();
    [red, green, blue]
}

/// Write one tag line, with "None" when the tag is missing.
fn write_optional(output: &mut String, tag: SeratoTag, value: Option<&impl std::fmt::Display>) {
    let _ = match value {
        Some(value) => writeln!(output, "{tag}: {value}"),
        None => writeln!(output, "{tag}: None"),
    };
}

#[cfg(test)]
mod test_serato_data {
    use std::path::{Path, PathBuf};

    use cli_tools_common::utils::strip_ansi_codes;

    use super::*;

    /// Return the path to the extended tags MP3 test file.
    fn extended_tags_mp3_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/extended_tags/Extended Tags - Song - 16-44.mp3")
    }

    /// Read the tags of a test file.
    fn read_file_tags(path: &Path) -> FileTags {
        let track = crate::track::Track::try_from_path(path).expect("Failed to create Track from test file");
        FileTags::read_quiet(&track).expect("Failed to read tags from test file")
    }

    /// Read the Serato data of the extended tags MP3 test file.
    fn extended_tags_serato_data() -> SeratoData {
        parse_serato_data(&read_file_tags(&extended_tags_mp3_path()))
            .expect("SeratoData should be present in test file")
    }

    #[test]
    fn parses_serato_data_from_real_file() {
        let serato_data = extended_tags_serato_data();
        assert_eq!(serato_data.errors, Vec::<String>::new());
        assert_eq!(serato_data.analysis.expect("analysis").to_string(), "Version 2.1");
        let autotags = serato_data.autotags.expect("autotags");
        assert!((autotags.bpm - 120.0).abs() < f64::EPSILON);
        assert!(serato_data.beatgrid.is_some());
        assert_eq!(serato_data.overview.expect("overview").slices().len(), 240);
        assert_eq!(serato_data.markers.len(), 3);
    }

    #[test]
    fn returns_none_for_file_without_serato_data() {
        let test_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/basic_tags/Basic Tags - Song - 16-44.mp3");
        assert!(parse_serato_data(&read_file_tags(&test_path)).is_none());
    }

    #[test]
    fn formats_all_tag_sections() {
        let output = strip_ansi_codes(&format_serato_data(&extended_tags_serato_data(), 80));
        for expected in [
            "Serato tags:",
            "SeratoAutotags: BPM: 120.000, Auto Gain: 2.995 dB, Gain: 0.000 dB",
            "SeratoAnalysis: Version 2.1",
            "SeratoBeatGrid: Empty",
            "SeratoOverview:\n",
            "SeratoMarkers:\n",
            "  Color: [255,255,255]",
            "  Cue 1: 1              0.042s",
            "  BPM Lock: false",
        ] {
            assert!(output.contains(expected), "missing {expected:?} in:\n{output}");
        }
    }

    #[test]
    fn formats_none_for_missing_tags() {
        let output = strip_ansi_codes(&format_serato_data(&SeratoData::default(), 80));
        for tag in [
            "SeratoAutotags",
            "SeratoAnalysis",
            "SeratoBeatGrid",
            "SeratoOverview",
            "SeratoMarkers",
        ] {
            assert!(output.contains(&format!("{tag}: None")), "missing {tag} in:\n{output}");
        }
    }
}

#[cfg(test)]
mod test_markers {
    use cli_tools_common::utils::strip_ansi_codes;

    use super::*;

    /// Format a marker without the color escape codes.
    fn plain_marker(marker: &Markers) -> String {
        strip_ansi_codes(&format_marker(marker))
    }

    #[test]
    fn formats_cue_with_timestamp_when_unnamed() {
        let cue = Cue {
            index: 1,
            position: 61_500,
            color: Color::new([0xcc, 0, 0]),
            name: String::new(),
        };
        assert_eq!(plain_marker(&Markers::Cue(cue)), "Cue 2: 01:01.5       61.500s");
    }

    #[test]
    fn formats_named_loop() {
        let saved_loop = Loop {
            index: 0,
            start_position: 1000,
            end_position: 3500,
            color: Color::new([0x27, 0xaa, 0xe1]),
            locked: true,
            name: String::from("Intro"),
        };
        assert_eq!(
            plain_marker(&Markers::Loop(saved_loop)),
            "Loop 1: Intro [1.00s - 3.50s] locked"
        );
    }

    #[test]
    fn formats_unnamed_loop_with_negative_start() {
        let saved_loop = Loop {
            index: 2,
            start_position: -500,
            end_position: 1500,
            color: Color::new([0, 0, 0]),
            locked: false,
            name: String::new(),
        };
        assert_eq!(
            plain_marker(&Markers::Loop(saved_loop)),
            "Loop 3: -00:00.5 [-0.50s - 1.50s] unlocked"
        );
    }

    #[test]
    fn formats_color_and_bpm_lock() {
        assert_eq!(plain_marker(&Markers::Color(Color::new([1, 2, 3]))), "Color: [1,2,3]");
        assert_eq!(
            plain_marker(&Markers::BpmLock(BpmLock { enabled: true })),
            "BPM Lock: true"
        );
    }
}

#[cfg(test)]
mod test_overview {
    use cli_tools_common::utils::strip_ansi_codes;

    use super::*;

    /// Background palette index.
    const BACKGROUND: u8 = 1;

    /// A foreground palette index, RGB (153, 102, 51).
    const FOREGROUND: u8 = 121;

    /// Build a slice whose cells from `first_row` to `last_row` are foreground.
    fn slice_with_rows(first_row: usize, last_row: usize) -> Slice {
        std::array::from_fn(|row| {
            if (first_row..=last_row).contains(&row) {
                FOREGROUND
            } else {
                BACKGROUND
            }
        })
    }

    #[test]
    fn draws_one_column_per_slice_when_wide_enough() {
        let overview = Overview::from_slices(vec![slice_with_rows(0, 15), slice_with_rows(4, 11)]);
        let waveform = strip_ansi_codes(&draw_overview(&overview, 80));
        let rows: Vec<&str> = waveform.lines().collect();
        assert_eq!(rows.len(), WAVEFORM_HEIGHT);
        assert_eq!(rows, ["█ ", "█ ", "██", "██", "██", "██", "█ ", "█ "]);
    }

    #[test]
    fn uses_half_blocks_for_odd_rows() {
        let overview = Overview::from_slices(vec![slice_with_rows(1, 2)]);
        let rows: Vec<String> = strip_ansi_codes(&draw_overview(&overview, 80))
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(rows.first().map(String::as_str), Some("▄"));
        assert_eq!(rows.get(1).map(String::as_str), Some("▀"));
        assert!(rows.iter().skip(2).all(|row| row == " "));
    }

    #[test]
    fn combines_slices_into_narrower_width() {
        let slices = (0..6).map(|index| slice_with_rows(index, index)).collect();
        let waveform = strip_ansi_codes(&draw_overview(&Overview::from_slices(slices), 3));
        let rows: Vec<&str> = waveform.lines().collect();
        assert_eq!(&rows[..3], ["█  ", " █ ", "  █"]);
        assert!(rows.iter().all(|row| row.chars().count() == 3));
    }

    #[test]
    fn ignores_reserved_and_black_cells() {
        let mut slice = [0_u8; BAND_COUNT];
        slice[0] = 255;
        slice[1] = 216;
        let waveform = strip_ansi_codes(&draw_overview(&Overview::from_slices(vec![slice]), 80));
        assert!(waveform.lines().all(|row| row == " "));
    }

    #[test]
    fn draws_nothing_without_width_or_slices() {
        assert_eq!(
            draw_overview(&Overview::from_slices(vec![slice_with_rows(0, 1)]), 0),
            ""
        );
        assert_eq!(draw_overview(&Overview::default(), 80), "");
    }

    #[test]
    fn colours_columns_with_decoded_palette() {
        let overview = Overview::from_slices(vec![slice_with_rows(0, 15)]);
        let colours = column_colours(&overview, 0.0, 1.0, 1);
        let colour = colours
            .first()
            .copied()
            .flatten()
            .expect("foreground column has a colour");
        assert_eq!(colour_components(colour), [153, 102, 51]);
    }
}
