//! Parsers for the Serato DJ tags that Serato stores as GEOB frames in audio file tags.
//!
//! track-rename and the AudioBatch Rust application use them,
//! and the AudioBatch C++ parser follows the same bounds and selection rules,
//! so a behavior change here needs the matching C++ change in AudioBatch.
//! The parsers take the raw frame bytes, so they work with any tag library,
//! and they do no terminal printing, so any front end can present the data.
//! `SeratoData::parse` takes `(description, data)` pairs of the GEOB frames
//! and collects the parse errors instead of printing them.

mod analysis;
mod autotags;
mod beatgrid;
pub mod colouring;
mod markers;
pub mod native;
mod overview;
#[cfg(test)]
mod test_helpers;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Display;
use std::str::FromStr;

pub use analysis::{AnalysisVersion, AnalysisVersionError};
pub use autotags::{AutoTags, AutoTagsError, AutoTagsField, AutoTagsNumberError, parse_tag_number};
pub use beatgrid::{BeatGrid, BeatGridError, BeatGridMarker};
pub use markers::{BpmLock, Color, Cue, Loop, Markers, MarkersError};
pub use overview::{
    BAND_COUNT, MAXIMUM_SLICES, OVERVIEW_PARSER_VERSION, OVERVIEW_TAG_KIND, Overview, OverviewError, Slice,
};

/// Highest record or duplicate count accepted for bounded Serato tags, matching the C++ parser contract.
pub const MAXIMUM_RECORDS: usize = 4096;

/// Largest raw Serato tag payload accepted in bytes, matching the C++ parser contract.
pub const MAXIMUM_PAYLOAD_BYTES: usize = 2 + MAXIMUM_SLICES * BAND_COUNT;

/// An unrecognized GEOB frame description.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Unknown tag description: {description}")]
pub struct UnknownTagError {
    /// The unrecognized description.
    pub description: String,
}

/// All Serato tag data of a file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeratoData {
    /// Parsed analysis version tag.
    pub analysis: Option<AnalysisVersion>,
    /// Parsed autotags data.
    pub autotags: Option<AutoTags>,
    /// Parsed beatgrid data.
    pub beatgrid: Option<BeatGrid>,
    /// Parsed cue, loop, color, and BPM lock markers.
    pub markers: Vec<Markers>,
    /// Parsed waveform overview data.
    pub overview: Option<Overview>,
    /// Errors from tags that could not be parsed, one message per tag.
    pub errors: Vec<String>,
}

/// Serato tag types, identified by the GEOB frame description.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum SeratoTag {
    /// Serato analysis version number.
    Analysis,
    /// BPM, auto gain, and manual gain values.
    Autotags,
    /// Beatgrid markers.
    BeatGrid,
    /// Cue points, loops, track color, and BPM lock status.
    Markers,
    /// Waveform overview data.
    Overview,
}

