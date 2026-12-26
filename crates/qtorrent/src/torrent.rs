//! Torrent file parsing module.
//!
//! Provides structs and functions to parse `.torrent` files and extract metadata.

use std::borrow::Cow;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize};
use serde_bytes::ByteBuf;
use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::utils::TorrentInfo;

const HEX_CHARS: &[u8] = b"0123456789abcdef";
const BYTES_PER_KB: u64 = 1024;
const BYTES_PER_MB: u64 = 1024 * 1024;

/// Text in the names of the padding files that `BitComet` creates.
const BITCOMET_PADDING_NAME: &str = "_____padding_file_";

/// Deepest nesting of bencode lists and dictionaries accepted when measuring a value.
/// Real torrents nest a handful of levels, so this only rejects hostile input.
const MAX_BENCODE_DEPTH: usize = 512;

/// Length in hex characters of a torrent ID, the length of a SHA-1 info hash.
const TORRENT_ID_LENGTH: usize = 40;

/// Represents a parsed `.torrent` file.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Torrent {
    #[serde(default)]
    pub announce: Option<String>,
    #[serde(default)]
    #[serde(rename = "announce-list")]
    pub announce_list: Option<Vec<Vec<String>>>,
    #[serde(default)]
    #[serde(rename = "comment", deserialize_with = "lossy_string_option")]
    pub comment: Option<String>,
    #[serde(default)]
    #[serde(rename = "created by", deserialize_with = "lossy_string_option")]
    pub created_by: Option<String>,
    #[serde(default)]
    #[serde(rename = "creation date")]
    pub creation_date: Option<i64>,
    #[serde(default)]
    pub encoding: Option<String>,
    pub info: Info,
    #[serde(default)]
    nodes: Option<Vec<Node>>,
    #[serde(default)]
    pub httpseeds: Option<Vec<String>>,
}

/// Contains metadata about the torrent content.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Info {
    #[serde(default)]
    pub files: Option<Vec<File>>,
    #[serde(default)]
    pub length: Option<i64>,
    #[serde(default)]
    pub md5sum: Option<String>,
    #[serde(default)]
    #[serde(deserialize_with = "lossy_string_option")]
    pub name: Option<String>,
    #[serde(default)]
    #[serde(deserialize_with = "lossy_string_vec_option")]
    pub path: Option<Vec<String>>,
    #[serde(rename = "piece length")]
    pub piece_length: i64,
    #[serde(default)]
    pub pieces: ByteBuf,
    #[serde(default)]
    pub private: Option<u8>,
    #[serde(default, rename = "meta version")]
    pub meta_version: Option<u8>,
    #[serde(default)]
    #[serde(rename = "root hash")]
    pub root_hash: Option<ByteBuf>,
}

/// Represents a file within a multi-file torrent.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct File {
    /// File size in bytes.
    pub length: i64,
    /// Directory names and the file name.
    #[serde(deserialize_with = "lossy_string_vec")]
    pub path: Vec<String>,
    /// BEP 47 attributes, where "p" marks a padding file.
    #[serde(
        default,
        deserialize_with = "lossy_string_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub attr: Option<String>,
    /// MD5 checksum of the file, as hexadecimal text.
    #[serde(default)]
    pub md5sum: Option<String>,
}

/// Information about a single file in a torrent.
#[derive(Debug, Clone)]
pub struct FileInfo<'a> {
    /// File index in the torrent, counted without padding files like qBittorrent does.
    pub index: usize,
    /// Full path within the torrent.
    pub path: Cow<'a, str>,
    /// File size in bytes.
    pub size: u64,
    /// Reason for exclusion (if any).
    pub exclusion_reason: Option<String>,
}

/// File filter configuration.
#[derive(Debug)]
pub struct FileFilter {
    /// File extensions to skip (lowercase, without dot).
    pub skip_extensions: Vec<String>,
    /// Directory names to skip (lowercase for case-insensitive full name matching).
    pub skip_directories: Vec<String>,
    /// Minimum file size in bytes.
    pub min_size_bytes: Option<u64>,
    /// Minimum file size in MB (pre-calculated for display).
    pub min_size_mb: Option<u64>,
    /// Include image files (.jpg, .jpeg, .png).
    pub include_images: bool,
    /// Minimum number of image files required before images are included.
    pub min_image_file_count: Option<usize>,
    /// Minimum image file size in bytes.
    pub min_image_size_bytes: Option<u64>,
    /// Minimum image file size in KB (pre-calculated for display).
    pub min_image_size_kb: Option<u64>,
}

/// Result of filtering files in a multi-file torrent.
#[derive(Debug, Default)]
pub struct FilteredFiles<'a> {
    /// Files that will be downloaded.
    pub included: Vec<FileInfo<'a>>,
    /// Files that will be skipped.
    pub excluded: Vec<FileInfo<'a>>,
}

/// Node information for DHT.
#[derive(Debug, Deserialize, Serialize)]
struct Node(String, i64);

impl Torrent {
    /// Create `Torrent` from bytes.
    ///
    /// # Errors
    /// Returns an error if the bytes cannot be parsed as a torrent.
    /// The error message includes the path to the field where parsing failed, for example "info.files[3].path".
    pub fn from_buffer(buffer: &[u8]) -> Result<Self> {
        // The deserializer recurses without a depth limit, even through fields it skips,
        // so nesting is checked first to turn a hostile file into an error instead of a stack overflow.
        bencode_value_length(buffer).context("Failed to parse torrent file")?;
        let mut deserializer = serde_bencode::de::Deserializer::new(buffer);
        let torrent: Self =
            serde_path_to_error::deserialize(&mut deserializer).context("Failed to parse torrent file")?;
        if torrent.info.meta_version == Some(2) && torrent.info.pieces.is_empty() {
            anyhow::bail!("BitTorrent v2-only (BEP 52) torrents are not supported");
        }
        Ok(torrent)
    }

    /// Check if this is a multi-file torrent.
    #[must_use]
    pub const fn is_multi_file(&self) -> bool {
        self.info.files.is_some()
    }

    /// Get the torrent name (internal name from the info dictionary).
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.info.name.as_deref()
    }

    /// Get total size of all files in the torrent, without padding files.
    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.info.files.as_ref().map_or_else(
            || u64::try_from(self.info.length.unwrap_or(0)).unwrap_or(0),
            |files| {
                files
                    .iter()
                    .filter(|file| !file.is_padding())
                    .map(|file| u64::try_from(file.length).unwrap_or(0))
                    .fold(0_u64, u64::saturating_add)
            },
        )
    }

    /// Get the list of files in a multi-file torrent, without padding files.
    #[must_use]
    pub fn files(&self) -> Vec<FileInfo<'_>> {
        self.info.files.as_ref().map_or_else(
            || {
                // Single-file torrent
                vec![FileInfo {
                    index: 0,
                    path: Cow::Borrowed(self.name().unwrap_or_default()),
                    size: u64::try_from(self.info.length.unwrap_or(0)).unwrap_or(0),
                    exclusion_reason: None,
                }]
            },
            |files| {
                files
                    .iter()
                    .filter(|file| !file.is_padding())
                    .enumerate()
                    .map(|(index, file)| FileInfo {
                        index,
                        path: Cow::Owned(file.path.join("/")),
                        size: u64::try_from(file.length).unwrap_or(0),
                        exclusion_reason: None,
                    })
                    .collect()
            },
        )
    }

    /// Filter files according to the given filter configuration.
    #[must_use]
    pub fn filter_files(&self, filter: &FileFilter) -> FilteredFiles<'_> {
        let mut result = FilteredFiles::default();
        let files = self.files();
        let image_file_count = count_image_files(&files);

        for mut file_info in files {
            if let Some(reason) = filter.should_exclude_with_image_count(&file_info, image_file_count) {
                file_info.exclusion_reason = Some(reason);
                result.excluded.push(file_info);
            } else {
                result.included.push(file_info);
            }
        }

        result
    }

    /// Calculate SHA-1 info hash directly from raw torrent bytes.
    ///
    /// This extracts the original `info` dictionary bytes and hashes them,
    /// which is more reliable than re-serializing the parsed struct.
    ///
    /// # Errors
    /// Returns an error if the info dictionary cannot be found.
    pub fn info_hash_from_bytes(buffer: &[u8]) -> Result<Vec<u8>> {
        let info_bytes = extract_info_dict_bytes(buffer)?;
        let hash: Vec<u8> = Sha1::digest(info_bytes).to_vec();
        Ok(hash)
    }

    /// Get the info hash as a hex string from raw torrent bytes.
    ///
    /// # Errors
    /// Returns an error if the info hash cannot be calculated.
    pub fn info_hash_hex_from_bytes(buffer: &[u8]) -> Result<String> {
        let hash = Self::info_hash_from_bytes(buffer)?;
        Ok(to_hex(&hash))
    }

    /// Get the hash qBittorrent identifies the torrent by, as lowercase hex.
    ///
    /// A v1 torrent is identified by its SHA-1 info hash.
    /// A hybrid v1 and v2 torrent, marked with "meta version" 2,
    /// is identified by its SHA-256 v2 info hash truncated to the 40 characters of a v1 hash,
    /// and the API does not accept the v1 hash for it.
    ///
    /// # Errors
    /// Returns an error if the info dictionary cannot be found.
    pub fn torrent_id_from_bytes(buffer: &[u8]) -> Result<String> {
        let info_bytes = extract_info_dict_bytes(buffer)?;
        if !is_v2_info_dict(info_bytes) {
            return Ok(to_hex(&Sha1::digest(info_bytes)));
        }
        let mut id = to_hex(&Sha256::digest(info_bytes));
        id.truncate(TORRENT_ID_LENGTH);
        Ok(id)
    }
}

