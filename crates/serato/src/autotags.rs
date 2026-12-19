//! The Serato Autotags tag, which holds the detected BPM and the auto and manual gain.

use std::fmt;
use std::fmt::Display;
use std::num::FpCategory;

/// Offset of the BPM field after the two version bytes.
const BPM_OFFSET: usize = 2;

/// Offset of the auto gain field.
const AUTO_GAIN_OFFSET: usize = 9;

/// Offset of the manual gain field, which is also the size of tags written without it.
const GAIN_OFFSET: usize = 16;

/// Size of a tag with all three fields.
const FULL_BYTES: usize = 22;

/// Longest tag number text accepted after trimming, the same bound as every other bounded tag text.
const MAXIMUM_NUMBER_TEXT_BYTES: usize = 32_768;

/// Serato autotags with BPM and gain values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutoTags {
    /// Beats per minute.
    pub bpm: f64,
    /// Calculated auto gain in dB.
    pub auto_gain: f64,
    /// Manually adjusted gain in dB.
    pub gain: f64,
}

/// An ASCII number field in an Autotags payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoTagsField {
    /// Beats per minute.
    Bpm,
    /// Calculated gain.
    AutoGain,
    /// Manual gain.
    Gain,
}

/// A malformed Autotags header or numeric field.
#[derive(Debug, thiserror::Error)]
pub enum AutoTagsError {
    /// The required fields are incomplete.
    #[error("Data is too short to contain all necessary information")]
    TooShort {
        /// Payload length in bytes.
        length: usize,
    },
    /// The size or version does not match the known layouts.
    #[error("Unexpected autotags size or version")]
    SizeOrVersion {
        /// Payload length in bytes.
        length: usize,
        /// Version bytes in the header.
        version: [u8; 2],
    },
    /// An ASCII field could not be decoded.
    #[error("Failed to parse {field}: {source}")]
    InvalidField {
        /// Field that could not be decoded.
        field: AutoTagsField,
        /// Concrete numeric decoding failure.
        #[source]
        source: AutoTagsNumberError,
    },
    /// The BPM is negative.
    #[error("Negative BPM: {bpm}")]
    NegativeBpm {
        /// Rejected BPM.
        bpm: f64,
    },
}

