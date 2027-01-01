//! Reading, formatting, and writing the tags of audio files through lofty.
//!
//! MP3 and AIFF files keep their tags in `ID3v2`, FLAC files in Vorbis comments, and M4A files in an `ilst` atom.
//! `ID3v2` tags are read one frame at a time as `id3_frames` describes,
//! so a malformed frame is reported and repaired, removed, or kept undecoded
//! instead of failing or cutting short the whole tag.
//! Tags are written to a staged copy of the file, which replaces the original only after every write succeeds.

use std::borrow::Cow;
use std::fs::File;
use std::path::Path;

use anyhow::Context;
use cli_tools_common::{OverwritePolicy, StagedFile, print_yellow};
use colored::Colorize;
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use lofty::id3::v2::{Frame, FrameId, GeneralEncapsulatedObject, Id3v2Tag, Id3v2Version};
use lofty::iff::aiff::AiffFile;
use lofty::mp4::{AtomData, AtomIdent, Ilst, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::OggPictureStorage;
use lofty::ogg::tag::VorbisComments;
use lofty::picture::Picture;
use lofty::prelude::{Accessor, TagExt};
use lofty::tag::items::Timestamp;

use crate::file_format::FileFormat;
use crate::id3_frames::{self, FrameOutcome, UnreadableFrame};
use crate::id3_write;
use crate::output::{print_diff, print_stacked_diff};
use crate::track::{STAGED_PREFIX, Track};
use crate::utils::into_nfc;

/// `ID3v2` frames removed when tags are written: lyrics, which DJ software does not use.
const REMOVED_ID3_FRAMES: [&str; 2] = ["USLT", "SYLT"];
/// Vorbis comment keys that track-rename writes.
const VORBIS_KEYS: [&str; 4] = ["ARTIST", "TITLE", "ALBUM", "GENRE"];
/// Frame id of a general encapsulated object, which Serato uses for its data.
const GEOB_FRAME_ID: &str = "GEOB";
/// Frame id of the year in an `ID3v2.3` tag, which `ID3v2.4` replaced with the recording time.
const YEAR_FRAME_ID: &str = "TYER";

/// Track tag data with current and formatted field values.
#[derive(Debug, Default, Clone)]
pub struct TrackTags {
    /// Artist value currently read from the file.
    pub current_artist: String,
    /// Title value currently read from the file.
    pub current_title: String,
    /// Album value currently read from the file.
    pub current_album: String,
    /// Genre value currently read from the file.
    pub current_genre: String,
    /// Year currently read from the file.
    pub current_year: Option<u16>,
    /// Current combined display name derived from artist and title.
    pub current_name: String,
    /// Final combined display name after formatting.
    pub formatted_name: String,
    /// Final formatted artist value.
    pub formatted_artist: String,
    /// Final formatted title value.
    pub formatted_title: String,
    /// Final formatted album value.
    pub formatted_album: String,
    /// Final formatted genre value.
    pub formatted_genre: String,
    /// Final year, which differs from the current one only when a chart genre gives a file without a year its year.
    pub formatted_year: Option<u16>,
    /// Whether downstream processing marked the tags for update.
    pub update_needed: bool,
    /// `ID3v2` frames with clearly wrong content that reading repaired or removed,
    /// which a write puts in the file.
    pub repaired_frames: Vec<String>,
}

/// Tags read from a file, with the `ID3v2` frames that lofty could not decode.
#[derive(Debug, Clone)]
pub struct ReadTags {
    /// The tags that were read.
    pub tags: FileTags,
    /// The `ID3v2` frames that lofty rejected even on their own.
    pub unreadable: Vec<UnreadableFrame>,
    /// Why the `ID3v2` frames could not be walked, when the tags come from lofty's whole-file read instead.
    ///
    /// That read can lose the frames after the damage, so a tag read this way must not be written back.
    pub walk_error: Option<String>,
}

/// The tag of an audio file in the native format of its container.
#[derive(Debug, Clone)]
pub enum FileTags {
    /// `ID3v2` tag of an MP3 or AIFF file.
    Id3(Id3v2Tag),
    /// Vorbis comments of a FLAC file, with the pictures of the file.
    Vorbis(VorbisComments),
    /// iTunes-style `ilst` metadata of an M4A file.
    Mp4(Ilst),
}

impl TrackTags {
    /// Create a tag snapshot from the current raw values.
    #[must_use]
    pub fn new(name: String, artist: String, title: String, album: String, genre: String) -> Self {
        Self {
            current_name: name,
            current_artist: artist,
            current_title: title,
            current_album: album,
            current_genre: genre,
            ..Default::default()
        }
    }

    /// Try to read tags such as artist and title from tags.
    ///
    /// Fallback to parsing them from filename if tags are missing or hold only whitespace.
    #[must_use]
    pub fn parse_tag_data(track: &Track, tag: &FileTags) -> Self {
        let mut artist = String::new();
        let mut title = String::new();

        // Tags might be formatted correctly but a missing field needs to be written.
        // Store formatted name before parsing missing fields from filename.
        let current_name: String;

        // A tag that holds only whitespace names nothing, so it is treated as missing.
        match (non_blank(tag.artist()), non_blank(tag.title())) {
            (Some(artist_tag), Some(title_tag)) => {
                artist = into_nfc(artist_tag.into_owned());
                title = into_nfc(title_tag.into_owned());
                current_name = format!("{artist} - {title}");
            }
            (None, None) => {
                print_yellow!("\nMissing tags: {}", track.path.display());
                current_name = format!("{artist} - {title}");
                if let Some((parsed_artist, parsed_title)) = crate::utils::get_tags_from_filename(&track.name) {
                    artist = parsed_artist;
                    title = parsed_title;
                }
            }
            (None, Some(title_tag)) => {
                print_yellow!("\nMissing artist tag: {}", track.path.display());
                title = into_nfc(title_tag.into_owned());
                current_name = format!("{artist} - {title}");
                if let Some((parsed_artist, _)) = crate::utils::get_tags_from_filename(&track.name) {
                    artist = parsed_artist;
                }
            }
            (Some(artist_tag), None) => {
                print_yellow!("\nMissing title tag: {}", track.path.display());
                artist = into_nfc(artist_tag.into_owned());
                current_name = format!("{artist} - {title}");
                if let Some((_, parsed_title)) = crate::utils::get_tags_from_filename(&track.name) {
                    title = parsed_title;
                }
            }
        }
        let album = into_nfc(tag.album().unwrap_or_default().into_owned());
        let genre = into_nfc(tag.genre().unwrap_or_default().into_owned());
        let year = tag.year();
        Self {
            current_year: year,
            formatted_year: year,
            ..Self::new(current_name, artist, title, album, genre)
        }
    }

    /// Returns true if any of the formatted tag fields differ from their current value,
    /// or artist and/or title tag is missing, or reading repaired `ID3v2` frames.
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.repaired_frames.is_empty()
            || self.current_name != self.formatted_name
            || self.current_artist != self.formatted_artist
            || self.current_title != self.formatted_title
            || self.current_album != self.formatted_album
            || self.current_genre != self.formatted_genre
            || self.current_year != self.formatted_year
    }

    /// Print coloured diff for changes in tags.
    ///
    /// Prints nothing if there are no changes.
    pub fn show_diff(&self) {
        if self.current_name != self.formatted_name {
            print_stacked_diff(&self.current_name, &self.formatted_name);
        }
        if self.current_album != self.formatted_album {
            print!("{}: ", "Album".bold());
            print_diff(&self.current_album, &self.formatted_album);
        }
        if self.current_genre != self.formatted_genre {
            print!("{}: ", "Genre".bold());
            print_diff(&self.current_genre, &self.formatted_genre);
        }
        if self.current_year != self.formatted_year {
            print!("{}: ", "Year".bold());
            print_diff(&year_label(self.current_year), &year_label(self.formatted_year));
        }
        for repair in &self.repaired_frames {
            println!("{}: {}", "Repair".bold(), repair.yellow());
        }
    }
}