impl File {
    /// Whether this is a padding file, which only aligns the next file to a piece and is never written to disk.
    ///
    /// Hybrid torrents mark them with the BEP 47 attribute, and `BitComet` with a reserved name.
    #[must_use]
    pub fn is_padding(&self) -> bool {
        self.attr.as_deref().is_some_and(|attributes| attributes.contains('p'))
            || self.path.iter().any(|name| name.contains(BITCOMET_PADDING_NAME))
    }
}

impl FileInfo<'_> {
    /// Get the file extension in lowercase.
    #[must_use]
    pub fn lowercase_extension(&self) -> Option<String> {
        cli_tools_common::lowercase_extension(self.path.as_ref())
    }

    /// Check whether the lowercase file extension matches the given predicate.
    #[must_use]
    pub fn has_extension(&self, predicate: impl FnOnce(&str) -> bool) -> bool {
        self.lowercase_extension().as_deref().is_some_and(predicate)
    }
}

impl FileFilter {
    /// Create a new file filter including image handling settings.
    #[must_use]
    pub fn new(
        skip_extensions: Vec<String>,
        skip_directories: Vec<String>,
        min_size_bytes: Option<u64>,
        include_images: bool,
        min_image_size_bytes: Option<u64>,
        min_image_file_count: Option<usize>,
    ) -> Self {
        let min_size_mb = min_size_bytes.map(|bytes| bytes / BYTES_PER_MB);
        let min_image_size_kb = min_image_size_bytes.map(|bytes| bytes / BYTES_PER_KB);
        Self {
            skip_extensions,
            skip_directories,
            min_size_bytes,
            min_size_mb,
            include_images,
            min_image_file_count,
            min_image_size_bytes,
            min_image_size_kb,
        }
    }

    /// Check if any filters are configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        let has_image_count_threshold = self.include_images
            && matches!(self.min_image_file_count, Some(min_image_file_count) if min_image_file_count > 1);

        self.skip_extensions.is_empty()
            && self.skip_directories.is_empty()
            && self.min_size_bytes.is_none()
            && self.include_images
            && self.min_image_size_bytes.is_none()
            && !has_image_count_threshold
    }

    /// Check if a single file should be excluded. Returns the reason if excluded.
    ///
    /// The minimum image file count depends on the whole torrent, so it is not checked here.
    #[must_use]
    pub fn should_exclude(&self, file: &FileInfo<'_>) -> Option<String> {
        self.should_exclude_with_image_count(file, usize::MAX)
    }

    /// Check if a file should be excluded using the image file count for the torrent.
    fn should_exclude_with_image_count(&self, file: &FileInfo<'_>, image_file_count: usize) -> Option<String> {
        let path_lower = file.path.to_lowercase();

        // Check directory names (full match only, not the filename itself)
        // Path format in torrents is "dir1/dir2/filename.ext"
        let path = Path::new(path_lower.as_str());
        if let Some(parent) = path.parent() {
            for component in parent.components() {
                if let std::path::Component::Normal(dir_name) = component {
                    let dir_name_str = dir_name.to_string_lossy();
                    if self.skip_directories.iter().any(|skip| skip == dir_name_str.as_ref()) {
                        return Some(format!("directory: {dir_name_str}"));
                    }
                }
            }
        }

        // Check extension
        if let Some(extension) = file.lowercase_extension() {
            if self.skip_extensions.contains(&extension) {
                return Some(format!("extension: .{extension}"));
            }

            if is_image_extension(&extension) {
                if !self.include_images {
                    return Some(format!("images disabled: .{extension}"));
                }

                if let Some(reason) = image_count_exclusion_reason(image_file_count, self.min_image_file_count) {
                    return Some(reason);
                }

                if let Some(reason) =
                    image_size_exclusion_reason(file.size, self.min_image_size_bytes, self.min_image_size_kb)
                {
                    return Some(reason);
                }

                return None;
            }
        }

        // Check minimum size
        if let Some(reason) = size_exclusion_reason(file.size, self.min_size_bytes, self.min_size_mb, false) {
            return Some(reason);
        }

        None
    }
}

impl Default for FileFilter {
    fn default() -> Self {
        Self {
            skip_extensions: Vec::new(),
            skip_directories: Vec::new(),
            min_size_bytes: None,
            min_size_mb: None,
            include_images: true,
            min_image_file_count: None,
            min_image_size_bytes: None,
            min_image_size_kb: None,
        }
    }
}

impl FilteredFiles<'_> {
    /// Get the total size of included files.
    #[must_use]
    pub fn included_size(&self) -> u64 {
        self.included.iter().map(|file| file.size).sum()
    }

    /// Get the total size of excluded files.
    #[must_use]
    pub fn excluded_size(&self) -> u64 {
        self.excluded.iter().map(|file| file.size).sum()
    }
}

/// Parse a single torrent file.
///
/// Applies file filtering and determines whether to treat this
/// as a multi-file torrent based on how many files will actually be included after filtering.
/// The tags are stored on the result for adding the torrent.
///
/// # Errors
/// Returns an error if the file cannot be read or is not a valid torrent.
pub fn parse_torrent(path: &Path, filter: &FileFilter, tags: Option<String>) -> Result<TorrentInfo> {
    let bytes = fs::read(path).context("Failed to read torrent file")?;
    let torrent = Torrent::from_buffer(&bytes)?;

    // Calculate the ID from the raw bytes (not re-serialized) for the hash qBittorrent uses
    let info_hash = Torrent::torrent_id_from_bytes(&bytes)?;

    let original_is_multi_file = torrent.is_multi_file();
    let original_name = torrent.name().map(String::from);

    // Filter files and determine effective multi-file status based on included files
    let (effective_is_multi_file, excluded_indices, single_included_file, effective_original_name, included_size) =
        if original_is_multi_file && !filter.is_empty() {
            let filtered = torrent.filter_files(filter);
            let excluded: Vec<usize> = filtered.excluded.iter().map(|file| file.index).collect();
            let included_size = filtered.included_size();
            // Treat as multi-file only if more than one file will be included
            let effective_multi = filtered.included.len() > 1;
            // If only one file remains, store its name for extension extraction
            // and use its path as the original name for renaming (since NoSubfolder is used)
            let (single_file, eff_name) = if let [file] = filtered.included.as_slice() {
                let file_path = file.path.to_string();
                (Some(file_path.clone()), Some(file_path))
            } else {
                (None, original_name)
            };
            (effective_multi, excluded, single_file, eff_name, included_size)
        } else {
            // No filtering applied - use original multi-file status
            (
                original_is_multi_file,
                Vec::new(),
                None,
                original_name,
                torrent.total_size(),
            )
        };

    Ok(TorrentInfo {
        path: path.to_path_buf(),
        torrent,
        bytes,
        info_hash,
        original_is_multi_file,
        effective_is_multi_file,
        rename_to: None,
        included_size,
        excluded_indices,
        single_included_file,
        original_name: effective_original_name,
        tags,
    })
}