impl SeratoData {
    /// Parses the Serato tags among the given GEOB frames, as `(description, data)` pairs.
    ///
    /// Frames with other descriptions are ignored. The first valid frame of each kind wins,
    /// and recovered invalid duplicates do not leave errors.
    /// Valid Markers2 frames take precedence over legacy markers regardless of frame order.
    /// Returns `None` when no Serato tag was found, valid or not.
    #[must_use]
    pub fn parse<'a>(frames: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Option<Self> {
        let mut data = Self::default();
        let mut found_any = false;
        let mut selected = BTreeSet::new();
        let mut counts = BTreeMap::new();
        let mut errors = BTreeMap::new();
        let mut legacy = Vec::new();
        for (description, bytes) in frames {
            let Ok(tag) = SeratoTag::from_str(description) else {
                continue;
            };
            found_any = true;
            if description == "Serato Markers_" {
                if legacy.len() < MAXIMUM_RECORDS {
                    legacy.push(bytes);
                } else {
                    errors
                        .entry(SeratoTag::Markers)
                        .or_insert_with(|| String::from("Too many legacy marker frames"));
                }
                continue;
            }
            if selected.contains(&tag) {
                continue;
            }
            if tag != SeratoTag::Overview {
                let count = counts.entry(tag).or_insert(0_usize);
                if *count >= MAXIMUM_RECORDS {
                    continue;
                }
                *count += 1;
            }
            let result = match tag {
                SeratoTag::Analysis => AnalysisVersion::parse(bytes)
                    .map(|value| data.analysis = Some(value))
                    .map_err(|error| error.to_string()),
                SeratoTag::Autotags => AutoTags::parse(bytes)
                    .map(|value| data.autotags = Some(value))
                    .map_err(|error| error.to_string()),
                SeratoTag::BeatGrid => BeatGrid::parse(bytes)
                    .map(|value| data.beatgrid = Some(value))
                    .map_err(|error| error.to_string()),
                SeratoTag::Markers => Markers::parse(bytes)
                    .map(|value| data.markers = value)
                    .map_err(|error| error.to_string()),
                SeratoTag::Overview => Overview::parse(bytes)
                    .map(|value| data.overview = Some(value))
                    .map_err(|error| error.to_string()),
            };
            if let Err(error) = result {
                errors.entry(tag).or_insert(error);
            } else {
                selected.insert(tag);
                errors.remove(&tag);
            }
        }
        if !selected.contains(&SeratoTag::Markers) {
            for bytes in legacy {
                match Markers::parse_legacy(bytes) {
                    Ok(markers) => {
                        data.markers = markers;
                        errors.remove(&SeratoTag::Markers);
                        break;
                    }
                    Err(error) => {
                        errors.insert(SeratoTag::Markers, error.to_string());
                    }
                }
            }
        }
        data.errors = errors
            .into_iter()
            .map(|(tag, error)| format!("{tag}: {error}"))
            .collect();
        found_any.then_some(data)
    }

    /// Returns the BPM from the autotags, or from the beatgrid when the autotags have none.
    #[must_use]
    pub fn bpm(&self) -> Option<f64> {
        self.autotags
            .as_ref()
            .map(|autotags| autotags.bpm)
            .filter(|&bpm| bpm > 0.0)
            .or_else(|| self.beatgrid.as_ref().and_then(BeatGrid::bpm).map(f64::from))
    }

    /// Returns true when the file had the given tag but it could not be parsed.
    #[must_use]
    pub fn failed_to_parse(&self, tag: SeratoTag) -> bool {
        let prefix = format!("{tag}: ");
        self.errors.iter().any(|error| error.starts_with(&prefix))
    }

    /// Returns the cue points.
    pub fn cues(&self) -> impl Iterator<Item = &Cue> {
        self.markers.iter().filter_map(|marker| match marker {
            Markers::Cue(cue) => Some(cue),
            _ => None,
        })
    }

    /// Returns the track color, from the last COLOR record when the tag holds several, as each record replaces the last.
    #[must_use]
    pub fn track_color(&self) -> Option<Color> {
        self.markers.iter().rev().find_map(|marker| match marker {
            Markers::Color(color) => Some(*color),
            _ => None,
        })
    }
}

impl Display for SeratoData {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        writeln!(formatter, "Serato tags:")?;
        write_optional(formatter, SeratoTag::Autotags, self.autotags.as_ref())?;
        write_optional(formatter, SeratoTag::Analysis, self.analysis.as_ref())?;
        write_optional(formatter, SeratoTag::BeatGrid, self.beatgrid.as_ref())?;
        write_optional(formatter, SeratoTag::Overview, self.overview.as_ref())?;
        if self.markers.is_empty() {
            writeln!(formatter, "{}: None", SeratoTag::Markers)?;
        } else {
            writeln!(formatter, "{}:", SeratoTag::Markers)?;
            for marker in &self.markers {
                writeln!(formatter, "  {marker}")?;
            }
        }
        for error in &self.errors {
            writeln!(formatter, "Error: {error}")?;
        }
        Ok(())
    }
}