/// A malformed fixed-width ASCII number in an Autotags field.
#[derive(Debug, thiserror::Error)]
pub enum AutoTagsNumberError {
    /// The field has no zero padding.
    #[error("missing zero terminator")]
    MissingTerminator,
    /// Nonzero bytes follow the first zero.
    #[error("data after the zero terminator")]
    DataAfterTerminator,
    /// The field is not valid UTF-8.
    #[error("not UTF-8")]
    Utf8(#[source] std::str::Utf8Error),
    /// The trimmed text is longer than `MAXIMUM_NUMBER_TEXT_BYTES`.
    #[error("number text of {length} bytes is too long")]
    TooLong {
        /// Length of the trimmed text in bytes.
        length: usize,
    },
    /// The field does not use the accepted numeric syntax.
    #[error("not a number {text:?}")]
    InvalidSyntax {
        /// Original field text, including whitespace.
        text: String,
    },
    /// The floating-point parser rejected the field.
    #[error("{source} {text:?}")]
    Parse {
        /// Original field text, including whitespace.
        text: String,
        /// Floating-point parser failure.
        #[source]
        source: std::num::ParseFloatError,
    },
    /// The field overflowed or underflowed.
    #[error("out of range {text:?}")]
    OutOfRange {
        /// Original field text, including whitespace.
        text: String,
    },
}

impl AutoTags {
    /// Parses autotags data, which contains the BPM, auto gain, and manual gain values as ASCII numbers.
    ///
    /// | Offset | Length | Raw Value              | Decoded Value | Type                    | Description
    /// | ------ | ------ | ---------------------- | ------------- | ----------------------- | -----------
    /// |   `00` |   `02` | `01 01`                |               | *?* (2 bytes)           |
    /// |   `02` |   `07` | `31 31 35 2e 30 30 00` |      `115.00` | ASCII (zero-terminated) | BPM
    /// |   `09` |   `07` | `2d 33 2e 32 35 37 00` |      `-3.257` | ASCII (zero-terminated) | Auto Gain
    /// |   `16` |   `06` | `30 2e 30 30 30 00`    |       `0.000` | ASCII (zero-terminated) | Gain dB
    ///
    /// Real Serato exports also use compact, unpadded numeric fields in 20- or 21-byte payloads.
    /// Both layouts require terminated, finite numbers and reject extra nonzero data.
    ///
    /// # Errors
    ///
    /// Returns an error when the size or version is unexpected, a number cannot be parsed,
    /// or the BPM is negative.
    pub fn parse(data: &[u8]) -> Result<Self, AutoTagsError> {
        if matches!(data.len(), 20 | 21) && data.starts_with(&[1, 1]) {
            return Self::parse_compact(data);
        }
        let (Some(bpm_bytes), Some(auto_gain_bytes)) = (
            data.get(BPM_OFFSET..AUTO_GAIN_OFFSET),
            data.get(AUTO_GAIN_OFFSET..GAIN_OFFSET),
        ) else {
            return Err(AutoTagsError::TooShort { length: data.len() });
        };
        if !matches!(data.len(), GAIN_OFFSET | FULL_BYTES) || !data.starts_with(&[0x01, 0x01]) {
            return Err(AutoTagsError::SizeOrVersion {
                length: data.len(),
                version: data.first_chunk::<2>().copied().unwrap_or_default(),
            });
        }
        let bpm = fixed_number(bpm_bytes).map_err(|source| AutoTagsError::InvalidField {
            field: AutoTagsField::Bpm,
            source,
        })?;
        if bpm < 0.0 {
            return Err(AutoTagsError::NegativeBpm { bpm });
        }
        let auto_gain = fixed_number(auto_gain_bytes).map_err(|source| AutoTagsError::InvalidField {
            field: AutoTagsField::AutoGain,
            source,
        })?;
        // The manual gain field is missing in older files.
        let gain = match data.get(GAIN_OFFSET..) {
            Some(gain_bytes) if !gain_bytes.is_empty() => {
                fixed_number(gain_bytes).map_err(|source| AutoTagsError::InvalidField {
                    field: AutoTagsField::Gain,
                    source,
                })?
            }
            _ => 0.0,
        };
        Ok(Self { bpm, auto_gain, gain })
    }

    /// Parses three compact terminated numbers and at most one padding byte.
    fn parse_compact(data: &[u8]) -> Result<Self, AutoTagsError> {
        let mut remaining = data.get(2..).ok_or(AutoTagsError::TooShort { length: data.len() })?;
        let mut number = |field| {
            let length = remaining
                .iter()
                .position(|byte| *byte == 0)
                .ok_or(AutoTagsError::InvalidField {
                    field,
                    source: AutoTagsNumberError::MissingTerminator,
                })?;
            let (bytes, rest) = remaining.split_at(length + 1);
            remaining = rest;
            fixed_number(bytes).map_err(|source| AutoTagsError::InvalidField { field, source })
        };
        let bpm = number(AutoTagsField::Bpm)?;
        if bpm < 0.0 {
            return Err(AutoTagsError::NegativeBpm { bpm });
        }
        let auto_gain = number(AutoTagsField::AutoGain)?;
        let gain = number(AutoTagsField::Gain)?;
        if remaining.len() > 1 || remaining.iter().any(|byte| *byte != 0) {
            return Err(AutoTagsError::SizeOrVersion {
                length: data.len(),
                version: [1, 1],
            });
        }
        Ok(Self { bpm, auto_gain, gain })
    }
}

impl Display for AutoTags {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(
            formatter,
            "BPM: {:.3}, Auto Gain: {:.3} dB, Gain: {:.3} dB",
            self.bpm, self.auto_gain, self.gain
        )
    }
}