/// Convert bytes to a lowercase hex string.
///
/// # Panics
/// Never panics in practice, since the hex digits are always valid UTF-8.
#[must_use]
pub fn to_hex(bytes: &[u8]) -> String {
    let mut hex = Vec::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push(HEX_CHARS.get(usize::from(byte >> 4)).copied().unwrap_or(b'0'));
        hex.push(HEX_CHARS.get(usize::from(byte & 0x0f)).copied().unwrap_or(b'0'));
    }
    String::from_utf8(hex).expect("hex chars are valid UTF-8")
}

/// Convert a byte string to a `String`, dropping any invalid UTF-8 sequences.
///
/// Torrent files created by legacy clients may contain file names in non UTF-8 encodings,
/// for example Windows-1251, or invalid UTF-8 such as CESU-8 encoded surrogate pairs.
/// Strict UTF-8 decoding would fail on such files even though they are otherwise valid.
/// Invalid sequences are removed entirely so the resulting names contain only valid characters.
fn string_from_bytes_dropping_invalid_utf8(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.contains(char::REPLACEMENT_CHARACTER) {
        text.replace(char::REPLACEMENT_CHARACTER, "")
    } else {
        text.into_owned()
    }
}

/// Deserialize a bencode byte string into a `String`, dropping invalid UTF-8 sequences.
fn lossy_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let bytes = ByteBuf::deserialize(deserializer)?;
    Ok(string_from_bytes_dropping_invalid_utf8(&bytes))
}

/// Deserialize an optional bencode byte string into a `String`, dropping invalid UTF-8 sequences.
fn lossy_string_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    lossy_string(deserializer).map(Some)
}

/// Deserialize a list of bencode byte strings into strings, dropping invalid UTF-8 sequences.
fn lossy_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let parts = Vec::<ByteBuf>::deserialize(deserializer)?;
    Ok(parts
        .iter()
        .map(|bytes| string_from_bytes_dropping_invalid_utf8(bytes))
        .collect())
}

/// Deserialize an optional list of bencode byte strings into strings, dropping invalid UTF-8 sequences.
fn lossy_string_vec_option<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    lossy_string_vec(deserializer).map(Some)
}

/// Extract the raw `info` dictionary bytes from a torrent file.
///
/// This finds the `info` key in the top-level dictionary and returns the raw bytes of the value (the info dictionary),
/// which can then be hashed to get the correct info hash.
///
/// # Errors
/// Returns an error if the info dictionary cannot be found.
fn extract_info_dict_bytes(buffer: &[u8]) -> Result<&[u8]> {
    // Torrent files are bencoded with a dictionary at the top level.
    // Its keys are walked one value at a time, so text that looks like an info key inside another value,
    // such as a comment, is never taken for the real one.
    if buffer.first() != Some(&b'd') {
        bail!("Torrent file does not start with a dictionary");
    }
    let mut position = 1;
    while let Some(&next) = buffer.get(position) {
        if next == b'e' {
            break;
        }
        let key_data = buffer.get(position..).context("Torrent file truncated")?;
        let key_length = bencode_value_length(key_data)?;
        let key = key_data.get(..key_length).context("Torrent file truncated in a key")?;
        let value_start = position
            .checked_add(key_length)
            .context("Torrent key length overflow")?;
        let value_data = buffer
            .get(value_start..)
            .context("Torrent file truncated after a key")?;
        let value_length = bencode_value_length(value_data)?;
        if key == b"4:info" {
            return value_data
                .get(..value_length)
                .context("Info dictionary extends beyond end of file");
        }
        position = value_start
            .checked_add(value_length)
            .context("Torrent value length overflow")?;
    }
    bail!("Could not find 'info' key in torrent file")
}

/// Return whether a raw info dictionary declares `BitTorrent` v2 metadata with "meta version" 2.
fn is_v2_info_dict(info_bytes: &[u8]) -> bool {
    /// The only info dictionary field needed to tell v1 from v2 metadata.
    #[derive(Deserialize)]
    struct MetaVersion {
        #[serde(default, rename = "meta version")]
        meta_version: Option<u8>,
    }
    serde_bencode::from_bytes::<MetaVersion>(info_bytes).is_ok_and(|info| info.meta_version == Some(2))
}

/// Find the position of a subsequence in a byte slice.
fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Calculate the length of a bencoded value starting at the given position.
///
/// # Errors
/// Returns an error if the bencode is malformed or nested deeper than `MAX_BENCODE_DEPTH`.
fn bencode_value_length(data: &[u8]) -> Result<usize> {
    bencode_value_length_at_depth(data, 1)
}

/// Calculate the length of a bencoded value nested `depth` levels deep.
///
/// Lists and dictionaries recurse,
/// so the depth is capped to turn a hostile file of nested containers into an error
/// instead of a stack overflow.
fn bencode_value_length_at_depth(data: &[u8], depth: usize) -> Result<usize> {
    if depth > MAX_BENCODE_DEPTH {
        bail!("Bencode nested deeper than {MAX_BENCODE_DEPTH} levels");
    }
    let Some(&value_type) = data.first() else {
        bail!("Empty bencode value");
    };

    match value_type {
        // Integer: i<number>e
        b'i' => {
            let end = find_subsequence(data, b"e").context("Malformed bencode integer")?;
            Ok(end + 1)
        }
        // List: l<items>e
        b'l' => {
            let mut pos = 1;
            while data.get(pos).is_some_and(|byte| *byte != b'e') {
                let remaining = data.get(pos..).context("Malformed bencode list")?;
                let item_len = bencode_value_length_at_depth(remaining, depth + 1)?;
                pos = pos.checked_add(item_len).context("Bencode list length overflow")?;
            }
            if data.get(pos).is_none() {
                bail!("Malformed bencode list");
            }
            // +1 for the 'e'
            Ok(pos + 1)
        }
        // Dictionary: d<key><value>...e
        b'd' => {
            let mut pos = 1;
            while data.get(pos).is_some_and(|byte| *byte != b'e') {
                // Key (must be a string)
                let remaining = data.get(pos..).context("Malformed bencode dictionary")?;
                let key_len = bencode_value_length_at_depth(remaining, depth + 1)?;
                pos = pos.checked_add(key_len).context("Bencode dictionary length overflow")?;
                // Value
                let remaining = data.get(pos..).context("Malformed bencode dictionary")?;
                let value_len = bencode_value_length_at_depth(remaining, depth + 1)?;
                pos = pos
                    .checked_add(value_len)
                    .context("Bencode dictionary length overflow")?;
            }
            if data.get(pos).is_none() {
                bail!("Malformed bencode dictionary");
            }
            // +1 for the 'e'
            Ok(pos + 1)
        }
        // String: <length>:<content>
        b'0'..=b'9' => {
            let colon_pos = find_subsequence(data, b":").context("Malformed bencode string")?;
            let length_bytes = data.get(..colon_pos).context("Malformed bencode string")?;
            let len_str = std::str::from_utf8(length_bytes).context("Invalid length in bencode string")?;
            let str_len: usize = len_str.parse().context("Invalid length number in bencode string")?;
            let end = colon_pos
                .checked_add(1)
                .and_then(|content_start| content_start.checked_add(str_len))
                .context("Bencode string length overflow")?;
            if end > data.len() {
                bail!("Bencode string extends beyond the end of the data");
            }
            Ok(end)
        }
        other => bail!("Unknown bencode type: {}", other as char),
    }
}

/// Return whether a lowercase extension is a supported image extension.
fn is_image_extension(extension: &str) -> bool {
    matches!(extension, "jpg" | "jpeg" | "png")
}