impl SeratoTag {
    /// Returns the GEOB frame description of the tag.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Analysis => "Serato Analysis",
            Self::Autotags => "Serato Autotags",
            Self::BeatGrid => "Serato BeatGrid",
            Self::Markers => "Serato Markers2",
            Self::Overview => "Serato Overview",
        }
    }
}

impl FromStr for SeratoTag {
    type Err = UnknownTagError;

    fn from_str(description: &str) -> Result<Self, Self::Err> {
        match description {
            "Serato Analysis" => Ok(Self::Analysis),
            "Serato Autotags" => Ok(Self::Autotags),
            "Serato BeatGrid" => Ok(Self::BeatGrid),
            "Serato Markers2" | "Serato Markers_" => Ok(Self::Markers),
            "Serato Overview" => Ok(Self::Overview),
            _ => Err(UnknownTagError {
                description: description.to_owned(),
            }),
        }
    }
}

impl Display for SeratoTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}",
            match self {
                Self::Analysis => "SeratoAnalysis",
                Self::Autotags => "SeratoAutotags",
                Self::BeatGrid => "SeratoBeatGrid",
                Self::Markers => "SeratoMarkers",
                Self::Overview => "SeratoOverview",
            }
        )
    }
}

/// Formats a position in milliseconds as `MM:SS.T`, the way Serato shows it.
#[must_use]
pub fn format_position_timestamp(position_in_ms: u32) -> String {
    // Rounding to whole tenths first carries into the seconds and minutes, so 59 999 ms reads "01:00.0".
    let total_tenths = (u64::from(position_in_ms) + 50) / 100;
    let minutes = total_tenths / 600;
    let seconds = (total_tenths % 600) / 10;
    let tenths = total_tenths % 10;
    format!("{minutes:02}:{seconds:02}.{tenths}")
}

/// Writes one tag line, with "None" when the tag is missing.
fn write_optional(formatter: &mut fmt::Formatter, tag: SeratoTag, value: Option<&impl Display>) -> fmt::Result {
    match value {
        Some(value) => writeln!(formatter, "{tag}: {value}"),
        None => writeln!(formatter, "{tag}: None"),
    }
}

#[cfg(test)]
mod test_serato_tag {
    use super::*;

    #[test]
    fn parses_known_descriptions() {
        for tag in [
            SeratoTag::Analysis,
            SeratoTag::Autotags,
            SeratoTag::BeatGrid,
            SeratoTag::Markers,
            SeratoTag::Overview,
        ] {
            assert_eq!(SeratoTag::from_str(tag.description()).expect("parses"), tag);
        }
    }

    #[test]
    fn rejects_unknown_descriptions() {
        let error = SeratoTag::from_str("Unknown Tag").expect_err("unknown description");
        assert_eq!(error.description, "Unknown Tag");
        assert_eq!(error.to_string(), "Unknown tag description: Unknown Tag");
        assert!(SeratoTag::from_str("").is_err());
    }

    #[test]
    fn displays_short_names() {
        assert_eq!(SeratoTag::Analysis.to_string(), "SeratoAnalysis");
        assert_eq!(SeratoTag::Markers.to_string(), "SeratoMarkers");
    }
}

#[cfg(test)]
mod test_serato_data {
    use base64::Engine as _;
    use base64::engine::general_purpose;

    use super::*;

    const AUTOTAGS: &[u8] = b"\x01\x01128.00\0-3.257\x000.000\0";

    #[test]
    fn parses_known_frames_and_ignores_others() {
        let frames = [
            ("Serato Analysis", &[2_u8, 1][..]),
            ("Serato Autotags", AUTOTAGS),
            ("Other", &[0xFF][..]),
        ];
        let data = SeratoData::parse(frames).expect("found serato tags");
        assert_eq!(
            data.analysis,
            Some(AnalysisVersion {
                major_version: 2,
                minor_version: 1
            })
        );
        assert_eq!(data.bpm(), Some(128.0));
        assert_eq!(data.errors, Vec::<String>::new());
    }