impl From<FileTags> for ReadTags {
    fn from(tags: FileTags) -> Self {
        Self {
            tags,
            unreadable: Vec::new(),
            walk_error: None,
        }
    }
}

impl ReadTags {
    /// Return the warning lines about a read that was not complete and clean, or nothing when it was.
    ///
    /// A failed frame walk is reported with its error,
    /// and otherwise each frame that lofty rejected with what was done with it.
    #[must_use]
    pub fn warnings(&self, track: &Track) -> Vec<String> {
        if let Some(walk_error) = &self.walk_error {
            return vec![
                format!("Failed to walk the ID3 frames of: {track}"),
                walk_error.clone(),
                String::from("The tag is read as far as possible and not written."),
            ];
        }
        if self.unreadable.is_empty() {
            return Vec::new();
        }
        std::iter::once(format!("Unreadable ID3 frames in: {track}"))
            .chain(self.unreadable.iter().map(|frame| match &frame.outcome {
                FrameOutcome::Repaired(description) => format!("  Repaired {} frame: {description}", frame.id),
                FrameOutcome::KeptUndecoded => format!("  Kept undecoded {} frame: {}", frame.id, frame.reason),
                FrameOutcome::LeftOut => format!("  Left out {} frame: {}", frame.id, frame.reason),
            }))
            .collect()
    }

    /// Return the repairs of the `ID3v2` frames with clearly wrong content, one line per frame.
    #[must_use]
    pub fn repairs(&self) -> Vec<String> {
        self.unreadable
            .iter()
            .filter_map(|frame| frame.repair().map(|repair| format!("{} {repair}", frame.id)))
            .collect()
    }
}

impl FileTags {
    /// Try to read tags from the given track.
    ///
    /// Returns empty tags when the file has no tag.
    /// The `ID3v2` frames that lofty rejects are reported,
    /// and verbose mode then prints the tag that was read.
    /// Returns `None` when no tag data could be read.
    #[must_use]
    pub fn read(track: &Track, verbose: bool) -> Option<Self> {
        Self::read_reporting(track, verbose).map(|read| read.tags)
    }

    /// Read tags without printing anything.
    ///
    /// Returns `None` when the tags cannot be read, an `ID3v2` frame could not be decoded,
    /// or the `ID3v2` frames could not be walked,
    /// so the caller can fall back to [`FileTags::read_reporting`] for reporting.
    #[must_use]
    pub fn read_quiet(track: &Track) -> Option<Self> {
        read_tags(track)
            .ok()
            .filter(|read| read.unreadable.is_empty() && read.walk_error.is_none())
            .map(|read| read.tags)
    }