/// Count how many files in the slice have a supported image extension.
fn count_image_files(files: &[FileInfo<'_>]) -> usize {
    files
        .iter()
        .filter(|file| file.has_extension(is_image_extension))
        .count()
}

/// Return an exclusion reason when a file is smaller than the configured minimum size in megabytes.
fn size_exclusion_reason(
    file_size: u64,
    min_size_bytes: Option<u64>,
    min_size_mb: Option<u64>,
    is_image: bool,
) -> Option<String> {
    if let Some(min_size) = min_size_bytes
        && file_size < min_size
    {
        let label = if is_image { "image size" } else { "size" };
        if let Some(mb) = min_size_mb
            && mb > 0
            && mb * BYTES_PER_MB == min_size
        {
            return Some(format!("{label} < {mb} MB"));
        }
        return Some(format!("{label} < {}", cli_tools_common::format_size(min_size)));
    }

    None
}

/// Return an exclusion reason when the torrent has fewer image files than the configured minimum.
fn image_count_exclusion_reason(image_file_count: usize, min_image_file_count: Option<usize>) -> Option<String> {
    if let Some(min_image_file_count) = min_image_file_count
        && min_image_file_count > 1
        && image_file_count < min_image_file_count
    {
        return Some(format!(
            "image count < {min_image_file_count} (found {image_file_count})"
        ));
    }

    None
}

/// Return an exclusion reason when an image file is smaller than the configured minimum size in kilobytes.
fn image_size_exclusion_reason(
    file_size: u64,
    min_size_bytes: Option<u64>,
    min_size_kb: Option<u64>,
) -> Option<String> {
    if let Some(min_size) = min_size_bytes
        && file_size < min_size
    {
        if let Some(kb) = min_size_kb
            && kb > 0
            && kb * BYTES_PER_KB == min_size
        {
            return Some(format!("image size < {kb} KB"));
        }
        return Some(format!("image size < {}", cli_tools_common::format_size(min_size)));
    }

    None
}

#[cfg(test)]
mod test_to_hex {
    use super::*;

    #[test]
    fn empty_bytes() {
        assert_eq!(to_hex(&[]), "");
    }

    #[test]
    fn single_byte_zero() {
        assert_eq!(to_hex(&[0x00]), "00");
    }

    #[test]
    fn single_byte_max() {
        assert_eq!(to_hex(&[0xff]), "ff");
    }

    #[test]
    fn multiple_bytes() {
        assert_eq!(
            to_hex(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]),
            "0123456789abcdef"
        );
    }

    #[test]
    fn sha1_hash_length() {
        // SHA-1 produces 20 bytes = 40 hex characters
        let hash = vec![
            0xda, 0x39, 0xa3, 0xee, 0x5e, 0x6b, 0x4b, 0x0d, 0x32, 0x55, 0xbf, 0xef, 0x95, 0x60, 0x18, 0x90, 0xaf, 0xd8,
            0x07, 0x09,
        ];
        let hex = to_hex(&hash);
        assert_eq!(hex.len(), 40);
        assert_eq!(hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }
}

#[cfg(test)]
mod test_find_subsequence {
    use super::*;

    #[test]
    fn finds_at_start() {
        let haystack = b"hello world";
        let needle = b"hello";
        assert_eq!(find_subsequence(haystack, needle), Some(0));
    }

    #[test]
    fn finds_at_end() {
        let haystack = b"hello world";
        let needle = b"world";
        assert_eq!(find_subsequence(haystack, needle), Some(6));
    }

    #[test]
    fn finds_in_middle() {
        let haystack = b"hello world";
        let needle = b"lo wo";
        assert_eq!(find_subsequence(haystack, needle), Some(3));
    }

    #[test]
    fn not_found() {
        let haystack = b"hello world";
        let needle = b"xyz";
        assert_eq!(find_subsequence(haystack, needle), None);
    }

    #[test]
    fn empty_haystack() {
        let haystack = b"";
        let needle = b"hello";
        assert_eq!(find_subsequence(haystack, needle), None);
    }

    #[test]
    fn finds_bencode_info_key() {
        let data = b"d8:announce35:http://tracker.example.com/announce4:infod4:name4:test12:piece lengthi16384eee";
        assert_eq!(find_subsequence(data, b"4:info"), Some(49));
    }
}

#[cfg(test)]
mod test_bencode_value_length {
    use super::*;

    #[test]
    fn integer_positive() {
        let data = b"i42e";
        assert_eq!(bencode_value_length(data).expect("should parse"), 4);
    }

    #[test]
    fn integer_negative() {
        let data = b"i-123e";
        assert_eq!(bencode_value_length(data).expect("should parse"), 6);
    }

    #[test]
    fn integer_zero() {
        let data = b"i0e";
        assert_eq!(bencode_value_length(data).expect("should parse"), 3);
    }

    #[test]
    fn string_simple() {
        let data = b"4:test";
        assert_eq!(bencode_value_length(data).expect("should parse"), 6);
    }

    #[test]
    fn string_empty() {
        let data = b"0:";
        assert_eq!(bencode_value_length(data).expect("should parse"), 2);
    }

    #[test]
    fn string_longer() {
        let data = b"11:hello world";
        assert_eq!(bencode_value_length(data).expect("should parse"), 14);
    }

    #[test]
    fn list_empty() {
        let data = b"le";
        assert_eq!(bencode_value_length(data).expect("should parse"), 2);
    }

    #[test]
    fn list_with_items() {
        let data = b"l4:spam4:eggse";
        assert_eq!(bencode_value_length(data).expect("should parse"), 14);
    }

    #[test]
    fn list_nested() {
        let data = b"ll4:testee";
        assert_eq!(bencode_value_length(data).expect("should parse"), 10);
    }

    #[test]
    fn dict_empty() {
        let data = b"de";
        assert_eq!(bencode_value_length(data).expect("should parse"), 2);
    }

    #[test]
    fn dict_with_items() {
        let data = b"d3:cow3:moo4:spam4:eggse";
        assert_eq!(bencode_value_length(data).expect("should parse"), 24);
    }

    #[test]
    fn dict_nested() {
        let data = b"d4:infod4:name4:testee";
        assert_eq!(bencode_value_length(data).expect("should parse"), 22);
    }

    #[test]
    fn error_on_empty() {
        let data = b"";
        assert!(bencode_value_length(data).is_err());
    }

    #[test]
    fn error_on_unknown_type() {
        let data = b"x";
        assert!(bencode_value_length(data).is_err());
    }

    #[test]
    fn deeply_nested_lists_are_an_error_instead_of_a_stack_overflow() {
        let mut data = vec![b'l'; 100_000];
        data.extend(std::iter::repeat_n(b'e', 100_000));
        assert!(bencode_value_length(&data).is_err());
    }

    #[test]
    fn deeply_nested_dictionaries_are_an_error_instead_of_a_stack_overflow() {
        let data = b"d1:a".repeat(100_000);
        assert!(bencode_value_length(&data).is_err());
    }

    #[test]
    fn error_on_string_longer_than_the_data() {
        assert!(bencode_value_length(b"1:").is_err());
        assert!(bencode_value_length(b"5:abc").is_err());
        assert_eq!(bencode_value_length(b"3:abc").expect("should parse"), 5);
    }

    #[test]
    fn nesting_up_to_the_limit_is_accepted() {
        let depth = MAX_BENCODE_DEPTH;
        let mut data = vec![b'l'; depth];
        data.extend(std::iter::repeat_n(b'e', depth));
        assert_eq!(bencode_value_length(&data).expect("should parse"), depth * 2);
    }
}

#[cfg(test)]
mod test_file_info {
    use super::*;

    fn make_file_info(path: &str) -> FileInfo<'static> {
        FileInfo {
            index: 0,
            path: Cow::Owned(path.to_string()),
            size: 0,
            exclusion_reason: None,
        }
    }

    #[test]
    fn lowercase_extension_returns_lowercased_extension() {
        let file = make_file_info("folder/image.PNG");
        assert_eq!(file.lowercase_extension(), Some("png".to_string()));
    }

    #[test]
    fn lowercase_extension_returns_none_without_extension() {
        let file = make_file_info("folder/README");
        assert_eq!(file.lowercase_extension(), None);
    }

    #[test]
    fn has_extension_matches_predicate() {
        let file = make_file_info("folder/image.JPG");
        assert!(file.has_extension(is_image_extension));
    }
}

#[cfg(test)]
mod test_file_filter {
    use super::*;