impl Display for AutoTagsField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Bpm => "BPM",
            Self::AutoGain => "Auto Gain",
            Self::Gain => "Gain dB",
        })
    }
}

/// Strictly parses a finite ASCII number with no ignored text.
///
/// Spaces and tabs around the number are ignored, but no other whitespace, sign prefix, or trailing text is,
/// so the Autotags fields and the standard tempo tags accept the same text.
///
/// # Errors
///
/// Returns an error when the text is too long, is not a plain decimal number, or overflows or underflows.
pub fn parse_tag_number(text: &str) -> Result<f64, AutoTagsNumberError> {
    let trimmed = text.trim_matches([' ', '\t']);
    if trimmed.len() > MAXIMUM_NUMBER_TEXT_BYTES {
        return Err(AutoTagsNumberError::TooLong { length: trimmed.len() });
    }
    if trimmed.is_empty()
        || trimmed.starts_with('+')
        || !trimmed.chars().all(|character| "0123456789.eE+-".contains(character))
    {
        return Err(AutoTagsNumberError::InvalidSyntax { text: text.to_owned() });
    }
    let value: f64 = trimmed.parse().map_err(|source| AutoTagsNumberError::Parse {
        text: text.to_owned(),
        source,
    })?;
    let significand = trimmed.split(['e', 'E']).next().unwrap_or_default();
    // A zero from a nonzero significand is an underflow, so the zero is classified exactly instead of with a tolerance.
    let underflowed = value.classify() == FpCategory::Zero
        && significand.contains(|character: char| ('1'..='9').contains(&character));
    if !value.is_finite() || underflowed {
        return Err(AutoTagsNumberError::OutOfRange { text: text.to_owned() });
    }
    Ok(value)
}

/// Parses a fixed-width ASCII number padded with zero bytes, rejecting anything after the padding.
fn fixed_number(bytes: &[u8]) -> Result<f64, AutoTagsNumberError> {
    let length = bytes
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(AutoTagsNumberError::MissingTerminator)?;
    let (digits, padding) = bytes.split_at(length);
    if padding.iter().any(|&byte| byte != 0) {
        return Err(AutoTagsNumberError::DataAfterTerminator);
    }
    let text = std::str::from_utf8(digits).map_err(AutoTagsNumberError::Utf8)?;
    parse_tag_number(text)
}

#[cfg(test)]
mod test_autotags {
    use super::*;

    /// Autotags payload version header.
    const HEADER: &[u8] = &[0x01, 0x01];

    #[test]
    fn parses_full_autotags_data() {
        let data = [HEADER, b"128.00\0", b"-3.257\0", b"0.000\0"].concat();
        let autotags = AutoTags::parse(&data).expect("Should parse valid autotags data");
        assert!((autotags.bpm - 128.0).abs() < 0.001);
        assert!((autotags.auto_gain + 3.257).abs() < 0.001);
        assert!(autotags.gain.abs() < 0.001);
    }

    #[test]
    fn ascii_values_retain_binary64_precision_and_range() {
        let data = [HEADER, b"127.12\0", b"1.135\0\0", b"0.001\0"].concat();
        let tags = AutoTags::parse(&data).expect("exact decimal source values");
        assert_eq!(tags.bpm.to_bits(), 127.12_f64.to_bits());
        assert_eq!(tags.auto_gain.to_bits(), 1.135_f64.to_bits());
        assert_eq!(tags.gain.to_bits(), 0.001_f64.to_bits());
        let data = [HEADER, b"1e100\0\0", b"1e-100\0", b"0.000\0"].concat();
        let tags = AutoTags::parse(&data).expect("finite binary64 range");
        assert_eq!(tags.bpm.to_bits(), 1e100_f64.to_bits());
        assert_eq!(tags.auto_gain.to_bits(), 1e-100_f64.to_bits());
    }