    /// Return the artist field if present.
    #[must_use]
    pub fn artist(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Id3(tag) => tag.artist(),
            Self::Vorbis(tag) => tag.artist(),
            Self::Mp4(tag) => tag.artist(),
        }
    }

    /// Return the title field if present.
    #[must_use]
    pub fn title(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Id3(tag) => tag.title(),
            Self::Vorbis(tag) => tag.title(),
            Self::Mp4(tag) => tag.title(),
        }
    }

    /// Return the album field if present.
    #[must_use]
    pub fn album(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Id3(tag) => tag.album(),
            Self::Vorbis(tag) => tag.album(),
            Self::Mp4(tag) => tag.album(),
        }
    }

    /// Return the genre field if present.
    ///
    /// A numeric `ID3v1` genre such as "(31)" is returned as its name,
    /// and several `ID3v2.4` genres are joined with " / ".
    #[must_use]
    pub fn genre(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Id3(tag) => tag.genre(),
            Self::Vorbis(tag) => tag.genre(),
            Self::Mp4(tag) => tag.genre(),
        }
    }

    /// Return the year of the recording date if present.
    ///
    /// An `ID3v2.3` tag can keep the year in a "TYER" frame instead of a recording date.
    #[must_use]
    pub fn year(&self) -> Option<u16> {
        match self {
            Self::Id3(tag) => tag.date().map(|date| date.year).or_else(|| {
                tag.get_text(&FrameId::Valid(Cow::Borrowed(YEAR_FRAME_ID)))
                    .and_then(|year| year.trim().get(..4))
                    .and_then(|year| year.parse().ok())
            }),
            Self::Vorbis(tag) => tag.date().map(|date| date.year),
            Self::Mp4(tag) => tag.date().map(|date| date.year),
        }
    }

    /// Return `true` when the tag holds no fields and no pictures.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Id3(tag) => tag.is_empty(),
            Self::Vorbis(tag) => tag.is_empty(),
            Self::Mp4(tag) => tag.is_empty(),
        }
    }

    /// Return a short label describing the tag format and version.
    #[must_use]
    pub fn version_label(&self) -> String {
        match self {
            Self::Id3(tag) => String::from(match tag.original_version() {
                Id3v2Version::V2 => "ID3v2.2",
                Id3v2Version::V3 => "ID3v2.3",
                Id3v2Version::V4 => "ID3v2.4",
            }),
            Self::Vorbis(_) => String::from("FLAC/Vorbis"),
            Self::Mp4(_) => String::from("MP4/iTunes"),
        }
    }

    /// Return the wrapped `ID3v2` tag of an MP3 or AIFF file.
    #[must_use]
    pub const fn get_id3(&self) -> Option<&Id3v2Tag> {
        match self {
            Self::Id3(tag) => Some(tag),
            Self::Vorbis(_) | Self::Mp4(_) => None,
        }
    }

    /// Return the wrapped Vorbis comments of a FLAC file.
    #[must_use]
    pub const fn get_vorbis_comments(&self) -> Option<&VorbisComments> {
        match self {
            Self::Vorbis(tag) => Some(tag),
            Self::Id3(_) | Self::Mp4(_) => None,
        }
    }

    /// Replace the artist, title, album, and genre with the formatted values of the track.
    ///
    /// Empty values remove their field.
    /// `ID3v2` tags also lose their track and disc numbers and their lyrics.
    pub fn set_formatted_fields(&mut self, tags: &TrackTags) {
        match self {
            Self::Id3(tag) => {
                tag.remove_track();
                tag.remove_track_total();
                tag.remove_disk();
                tag.remove_disk_total();
                for id in REMOVED_ID3_FRAMES {
                    tag.remove(&FrameId::Valid(Cow::Borrowed(id))).for_each(drop);
                }
                set_accessor_fields(tag, tags);
            }
            Self::Vorbis(tag) => {
                // Remove every spelling of the written keys, since Vorbis comment keys are case-insensitive.
                let existing_keys: Vec<String> = tag
                    .items()
                    .map(|(key, _)| key)
                    .filter(|key| VORBIS_KEYS.iter().any(|target| key.eq_ignore_ascii_case(target)))
                    .map(String::from)
                    .collect();
                for key in &existing_keys {
                    tag.remove(key).for_each(drop);
                }
                set_accessor_fields(tag, tags);
            }
            Self::Mp4(tag) => set_accessor_fields(tag, tags),
        }
    }

    /// Write the tag into the file at the given path, leaving its other tags and its audio unchanged.
    ///
    /// `ID3v2` tags are placed in the file as `id3_write` describes, and the other tags by lofty.
    ///
    /// # Errors
    ///
    /// Returns an error if the tag cannot be encoded or written into the file.
    pub fn save_to_path(&self, path: &Path, format: FileFormat) -> anyhow::Result<()> {
        let options = WriteOptions::default();
        match self {
            Self::Id3(tag) => id3_write::write_id3v2(path, format == FileFormat::Mp3, tag)?,
            Self::Vorbis(tag) => tag.save_to_path(path, options)?,
            Self::Mp4(tag) => tag.save_to_path(path, options)?,
        }
        Ok(())
    }

    /// Try to read tags from the given track as [`FileTags::read`] does,
    /// returning the `ID3v2` frames that lofty rejected with the tags.
    #[must_use]
    pub fn read_reporting(track: &Track, verbose: bool) -> Option<ReadTags> {
        match read_tags(track) {
            Ok(read) => {
                let warnings = read.warnings(track);
                if !warnings.is_empty() {
                    eprintln!();
                    for warning in &warnings {
                        eprintln!("{}", warning.yellow());
                    }
                    if verbose {
                        print_tag_data(&read.tags);
                    }
                }
                Some(read)
            }
            Err(error) => {
                eprintln!("\n{}", format!("Failed to read tags for: {track}\n{error:#}").red());
                None
            }
        }
    }
}

/// Print all tag data.
pub fn print_tag_data(file_tags: &FileTags) {
    println!("{}", format!("Tags ({}):", file_tags.version_label()).cyan().bold());
    for tag_string in tag_lines(file_tags) {
        println!("  {tag_string}");
    }
}

/// Return all tag fields formatted for printing in stable sorted order.
#[must_use]
pub fn tag_lines(file_tags: &FileTags) -> Vec<String> {
    let mut lines = match file_tags {
        FileTags::Id3(tag) => tag
            .into_iter()
            .map(|frame| format!("{}: {}", frame.id_str(), frame_content(frame)))
            .collect(),
        FileTags::Vorbis(tag) => {
            let mut lines: Vec<String> = tag.items().map(|(key, value)| format!("{key}: {value}")).collect();
            let pictures = tag.pictures().len();
            if pictures > 0 {
                lines.push(format!("PICTURES: {pictures}"));
            }
            lines
        }
        FileTags::Mp4(tag) => tag
            .into_iter()
            .flat_map(|atom| {
                let ident = atom_ident_label(atom.ident());
                atom.data()
                    .map(move |data| format!("{ident}: {}", atom_data_content(data)))
            })
            .collect(),
    };
    lines.sort_unstable();
    lines
}

/// Write the formatted tags of the track into its file.
///
/// The tags are written to a staged copy of the file, which replaces the original only when the write succeeds.
///
/// # Errors
///
/// Returns an error if the staged copy cannot be created, written, or moved over the original file.
pub fn write_tags(track: &Track, file_tags: &mut FileTags) -> anyhow::Result<()> {
    file_tags.set_formatted_fields(&track.tags);
    write_staged(track, |path| {
        file_tags
            .save_to_path(path, track.format)
            .with_context(|| format!("Failed to write tags for: {track}"))
    })
}

/// Return the lofty parse options for reading tags: every frame and picture, but no audio properties.
fn parse_options() -> ParseOptions {
    ParseOptions::new()
        .read_properties(false)
        .parsing_mode(ParsingMode::BestAttempt)
}

/// Read the native tag of the track's file format, or an empty tag when the file has none.
fn read_tags(track: &Track) -> anyhow::Result<ReadTags> {
    let tags = match track.format {
        FileFormat::Mp3 | FileFormat::Aif => return read_id3_tags(track),
        FileFormat::Flac => {
            let mut flac = FlacFile::read_from(&mut File::open(&track.path)?, parse_options())?;
            let mut comments = flac.remove_vorbis_comments().unwrap_or_default();
            // FLAC keeps pictures in their own metadata blocks,
            // which a Vorbis comments write replaces with the pictures of the tag.
            for (picture, information) in flac.remove_pictures() {
                comments.insert_picture(picture, Some(information))?;
            }
            FileTags::Vorbis(comments)
        }
        FileFormat::M4a => FileTags::Mp4(
            Mp4File::read_from(&mut File::open(&track.path)?, parse_options())?
                .remove_ilst()
                .unwrap_or_default(),
        ),
    };
    Ok(ReadTags::from(tags))
}