    fn make_file_info(path: &str, size: u64) -> FileInfo<'static> {
        FileInfo {
            index: 0,
            path: Cow::Owned(path.to_string()),
            size,
            exclusion_reason: None,
        }
    }

    fn make_multi_file_torrent(files: &[(&str, i64)]) -> Torrent {
        Torrent {
            info: Info {
                files: Some(
                    files
                        .iter()
                        .map(|(path, length)| File {
                            length: *length,
                            path: vec![(*path).to_string()],
                            ..File::default()
                        })
                        .collect(),
                ),
                name: Some("movie".to_string()),
                piece_length: 0,
                ..Info::default()
            },
            ..Torrent::default()
        }
    }

    #[test]
    fn excludes_by_extension() {
        let filter = FileFilter::new(
            vec!["txt".to_string(), "nfo".to_string()],
            vec![],
            None,
            true,
            None,
            None,
        );

        let file = make_file_info("movie/sample.txt", 1000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_some());
        assert!(reason.unwrap().contains("extension"));
    }

    #[test]
    fn excludes_by_directory_name() {
        let filter = FileFilter::new(vec![], vec!["sample".to_string()], None, true, None, None);

        let file = make_file_info("movie/sample/video.mp4", 1_000_000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_some());
        assert!(reason.unwrap().contains("directory"));
    }

    #[test]
    fn excludes_by_size() {
        // 10 MB
        let min_size = 10 * 1024 * 1024;
        let filter = FileFilter::new(vec![], vec![], Some(min_size), true, None, None);

        // 1 MB
        let file = make_file_info("movie/small.mp4", 1_000_000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_some());
        assert!(reason.unwrap().contains("size"));
    }

    #[test]
    fn excludes_images_when_disabled() {
        let filter = FileFilter::new(vec![], vec![], None, false, None, None);

        let file = make_file_info("movie/poster.jpg", 1_000_000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_some());
        assert!(reason.unwrap().contains("images disabled"));
    }

    #[test]
    fn excludes_images_when_torrent_has_too_few_images() {
        let filter = FileFilter::new(vec![], vec![], None, true, None, Some(10));

        let file = make_file_info("movie/poster.jpg", 1_000_000);
        let reason = filter.should_exclude_with_image_count(&file, 1);

        assert!(reason.is_some());
        assert!(reason.unwrap().contains("image count"));
    }

    #[test]
    fn filter_files_excludes_images_when_torrent_has_too_few_images() {
        let torrent = make_multi_file_torrent(&[("poster.jpg", 1_000_000), ("video.mkv", 10_000_000)]);
        let filter = FileFilter::new(vec![], vec![], None, true, None, Some(10));

        let filtered = torrent.filter_files(&filter);

        assert_eq!(filtered.included.len(), 1);
        assert_eq!(filtered.excluded.len(), 1);
        assert_eq!(filtered.included[0].path, "video.mkv");
        assert_eq!(filtered.excluded[0].path, "poster.jpg");
        assert!(
            filtered.excluded[0]
                .exclusion_reason
                .as_ref()
                .is_some_and(|reason| reason.contains("image count"))
        );
    }

    #[test]
    fn includes_images_when_enabled() {
        let filter = FileFilter::new(vec!["jpg".to_string()], vec![], None, true, None, None);

        let file = make_file_info("movie/poster.jpeg", 1_000_000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_none());
    }

    #[test]
    fn explicitly_excluded_image_extension_wins_when_images_are_enabled() {
        let filter = FileFilter::new(vec!["jpg".to_string()], vec![], None, true, None, Some(3));
        let jpeg = make_file_info("movie/poster.JPG", 1_000_000);
        let png = make_file_info("movie/poster.png", 1_000_000);

        assert_eq!(
            filter.should_exclude_with_image_count(&jpeg, 3).as_deref(),
            Some("extension: .jpg")
        );
        assert!(filter.should_exclude_with_image_count(&png, 3).is_none());
    }

    #[test]
    fn includes_images_when_image_count_meets_threshold() {
        let filter = FileFilter::new(vec![], vec![], None, true, None, Some(3));

        let file = make_file_info("movie/poster.png", 1_000_000);
        let reason = filter.should_exclude_with_image_count(&file, 3);

        assert!(reason.is_none());
    }

    #[test]
    fn applies_image_size_limit_when_enabled() {
        let min_size = 2 * 1024 * 1024;
        let filter = FileFilter::new(vec![], vec![], None, true, Some(min_size), None);

        let file = make_file_info("movie/poster.png", 1_000_000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_some());
        assert!(reason.unwrap().contains("image size"));
    }

    #[test]
    fn includes_when_no_filter_matches() {
        let filter = FileFilter::new(
            vec!["nfo".to_string()],
            vec!["sample".to_string()],
            Some(100),
            true,
            None,
            None,
        );

        let file = make_file_info("movie/video.mp4", 1_000_000);
        let reason = filter.should_exclude(&file);

        assert!(reason.is_none());
    }

    #[test]
    fn is_empty_returns_true_for_no_filters() {
        let filter = FileFilter::default();
        assert!(filter.is_empty());
    }

    #[test]
    fn is_empty_returns_false_with_extension_filter() {
        let filter = FileFilter::new(vec!["txt".to_string()], vec![], None, true, None, None);
        assert!(!filter.is_empty());
    }

    #[test]
    fn is_empty_returns_false_with_size_filter() {
        let filter = FileFilter::new(vec![], vec![], Some(100), true, None, None);
        assert!(!filter.is_empty());
    }

    #[test]
    fn is_empty_returns_false_with_image_count_threshold() {
        let filter = FileFilter::new(vec![], vec![], None, true, None, Some(10));
        assert!(!filter.is_empty());
    }

    #[test]
    fn is_empty_returns_false_when_images_are_disabled() {
        let filter = FileFilter::new(vec![], vec![], None, false, None, None);
        assert!(!filter.is_empty());
    }
}

#[cfg(test)]
mod test_filtered_files {
    use super::*;

    fn make_file_info(path: &str, size: u64) -> FileInfo<'static> {
        FileInfo {
            index: 0,
            path: Cow::Owned(path.to_string()),
            size,
            exclusion_reason: None,
        }
    }

    #[test]
    fn calculates_included_size() {
        let filtered = FilteredFiles {
            included: vec![make_file_info("a.mp4", 1000), make_file_info("b.mp4", 2000)],
            excluded: vec![make_file_info("c.txt", 500)],
        };

        assert_eq!(filtered.included_size(), 3000);
    }

    #[test]
    fn calculates_excluded_size() {
        let filtered = FilteredFiles {
            included: vec![make_file_info("a.mp4", 1000)],
            excluded: vec![make_file_info("b.txt", 500), make_file_info("c.nfo", 300)],
        };

        assert_eq!(filtered.excluded_size(), 800);
    }

    #[test]
    fn handles_empty_lists() {
        let filtered = FilteredFiles::default();

        assert_eq!(filtered.included_size(), 0);
        assert_eq!(filtered.excluded_size(), 0);
    }
}

#[cfg(test)]
mod test_torrent_parsing_from_file {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn read_dummy_torrent() -> Vec<u8> {
        fs::read(Path::new("tests/fixtures/dummy.torrent")).expect("Failed to read dummy.torrent")
    }

    /// Hybrid v1 and v2 torrent created by qBittorrent 5.3 for one 70000 byte file.
    const HYBRID_TORRENT: &str = "tests/fixtures/hybrid.torrent";

    /// Hybrid torrent of three files with a padding file after each of the first two.
    const HYBRID_MULTI_FILE_TORRENT: &str = "tests/fixtures/hybrid-multi.torrent";

    #[test]
    fn a_hybrid_torrent_is_identified_by_its_truncated_v2_hash() {
        let buffer = fs::read(HYBRID_TORRENT).unwrap();

        assert_eq!(
            Torrent::info_hash_hex_from_bytes(&buffer).unwrap(),
            "0df7ef212147cf2c01755cf2563f55609598ed2d"
        );
        assert_eq!(
            Torrent::torrent_id_from_bytes(&buffer).unwrap(),
            "670c465e90ad9ac861938287baec6a7bdee5b392"
        );
    }

    #[test]
    fn padding_files_are_left_out_of_the_file_list() {
        let torrent = Torrent::from_buffer(&fs::read(HYBRID_MULTI_FILE_TORRENT).unwrap()).unwrap();

        assert_eq!(torrent.info.files.as_ref().unwrap().len(), 5);
        let files: Vec<(usize, String)> = torrent
            .files()
            .into_iter()
            .map(|file| (file.index, file.path.into_owned()))
            .collect();
        assert_eq!(
            files,
            [
                (0, "a one.mkv".to_string()),
                (1, "b two.nfo".to_string()),
                (2, "c three.txt".to_string())
            ]
        );
        assert_eq!(torrent.total_size(), 20_110);
    }