    #[test]
    fn parses_without_gain_field() {
        let data = [HEADER, b"128.00\0", b"-3.257\0"].concat();
        let autotags = AutoTags::parse(&data).expect("Should parse autotags without gain");
        assert!((autotags.bpm - 128.0).abs() < 0.001);
        assert!(autotags.gain.abs() < 0.001);
    }

    #[test]
    fn parses_positive_auto_gain() {
        let data = [HEADER, b"115.00\0", b"2.500\0\0", b"1.200\0"].concat();
        let autotags = AutoTags::parse(&data).expect("Should parse positive auto gain");
        assert!((autotags.bpm - 115.0).abs() < 0.001);
        assert!((autotags.auto_gain - 2.5).abs() < 0.001);
        assert!((autotags.gain - 1.2).abs() < 0.001);
    }

    #[test]
    fn parses_compact_real_serato_fields() {
        for data in [
            b"\x01\x01127.12\x001.135\x000.000\0".as_slice(),
            b"\x01\x0196.81\x002.682\x000.000\0",
            b"\x01\x0196.81\x002.682\x000.000\0\0",
        ] {
            let tags = AutoTags::parse(data).expect("compact terminated fields");
            assert!(tags.bpm > 0.0);
            assert!(tags.auto_gain > 0.0);
            assert_eq!(tags.gain, 0.0);
        }
    }

    #[test]
    fn compact_layout_rejects_corruption() {
        for data in [
            b"\x01\x01127.12\x001.135\x000.000x".as_slice(),
            b"\x01\x01127.12\x001.135\0NaNxx\0",
            b"\x01\x0196.81\x002.682\x000.000\0x",
            b"\x01\x01-27.12\x001.135\x000.000\0",
        ] {
            assert!(AutoTags::parse(data).is_err(), "{data:?}");
        }
    }

    #[test]
    fn fails_on_short_data() {
        let error = AutoTags::parse(&[0x01, 0x01, 0x31, 0x32, 0x38]).expect_err("short payload");
        assert!(matches!(error, AutoTagsError::TooShort { length: 5 }));
        assert_eq!(
            error.to_string(),
            "Data is too short to contain all necessary information"
        );
        assert!(AutoTags::parse(&[]).is_err());
    }

    #[test]
    fn invalid_fields_preserve_the_field_and_source() {
        let data = [HEADER, b"\xff28.00\0", b"-3.257\0"].concat();
        let error = AutoTags::parse(&data).expect_err("invalid UTF-8");
        assert_eq!(error.to_string(), "Failed to parse BPM: not UTF-8");
        assert!(std::error::Error::source(&error).is_some());
        let AutoTagsError::InvalidField {
            field: AutoTagsField::Bpm,
            source,
        } = error
        else {
            panic!("expected the BPM field");
        };
        assert!(matches!(source, AutoTagsNumberError::Utf8(_)));
        assert!(std::error::Error::source(&source).is_some());
        let error = parse_tag_number("1e").expect_err("incomplete exponent");
        assert!(matches!(error, AutoTagsNumberError::Parse { .. }));
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(error.to_string(), "invalid float literal \"1e\"");
    }

    #[test]
    fn rejects_damaged_numbers_and_sizes() {
        let valid = [HEADER, b"128.00\0", b"-3.257\0", b"0.000\0"].concat();
        let mut wrong_version = valid.clone();
        wrong_version[1] = 0x02;
        assert!(AutoTags::parse(&wrong_version).is_err());
        assert!(AutoTags::parse(&[valid.as_slice(), b"\0"].concat()).is_err());
        assert!(AutoTags::parse(&[HEADER, b"12x.00\0", b"-3.257\0"].concat()).is_err());
        assert!(AutoTags::parse(&[HEADER, b"-12.00\0", b"-3.257\0"].concat()).is_err());
        assert!(AutoTags::parse(&[HEADER, b"128\0\0\x017", b"-3.257\0"].concat()).is_err());
        assert!(AutoTags::parse(&[HEADER, b"+128.0\0", b"-3.257\0"].concat()).is_err());
        assert!(AutoTags::parse(&[HEADER, b"128.000", b"-3.257\0"].concat()).is_err());
    }