    #[test]
    fn the_last_markers2_color_record_is_the_track_color() {
        let mut payload = vec![0x01, 0x01];
        for color in [[0x00, 0x11, 0x22, 0x33], [0x00, 0x44, 0x55, 0x66]] {
            payload.extend_from_slice(b"COLOR\0");
            payload.extend_from_slice(&4_u32.to_be_bytes());
            payload.extend_from_slice(&color);
        }
        payload.push(0);
        let mut tag = vec![0x01, 0x01];
        tag.extend(general_purpose::STANDARD_NO_PAD.encode(&payload).bytes());
        tag.push(0);
        let data = SeratoData::parse([("Serato Markers2", tag.as_slice())]).expect("parses the markers");
        assert_eq!(data.track_color(), Some(Color::new([0x44, 0x55, 0x66])));
    }

    #[test]
    fn returns_none_without_serato_frames() {
        assert_eq!(SeratoData::parse([("Other", &[0_u8][..])]), None);
    }

    #[test]
    fn first_valid_duplicate_wins_and_clears_previous_failures() {
        for frames in [
            vec![
                ("Serato Analysis", &[2_u8][..]),
                ("Serato Analysis", &[2, 1]),
                ("Serato Analysis", &[3, 4]),
            ],
            vec![
                ("Serato Analysis", &[2_u8, 1][..]),
                ("Serato Analysis", &[2]),
                ("Serato Analysis", &[3, 4]),
            ],
        ] {
            let data = SeratoData::parse(frames).expect("matching tags");
            assert_eq!(
                data.analysis,
                Some(AnalysisVersion {
                    major_version: 2,
                    minor_version: 1
                })
            );
            assert_eq!(data.errors, [] as [std::string::String; 0]);
            assert!(!data.failed_to_parse(SeratoTag::Analysis));
        }
        let data = SeratoData::parse([("Serato Analysis", &[2_u8][..]), ("Serato Analysis", &[])])
            .expect("invalid duplicates");
        assert_eq!(data.errors.len(), 1);
    }
    #[test]
    fn legacy_fallback_and_markers2_precedence_are_independent_of_order() {
        let legacy = crate::markers::test_legacy::payload();
        let modern = b"\x01\x01AQFDT0xPUgAAAAAEAASRAA==\0".as_slice();
        let modern_markers = Markers::parse(modern).expect("modern track color");
        for frames in [
            vec![("Serato Markers_", legacy.as_slice()), ("Serato Markers2", modern)],
            vec![("Serato Markers2", modern), ("Serato Markers_", legacy.as_slice())],
        ] {
            let data = SeratoData::parse(frames).expect("markers");
            assert_eq!(data.markers, modern_markers);
            assert_eq!(data.errors, [] as [std::string::String; 0]);
        }
        for frames in [
            vec![
                ("Serato Markers2", b"invalid".as_slice()),
                ("Serato Markers_", legacy.as_slice()),
            ],
            vec![
                ("Serato Markers_", b"invalid".as_slice()),
                ("Serato Markers_", legacy.as_slice()),
            ],
        ] {
            let data = SeratoData::parse(frames).expect("fallback");
            assert_eq!(data.markers, Markers::parse_legacy(&legacy).expect("legacy"));
            assert_eq!(data.errors, [] as [std::string::String; 0]);
        }
        let data = SeratoData::parse([("Serato Markers_", b"invalid".as_slice())]).expect("invalid legacy");
        assert!(data.failed_to_parse(SeratoTag::Markers));
    }