/// Read the `ID3v2` tag of an MP3 or AIFF file one frame at a time.
///
/// When the raw frames cannot be walked, for example because a frame size runs past the end of the tag,
/// lofty's whole-file read gets its chance, which may still recover the frames before the damage.
/// The walk error is kept with such a read, so the partial tag is never written back.
fn read_id3_tags(track: &Track) -> anyhow::Result<ReadTags> {
    let mpeg = track.format == FileFormat::Mp3;
    match id3_frames::read_id3v2(&track.path, mpeg) {
        Ok(Some(frames)) => Ok(ReadTags {
            tags: FileTags::Id3(frames.tag),
            unreadable: frames.unreadable,
            walk_error: None,
        }),
        Ok(None) => Ok(ReadTags::from(FileTags::Id3(Id3v2Tag::new()))),
        Err(walk_error) => {
            let mut file = File::open(&track.path)?;
            let tag = if mpeg {
                MpegFile::read_from(&mut file, parse_options()).map(|mut mpeg_file| mpeg_file.remove_id3v2())
            } else {
                AiffFile::read_from(&mut file, parse_options()).map(|mut aiff_file| aiff_file.remove_id3v2())
            }
            .with_context(|| format!("Failed to walk the ID3 frames: {walk_error}"))?;
            Ok(ReadTags {
                tags: FileTags::Id3(tag.unwrap_or_default()),
                unreadable: Vec::new(),
                walk_error: Some(walk_error.to_string()),
            })
        }
    }
}

/// Return a year for printing, or an empty string when there is none.
fn year_label(year: Option<u16>) -> String {
    year.map_or_default(|year| year.to_string())
}

