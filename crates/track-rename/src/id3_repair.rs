//! Repairing `ID3v2` frames whose content is clearly wrong.
//!
//! Some taggers and download sites write values that no reader can use into frames with a fixed format,
//! such as a web address in the `TDRL` release date or a date in a day, month, and year order in `TYER`.
//! lofty rejects these frames.
//! A date frame whose text holds exactly one plausible year is replaced with a valid date frame,
//! keeping the month and day when their order is unambiguous.
//! A date frame without a year, and a relative volume adjustment frame that cannot be parsed, are removed.
//! Every other rejected frame is left for the caller to keep undecoded.

use std::collections::BTreeSet;

use lofty::TextEncoding;
use lofty::id3::v2::{Frame, FrameId, Id3v2Tag, TimestampFrame};
use lofty::tag::items::Timestamp;

/// Date frames and the frame each is written back as, since tags are written as `ID3v2.4`.
const DATE_FRAMES: [DateFrame; 7] = [
    DateFrame::same("TDRC"),
    DateFrame::same("TDRL"),
    DateFrame::same("TDOR"),
    DateFrame::same("TDEN"),
    DateFrame::same("TDTG"),
    DateFrame {
        id: "TYER",
        written_as: "TDRC",
    },
    DateFrame {
        id: "TORY",
        written_as: "TDOR",
    },
];
/// Frame id of a relative volume adjustment.
const RELATIVE_VOLUME_FRAME: &str = "RVA2";
/// Earliest year accepted as a recording or release year.
const EARLIEST_YEAR: u16 = 1900;
/// Latest year accepted as a recording or release year.
const LATEST_YEAR: u16 = 2100;
/// Number of digits in a year.
const YEAR_DIGITS: usize = 4;
/// Number of months in a year.
const MONTHS: u8 = 12;
/// Largest day of a month.
const LAST_DAY: u8 = 31;
/// Text encoding byte of Latin-1 text.
const ENCODING_LATIN1: u8 = 0;
/// Text encoding byte of UTF-16 text with a byte order mark.
const ENCODING_UTF16: u8 = 1;
/// Text encoding byte of big-endian UTF-16 text without a byte order mark.
const ENCODING_UTF16_BIG_ENDIAN: u8 = 2;
/// Text encoding byte of UTF-8 text.
const ENCODING_UTF8: u8 = 3;
/// Byte order mark of little-endian UTF-16 text.
const LITTLE_ENDIAN_BYTE_ORDER_MARK: [u8; 2] = [0xff, 0xfe];
/// Byte order mark of big-endian UTF-16 text.
const BIG_ENDIAN_BYTE_ORDER_MARK: [u8; 2] = [0xfe, 0xff];

/// The repair of a frame whose content is clearly wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repair {
    /// The valid frame that replaces the wrong one, or `None` when the frame is removed.
    pub frame: Option<Frame<'static>>,
    /// What was wrong and what the repair does, for reporting.
    pub description: String,
}

/// A date frame id and the id of the frame its repaired value is written to.
struct DateFrame {
    /// Frame id as read from the file.
    id: &'static str,
    /// Frame id of the repaired frame.
    written_as: &'static str,
}

impl DateFrame {
    /// Create a date frame that is written back with its own id.
    const fn same(id: &'static str) -> Self {
        Self { id, written_as: id }
    }
}

/// Return the repair of a frame that lofty rejected, or `None` when the frame is not clearly wrong.
///
/// `body` is the frame content after its header, stored as is.
/// A repaired date is not written over a valid date frame the tag already has, so the wrong frame is removed instead.
pub fn repair_frame(id: &str, body: &[u8], tag: &Id3v2Tag) -> Option<Repair> {
    if id == RELATIVE_VOLUME_FRAME {
        return Some(Repair {
            frame: None,
            description: String::from("removed invalid relative volume adjustment"),
        });
    }
    let date_frame = DATE_FRAMES.iter().find(|date_frame| date_frame.id == id)?;
    let text = decode_text(body)?;
    let Some(timestamp) = parse_date(&text) else {
        return Some(Repair {
            frame: None,
            description: format!("removed \"{text}\", which is not a date"),
        });
    };
    let written_as = FrameId::new(date_frame.written_as).ok()?;
    if tag.get(&written_as).is_some() {
        return Some(Repair {
            frame: None,
            description: format!(
                "removed \"{text}\", since the tag already has a {} frame",
                date_frame.written_as
            ),
        });
    }
    Some(Repair {
        frame: Some(Frame::Timestamp(TimestampFrame::new(
            written_as,
            TextEncoding::Latin1,
            timestamp,
        ))),
        description: format!("replaced \"{text}\" with {} {timestamp}", date_frame.written_as),
    })
}