    #[test]
    fn every_kind_selects_first_valid_and_reports_only_unrecovered_failures() {
        let grid = [
            &[1, 0, 0, 0, 0, 1][..],
            &0.25_f32.to_be_bytes(),
            &127.12_f32.to_be_bytes(),
            &[0],
        ]
        .concat();
        let cases = [
            ("Serato Analysis", &[2, 1][..]),
            ("Serato Autotags", AUTOTAGS),
            ("Serato BeatGrid", grid.as_slice()),
            ("Serato Markers2", b"\x01\x01AQFDT0xPUgAAAAAEAASRAA==\0"),
            (
                "Serato Overview",
                &[1, 5, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
            ),
        ];
        for (description, valid) in cases {
            let expected = SeratoData::parse([(description, valid)]).expect("valid kind");
            assert!(expected.errors.is_empty(), "{description}: {:?}", expected.errors);
            for frames in [
                [
                    (description, b"bad".as_slice()),
                    (description, valid),
                    (description, b"bad".as_slice()),
                ],
                [
                    (description, valid),
                    (description, valid),
                    (description, b"bad".as_slice()),
                ],
            ] {
                assert_eq!(SeratoData::parse(frames), Some(expected.clone()), "{description}");
            }
        }
        let data = SeratoData::parse([("Serato BeatGrid", grid.as_slice())]).expect("grid fallback");
        assert_eq!(
            data.bpm().expect("final BPM").to_bits(),
            f64::from(127.12_f32).to_bits()
        );
    }
    #[test]
    fn collects_errors_instead_of_printing() {
        let data = SeratoData::parse([("Serato Analysis", &[2_u8][..])]).expect("found serato tags");
        assert_eq!(data.analysis, None);
        assert_eq!(
            data.errors,
            ["SeratoAnalysis: Data is too short to contain version information"]
        );
        assert!(data.to_string().contains("Error: SeratoAnalysis"));
        assert!(data.failed_to_parse(SeratoTag::Analysis));
        assert!(!data.failed_to_parse(SeratoTag::Overview));
    }

    /// Selects the physically first valid overview against independent literal expectations for duplicate frames.
    #[test]
    fn overview_duplicate_order_has_independent_literal_expectations() {
        let first = [1, 5, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37];
        let mut second = first;
        second[2] = 180;
        let invalid = [1, 5, 0];
        for values in [
            vec![first.as_slice(), &second, &first],
            vec![invalid.as_slice(), &first, &second, &first],
            vec![first.as_slice(), &invalid, &second],
        ] {
            let data =
                SeratoData::parse(values.into_iter().map(|value| ("Serato Overview", value))).expect("overview tags");
            assert_eq!(data.overview.expect("first valid overview").slices(), &[[37; 16]]);
            assert_eq!(data.errors, [] as [String; 0]);
        }
        let invalid = SeratoData::parse([("Serato Overview", invalid.as_slice())]).expect("invalid overview");
        assert!(invalid.overview.is_none());
        assert!(invalid.failed_to_parse(SeratoTag::Overview));
    }

    #[test]
    fn overview_with_a_partial_slice_failed_to_parse() {
        let data = SeratoData::parse([("Serato Overview", &[1_u8, 5, 0][..])]).expect("found serato tags");
        assert_eq!(data.overview, None);
        assert!(data.failed_to_parse(SeratoTag::Overview));
    }

    #[test]
    fn parser_messages_are_flattened_only_at_the_reporting_boundary() {
        let data = SeratoData::parse([
            ("Serato Autotags", b"\x01\x0112x.00\0-3.257\0".as_slice()),
            ("Serato Markers2", b"\x01\x01!\0".as_slice()),
        ])
        .expect("found serato tags");
        assert_eq!(
            data.errors,
            [
                "SeratoAutotags: Failed to parse BPM: not a number \"12x.00\"",
                "SeratoMarkers: Failed to decode base64 data",
            ]
        );
    }

    #[test]
    fn display_lists_every_section() {
        let output = SeratoData::default().to_string();
        for section in [
            "Serato tags:",
            "SeratoAutotags: None",
            "SeratoMarkers: None",
            "SeratoOverview: None",
        ] {
            assert!(output.contains(section), "missing {section} in {output}");
        }
    }

    #[test]
    fn formats_positions_like_serato() {
        assert_eq!(format_position_timestamp(0), "00:00.0");
        assert_eq!(format_position_timestamp(61_500), "01:01.5");
        assert_eq!(format_position_timestamp(600_000), "10:00.0");
        assert_eq!(format_position_timestamp(59_999), "01:00.0");
        assert_eq!(format_position_timestamp(950), "00:01.0");
        assert_eq!(format_position_timestamp(949), "00:00.9");
        assert_eq!(format_position_timestamp(u32::MAX), "71582:47.3");
    }

    #[test]
    fn zero_autotags_bpm_falls_back_to_the_beatgrid() {
        let grid = [
            &[1, 0, 0, 0, 0, 1][..],
            &0.25_f32.to_be_bytes(),
            &120.0_f32.to_be_bytes(),
            &[0],
        ]
        .concat();
        let data = SeratoData::parse([
            ("Serato Autotags", b"\x01\x0100.00\x000.000\x000.000\0".as_slice()),
            ("Serato BeatGrid", grid.as_slice()),
        ])
        .expect("autotags and beatgrid");
        assert_eq!(data.bpm(), Some(120.0));
    }

    #[test]
    fn cues_lists_only_the_cue_points() {
        let legacy = crate::markers::test_legacy::payload();
        let data = SeratoData::parse([("Serato Markers_", legacy.as_slice())]).expect("legacy markers");
        let positions: Vec<u32> = data.cues().map(|cue| cue.position).collect();
        assert_eq!(positions, [488, 1000]);
    }

    #[test]
    fn attempts_per_kind_are_bounded_except_for_the_overview() {
        let mut frames = vec![("Serato Autotags", b"bad".as_slice()); MAXIMUM_RECORDS];
        frames.push(("Serato Autotags", AUTOTAGS));
        let data = SeratoData::parse(frames).expect("autotags");
        assert_eq!(data.autotags, None, "a valid frame after the bound is not read");
        assert!(data.failed_to_parse(SeratoTag::Autotags));
        let overview = [1_u8, 5, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2];
        let mut frames = vec![("Serato Overview", b"bad".as_slice()); MAXIMUM_RECORDS];
        frames.push(("Serato Overview", overview.as_slice()));
        let data = SeratoData::parse(frames).expect("overview");
        assert!(data.overview.is_some(), "overview duplicates are not bounded");
    }

    #[test]
    fn legacy_marker_frames_are_bounded() {
        let legacy = crate::markers::test_legacy::payload();
        let mut frames = vec![("Serato Markers_", b"bad".as_slice()); MAXIMUM_RECORDS];
        frames.push(("Serato Markers_", legacy.as_slice()));
        let data = SeratoData::parse(frames).expect("legacy markers");
        assert_eq!(data.markers, [], "a legacy frame after the bound is not read");
        assert!(data.failed_to_parse(SeratoTag::Markers));
    }
}

#[cfg(test)]
mod test_parser_properties {
    use base64::Engine as _;
    use proptest::prelude::*;