/// Return the tag value, or `None` when it holds only whitespace.
fn non_blank(value: Option<Cow<'_, str>>) -> Option<Cow<'_, str>> {
    value.filter(|value| !value.trim().is_empty())
}

/// Keep the original audio untouched until the staged write succeeds.
///
/// The staged file keeps the extension of the track, which the tag writers use to tell the format.
fn write_staged(track: &Track, write: impl FnOnce(&Path) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let parent = track.path.parent().context("Track has no parent directory")?;
    let staged = StagedFile::create_in(parent, STAGED_PREFIX, &format!(".{}", track.extension))?;
    std::fs::copy(&track.path, staged.path())?;

    write(staged.path())?;
    staged.publish(&track.path, OverwritePolicy::Overwrite)?;
    Ok(())
}

/// Set the artist, title, album, and genre through lofty's generic accessors, removing the empty ones.
///
/// The year is written only when it changed, so an existing recording date is never rewritten.
fn set_accessor_fields(tag: &mut impl Accessor, tags: &TrackTags) {
    if let Some(year) = tags.formatted_year
        && tags.current_year != tags.formatted_year
    {
        tag.set_date(Timestamp {
            year,
            ..Timestamp::default()
        });
    }
    if tags.formatted_artist.is_empty() {
        tag.remove_artist();
    } else {
        tag.set_artist(tags.formatted_artist.clone());
    }
    if tags.formatted_title.is_empty() {
        tag.remove_title();
    } else {
        tag.set_title(tags.formatted_title.clone());
    }
    if tags.formatted_album.is_empty() {
        tag.remove_album();
    } else {
        tag.set_album(tags.formatted_album.clone());
    }
    if tags.formatted_genre.is_empty() {
        tag.remove_genre();
    } else {
        tag.set_genre(tags.formatted_genre.clone());
    }
}

/// Format the content of an `ID3v2` frame for printing.
fn frame_content(frame: &Frame<'_>) -> String {
    match frame {
        Frame::Text(text) => text.value.to_string(),
        Frame::UserText(text) => format!("{}: {}", text.description, text.content),
        Frame::Comment(comment) => format!("{}: {}", comment.description, comment.content),
        Frame::UnsynchronizedText(lyrics) => format!("{}: {}", lyrics.description, lyrics.content),
        Frame::Url(url) => url.url().to_string(),
        Frame::UserUrl(url) => format!("{}: {}", url.description, url.content),
        Frame::Picture(picture) => picture_content(&picture.picture),
        Frame::Popularimeter(popularimeter) => format!(
            "{} rating {} count {}",
            popularimeter.email, popularimeter.rating, popularimeter.counter
        ),
        Frame::UniqueFileIdentifier(identifier) => {
            format!("{} ({} bytes)", identifier.owner, identifier.identifier.len())
        }
        Frame::Private(private) => format!("{} ({} bytes)", private.owner, private.private_data.len()),
        Frame::Timestamp(timestamp) => timestamp.timestamp.to_string(),
        Frame::KeyValue(key_value) => key_value
            .key_value_pairs
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(", "),
        Frame::Binary(binary) if frame.id_str() == GEOB_FRAME_ID => {
            GeneralEncapsulatedObject::parse(&binary.data, ParsingMode::BestAttempt, frame.flags()).map_or_else(
                |_| format!("{} bytes", binary.data.len()),
                |object| {
                    format!(
                        "{} {} ({} bytes)",
                        object.mime_type.unwrap_or_default(),
                        object.descriptor.unwrap_or_default(),
                        object.data.len()
                    )
                },
            )
        }
        Frame::Binary(binary) => format!("{} bytes", binary.data.len()),
        Frame::RelativeVolumeAdjustment(_)
        | Frame::Ownership(_)
        | Frame::EventTimingCodes(_)
        | Frame::Chapter(_)
        | Frame::TableOfContents(_) => String::from("<binary data>"),
        _ => String::from("<unknown frame>"),
    }
}

/// Format an MP4 atom identifier for printing, with freeform atoms as "----:mean:name".
fn atom_ident_label(ident: &AtomIdent<'_>) -> String {
    match ident {
        AtomIdent::Fourcc(fourcc) => fourcc.iter().copied().map(char::from).collect(),
        AtomIdent::Freeform { mean, name } => format!("----:{mean}:{name}"),
    }
}

/// Format the value of an MP4 atom for printing.
fn atom_data_content(data: &AtomData) -> String {
    match data {
        AtomData::UTF8(text) | AtomData::UTF16(text) => text.clone(),
        AtomData::Picture(picture) => picture_content(picture),
        AtomData::SignedInteger(value) => value.to_string(),
        AtomData::UnsignedInteger(value) => value.to_string(),
        AtomData::Bool(value) => value.to_string(),
        AtomData::Unknown { data, .. } => format!("{} bytes", data.len()),
    }
}

/// Format an embedded picture for printing as its type, MIME type, and size.
fn picture_content(picture: &Picture) -> String {
    format!(
        "{:?} {} ({} bytes)",
        picture.pic_type(),
        picture.mime_type().map_or_default(ToString::to_string),
        picture.data().len()
    )
}

#[cfg(test)]
mod test_track_tags {
    use super::*;

    /// Helper to create a `TrackTags` with all formatted fields matching current fields.
    fn create_matching_tags() -> TrackTags {
        let mut tags = TrackTags::new(
            String::from("Artist - Title"),
            String::from("Artist"),
            String::from("Title"),
            String::from("Album"),
            String::from("Genre"),
        );
        tags.formatted_name = String::from("Artist - Title");
        tags.formatted_artist = String::from("Artist");
        tags.formatted_title = String::from("Title");
        tags.formatted_album = String::from("Album");
        tags.formatted_genre = String::from("Genre");
        tags
    }

    #[test]
    fn all_fields_match_returns_false() {
        let tags = create_matching_tags();
        assert!(!tags.changed(), "Expected changed() to be false when all fields match");
    }

    #[test]
    fn different_formatted_name_returns_true() {
        let mut tags = create_matching_tags();
        tags.formatted_name = String::from("Different Artist - Different Title");
        assert!(
            tags.changed(),
            "Expected changed() to be true when formatted_name differs"
        );
    }

    #[test]
    fn different_formatted_artist_returns_true() {
        let mut tags = create_matching_tags();
        tags.formatted_artist = String::from("Different Artist");
        assert!(
            tags.changed(),
            "Expected changed() to be true when formatted_artist differs"
        );
    }

    #[test]
    fn different_formatted_title_returns_true() {
        let mut tags = create_matching_tags();
        tags.formatted_title = String::from("Different Title");
        assert!(
            tags.changed(),
            "Expected changed() to be true when formatted_title differs"
        );
    }

    #[test]
    fn different_formatted_album_returns_true() {
        let mut tags = create_matching_tags();
        tags.formatted_album = String::from("Different Album");
        assert!(
            tags.changed(),
            "Expected changed() to be true when formatted_album differs"
        );
    }

    #[test]
    fn different_formatted_genre_returns_true() {
        let mut tags = create_matching_tags();
        tags.formatted_genre = String::from("Different Genre");
        assert!(
            tags.changed(),
            "Expected changed() to be true when formatted_genre differs"
        );
    }

    #[test]
    fn a_year_from_a_chart_genre_is_a_change() {
        let mut tags = create_matching_tags();
        tags.formatted_year = Some(2017);
        assert!(tags.changed());
    }

    #[test]
    fn the_same_year_is_no_change() {
        let mut tags = create_matching_tags();
        tags.current_year = Some(2017);
        tags.formatted_year = Some(2017);
        assert!(!tags.changed());
    }

    #[test]
    fn current_fields_are_set_correctly() {
        let tags = TrackTags::new(
            String::from("Artist - Title"),
            String::from("Artist"),
            String::from("Title"),
            String::from("Album"),
            String::from("Genre"),
        );
        assert_eq!(tags.current_name, "Artist - Title");
        assert_eq!(tags.current_artist, "Artist");
        assert_eq!(tags.current_title, "Title");
        assert_eq!(tags.current_album, "Album");
        assert_eq!(tags.current_genre, "Genre");
    }

    #[test]
    fn formatted_fields_default_to_empty_strings() {
        let tags = TrackTags::new(
            String::from("Name"),
            String::from("Artist"),
            String::from("Title"),
            String::from("Album"),
            String::from("Genre"),
        );
        assert_eq!(tags.formatted_name, "");
        assert_eq!(tags.formatted_artist, "");
        assert_eq!(tags.formatted_title, "");
        assert_eq!(tags.formatted_album, "");
        assert_eq!(tags.formatted_genre, "");
    }

    #[test]
    fn update_needed_defaults_to_false() {
        let tags = TrackTags::new(
            String::from("Name"),
            String::from("Artist"),
            String::from("Title"),
            String::from("Album"),
            String::from("Genre"),
        );
        assert!(!tags.update_needed, "Expected update_needed to default to false");
    }

    /// Create a `TrackTags` where the formatted name differs from the current name.
    fn create_tags_with_name_difference() -> TrackTags {
        let mut tags = TrackTags::new(
            String::from("old artist - old title"),
            String::from("old artist"),
            String::from("old title"),
            String::from("Old Album"),
            String::from("Old Genre"),
        );
        tags.formatted_name = String::from("New Artist - New Title");
        tags.formatted_artist = String::from("New Artist");
        tags.formatted_title = String::from("New Title");
        tags.formatted_album = String::from("New Album");
        tags.formatted_genre = String::from("New Genre");
        tags
    }

    /// Create a `TrackTags` where all formatted fields match current fields.
    fn create_tags_with_no_difference() -> TrackTags {
        let mut tags = TrackTags::new(
            String::from("Artist - Title"),
            String::from("Artist"),
            String::from("Title"),
            String::from("Album"),
            String::from("Genre"),
        );
        tags.formatted_name = String::from("Artist - Title");
        tags.formatted_artist = String::from("Artist");
        tags.formatted_title = String::from("Title");
        tags.formatted_album = String::from("Album");
        tags.formatted_genre = String::from("Genre");
        tags
    }

    #[test]
    fn show_diff_with_changes_does_not_panic() {
        let tags = create_tags_with_name_difference();
        tags.show_diff();
    }

    #[test]
    fn show_diff_with_no_changes_does_not_panic() {
        let tags = create_tags_with_no_difference();
        tags.show_diff();
    }
}

#[cfg(test)]
mod test_parse_tag_data {
    use super::*;

    /// Return the path to a fixture file in the given fixture directory.
    fn fixture_path(directory: &str, file_name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/files")
            .join(directory)
            .join(file_name)
    }

    #[test]
    fn parses_artist_and_title_from_basic_tags() {
        let path = fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&path).expect("Failed to create Track from basic tags MP3");
        let tag = track.read_tags(false).expect("Failed to read tags from basic tags MP3");
        let tags = TrackTags::parse_tag_data(&track, &tag);
        assert_eq!(tags.current_artist, "Basic Tags");
        assert_eq!(tags.current_title, "Song - 16-44");
        assert_eq!(tags.current_name, "Basic Tags - Song - 16-44");
    }

    #[test]
    fn parses_artist_and_title_from_basic_flac_tags() {
        let path = fixture_path("basic_tags", "Basic Tags - Song - 16-44.flac");
        let track = Track::try_from_path(&path).expect("Failed to create Track from basic tags FLAC");
        let tag = track
            .read_tags(false)
            .expect("Failed to read tags from basic tags FLAC");
        let tags = TrackTags::parse_tag_data(&track, &tag);
        assert_eq!(tags.current_artist, "Basic Tags");
        assert_eq!(tags.current_title, "Song - 16-44");
    }

    #[test]
    fn parses_numeric_id3_genre_to_human_readable_name() {
        let path = fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&path).expect("Failed to create Track from basic tags MP3");
        let mut tag = Id3v2Tag::new();
        tag.set_artist(String::from("Genre Artist"));
        tag.set_title(String::from("Genre Title"));
        tag.set_genre(String::from("(31)"));

        let tags = TrackTags::parse_tag_data(&track, &FileTags::Id3(tag));
        assert_eq!(tags.current_genre, "Trance");
    }

    #[test]
    fn parses_artist_and_title_from_filename_when_no_tags() {
        let path = fixture_path("no_tags", "No Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&path).expect("Failed to create Track from no tags MP3");
        let tags = TrackTags::parse_tag_data(&track, &FileTags::Id3(Id3v2Tag::new()));
        assert_eq!(tags.current_artist, "No Tags");
        assert_eq!(tags.current_title, "Song - 16-44");
    }

    #[test]
    fn blank_artist_tag_is_parsed_from_the_filename() {
        let track = Track::new(Path::new("/music/Real Artist - Song Title.mp3")).unwrap();
        let mut tag = Id3v2Tag::new();
        tag.set_artist(String::from(" "));
        tag.set_title(String::from("Song Title"));

        let tags = TrackTags::parse_tag_data(&track, &FileTags::Id3(tag));

        assert_eq!(tags.current_artist, "Real Artist");
        assert_eq!(tags.current_title, "Song Title");
    }

    #[test]
    fn blank_title_tag_is_parsed_from_the_filename() {
        let track = Track::new(Path::new("/music/Real Artist - Song Title.mp3")).unwrap();
        let mut tag = Id3v2Tag::new();
        tag.set_artist(String::from("Real Artist"));
        tag.set_title(String::from("\t"));

        let tags = TrackTags::parse_tag_data(&track, &FileTags::Id3(tag));

        assert_eq!(tags.current_artist, "Real Artist");
        assert_eq!(tags.current_title, "Song Title");
    }
}