    #[test]
    fn padding_files_of_bitcomet_are_recognized_by_their_name() {
        let torrent = Torrent {
            info: Info {
                files: Some(
                    [
                        "one.mkv",
                        "_____padding_file_0_if you see this file, please update to BitComet 0.85 or above____",
                        "two.nfo",
                    ]
                    .map(|name| File {
                        length: 10,
                        path: vec![name.to_string()],
                        ..File::default()
                    })
                    .to_vec(),
                ),
                ..Info::default()
            },
            ..Torrent::default()
        };

        let files = torrent.files();
        assert_eq!(files.len(), 2);
        assert_eq!((files[1].index, files[1].path.as_ref()), (1, "two.nfo"));
    }

    #[test]
    fn a_v1_torrent_is_identified_by_its_info_hash() {
        let buffer = read_dummy_torrent();

        assert_eq!(
            Torrent::torrent_id_from_bytes(&buffer).unwrap(),
            Torrent::info_hash_hex_from_bytes(&buffer).unwrap()
        );
    }

    #[test]
    fn a_parsed_hybrid_torrent_carries_the_id_qbittorrent_uses() {
        let info = parse_torrent(Path::new(HYBRID_TORRENT), &FileFilter::default(), None).unwrap();

        assert_eq!(info.info_hash, "670c465e90ad9ac861938287baec6a7bdee5b392");
    }

    #[test]
    fn parses_dummy_torrent_file() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.info.name.is_some());
        assert_eq!(torrent.info.name.as_deref(), Some("dummy.txt"));
    }

    #[test]
    fn extracts_announce_url() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.announce.is_some());
        assert!(torrent.announce.as_ref().unwrap().contains("tracker.opentrackr.org"));
    }

    #[test]
    fn extracts_announce_list() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.announce_list.is_some());
        let announce_list = torrent.announce_list.as_ref().unwrap();
        assert_ne!(announce_list.as_slice(), [] as [Vec<String>; 0]);
    }

    #[test]
    fn extracts_comment() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.comment.is_some());
        assert!(torrent.comment.as_ref().unwrap().contains("example.com"));
    }

    #[test]
    fn extracts_created_by() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.created_by.is_some());
        assert!(torrent.created_by.as_ref().unwrap().contains("torrent-creator"));
    }

    #[test]
    fn extracts_creation_date() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.creation_date.is_some());
        assert!(torrent.creation_date.unwrap() > 0);
    }

    #[test]
    fn extracts_file_length() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        // Single file torrent has length in info
        assert!(torrent.info.length.is_some());
        assert_eq!(torrent.info.length, Some(7));
    }

    #[test]
    fn extracts_piece_length() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert_eq!(torrent.info.piece_length, 16384);
    }

    #[test]
    fn extracts_private_flag() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(torrent.info.private.is_some());
        assert_eq!(torrent.info.private, Some(1));
    }

    #[test]
    fn is_single_file_torrent() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert!(!torrent.is_multi_file());
    }

    #[test]
    fn calculates_total_size() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert_eq!(torrent.total_size(), 7);
    }

    #[test]
    fn gets_torrent_name() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        assert_eq!(torrent.name(), Some("dummy.txt"));
    }

    #[test]
    fn gets_files_list_for_single_file() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        let files = torrent.files();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path.as_ref(), "dummy.txt");
        assert_eq!(files[0].size, 7);
        assert_eq!(files[0].index, 0);
    }

    #[test]
    fn calculates_info_hash() {
        let buffer = read_dummy_torrent();
        let hash = Torrent::info_hash_from_bytes(&buffer).expect("should calculate hash");

        // SHA-1 hash is 20 bytes
        assert_eq!(hash.len(), 20);
    }

    #[test]
    fn calculates_info_hash_hex() {
        let buffer = read_dummy_torrent();
        let hex = Torrent::info_hash_hex_from_bytes(&buffer).expect("should calculate hash");

        // SHA-1 hex is 40 characters
        assert_eq!(hex.len(), 40);
        // Should only contain hex characters
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn filter_files_with_no_filters() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        let filter = FileFilter::default();
        let result = torrent.filter_files(&filter);

        assert_eq!(result.included.len(), 1);
        assert_eq!(result.excluded.len(), 0);
    }

    #[test]
    fn filter_files_excludes_by_extension() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        let filter = FileFilter::new(vec!["txt".to_string()], vec![], None, true, None, None);
        let result = torrent.filter_files(&filter);

        assert_eq!(result.included.len(), 0);
        assert_eq!(result.excluded.len(), 1);
        assert!(
            result.excluded[0]
                .exclusion_reason
                .as_ref()
                .unwrap()
                .contains("extension")
        );
    }

    #[test]
    fn filter_files_excludes_by_size() {
        let buffer = read_dummy_torrent();
        let torrent = Torrent::from_buffer(&buffer).expect("should parse torrent");

        // File is 7 bytes, set minimum to 1MB
        let min_size = 1024 * 1024;
        let filter = FileFilter::new(vec![], vec![], Some(min_size), true, None, None);
        let result = torrent.filter_files(&filter);

        assert_eq!(result.included.len(), 0);
        assert_eq!(result.excluded.len(), 1);
        assert!(result.excluded[0].exclusion_reason.as_ref().unwrap().contains("size"));
    }
}

#[cfg(test)]
mod test_lossy_utf8_parsing {
    use super::*;

    #[test]
    fn parses_file_path_with_invalid_utf8_byte() {
        // The file path contains "\x85", a Windows-1251 ellipsis, which is not valid UTF-8.
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"d4:infod5:filesld6:lengthi100e4:pathl13:One Love\x85.mp4eee");
        data.extend_from_slice(b"4:name4:test12:piece lengthi16384e6:pieces0:ee");

        let torrent = Torrent::from_buffer(&data).expect("should parse with lossy decoding");
        let files = torrent.files();

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path.as_ref(), "One Love.mp4");
    }

    #[test]
    fn parses_name_with_cesu8_surrogate_pair() {
        // "\xed\xa0\xbd\xed\xb8\x9d" is a CESU-8 encoded surrogate pair (an emoji), invalid UTF-8.
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"d4:infod6:lengthi100e4:name13:hi \xed\xa0\xbd\xed\xb8\x9d.mp4");
        data.extend_from_slice(b"12:piece lengthi16384e6:pieces0:ee");

        let torrent = Torrent::from_buffer(&data).expect("should parse with lossy decoding");

        assert_eq!(torrent.name(), Some("hi .mp4"));
    }

    #[test]
    fn keeps_valid_utf8_unchanged() {
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"d4:infod6:lengthi100e4:name12:file\xe2\x80\xa6.mp4x");
        data.extend_from_slice(b"12:piece lengthi16384e6:pieces0:ee");

        let torrent = Torrent::from_buffer(&data).expect("should parse");

        assert_eq!(torrent.name(), Some("file\u{2026}.mp4x"));
    }

    #[test]
    fn parses_merkle_torrent_with_binary_root_hash() {
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"d4:infod6:lengthi100e4:name8:test.mp412:piece lengthi16384e9:root hash20:");
        data.extend_from_slice(&[
            0xff, 0xfe, 0x80, 0x01, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80,
            0x90, 0xa0,
        ]);
        data.extend_from_slice(b"ee");

        let torrent = Torrent::from_buffer(&data).expect("binary Merkle root hash should parse");
        assert_eq!(torrent.name(), Some("test.mp4"));
        assert!(torrent.info.root_hash.is_some());
    }
}

#[cfg(test)]
mod test_torrent_struct_methods {
    use super::*;

    #[test]
    fn from_buffer_fails_on_invalid_data() {
        let invalid_data = b"not a valid torrent";
        let result = Torrent::from_buffer(invalid_data);
        assert!(result.is_err());
    }