    #[test]
    fn tag_numbers_are_bounded_and_strict_around_their_padding() {
        let padded = format!(" 1.{}\t", "0".repeat(MAXIMUM_NUMBER_TEXT_BYTES - 2));
        assert!(
            parse_tag_number(&padded).is_ok(),
            "the bound applies to the trimmed text"
        );
        let too_long = "1".repeat(MAXIMUM_NUMBER_TEXT_BYTES + 1);
        assert!(matches!(
            parse_tag_number(&too_long),
            Err(AutoTagsNumberError::TooLong { length }) if length == MAXIMUM_NUMBER_TEXT_BYTES + 1
        ));
        assert!(parse_tag_number("128\n").is_err());
        assert!(parse_tag_number("+128").is_err());
    }

    #[test]
    fn formats_all_fields() {
        let data = [HEADER, b"128.00\0", b"-3.257\0", b"0.000\0"].concat();
        let autotags = AutoTags::parse(&data).expect("Should parse valid autotags data");
        assert_eq!(
            autotags.to_string(),
            "BPM: 128.000, Auto Gain: -3.257 dB, Gain: 0.000 dB"
        );
    }

    #[test]
    fn zero_bpm_is_accepted_in_both_layouts() {
        let full = AutoTags::parse(&[HEADER, b"0.00\0\0\0", b"-3.257\0", b"0.000\0"].concat()).expect("zero BPM");
        assert_eq!(full.bpm.to_bits(), 0.0_f64.to_bits());
        let compact = AutoTags::parse(b"\x01\x0100.00\x001.135\x000.000\0").expect("compact zero BPM");
        assert_eq!(compact.bpm.to_bits(), 0.0_f64.to_bits());
    }

    #[test]
    fn overflowing_and_underflowing_numbers_are_out_of_range() {
        for text in ["1e400", "-1e400", "1e-400"] {
            assert!(
                matches!(parse_tag_number(text), Err(AutoTagsNumberError::OutOfRange { .. })),
                "{text}"
            );
        }
        assert_eq!(
            parse_tag_number("0e-400").expect("an exact zero").to_bits(),
            0.0_f64.to_bits()
        );
    }
}

#[cfg(test)]
mod test_number_properties {
    use proptest::prelude::*;

    use super::*;
    use crate::test_helpers::proptest_config;

    proptest! {
        #![proptest_config(proptest_config())]

        #[test]
        #[cfg_attr(miri, ignore = "property cases multiply the run time under Miri")]
        fn plain_decimals_with_space_or_tab_padding_parse_exactly(
            number in "-?[0-9]{1,6}(\\.[0-9]{1,6})?",
            before in "[ \t]{0,3}",
            after in "[ \t]{0,3}",
        ) {
            let expected: f64 = number.parse().expect("plain decimal");
            let parsed = parse_tag_number(&format!("{before}{number}{after}"));
            prop_assert_eq!(parsed.ok().map(f64::to_bits), Some(expected.to_bits()));
        }

        #[test]
        #[cfg_attr(miri, ignore = "property cases multiply the run time under Miri")]
        fn a_sign_prefix_or_foreign_character_is_rejected(
            number in "[0-9]{1,6}(\\.[0-9]{1,6})?",
            foreign in prop::sample::select(vec!['+', '\n', '\r', '\u{a0}', 'a', ',', '_', '/']),
            position in any::<prop::sample::Index>(),
        ) {
            let mut text = number;
            let position = if foreign == '+' { 0 } else { position.index(text.len() + 1) };
            text.insert(position, foreign);
            prop_assert!(parse_tag_number(&text).is_err(), "{text:?} was accepted");
        }
    }
}