#[cfg(test)]
mod test_read_tags {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use cli_tools_common::test_support::TempTree;
    use tempfile::Builder;

    use super::*;

    /// Return the path to a fixture file in the given fixture directory.
    fn fixture_path(directory: &str, file_name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/files")
            .join(directory)
            .join(file_name)
    }

    /// Copy a fixture to a unique temporary file with the same extension and return its path.
    fn temp_copy(source: &Path, label: &str) -> tempfile::TempPath {
        let extension = source
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        let path = Builder::new()
            .prefix(&format!("track-rename-{label}-"))
            .suffix(&format!(".{extension}"))
            .tempfile()
            .expect("Failed to create temp file")
            .into_temp_path();
        std::fs::copy(source, &path).expect("Failed to copy fixture");
        path
    }

    #[test]
    fn failed_staged_write_preserves_original_file() {
        let source = fixture_path("extended_tags", "Extended Tags - Song - 16-44.mp3");
        let path = temp_copy(&source, "staged");
        let original = std::fs::read(&path).expect("Failed to read original audio");
        let track = Track::try_from_path(&path).expect("Failed to create track");

        let result = write_staged(&track, |staged_path| {
            let mut tags = read_tags(&track).expect("Fixture tags should read").tags;
            tags.set_formatted_fields(&TrackTags::default());
            tags.save_to_path(staged_path, track.format)?;
            anyhow::bail!("simulated failure after the staged write")
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).expect("Failed to read original audio"), original);
    }

    #[cfg(windows)]
    #[test]
    fn staged_write_keeps_streams_and_leaves_no_temporary_file() {
        let tree = TempTree::new();
        let source = fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3");
        let path = tree.file("track.mp3");
        std::fs::copy(source, &path).expect("Failed to copy fixture");
        let stream = PathBuf::from(format!("{}:note", path.display()));
        std::fs::write(&stream, "keep me").expect("Failed to write stream");
        let track = Track::try_from_path(&path).expect("Failed to create track");

        write_staged(&track, |staged_path| Ok(std::fs::write(staged_path, "new audio")?)).expect("Staged write");

        assert_eq!(
            std::fs::read_to_string(&stream).expect("Failed to read stream"),
            "keep me"
        );
        assert_eq!(tree.snapshot(), ["track.mp3: new audio"]);
    }