    #[test]
    fn info_hash_from_bytes_fails_without_info_dict() {
        let invalid_data = b"d8:announce5:test1e";
        let result = Torrent::info_hash_from_bytes(invalid_data);
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod test_extract_info_dict_bytes {
    use super::*;

    #[test]
    fn an_info_key_inside_an_earlier_value_is_not_used() {
        let info = b"d6:lengthi5e4:name5:a.mkv12:piece lengthi16384ee";
        let comment = b"see 4:infod4:name3:xyze";
        let mut torrent = b"d7:comment".to_vec();
        torrent.extend_from_slice(format!("{}:", comment.len()).as_bytes());
        torrent.extend_from_slice(comment);
        torrent.extend_from_slice(b"4:info");
        torrent.extend_from_slice(info);
        torrent.push(b'e');

        let result = extract_info_dict_bytes(&torrent).expect("the info dictionary should be found");

        assert_eq!(result, info);
    }

    #[test]
    fn extracts_info_dict_from_valid_torrent() {
        let buffer = std::fs::read("tests/fixtures/dummy.torrent").expect("should read file");
        let result = extract_info_dict_bytes(&buffer);
        assert!(result.is_ok());
        let info_bytes = result.unwrap();
        // Info dict should start with 'd' (dictionary)
        assert_eq!(info_bytes[0], b'd');
    }

    #[test]
    fn fails_on_missing_info_key() {
        let data = b"d8:announce5:test1e";
        let result = extract_info_dict_bytes(data);
        assert!(result.is_err());
    }

    #[test]
    fn deeply_nested_info_value_is_an_error_instead_of_a_stack_overflow() {
        let mut data = b"d4:info".to_vec();
        data.extend(std::iter::repeat_n(b'l', 100_000));
        assert!(extract_info_dict_bytes(&data).is_err());
        assert!(Torrent::info_hash_from_bytes(&data).is_err());
    }

    #[test]
    fn deeply_nested_torrent_fails_to_parse_instead_of_overflowing_the_stack() {
        let mut data = b"d4:info".to_vec();
        data.extend(std::iter::repeat_n(b'l', 100_000));
        assert!(Torrent::from_buffer(&data).is_err());
    }

    #[test]
    fn deeply_nested_unknown_field_fails_to_parse_instead_of_overflowing_the_stack() {
        let mut data = b"d5:extra".to_vec();
        data.extend(std::iter::repeat_n(b'l', 100_000));
        data.extend(std::iter::repeat_n(b'e', 100_000));
        data.extend_from_slice(b"4:infod6:lengthi1e4:name1:a12:piece lengthi1e6:pieces0:ee");

        assert!(Torrent::from_buffer(&data).is_err());
    }
}

#[cfg(test)]
mod test_parse_torrent {
    use super::*;
    use std::path::Path;

    fn dummy_torrent_path() -> &'static Path {
        Path::new("tests/fixtures/dummy.torrent")
    }

    #[test]
    fn parses_valid_torrent_file() {
        let filter = FileFilter::default();
        let result = parse_torrent(dummy_torrent_path(), &filter, None);
        assert!(result.is_ok());
    }

    #[test]
    fn sets_path_correctly() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert_eq!(info.path, dummy_torrent_path());
    }

    #[test]
    fn calculates_info_hash() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert_eq!(info.info_hash.len(), 40);
        assert!(info.info_hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn stores_raw_bytes() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert_ne!(info.bytes, [] as [u8; 0]);
    }

    #[test]
    fn single_file_torrent_not_multi_file() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert!(!info.original_is_multi_file);
        assert!(!info.effective_is_multi_file);
    }

    #[test]
    fn calculates_included_size() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert_eq!(info.included_size, 7);
    }

    #[test]
    fn no_excluded_indices_without_filter() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert_eq!(info.excluded_indices, [] as [usize; 0]);
    }

    #[test]
    fn sets_original_name() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert_eq!(info.original_name, Some("dummy.txt".to_string()));
    }

    #[test]
    fn rename_to_is_none_initially() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert!(info.rename_to.is_none());
    }

    #[test]
    fn single_included_file_is_none_for_single_file_torrent() {
        let filter = FileFilter::default();
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");
        assert!(info.single_included_file.is_none());
    }

    #[test]
    fn fails_on_nonexistent_file() {
        let filter = FileFilter::default();
        let result = parse_torrent(Path::new("nonexistent.torrent"), &filter, None);
        assert!(result.is_err());
    }

    #[test]
    fn fails_on_invalid_torrent_data() {
        // Create a temp file with invalid data
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.join("invalid_test.torrent");
        std::fs::write(&temp_path, b"not a valid torrent").expect("should write temp file");

        let filter = FileFilter::default();
        let result = parse_torrent(&temp_path, &filter, None);

        std::fs::remove_file(&temp_path).ok();
        assert!(result.is_err());
    }

    #[test]
    fn filter_excludes_by_extension() {
        let filter = FileFilter {
            skip_extensions: vec!["txt".to_string()],
            ..FileFilter::default()
        };
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");

        // Single file torrent with txt extension should have the file excluded
        // but since it's single-file, excluded_indices is only populated for multi-file
        // The included_size should still be the full size for single-file torrents
        assert_eq!(info.included_size, 7);
    }

    #[test]
    fn filter_by_size_on_single_file() {
        // File is 7 bytes, set minimum to 100 bytes
        let filter = FileFilter {
            min_size_bytes: Some(100),
            ..FileFilter::default()
        };
        let info = parse_torrent(dummy_torrent_path(), &filter, None).expect("should parse");

        // Single file torrent - size filter doesn't affect single-file torrents at parse time
        assert_eq!(info.included_size, 7);
    }
}

#[cfg(test)]
mod test_parse_torrent_all_files_excluded {
    use super::*;
    use serde_bytes::ByteBuf;

    /// Create a valid multi-file torrent file on disk and return its path.
    /// The torrent contains two `.txt` files, each 500 bytes.
    fn create_multi_file_torrent(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let torrent = Torrent {
            announce: Some("http://tracker.example.com/announce".to_string()),
            info: Info {
                name: Some("test_folder".to_string()),
                piece_length: 262_144,
                pieces: ByteBuf::from(vec![0u8; 20]),
                files: Some(vec![
                    File {
                        length: 500,
                        path: vec!["file1.txt".to_string()],
                        ..File::default()
                    },
                    File {
                        length: 500,
                        path: vec!["file2.txt".to_string()],
                        ..File::default()
                    },
                ]),
                ..Info::default()
            },
            ..Torrent::default()
        };

        let bytes = serde_bencode::to_bytes(&torrent).expect("should serialize torrent");
        let path = dir.join(name);
        std::fs::write(&path, &bytes).expect("should write torrent file");
        path
    }

    #[test]
    fn all_files_excluded_by_extension() {
        let temp_dir = tempfile::tempdir().expect("should create temp dir");
        let torrent_path = create_multi_file_torrent(temp_dir.path(), "test.torrent");

        let filter = FileFilter::new(vec!["txt".to_string()], vec![], None, true, None, None);

        let info = parse_torrent(&torrent_path, &filter, None).expect("should parse");
        assert!(info.all_files_excluded());
        assert_eq!(info.excluded_indices.len(), 2);
        assert_eq!(info.included_size, 0);
    }

    #[test]
    fn all_files_excluded_by_size() {
        let temp_dir = tempfile::tempdir().expect("should create temp dir");
        let torrent_path = create_multi_file_torrent(temp_dir.path(), "test.torrent");

        // Both files are 500 bytes. Require at least 1 MB
        let filter = FileFilter::new(vec![], vec![], Some(1024 * 1024), true, None, None);

        let info = parse_torrent(&torrent_path, &filter, None).expect("should parse");
        assert!(info.all_files_excluded());
        assert_eq!(info.excluded_indices.len(), 2);
        assert_eq!(info.included_size, 0);
    }

    #[test]
    fn not_all_excluded_when_some_files_remain() {
        let temp_dir = tempfile::tempdir().expect("should create temp dir");

        // Create a torrent with one .txt and one .mp4 file
        let torrent = Torrent {
            announce: Some("http://tracker.example.com/announce".to_string()),
            info: Info {
                name: Some("mixed_folder".to_string()),
                piece_length: 262_144,
                pieces: ByteBuf::from(vec![0u8; 20]),
                files: Some(vec![
                    File {
                        length: 500,
                        path: vec!["readme.txt".to_string()],
                        ..File::default()
                    },
                    File {
                        length: 1_000_000,
                        path: vec!["video.mp4".to_string()],
                        ..File::default()
                    },
                ]),
                ..Info::default()
            },
            ..Torrent::default()
        };

        let bytes = serde_bencode::to_bytes(&torrent).expect("should serialize torrent");
        let torrent_path = temp_dir.path().join("mixed.torrent");
        std::fs::write(&torrent_path, &bytes).expect("should write torrent file");

        let filter = FileFilter::new(vec!["txt".to_string()], vec![], None, true, None, None);

        let info = parse_torrent(&torrent_path, &filter, None).expect("should parse");
        assert!(!info.all_files_excluded());
        assert_eq!(info.excluded_indices.len(), 1);
        assert_eq!(info.included_size, 1_000_000);
    }