    use super::*;
    use crate::test_helpers::proptest_config;

    proptest! {
        #![proptest_config(proptest_config())]

        #[test]
        #[cfg_attr(miri, ignore = "property cases multiply the run time under Miri")]
        fn every_parser_returns_for_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = Overview::parse(&bytes);
            let _ = Overview::deserialize(&bytes);
            let _ = Markers::parse(&bytes);
            let _ = Markers::parse_legacy(&bytes);
            let _ = BeatGrid::parse(&bytes);
            let _ = AutoTags::parse(&bytes);
            let _ = native::decode_tag_base64(&bytes);
            let text = String::from_utf8_lossy(&bytes);
            for description in ["Serato Analysis", "Serato Overview", "Serato BeatGrid", "Serato Markers2"] {
                let _ = native::decode_native_value(&text, description);
            }
            let _ = SeratoData::parse([("Serato Markers2", bytes.as_slice()), ("Serato Autotags", bytes.as_slice())]);
        }

        #[test]
        #[cfg_attr(miri, ignore = "property cases multiply the run time under Miri")]
        fn markers2_envelopes_of_arbitrary_bodies_return(body in prop::collection::vec(any::<u8>(), 0..512)) {
            let mut payload = vec![0x01, 0x01];
            payload.extend(body);
            let text = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&payload);
            let envelope = [b"\x01\x01".as_slice(), text.as_bytes(), b"\0"].concat();
            let _ = Markers::parse(&envelope);
        }
    }
}