/// Whether a frame with this id holds a date, in the version it was read from or the one it is written as.
pub fn is_date_frame(id: &str) -> bool {
    DATE_FRAMES
        .iter()
        .any(|date_frame| date_frame.id == id || date_frame.written_as == id)
}

/// Decode the text of a text frame body, joining multiple values with " / ".
///
/// Returns `None` for an unknown text encoding.
fn decode_text(body: &[u8]) -> Option<String> {
    let (&encoding, text) = body.split_first()?;
    let decoded = match encoding {
        ENCODING_LATIN1 => text.iter().copied().map(char::from).collect(),
        ENCODING_UTF16 => match text.first_chunk::<2>() {
            Some(&LITTLE_ENDIAN_BYTE_ORDER_MARK) => decode_utf16(text.get(2..).unwrap_or_default(), u16::from_le_bytes),
            Some(&BIG_ENDIAN_BYTE_ORDER_MARK) => decode_utf16(text.get(2..).unwrap_or_default(), u16::from_be_bytes),
            _ => decode_utf16(text, u16::from_be_bytes),
        },
        ENCODING_UTF16_BIG_ENDIAN => decode_utf16(text, u16::from_be_bytes),
        ENCODING_UTF8 => String::from_utf8_lossy(text).into_owned(),
        _ => return None,
    };
    let values: Vec<&str> = decoded
        .split(['\0', '\u{feff}'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    Some(values.join(" / "))
}

/// Decode UTF-16 code units, replacing invalid ones.
fn decode_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    char::decode_utf16(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|pair| pair.first_chunk::<2>().copied().map(unit)),
    )
    .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER))
    .collect()
}

/// Parse a date from text that holds exactly one plausible year.
///
/// The month and day are kept when the text is a year with a month and a day in an unambiguous order,
/// such as "19.4.2016" or "2016.04.19".
fn parse_date(text: &str) -> Option<Timestamp> {
    let numbers: Vec<&str> = text
        .split(|character: char| !character.is_ascii_digit())
        .filter(|number| !number.is_empty())
        .collect();
    let years: BTreeSet<u16> = numbers
        .iter()
        .filter(|number| number.len() == YEAR_DIGITS)
        .filter_map(|number| number.parse().ok())
        .filter(|year| (EARLIEST_YEAR..=LATEST_YEAR).contains(year))
        .collect();
    let mut years = years.into_iter();
    let year = years.next()?;
    if years.next().is_some() {
        return None;
    }
    let (month, day) = month_and_day(&numbers, year).unzip();
    Some(Timestamp {
        year,
        month,
        day,
        ..Timestamp::default()
    })
}

/// Return the month and day of three numbers that hold the year first or last,
/// when the order of the other two is unambiguous.
fn month_and_day(numbers: &[&str], year: u16) -> Option<(u8, u8)> {
    let is_year = |number: &str| number.len() == YEAR_DIGITS && number.parse() == Ok(year);
    let [first, second, third] = numbers else {
        return None;
    };
    if is_year(first) {
        let month = second.parse().ok()?;
        let day = third.parse().ok()?;
        return (is_month(month) && is_day(day)).then_some((month, day));
    }
    if !is_year(third) {
        return None;
    }
    let first: u8 = first.parse().ok()?;
    let second: u8 = second.parse().ok()?;
    if is_month(second) && first > MONTHS && is_day(first) {
        Some((second, first))
    } else if is_month(first) && second > MONTHS && is_day(second) {
        Some((first, second))
    } else {
        None
    }
}

/// Return true for a month number.
fn is_month(number: u8) -> bool {
    (1..=MONTHS).contains(&number)
}

/// Return true for a day of a month.
fn is_day(number: u8) -> bool {
    (1..=LAST_DAY).contains(&number)
}

#[cfg(test)]
mod test_id3_repair {
    use super::*;