    #[test]
    fn not_all_excluded_without_filters() {
        let temp_dir = tempfile::tempdir().expect("should create temp dir");
        let torrent_path = create_multi_file_torrent(temp_dir.path(), "test.torrent");

        let filter = FileFilter::default();

        let info = parse_torrent(&torrent_path, &filter, None).expect("should parse");
        assert!(!info.all_files_excluded());
        assert_eq!(info.excluded_indices, [] as [usize; 0]);
        assert_eq!(info.included_size, 1000);
    }

    #[test]
    fn rejects_bittorrent_v2_only_torrent_while_accepting_hybrid_v1_v2() {
        // BEP 52 v2-only torrent: meta version = 2 and no v1 pieces field.
        let v2_only = b"d4:infod12:meta versioni2e4:name4:test12:piece lengthi16384eee";
        let error = Torrent::from_buffer(v2_only).expect_err("v2-only torrent must be rejected");
        assert!(
            error.to_string().contains("v2"),
            "expected clear v2 unsupported error, got: {error:#}"
        );

        // Hybrid v1+v2 torrent: meta version = 2 with non-empty v1 pieces.
        let hybrid =
            b"d4:infod6:lengthi100e12:meta versioni2e4:name8:test.mp412:piece lengthi16384e6:pieces20:01234567890123456789ee";
        let parsed = Torrent::from_buffer(hybrid).expect("hybrid v1+v2 torrent should still parse");
        assert_eq!(parsed.name(), Some("test.mp4"));
    }
}

#[cfg(test)]
mod test_bencode_properties {
    use proptest::prelude::*;

    use super::*;

    /// Generated bencode value.
    #[derive(Debug, Clone)]
    enum Value {
        Integer(i64),
        Bytes(Vec<u8>),
        List(Vec<Self>),
        Dictionary(Vec<(Vec<u8>, Self)>),
    }

    impl Value {
        /// Bencoded bytes of the value.
        fn encode(&self) -> Vec<u8> {
            match self {
                Self::Integer(number) => format!("i{number}e").into_bytes(),
                Self::Bytes(bytes) => {
                    let mut encoded = format!("{}:", bytes.len()).into_bytes();
                    encoded.extend_from_slice(bytes);
                    encoded
                }
                Self::List(items) => {
                    let mut encoded = vec![b'l'];
                    for item in items {
                        encoded.extend(item.encode());
                    }
                    encoded.push(b'e');
                    encoded
                }
                Self::Dictionary(entries) => {
                    let mut encoded = vec![b'd'];
                    for (key, value) in entries {
                        encoded.extend(Self::Bytes(key.clone()).encode());
                        encoded.extend(value.encode());
                    }
                    encoded.push(b'e');
                    encoded
                }
            }
        }
    }

    /// Nested bencode values whose strings often contain bencode syntax.
    fn value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            any::<i64>().prop_map(Value::Integer),
            prop::collection::vec(prop::sample::select(b"ie:ld0123456789info".to_vec()), 0..12).prop_map(Value::Bytes),
            prop::collection::vec(any::<u8>(), 0..12).prop_map(Value::Bytes),
        ];
        leaf.prop_recursive(6, 64, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..6).prop_map(Value::List),
                prop::collection::vec((prop::collection::vec(any::<u8>(), 0..8), inner), 0..6)
                    .prop_map(Value::Dictionary),
            ]
        })
    }

    proptest! {
        #[test]
        fn length_of_a_valid_value_is_its_encoded_length(value in value(), trailing in prop::collection::vec(any::<u8>(), 0..8)) {
            let mut encoded = value.encode();
            let length = encoded.len();
            encoded.extend(trailing);
            prop_assert_eq!(bencode_value_length(&encoded).expect("valid bencode should parse"), length);
        }

        #[test]
        fn length_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
            if let Ok(length) = bencode_value_length(&bytes) {
                prop_assert!(length <= bytes.len());
            }
        }

        #[test]
        fn truncated_values_are_errors(value in value()) {
            let encoded = value.encode();
            for end in 0..encoded.len() {
                let truncated = encoded.get(..end).unwrap_or_default();
                prop_assert!(bencode_value_length(truncated).is_err(), "{:?}", truncated);
            }
        }

        #[test]
        fn the_top_level_info_value_is_extracted(
            before in prop::collection::vec((prop::collection::vec(any::<u8>(), 0..8), value()), 0..4),
            info in value(),
            after in prop::collection::vec((prop::collection::vec(any::<u8>(), 0..8), value()), 0..4),
        ) {
            let without_info = |entries: Vec<(Vec<u8>, Value)>| {
                entries.into_iter().filter(|(key, _)| key != b"info").collect::<Vec<_>>()
            };
            let mut entries = without_info(before);
            entries.push((b"info".to_vec(), info.clone()));
            entries.extend(without_info(after));
            let torrent = Value::Dictionary(entries).encode();
            let extracted = extract_info_dict_bytes(&torrent).expect("the info value should be found");
            let expected = info.encode();
            prop_assert_eq!(extracted, expected.as_slice());
        }

        #[test]
        fn torrent_parsing_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = extract_info_dict_bytes(&bytes);
            let _ = Torrent::from_buffer(&bytes);
        }

        #[test]
        fn torrent_parsing_never_panics_on_near_valid_input(value in value(), position in any::<prop::sample::Index>(), byte: u8) {
            let mut encoded = Value::Dictionary(vec![(b"info".to_vec(), value)]).encode();
            let index = position.index(encoded.len());
            if let Some(slot) = encoded.get_mut(index) {
                *slot = byte;
            }
            let _ = extract_info_dict_bytes(&encoded);
            let _ = Torrent::from_buffer(&encoded);
        }
    }
}

#[cfg(test)]
mod test_torrent_mutation_gaps {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn image_count_and_size_exclusion_reasons_cover_exact_boundaries_and_units() {
        let files = [
            FileInfo {
                index: 0,
                path: Cow::Borrowed("cover.jpg"),
                size: 100,
                exclusion_reason: None,
            },
            FileInfo {
                index: 1,
                path: Cow::Borrowed("poster.png"),
                size: 200,
                exclusion_reason: None,
            },
            FileInfo {
                index: 2,
                path: Cow::Borrowed("clip.mp4"),
                size: 500,
                exclusion_reason: None,
            },
        ];
        assert!(files[0].has_extension(is_image_extension));
        assert!(!files[2].has_extension(is_image_extension));
        assert_eq!(count_image_files(&[]), 0);
        assert_eq!(count_image_files(&files[..1]), 1);
        assert_eq!(count_image_files(&files), 2);

        // Exact boundary passes, and values below it report MB or byte-formatted fallback.
        let five_mb = 5 * BYTES_PER_MB;
        assert_eq!(size_exclusion_reason(five_mb, Some(five_mb), Some(5), false), None);
        assert_eq!(
            size_exclusion_reason(five_mb - 1, Some(five_mb), Some(5), false).as_deref(),
            Some("size < 5 MB")
        );
        assert_eq!(
            size_exclusion_reason(100, Some(500), Some(0), true).as_deref(),
            Some("image size < 500 B")
        );

        // Image count threshold requires > 1.
        assert_eq!(image_count_exclusion_reason(0, Some(1)), None);
        assert!(image_count_exclusion_reason(1, Some(2)).is_some());
        assert_eq!(image_count_exclusion_reason(2, Some(2)), None);

        // Image KB exclusion checks exact boundary and KB formatting vs fallback.
        let fifty_kb = 50 * BYTES_PER_KB;
        assert_eq!(image_size_exclusion_reason(fifty_kb, Some(fifty_kb), Some(50)), None);
        assert_eq!(
            image_size_exclusion_reason(fifty_kb - 1, Some(fifty_kb), Some(50)).as_deref(),
            Some("image size < 50 KB")
        );
        assert_eq!(
            image_size_exclusion_reason(10, Some(500), Some(0)).as_deref(),
            Some("image size < 500 B")
        );
    }

    #[test]
    fn torrent_deserializes_info_path_via_lossy_string_vec_option() {
        let bencode = b"d4:infod6:lengthi1024e4:name4:Root4:pathl3:sub9:movie.mkve12:piece lengthi16384e6:pieces20:01234567890123456789ee";
        let torrent = Torrent::from_buffer(bencode).unwrap();
        assert_eq!(
            torrent.info.path.as_deref(),
            Some(&["sub".to_string(), "movie.mkv".to_string()][..])
        );
    }
}