    #[cfg(unix)]
    #[test]
    fn staged_write_keeps_permissions_and_leaves_no_temporary_file() {
        let tree = TempTree::new();
        let source = fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3");
        let path = tree.file("track.mp3");
        std::fs::copy(source, &path).expect("Failed to copy fixture");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("Failed to set permissions");
        let track = Track::try_from_path(&path).expect("Failed to create track");

        write_staged(&track, |staged_path| Ok(std::fs::write(staged_path, "new audio")?)).expect("Staged write");

        let mode = std::fs::metadata(&path)
            .expect("Failed to read metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(tree.snapshot(), ["track.mp3: new audio"]);
    }

    #[test]
    fn read_quiet_matches_read_for_fixtures() {
        for path in [
            fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3"),
            fixture_path("basic_tags", "Basic Tags - Song - 16-44.aif"),
            fixture_path("basic_tags", "Basic Tags - Song - 16-44.flac"),
        ] {
            let track = Track::try_from_path(&path).expect("Failed to create Track from fixture");
            let quiet = FileTags::read_quiet(&track).expect("Quiet read should succeed");
            let regular = FileTags::read(&track, false).expect("Regular read should succeed");
            assert_eq!(quiet.artist(), regular.artist());
            assert_eq!(quiet.title(), regular.title());
        }
    }

    #[test]
    fn read_quiet_returns_empty_tags_for_file_without_tags() {
        for extension in ["mp3", "aif", "flac"] {
            let path = fixture_path("no_tags", &format!("No Tags - Song - 16-44.{extension}"));
            let track = Track::try_from_path(&path).expect("Failed to create Track from fixture");
            let tags = FileTags::read_quiet(&track).expect("Missing tags should yield an empty tag");
            assert!(tags.artist().is_none(), "Expected no artist in {}", path.display());
        }
    }

    #[test]
    fn read_quiet_returns_none_for_missing_file() {
        let mut track = Track::try_from_path(&fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3"))
            .expect("Failed to create Track from fixture");
        track.path = std::env::temp_dir().join("track-rename-does-not-exist.mp3");
        assert!(FileTags::read_quiet(&track).is_none());
    }

    #[test]
    fn reads_tags_from_extended_mp3_in_verbose_mode() {
        let path = fixture_path("extended_tags", "Extended Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&path).expect("Failed to create Track from extended tags MP3");
        let tag = track
            .read_tags(true)
            .expect("read_tags returned None for extended tags MP3");
        assert!(tag.artist().is_some());
        assert!(tag.title().is_some());
    }

    #[test]
    fn version_label_reports_the_original_id3_version() {
        let path = fixture_path("basic_tags", "Basic Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&path).expect("Failed to create Track from fixture");
        let tag = track.read_tags(false).expect("Fixture tags should read");
        assert!(tag.version_label().starts_with("ID3v2."), "Got {}", tag.version_label());
        assert_eq!(
            FileTags::Vorbis(VorbisComments::default()).version_label(),
            "FLAC/Vorbis"
        );
        assert_eq!(FileTags::Mp4(Ilst::default()).version_label(), "MP4/iTunes");
    }

    #[test]
    fn sorts_id3_tag_lines() {
        let mut tag = Id3v2Tag::new();
        tag.set_title(String::from("Song"));
        tag.set_artist(String::from("Artist"));
        tag.set_album(String::from("Album"));

        assert_eq!(
            tag_lines(&FileTags::Id3(tag)),
            vec![
                String::from("TALB: Album"),
                String::from("TIT2: Song"),
                String::from("TPE1: Artist"),
            ]
        );
    }

    #[test]
    fn sorts_vorbis_tag_lines_including_pictures() {
        let mut tag = VorbisComments::default();
        tag.set_title(String::from("Song"));
        tag.set_album(String::from("Album"));
        tag.insert_picture(
            Picture::unchecked(vec![0xff, 0xd8, 0xff])
                .pic_type(lofty::picture::PictureType::CoverFront)
                .mime_type(lofty::picture::MimeType::Jpeg)
                .build(),
            Some(lofty::picture::PictureInformation::default()),
        )
        .expect("Picture should be inserted");

        assert_eq!(
            tag_lines(&FileTags::Vorbis(tag)),
            vec![
                String::from("ALBUM: Album"),
                String::from("PICTURES: 1"),
                String::from("TITLE: Song"),
            ]
        );
    }

    #[test]
    fn sorts_mp4_tag_lines() {
        let mut tag = Ilst::default();
        tag.set_title(String::from("Song"));
        tag.set_artist(String::from("Artist"));

        assert_eq!(
            tag_lines(&FileTags::Mp4(tag)),
            vec![String::from("©ART: Artist"), String::from("©nam: Song")]
        );
    }
}

#[cfg(test)]
mod test_set_formatted_fields {
    use super::*;

    /// Return track tags with the given formatted artist, title, album, and genre.
    fn formatted(artist: &str, title: &str, album: &str, genre: &str) -> TrackTags {
        TrackTags {
            formatted_artist: String::from(artist),
            formatted_title: String::from(title),
            formatted_album: String::from(album),
            formatted_genre: String::from(genre),
            ..TrackTags::default()
        }
    }

    #[test]
    fn sets_id3_fields_and_removes_numbers_and_lyrics() {
        let mut tag = Id3v2Tag::new();
        tag.set_track(3);
        tag.set_disk(1);
        tag.insert(Frame::Text(lofty::id3::v2::TextInformationFrame::new(
            FrameId::Valid(Cow::Borrowed("USLT")),
            lofty::TextEncoding::UTF8,
            String::from("lyrics"),
        )));
        let mut tags = FileTags::Id3(tag);

        tags.set_formatted_fields(&formatted("Artist", "Title", "Album", "House"));

        assert_eq!(tags.artist().as_deref(), Some("Artist"));
        assert_eq!(tags.title().as_deref(), Some("Title"));
        assert_eq!(tags.album().as_deref(), Some("Album"));
        assert_eq!(tags.genre().as_deref(), Some("House"));
        let tag = tags.get_id3().expect("ID3 tag");
        assert_eq!(tag.track(), None);
        assert_eq!(tag.disk(), None);
        assert!(tag.into_iter().all(|frame| frame.id_str() != "USLT"));
    }

    #[test]
    fn empty_values_remove_their_fields() {
        let mut tag = Id3v2Tag::new();
        tag.set_album(String::from("Old Album"));
        tag.set_genre(String::from("Old Genre"));
        let mut tags = FileTags::Id3(tag);

        tags.set_formatted_fields(&formatted("Artist", "Title", "", ""));

        assert_eq!(tags.album(), None);
        assert_eq!(tags.genre(), None);
    }

    #[test]
    fn replaces_vorbis_keys_in_any_case() {
        let mut tag = VorbisComments::default();
        tag.push(String::from("artist"), String::from("old artist"));
        tag.push(String::from("Title"), String::from("old title"));
        tag.push(String::from("COMMENT"), String::from("kept"));
        let mut tags = FileTags::Vorbis(tag);

        tags.set_formatted_fields(&formatted("Artist", "Title", "", "House"));

        let comments = tags.get_vorbis_comments().expect("Vorbis comments");
        assert_eq!(comments.get_all("ARTIST").collect::<Vec<_>>(), vec!["Artist"]);
        assert_eq!(comments.get_all("TITLE").collect::<Vec<_>>(), vec!["Title"]);
        assert_eq!(comments.get("ALBUM"), None);
        assert_eq!(comments.get("GENRE"), Some("House"));
        assert_eq!(comments.get("COMMENT"), Some("kept"));
    }

    #[test]
    fn sets_mp4_fields() {
        let mut tags = FileTags::Mp4(Ilst::default());

        tags.set_formatted_fields(&formatted("Artist", "Title", "Album", "Techno"));

        assert_eq!(tags.artist().as_deref(), Some("Artist"));
        assert_eq!(tags.title().as_deref(), Some("Title"));
        assert_eq!(tags.album().as_deref(), Some("Album"));
        assert_eq!(tags.genre().as_deref(), Some("Techno"));
    }
}

#[cfg(test)]
mod test_frame_content {
    use super::*;

    use lofty::TextEncoding;
    use lofty::id3::v2::{
        AttachedPictureFrame, BinaryFrame, CommentFrame, ExtendedTextFrame, ExtendedUrlFrame, KeyValueFrame,
        PopularimeterFrame, PrivateFrame, TextInformationFrame, TimestampFrame, UniqueFileIdentifierFrame,
        UnsynchronizedTextFrame, UrlLinkFrame,
    };
    use lofty::picture::{MimeType, PictureType};
    use lofty::tag::items::{Lang, Timestamp};

    /// English language code of the comment and lyrics frames.
    const ENGLISH: Lang = *b"eng";

    /// A small JPEG cover picture.
    fn cover() -> Picture {
        Picture::unchecked(vec![0xff, 0xd8, 0xff, 0xe0])
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build()
    }

    #[test]
    fn formats_text_frames_with_their_descriptions() {
        let text = Frame::Text(TextInformationFrame::new(
            FrameId::new("TIT2").unwrap(),
            TextEncoding::UTF8,
            "Song",
        ));
        let user_text = Frame::UserText(ExtendedTextFrame::new(TextEncoding::UTF8, "SERATO_PLAYCOUNT", "3"));
        let comment = Frame::Comment(CommentFrame::new(TextEncoding::UTF8, ENGLISH, "Note", "Great"));
        let lyrics = Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            ENGLISH,
            "Verse",
            "La la",
        ));

        assert_eq!(frame_content(&text), "Song");
        assert_eq!(frame_content(&user_text), "SERATO_PLAYCOUNT: 3");
        assert_eq!(frame_content(&comment), "Note: Great");
        assert_eq!(frame_content(&lyrics), "Verse: La la");
    }

    #[test]
    fn formats_url_frames() {
        let url = Frame::Url(UrlLinkFrame::new(FrameId::new("WOAR").unwrap(), "https://example.com"));
        let user_url = Frame::UserUrl(ExtendedUrlFrame::new(
            TextEncoding::UTF8,
            "Shop",
            "https://shop.example",
        ));

        assert_eq!(frame_content(&url), "https://example.com");
        assert_eq!(frame_content(&user_url), "Shop: https://shop.example");
    }

    #[test]
    fn formats_picture_and_rating_frames() {
        let picture = Frame::Picture(AttachedPictureFrame::new(TextEncoding::UTF8, cover()));
        let rating = Frame::Popularimeter(PopularimeterFrame::new("dj@example.com", 196, 12));

        assert_eq!(frame_content(&picture), "CoverFront image/jpeg (4 bytes)");
        assert_eq!(frame_content(&rating), "dj@example.com rating 196 count 12");
    }

    #[test]
    fn formats_identifier_and_private_frames_by_owner_and_size() {
        let identifier = Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new("owner", vec![1, 2, 3]));
        let private = Frame::Private(PrivateFrame::new("Serato", vec![0; 5]));

        assert_eq!(frame_content(&identifier), "owner (3 bytes)");
        assert_eq!(frame_content(&private), "Serato (5 bytes)");
    }

    #[test]
    fn formats_timestamp_and_key_value_frames() {
        let timestamp = Frame::Timestamp(TimestampFrame::new(
            FrameId::new("TDRC").unwrap(),
            TextEncoding::UTF8,
            "2024-05-01".parse::<Timestamp>().unwrap(),
        ));
        let pairs = vec![
            (Cow::Borrowed("Producer"), Cow::Borrowed("Someone")),
            (Cow::Borrowed("Mixer"), Cow::Borrowed("Another")),
        ];
        let key_value = Frame::KeyValue(KeyValueFrame::new(
            FrameId::new("TIPL").unwrap(),
            TextEncoding::UTF8,
            pairs,
        ));

        assert_eq!(frame_content(&timestamp), "2024-05-01");
        assert_eq!(frame_content(&key_value), "Producer=Someone, Mixer=Another");
    }

    #[test]
    fn formats_binary_frames_by_size() {
        let binary = Frame::Binary(BinaryFrame::new(FrameId::new("MCDI").unwrap(), vec![0; 7]));
        let malformed_object = Frame::Binary(BinaryFrame::new(FrameId::new(GEOB_FRAME_ID).unwrap(), Vec::new()));

        assert_eq!(frame_content(&binary), "7 bytes");
        assert_eq!(frame_content(&malformed_object), "0 bytes");
    }

    #[test]
    fn labels_fourcc_and_freeform_atoms() {
        let fourcc = AtomIdent::Fourcc(*b"\xa9nam");
        let freeform = AtomIdent::Freeform {
            mean: Cow::Borrowed("com.apple.iTunes"),
            name: Cow::Borrowed("SERATO"),
        };

        assert_eq!(atom_ident_label(&fourcc), "©nam");
        assert_eq!(atom_ident_label(&freeform), "----:com.apple.iTunes:SERATO");
    }

    #[test]
    fn formats_every_atom_data_kind() {
        assert_eq!(atom_data_content(&AtomData::UTF8(String::from("Song"))), "Song");
        assert_eq!(atom_data_content(&AtomData::UTF16(String::from("Wide"))), "Wide");
        assert_eq!(
            atom_data_content(&AtomData::Picture(cover())),
            "CoverFront image/jpeg (4 bytes)"
        );
        assert_eq!(atom_data_content(&AtomData::SignedInteger(-3)), "-3");
        assert_eq!(atom_data_content(&AtomData::UnsignedInteger(7)), "7");
        assert_eq!(atom_data_content(&AtomData::Bool(true)), "true");
        assert_eq!(
            atom_data_content(&AtomData::Unknown {
                code: lofty::mp4::DataType::Other(99),
                data: vec![0; 9]
            }),
            "9 bytes"
        );
    }

    #[test]
    fn picture_without_mime_type_has_an_empty_mime_field() {
        let picture = Picture::unchecked(vec![1, 2]).pic_type(PictureType::Other).build();

        assert_eq!(picture_content(&picture), "Other  (2 bytes)");
    }
}

#[cfg(test)]
mod test_read_warnings {
    use super::*;