    fn latin1(text: &str) -> Vec<u8> {
        let mut body = vec![ENCODING_LATIN1];
        body.extend(text.bytes());
        body
    }

    fn utf16_little_endian(text: &str) -> Vec<u8> {
        let mut body = vec![ENCODING_UTF16, 0xff, 0xfe];
        body.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        body.extend([0, 0]);
        body
    }

    fn timestamp(year: u16, month: Option<u8>, day: Option<u8>) -> Timestamp {
        Timestamp {
            year,
            month,
            day,
            ..Timestamp::default()
        }
    }

    fn repaired_timestamp(repair: &Repair) -> (String, Timestamp) {
        match &repair.frame {
            Some(Frame::Timestamp(frame)) => (frame.id().as_str().to_string(), frame.timestamp),
            other => panic!("Expected a timestamp frame, got {other:?}"),
        }
    }

    #[test]
    fn removes_release_date_holding_a_web_address() {
        let repair = repair_frame("TDRL", &utf16_little_endian("www.PromoTorrents.com"), &Id3v2Tag::new()).unwrap();

        assert_eq!(repair.frame, None);
        assert_eq!(
            repair.description,
            "removed \"www.PromoTorrents.com\", which is not a date"
        );
    }

    #[test]
    fn writes_year_frame_with_day_first_date_as_recording_date() {
        let repair = repair_frame("TYER", &latin1("19.4.2016"), &Id3v2Tag::new()).unwrap();

        assert_eq!(
            repaired_timestamp(&repair),
            (String::from("TDRC"), timestamp(2016, Some(4), Some(19)))
        );
        assert_eq!(repair.description, "replaced \"19.4.2016\" with TDRC 2016-04-19");
    }

    #[test]
    fn keeps_only_the_year_of_an_ambiguous_date() {
        let mut body = vec![ENCODING_UTF8];
        body.extend(b"2010 08/04/2010");

        let repair = repair_frame("TDRC", &body, &Id3v2Tag::new()).unwrap();

        assert_eq!(
            repaired_timestamp(&repair),
            (String::from("TDRC"), timestamp(2010, None, None))
        );
    }

    #[test]
    fn removes_date_with_several_years() {
        let repair = repair_frame("TDRC", &latin1("1999 / 2004"), &Id3v2Tag::new()).unwrap();

        assert_eq!(repair.frame, None);
    }

    #[test]
    fn removes_wrong_date_when_the_tag_has_a_valid_one() {
        let mut tag = Id3v2Tag::new();
        tag.insert(Frame::Timestamp(TimestampFrame::new(
            FrameId::new("TDRC").unwrap(),
            TextEncoding::Latin1,
            timestamp(2015, None, None),
        )));

        let repair = repair_frame("TYER", &latin1("19.4.2016"), &tag).unwrap();

        assert_eq!(repair.frame, None);
        assert_eq!(
            repair.description,
            "removed \"19.4.2016\", since the tag already has a TDRC frame"
        );
    }

    #[test]
    fn removes_relative_volume_adjustment() {
        let repair = repair_frame("RVA2", b"\0\x10\0\0\0", &Id3v2Tag::new()).unwrap();

        assert_eq!(repair.frame, None);
    }

    #[test]
    fn leaves_other_frames_and_unknown_encodings_alone() {
        assert_eq!(repair_frame("POPM", b"\x01\0\0", &Id3v2Tag::new()), None);
        assert_eq!(repair_frame("COMM", &latin1("text"), &Id3v2Tag::new()), None);
        assert_eq!(repair_frame("TDRL", b"\x07www.example.com", &Id3v2Tag::new()), None);
    }

    #[test]
    fn parses_unambiguous_month_and_day_orders() {
        assert_eq!(parse_date("2016.04.19"), Some(timestamp(2016, Some(4), Some(19))));
        assert_eq!(parse_date("4/19/2016"), Some(timestamp(2016, Some(4), Some(19))));
        assert_eq!(parse_date("19/4/2016"), Some(timestamp(2016, Some(4), Some(19))));
        assert_eq!(parse_date("4/5/2016"), Some(timestamp(2016, None, None)));
        assert_eq!(parse_date("2016.13.40"), Some(timestamp(2016, None, None)));
        assert_eq!(parse_date("1850"), None);
        assert_eq!(parse_date("track 12345"), None);
    }
}