    fn track() -> Track {
        Track::new(Path::new("/music/Artist - Song.mp3")).unwrap()
    }

    #[test]
    fn clean_read_has_no_warnings() {
        let read = ReadTags::from(FileTags::Id3(Id3v2Tag::new()));
        assert_eq!(read.warnings(&track()), Vec::<String>::new());
    }

    #[test]
    fn failed_walk_names_the_file_and_the_error() {
        let read = ReadTags {
            walk_error: Some(String::from("Truncated ID3 frame")),
            ..ReadTags::from(FileTags::Id3(Id3v2Tag::new()))
        };
        let warnings = read.warnings(&track());
        assert!(
            warnings
                .first()
                .unwrap()
                .starts_with("Failed to walk the ID3 frames of: ")
        );
        assert!(warnings.first().unwrap().contains("Artist - Song.mp3"));
        assert_eq!(warnings.get(1).map(String::as_str), Some("Truncated ID3 frame"));
    }

    #[test]
    fn unreadable_frames_are_listed_with_their_outcome() {
        let read = ReadTags {
            unreadable: vec![
                UnreadableFrame {
                    id: String::from("COMM"),
                    reason: String::from("bad encoding"),
                    outcome: FrameOutcome::KeptUndecoded,
                },
                UnreadableFrame {
                    id: String::from("TDRL"),
                    reason: String::from("not a date"),
                    outcome: FrameOutcome::Repaired(String::from("removed")),
                },
                UnreadableFrame {
                    id: String::from("APIC"),
                    reason: String::from("compressed"),
                    outcome: FrameOutcome::LeftOut,
                },
            ],
            ..ReadTags::from(FileTags::Id3(Id3v2Tag::new()))
        };
        let warnings = read.warnings(&track());
        assert!(warnings.first().unwrap().starts_with("Unreadable ID3 frames in: "));
        assert_eq!(
            warnings.get(1..).unwrap(),
            [
                "  Kept undecoded COMM frame: bad encoding",
                "  Repaired TDRL frame: removed",
                "  Left out APIC frame: compressed",
            ]
        );
    }
}
