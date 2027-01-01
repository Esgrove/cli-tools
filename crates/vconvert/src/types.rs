//! Core data types for video analysis and processing.
//!
//! Defines media metadata, file actions, processing results, subtitle sidecars, and output path rules.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use cli_tools_media::Resolution;
use cli_tools_media::file_hash::FileFingerprint;
use cli_tools_media::scan_cache::CachedVideoInfo;
use cli_tools_media::video_info::VideoInfo as SharedVideoInfo;
use regex::Regex;

use crate::bitrate_limit::MinimumBitrate;
use crate::classification::{RE_10BIT, RE_AV1, RE_SOURCE_CODEC, RE_X265};
use crate::observer::SubtitleMatchProblem;
use crate::options::{ConvertOptions, SortOrder, TARGET_EXTENSION};
use crate::stats::ConversionStats;

/// Information about a video file from ffprobe
#[derive(Debug, Clone)]
pub struct VideoInfo {
    /// Video codec name (e.g., "hevc", "h264")
    pub codec: String,
    /// Video bitrate in kbps
    pub bitrate_kbps: u64,
    /// File size in bytes
    pub size_bytes: u64,
    /// Duration in seconds
    pub duration: f64,
    /// Displayed video width in pixels, after applying the stream rotation
    pub width: u32,
    /// Displayed video height in pixels, after applying the stream rotation
    pub height: u32,
    /// Framerate in frames per second
    pub frames_per_second: f64,
    /// Video bit depth per color channel.
    pub bit_depth: u8,
    /// Warning message from ffprobe stderr (if any)
    pub warning: Option<String>,
}

/// Filter options for video file analysis.
#[derive(Debug, Clone, Copy)]
pub struct AnalysisFilter {
    /// Minimum bitrate threshold.
    pub min_bitrate: MinimumBitrate,
    /// Maximum bitrate threshold in kbps.
    pub max_bitrate: Option<u64>,
    /// Minimum duration threshold in seconds.
    pub min_duration: Option<f64>,
    /// Maximum duration threshold in seconds.
    pub max_duration: Option<f64>,
    /// Minimum height in pixels of the 16:9 frame that the video fits in.
    pub min_resolution: Option<u32>,
    /// Whether to overwrite existing output files.
    pub overwrite: bool,
}

/// A video file with its path and parsed name components.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VideoFile {
    /// Full path of the video file.
    pub path: PathBuf,
    /// File name without the extension.
    pub name: String,
    /// Lowercase file extension without the dot.
    pub extension: String,
    /// File size in bytes, captured from filesystem metadata during discovery.
    /// Used for scan cache lookups without additional `stat()` calls.
    pub size_bytes: u64,
}

/// Result of running ffprobe on a cache miss,
/// bundling everything needed to write the result back to the scan cache and continue with analysis.
pub struct VideoInfoCache {
    /// Classification result for the file.
    pub result: AnalysisResult,
    /// Original file path, kept separately
    /// so the caller can write the cache entry without digging into the `AnalysisResult` enum.
    pub path: PathBuf,
    /// `VideoInfo` from ffprobe to persist in the scan cache.
    /// `None` only when ffprobe itself failed.
    pub info: Option<VideoInfo>,
    /// Size and modification time from before ffprobe ran,
    /// so a file that changed during or after the probe does not match its cache entry.
    pub fingerprint: Option<FileFingerprint>,
}

/// A video file with its analyzed info, ready for processing.
#[derive(Debug)]
pub struct ProcessableFile {
    /// The input video file.
    pub file: VideoFile,
    /// Analyzed metadata of the input.
    pub info: VideoInfo,
    /// Path the processed output is written to.
    pub output_path: PathBuf,
    /// Subtitle sidecars embedded into a movie mode output.
    pub subtitle_files: Vec<SubtitleFile>,
    /// Whether the file is processed in movie mode, keeping subtitles and chapters and using a higher quality.
    pub movie_mode: bool,
}

/// A subtitle sidecar file that can be embedded into a movie-mode output file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleFile {
    pub path: PathBuf,
    pub extension: String,
    pub paired_sub_path: Option<PathBuf>,
}

/// Output from the analysis phase.
#[derive(Debug, Default)]
pub struct AnalysisOutput {
    /// Files that need full conversion (non-HEVC to HEVC).
    pub conversions: Vec<ProcessableFile>,
    /// Files that need remuxing (target codec but wrong container).
    pub remuxes: Vec<ProcessableFile>,
    /// Files that need to be renamed (target codec MP4 without codec suffix).
    pub renames: Vec<ProcessableFile>,
    /// Files that only need external subtitle sidecars muxed in.
    pub subtitle_muxes: Vec<ProcessableFile>,
}

/// Sorting operations for a slice of processable files.
pub trait ProcessableFileSliceExt {
    /// Sort processable files according to the specified sort order.
    fn sort_by_order(&mut self, sort_order: SortOrder);
}

/// A known video file with the normalized title tokens of its stem.
struct TokenizedVideo<'video> {
    /// The video file the tokens belong to.
    video_file: &'video VideoFile,
    /// Normalized title tokens of the video file stem.
    tokens: Vec<String>,
}

/// A video file with its subtitle match score.
struct ScoredVideo<'video> {
    /// Match score of the subtitle against this video.
    score: usize,
    /// The scored video file.
    video_file: &'video VideoFile,
}

/// Codec used in output filenames to identify the video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// HEVC/H.265 codec, uses "x265" suffix.
    X265,
    /// AV1 codec, uses "av1" suffix.
    Av1,
}

/// Reasons why a file was skipped
#[derive(Debug)]
pub enum SkipReason {
    /// File is already HEVC in MP4 container
    AlreadyConverted,
    /// File bitrate is below the minimum threshold
    BitrateBelowThreshold { bitrate: u64, threshold: u64 },
    /// File bitrate is above the maximum threshold
    BitrateAboveThreshold { bitrate: u64, threshold: u64 },
    /// File duration is below the minimum threshold
    DurationBelowThreshold { duration: f64, threshold: f64 },
    /// File duration is above the maximum threshold
    DurationAboveThreshold { duration: f64, threshold: f64 },
    /// The height of the 16:9 frame that the video fits in is below the minimum resolution limit
    ResolutionBelowLimit { width: u32, height: u32, limit: u32 },
    /// Output file already exists
    OutputExists { path: PathBuf, source_duration: f64 },
    /// Another file in the same run produces the same output path
    OutputConflict { path: PathBuf },
    /// File no longer exists (may have been moved or renamed)
    FileMissing,
    /// Failed to get video info
    AnalysisFailed { error: String },
}

/// Result of processing a single file
#[derive(Debug)]
pub enum ProcessResult {
    /// File was converted successfully
    Converted { stats: ConversionStats },
    /// File was remuxed (already HEVC, just changed container to MP4)
    Remuxed {},
    /// External subtitle sidecars were embedded without video conversion.
    SubtitlesMuxed {},
    /// Failed to process file
    Failed { error: String },
}

/// Outcome of processing a batch of files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessingOutcome {
    /// All files in the batch were processed, or the configured limit was reached.
    Completed,
    /// Processing was aborted by the user with Ctrl+C.
    Aborted,
    /// Processing was stopped because the disk does not have enough free space.
    OutOfDiskSpace,
}

/// Result of analyzing a video file to determine what action to take.
#[derive(Debug)]
pub enum AnalysisResult {
    /// File needs to be converted to HEVC
    NeedsConversion(ProcessableFile),
    /// File is already HEVC but needs remuxing to MP4
    NeedsRemux(ProcessableFile),
    /// File should be renamed to add codec suffix
    NeedsRename(ProcessableFile),
    /// File needs external subtitle sidecars muxed in without video conversion.
    NeedsSubtitleMux(ProcessableFile),
    /// File should be skipped
    Skip { file: VideoFile, reason: SkipReason },
}

impl From<&CachedVideoInfo> for VideoInfo {
    fn from(cached: &CachedVideoInfo) -> Self {
        Self {
            codec: cached.codec.clone(),
            bitrate_kbps: cached.bitrate_kbps,
            size_bytes: cached.size_bytes,
            duration: cached.duration,
            width: cached.width,
            height: cached.height,
            frames_per_second: cached.frames_per_second,
            bit_depth: cached.bit_depth,
            warning: None,
        }
    }
}

impl VideoInfo {
    /// Parse `VideoInfo` from ffprobe output.
    #[expect(clippy::too_many_lines, reason = "parsing reads every ffprobe field in one pass")]
    pub(crate) fn from_ffprobe_output(stdout: &str, stderr: &str, path: &Path) -> anyhow::Result<Self> {
        let mut codec = String::new();
        let mut bitrate_kbps: Option<u64> = None;
        let mut size_bytes: Option<u64> = None;
        let mut duration: Option<f64> = None;
        let mut width: Option<u32> = None;
        let mut height: Option<u32> = None;
        let mut rotation: Option<f64> = None;
        let mut frames_per_second: Option<f64> = None;
        let mut average_frames_per_second: Option<f64> = None;
        let mut bits_per_raw_sample: Option<u8> = None;
        let mut pix_fmt_bit_depth: Option<u8> = None;

        // Parse key=value pairs from output
        // Example output:
        // ```
        //  codec_name=h264
        //  bit_rate=7345573
        //  duration=2425.237007
        //  size=2292495805
        //  bit_rate=7562133
        //  r_frame_rate=30/1
        // ```
        for line in stdout.lines() {
            let line = line.trim();
            if let Some((key, value)) = line.split_once('=') {
                match key {
                    "codec_name" => {
                        if codec.is_empty() {
                            codec = value.to_lowercase();
                        }
                    }
                    "bit_rate" | "BPS" | "BPS-eng" | "TAG:BPS" | "TAG:BPS-eng" => {
                        if bitrate_kbps.is_none()
                            && let Ok(bps) = value.parse::<u64>()
                            && bps > 0
                        {
                            bitrate_kbps = Some(bps / 1000);
                        }
                    }
                    "size" => {
                        if let Ok(size) = value.parse::<u64>() {
                            size_bytes = Some(size);
                        }
                    }
                    "duration" => {
                        if let Ok(seconds) = value.parse::<f64>()
                            && seconds.is_finite()
                            && seconds > 0.0
                        {
                            duration = Some(seconds);
                        }
                    }
                    "width" => {
                        if width.is_none()
                            && let Ok(w) = value.parse::<u32>()
                        {
                            width = Some(w);
                        }
                    }
                    "height" => {
                        if height.is_none()
                            && let Ok(h) = value.parse::<u32>()
                        {
                            height = Some(h);
                        }
                    }
                    "rotation" | "TAG:rotate" => {
                        if rotation.is_none()
                            && let Ok(degrees) = value.parse::<f64>()
                        {
                            rotation = Some(degrees);
                        }
                    }
                    "bits_per_raw_sample" => {
                        if bits_per_raw_sample.is_none()
                            && let Ok(depth) = value.parse::<u8>()
                            && depth > 0
                        {
                            bits_per_raw_sample = Some(depth);
                        }
                    }
                    "pix_fmt" => {
                        if pix_fmt_bit_depth.is_none() {
                            pix_fmt_bit_depth = cli_tools_media::video_info::bit_depth_from_pixel_format(value);
                        }
                    }
                    "r_frame_rate" | "avg_frame_rate" => {
                        let candidate = if key == "r_frame_rate" {
                            &mut frames_per_second
                        } else {
                            &mut average_frames_per_second
                        };
                        if candidate.is_none()
                            && let Some((numerator, denominator)) = value.split_once('/')
                            && let (Ok(numerator), Ok(denominator)) =
                                (numerator.parse::<f64>(), denominator.parse::<f64>())
                            && denominator > 0.0
                        {
                            let fps = numerator / denominator;
                            if (1.0..=240.0).contains(&fps) {
                                *candidate = Some(fps);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Validate required fields
        if codec.is_empty() {
            anyhow::bail!("failed to detect video codec");
        }
        let Some(bitrate_kbps) = bitrate_kbps else {
            anyhow::bail!("failed to detect bitrate");
        };
        let Some(duration) = duration else {
            anyhow::bail!("failed to detect duration");
        };
        let Some(width) = width else {
            anyhow::bail!("failed to detect video width");
        };
        let Some(height) = height else {
            anyhow::bail!("failed to detect video height");
        };
        // Width and height describe the displayed picture, as in the shared scan cache,
        // so a video stored sideways reports its coded height as the width.
        let (width, height) = if rotation.is_some_and(cli_tools_media::video_info::is_quarter_turn) {
            (height, width)
        } else {
            (width, height)
        };
        let Some(frames_per_second) = frames_per_second.or(average_frames_per_second) else {
            anyhow::bail!("failed to detect framerate");
        };

        let bit_depth = bits_per_raw_sample.or(pix_fmt_bit_depth).unwrap_or(8);

        let warning = if stderr.is_empty() {
            None
        } else {
            Some(stderr.trim().to_string())
        };

        // Fall back to file metadata for size if not in ffprobe output
        let size_bytes = size_bytes.unwrap_or_else(|| fs::metadata(path).map_or(0, |metadata| metadata.len()));

        Ok(Self {
            codec,
            bitrate_kbps,
            size_bytes,
            duration,
            width,
            height,
            frames_per_second,
            bit_depth,
            warning,
        })
    }

    /// Convert to the [`VideoInfo`](SharedVideoInfo) type that the media tools share.
    ///
    /// Width and height are the displayed size, so the coded size and the rotation are left unknown.
    pub(crate) fn to_shared(&self) -> SharedVideoInfo {
        SharedVideoInfo {
            size_bytes: Some(self.size_bytes),
            resolution: Some(Resolution::new(self.width, self.height)),
            coded_resolution: None,
            rotation: None,
            duration: Some(self.duration),
            codec: Some(self.codec.clone()),
            bitrate_kbps: Some(self.bitrate_kbps),
            frames_per_second: Some(self.frames_per_second),
            bit_depth: Some(self.bit_depth),
        }
    }

    /// Determine quality level based on equivalent 16:9 height and bitrate.
    /// Quality level 1 to 51, lower is better quality and bigger file size.
    pub(crate) fn quality_level(&self) -> u8 {
        let equivalent = crate::bitrate_limit::equivalent_height(self.width, self.height);
        let bitrate_mbps = self.bitrate_kbps as f64 / 1000.0;

        if equivalent >= 2160 {
            if bitrate_mbps > 34.0 {
                28
            } else if bitrate_mbps > 26.0 {
                29
            } else if bitrate_mbps > 18.0 {
                30
            } else if bitrate_mbps > 12.0 {
                31
            } else {
                32
            }
        } else if equivalent >= 1080 {
            if bitrate_mbps > 20.0 {
                26
            } else if bitrate_mbps > 16.0 {
                27
            } else if bitrate_mbps > 12.0 {
                28
            } else if bitrate_mbps > 6.0 {
                29
            } else {
                30
            }
        } else if bitrate_mbps > 8.0 {
            29
        } else if bitrate_mbps > 6.0 {
            30
        } else if bitrate_mbps > 3.0 {
            31
        } else {
            32
        }
    }

    /// Check if the codec is a target codec that does not need conversion.
    pub(crate) fn is_target_codec(&self) -> bool {
        matches!(self.codec.as_str(), "hevc" | "h265" | "av1")
    }

    /// Return true when the source video uses more than 8 bits per color channel.
    pub(crate) const fn is_10_bit(&self) -> bool {
        self.bit_depth > 8
    }

    /// Get the codec suffix for this video's codec.
    pub(crate) fn codec_suffix(&self) -> Codec {
        match self.codec.as_str() {
            "av1" => Codec::Av1,
            _ => Codec::X265,
        }
    }

    /// Infer the per-channel bit depth from an ffmpeg pixel format name.
    #[cfg(test)]
    fn bit_depth_from_pixel_format(pixel_format: &str) -> Option<u8> {
        cli_tools_media::video_info::bit_depth_from_pixel_format(pixel_format)
    }
}

impl std::fmt::Display for VideoInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Codec:      {}", self.codec)?;
        writeln!(f, "Size:       {}", cli_tools_common::format_size(self.size_bytes))?;
        writeln!(
            f,
            "Bitrate:    {:.2} Mbps @ {:.0} FPS",
            self.bitrate_kbps as f64 / 1000.0,
            self.frames_per_second
        )?;
        writeln!(
            f,
            "Duration:   {}",
            cli_tools_common::format_duration_seconds(self.duration)
        )?;
        writeln!(f, "Resolution: {}x{}", self.width, self.height)?;
        write!(f, "Bit depth:  {}-bit", self.bit_depth)?;
        if let Some(warning) = &self.warning {
            write!(f, "\nWarning:    {warning}")?;
        }
        Ok(())
    }
}

impl From<&ConvertOptions> for AnalysisFilter {
    /// Create analysis filters from the run options.
    fn from(options: &ConvertOptions) -> Self {
        Self {
            min_bitrate: options.min_bitrate,
            max_bitrate: options.max_bitrate,
            min_duration: options.min_duration,
            max_duration: options.max_duration,
            min_resolution: options.min_resolution,
            overwrite: options.overwrite,
        }
    }
}

impl VideoFile {
    /// Create a new `VideoFile` from a path and pre-fetched file size.
    #[must_use]
    pub fn new(path: &Path, size_bytes: u64) -> Self {
        let path = path.to_owned();
        let name = cli_tools_common::path_to_file_stem_string(&path);
        let extension = cli_tools_common::path_to_file_extension_string(&path);

        Self {
            path,
            name,
            extension,
            size_bytes,
        }
    }

    /// Create a new `VideoFile` from a path, reading file size from filesystem metadata.
    ///
    /// Falls back to 0 if the metadata cannot be read.
    pub(crate) fn new_with_metadata(path: &Path) -> Self {
        let size_bytes = fs::metadata(path).map_or(0, |metadata| metadata.len());
        Self::new(path, size_bytes)
    }

    /// Create a new `VideoFile` from a path and metadata already read for it.
    pub(crate) fn from_metadata(path: &Path, metadata: &fs::Metadata) -> Self {
        Self::new(path, metadata.len())
    }

    /// Compute the output path using movie-mode and bit-depth filename rules.
    pub(crate) fn get_output_path_for_mode_and_bit_depth(
        &self,
        suffix: Codec,
        movie_mode: bool,
        has_mkv_subtitles: bool,
        bit_depth: u8,
    ) -> PathBuf {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let target_extension = self.target_extension(movie_mode, has_mkv_subtitles);
        let other_codec = match suffix {
            Codec::X265 => Codec::Av1,
            Codec::Av1 => Codec::X265,
        };
        let new_stem = if suffix.regex().is_match(&self.name) {
            self.name.clone()
        } else if other_codec.regex().is_match(&self.name) {
            other_codec
                .regex()
                .replace_all(&self.name, suffix.as_str())
                .into_owned()
        } else if RE_SOURCE_CODEC.is_match(&self.name) {
            RE_SOURCE_CODEC.replace_all(&self.name, suffix.as_str()).into_owned()
        } else {
            format!("{}.{suffix}", self.name)
        };
        let new_stem = if bit_depth > 8 {
            Self::add_10bit_label(&new_stem, suffix)
        } else {
            new_stem
        };
        parent.join(format!("{new_stem}.{target_extension}"))
    }

    /// Compute the output path after removing stale labels.
    pub(crate) fn get_output_path_without_stale_labels(
        &self,
        remove_target_codec_labels: bool,
        remove_10bit_label: bool,
    ) -> Option<PathBuf> {
        let cleaned_stem = self.name_without_stale_labels(remove_target_codec_labels, remove_10bit_label)?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        Some(parent.join(format!("{cleaned_stem}.{}", self.extension)))
    }

    /// Return the target container extension for this file.
    ///
    /// Movie mode preserves MKV containers and switches to MKV when external subtitles
    /// or retained embedded subtitles from a non-MP4 container are copied.
    pub(crate) fn target_extension(&self, movie_mode: bool, has_mkv_subtitles: bool) -> &'static str {
        if movie_mode && (self.extension == "mkv" || has_mkv_subtitles) {
            "mkv"
        } else {
            TARGET_EXTENSION
        }
    }

    /// Return whether movie-mode embedded subtitles require switching to an MKV container.
    ///
    /// MKV inputs already stay MKV, and MP4-family inputs (`mp4`, `m4v`) already hold MP4-compatible subtitles,
    /// whereas other containers such as TS, AVI, or MOV can carry subtitle codecs MP4 rejects under stream copy.
    pub(crate) fn needs_mkv_for_embedded_subtitles(&self, has_retained_subtitles: bool) -> bool {
        has_retained_subtitles && !matches!(self.extension.as_str(), "mkv" | "mp4" | "m4v")
    }

    /// Return whether the filename stem already contains a 10-bit label.
    pub(crate) fn has_10bit_label(&self) -> bool {
        RE_10BIT.is_match(&self.name)
    }

    /// Return whether the filename stem already contains a target codec label (`x265` or `AV1`).
    pub(crate) fn has_target_codec_label(&self) -> bool {
        RE_X265.is_match(&self.name) || RE_AV1.is_match(&self.name)
    }

    /// Strip stale codec or 10-bit labels from the filename stem, returning `None` if unchanged.
    fn name_without_stale_labels(&self, remove_target_codec_labels: bool, remove_10bit_label: bool) -> Option<String> {
        if (!remove_target_codec_labels || !self.has_target_codec_label())
            && (!remove_10bit_label || !self.has_10bit_label())
        {
            return None;
        }

        let mut cleaned = self.name.clone();
        if remove_target_codec_labels {
            cleaned = RE_X265.replace_all(&cleaned, "").into_owned();
            cleaned = RE_AV1.replace_all(&cleaned, "").into_owned();
        }
        if remove_10bit_label {
            cleaned = RE_10BIT.replace_all(&cleaned, "").into_owned();
        }

        let cleaned = cli_tools_common::collapse_repeated_separators(&cleaned);
        if cleaned.is_empty() || cleaned == self.name {
            None
        } else {
            Some(cleaned)
        }
    }

    /// Insert a `10bit` label before the codec suffix, or append `.10bit` when absent.
    fn add_10bit_label(stem: &str, suffix: Codec) -> String {
        if RE_10BIT.is_match(stem) {
            return stem.to_string();
        }
        if suffix.regex().is_match(stem) {
            suffix.regex().replace(stem, format!("10bit.{suffix}")).into_owned()
        } else {
            format!("{stem}.10bit")
        }
    }
}

impl std::fmt::Display for VideoFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.path.display())
    }
}

impl From<walkdir::DirEntry> for VideoFile {
    fn from(entry: walkdir::DirEntry) -> Self {
        let size_bytes = entry.metadata().map_or(0, |metadata| metadata.len());
        Self::new(entry.path(), size_bytes)
    }
}

impl ProcessableFile {
    /// Create a new `ProcessableFile` with its resolved output path.
    pub(crate) const fn new(
        file: VideoFile,
        info: VideoInfo,
        output_path: PathBuf,
        subtitle_files: Vec<SubtitleFile>,
    ) -> Self {
        Self {
            file,
            info,
            output_path,
            subtitle_files,
            movie_mode: false,
        }
    }

    /// Create a processable file using the output path rules for the selected mode.
    #[must_use]
    pub fn for_mode(file: VideoFile, info: VideoInfo, subtitle_files: Vec<SubtitleFile>, movie_mode: bool) -> Self {
        Self::for_mode_with_embedded_subtitles(file, info, subtitle_files, movie_mode, false)
    }

    /// Create a processable file using movie-mode container rules, including retained embedded subtitles.
    pub(crate) fn for_mode_with_embedded_subtitles(
        file: VideoFile,
        info: VideoInfo,
        subtitle_files: Vec<SubtitleFile>,
        movie_mode: bool,
        has_retained_embedded_subtitles: bool,
    ) -> Self {
        let has_mkv_subtitles =
            !subtitle_files.is_empty() || file.needs_mkv_for_embedded_subtitles(has_retained_embedded_subtitles);
        let output_path = file.get_output_path_for_mode_and_bit_depth(
            info.codec_suffix(),
            movie_mode,
            has_mkv_subtitles,
            info.bit_depth,
        );
        Self::new(file, info, output_path, subtitle_files).with_movie_mode(movie_mode)
    }

    /// Set whether the file is processed in movie mode.
    #[must_use]
    pub(crate) const fn with_movie_mode(mut self, movie_mode: bool) -> Self {
        self.movie_mode = movie_mode;
        self
    }
}

impl ProcessableFileSliceExt for [ProcessableFile] {
    #[inline]
    fn sort_by_order(&mut self, sort_order: SortOrder) {
        match sort_order {
            SortOrder::Bitrate => {
                self.sort_unstable_by_key(|file| std::cmp::Reverse(file.info.bitrate_kbps));
            }
            SortOrder::Size => {
                self.sort_unstable_by_key(|file| std::cmp::Reverse(file.info.size_bytes));
            }
            SortOrder::SizeAsc => {
                self.sort_unstable_by_key(|file| file.info.size_bytes);
            }
            SortOrder::Duration => {
                self.sort_unstable_by(|left, right| {
                    right
                        .info
                        .duration
                        .partial_cmp(&left.info.duration)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            SortOrder::DurationAsc => {
                self.sort_unstable_by(|left, right| {
                    left.info
                        .duration
                        .partial_cmp(&right.info.duration)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            SortOrder::Resolution => {
                self.sort_unstable_by(|left, right| {
                    let left_pixels = u64::from(left.info.width) * u64::from(left.info.height);
                    let right_pixels = u64::from(right.info.width) * u64::from(right.info.height);
                    right_pixels.cmp(&left_pixels)
                });
            }
            SortOrder::ResolutionAsc => {
                self.sort_unstable_by(|left, right| {
                    let left_pixels = u64::from(left.info.width) * u64::from(left.info.height);
                    let right_pixels = u64::from(right.info.width) * u64::from(right.info.height);
                    left_pixels.cmp(&right_pixels)
                });
            }
            SortOrder::Impact => {
                self.sort_unstable_by(|left, right| {
                    let left_impact =
                        (left.info.bitrate_kbps as f64 / left.info.frames_per_second) * left.info.duration;
                    let right_impact =
                        (right.info.bitrate_kbps as f64 / right.info.frames_per_second) * right.info.duration;
                    right_impact
                        .partial_cmp(&left_impact)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            SortOrder::Name => {
                self.sort_unstable_by(|left, right| left.file.path.cmp(&right.file.path));
            }
        }
    }
}

impl SubtitleFile {
    /// Create a subtitle sidecar file from a path and optional paired `.sub` file.
    pub(crate) fn new(path: &Path, paired_sub_path: Option<PathBuf>) -> Self {
        Self {
            path: path.to_owned(),
            extension: cli_tools_common::path_to_file_extension_string(path),
            paired_sub_path,
        }
    }

    /// Infer a supported movie subtitle language from the trailing filename qualifiers.
    pub(crate) fn language(&self) -> Option<&'static str> {
        let stem = self.path.file_stem()?.to_str()?;
        for qualifier in stem.rsplit(|character: char| !character.is_alphanumeric()) {
            match qualifier.to_ascii_lowercase().as_str() {
                "eng" | "english" => return Some("eng"),
                "fin" | "finnish" | "suomi" => return Some("fin"),
                "swe" | "swedish" | "svenska" => return Some("swe"),
                "" | "cc" | "forced" | "sdh" | "sub" | "subs" | "subtitle" | "subtitles" => (),
                _ => break,
            }
        }
        None
    }

    /// Return all sidecar paths that should be removed after successful muxing.
    pub(crate) fn paths_to_delete(&self) -> Vec<&Path> {
        let mut paths = vec![self.path.as_path()];
        if let Some(path) = &self.paired_sub_path {
            paths.push(path.as_path());
        }
        paths
    }

    /// Return true when the extension is a supported external subtitle format.
    pub(crate) fn is_supported_extension(extension: &str) -> bool {
        matches!(extension, "idx" | "srt" | "sub")
    }
}

impl Codec {
    /// Get the string representation of this codec suffix.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X265 => "x265",
            Self::Av1 => "av1",
        }
    }

    /// Get the regex that matches this codec suffix in filenames.
    #[must_use]
    pub fn regex(self) -> &'static Regex {
        match self {
            Self::X265 => &RE_X265,
            Self::Av1 => &RE_AV1,
        }
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyConverted => write!(f, "Already target codec in target container"),
            Self::BitrateBelowThreshold { bitrate, threshold } => {
                write!(f, "Bitrate {bitrate} kbps is below threshold {threshold} kbps")
            }
            Self::BitrateAboveThreshold { bitrate, threshold } => {
                write!(f, "Bitrate {bitrate} kbps is above threshold {threshold} kbps")
            }
            Self::DurationBelowThreshold { duration, threshold } => {
                write!(f, "Duration {duration:.1}s is below threshold {threshold:.1}s")
            }
            Self::DurationAboveThreshold { duration, threshold } => {
                write!(f, "Duration {duration:.1}s is above threshold {threshold:.1}s")
            }
            Self::ResolutionBelowLimit { width, height, limit } => {
                write!(f, "Resolution {width}x{height} is below minimum limit {limit}")
            }
            Self::OutputExists { path, .. } => {
                write!(f, "Output file already exists: \"{}\"", path.display())
            }
            Self::OutputConflict { path } => {
                write!(
                    f,
                    "Another file in this run has the same output: \"{}\"",
                    path.display()
                )
            }
            Self::FileMissing => write!(f, "File no longer exists"),
            Self::AnalysisFailed { error } => {
                write!(f, "Failed to analyze: {error}")
            }
        }
    }
}

impl ProcessResult {
    /// A successful conversion result with size statistics.
    pub(crate) const fn converted(
        original_size: u64,
        original_bitrate_kbps: u64,
        converted_size: u64,
        output_bitrate_kbps: u64,
    ) -> Self {
        Self::Converted {
            stats: ConversionStats::new(
                original_size,
                original_bitrate_kbps,
                converted_size,
                output_bitrate_kbps,
            ),
        }
    }
}

impl std::fmt::Display for ProcessingOutcome {
    /// Format the reason processing stopped. `Completed` formats as an empty string.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => Ok(()),
            Self::Aborted => f.write_str("Aborted by user"),
            Self::OutOfDiskSpace => f.write_str("Stopped: not enough free disk space"),
        }
    }
}

impl AnalysisResult {
    /// Create a skipped analysis result for a file that could not be analyzed.
    pub(crate) const fn analysis_failed(file: VideoFile, error: String) -> Self {
        Self::Skip {
            file,
            reason: SkipReason::AnalysisFailed { error },
        }
    }
}

/// Return a match score when a subtitle sidecar stem appears to belong to a video stem.
#[must_use]
pub fn movie_subtitle_match_score(video_stem: &str, subtitle_stem: &str) -> Option<usize> {
    movie_subtitle_match_score_for_tokens(
        &normalized_movie_tokens(video_stem),
        &normalized_movie_tokens(subtitle_stem),
    )
}

/// Return a match score for the normalized title tokens of a video stem and a subtitle stem.
///
/// The tokens come from `normalized_movie_tokens`,
/// so a caller that scores one stem against many others tokenizes each stem only once.
#[must_use]
pub fn movie_subtitle_match_score_for_tokens(video_tokens: &[String], subtitle_tokens: &[String]) -> Option<usize> {
    if video_tokens.is_empty() || subtitle_tokens.is_empty() {
        return None;
    }

    if video_tokens == subtitle_tokens {
        return Some(10_000 + video_tokens.len());
    }

    if contains_tokens(subtitle_tokens, video_tokens) {
        return Some(5_000 + video_tokens.len());
    }

    if subtitle_tokens.len() >= 2 && contains_tokens(video_tokens, subtitle_tokens) {
        return Some(2_000 + subtitle_tokens.len());
    }

    None
}

/// Match each subtitle sidecar to the one best scoring video in its own directory.
///
/// Returns one outcome per subtitle path, in order.
/// A subtitle without any matching video in its directory gets `SubtitleMatchProblem::NoMatchingVideo`,
/// and one with several equally good matches gets `SubtitleMatchProblem::Ambiguous`.
/// The videos are indexed by directory and tokenized once,
/// and each subtitle stem is tokenized once.
#[must_use]
pub fn match_subtitles_to_videos<'video, 'subtitle>(
    videos: &'video [VideoFile],
    subtitle_paths: impl IntoIterator<Item = &'subtitle Path>,
) -> Vec<Result<&'video VideoFile, SubtitleMatchProblem>> {
    let mut videos_by_directory: HashMap<Option<&Path>, Vec<TokenizedVideo<'video>>> = HashMap::new();
    for video_file in videos {
        videos_by_directory
            .entry(video_file.path.parent())
            .or_default()
            .push(TokenizedVideo {
                video_file,
                tokens: normalized_movie_tokens(&video_file.name),
            });
    }

    subtitle_paths
        .into_iter()
        .map(|subtitle_path| {
            let subtitle_tokens = normalized_movie_tokens(&cli_tools_common::path_to_file_stem_string(subtitle_path));
            let mut best: Option<ScoredVideo<'video>> = None;
            let mut best_count = 0;
            for video in videos_by_directory.get(&subtitle_path.parent()).into_iter().flatten() {
                let Some(score) = movie_subtitle_match_score_for_tokens(&video.tokens, &subtitle_tokens) else {
                    continue;
                };
                match &best {
                    Some(current) if score < current.score => {}
                    Some(current) if score == current.score => best_count += 1,
                    _ => {
                        best = Some(ScoredVideo {
                            score,
                            video_file: video.video_file,
                        });
                        best_count = 1;
                    }
                }
            }
            match best {
                None => Err(SubtitleMatchProblem::NoMatchingVideo),
                Some(_) if best_count > 1 => Err(SubtitleMatchProblem::Ambiguous),
                Some(best) => Ok(best.video_file),
            }
        })
        .collect()
}

/// Split a movie filename stem into lowercase alphanumeric tokens, dropping release metadata tokens.
pub(crate) fn normalized_movie_tokens(stem: &str) -> Vec<String> {
    stem.to_lowercase()
        .replace("h.264", "h264")
        .replace("h.265", "h265")
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .filter(|token| !is_ignored_movie_token(token))
        .map(ToOwned::to_owned)
        .collect()
}

/// Return whether `haystack` contains `needle` as a contiguous slice of tokens.
fn contains_tokens(haystack: &[String], needle: &[String]) -> bool {
    haystack.len() >= needle.len() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// Return whether a token is release or encoding metadata that should not affect subtitle matching.
fn is_ignored_movie_token(token: &str) -> bool {
    matches!(
        token,
        "3d" | "4k"
            | "480p"
            | "576p"
            | "720p"
            | "1080p"
            | "1440p"
            | "2160p"
            | "aac"
            | "atmos"
            | "av1"
            | "bluray"
            | "brrip"
            | "cc"
            | "dts"
            | "dv"
            | "eng"
            | "english"
            | "fin"
            | "finnish"
            | "forced"
            | "h264"
            | "h265"
            | "hdr"
            | "hevc"
            | "japanese"
            | "jpn"
            | "nor"
            | "norwegian"
            | "sdh"
            | "sub"
            | "subs"
            | "subtitle"
            | "subtitles"
            | "suomi"
            | "swe"
            | "swedish"
            | "truehd"
            | "uhd"
            | "web"
            | "webdl"
            | "webrip"
            | "x264"
            | "x265"
    )
}

#[cfg(test)]
mod video_file_tests {
    use super::*;

    fn output_path(file: &VideoFile, suffix: Codec) -> PathBuf {
        file.get_output_path_for_mode_and_bit_depth(suffix, false, false, 8)
    }

    fn output_path_for_mode(
        file: &VideoFile,
        suffix: Codec,
        movie_mode: bool,
        has_external_subtitles: bool,
    ) -> PathBuf {
        file.get_output_path_for_mode_and_bit_depth(suffix, movie_mode, has_external_subtitles, 8)
    }

    #[test]
    fn new_extracts_name_and_extension() {
        let file = VideoFile::new(Path::new("/path/to/video.mp4"), 1000);
        assert_eq!(file.name, "video");
        assert_eq!(file.extension, "mp4");
        assert_eq!(file.size_bytes, 1000);
    }

    #[test]
    fn new_handles_no_extension() {
        let file = VideoFile::new(Path::new("/path/to/video"), 0);
        assert_eq!(file.name, "video");
        assert_eq!(file.extension, "");
    }

    #[test]
    fn output_path_adds_x265_suffix() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let output = output_path(&file, Codec::X265);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mp4"));
    }

    #[test]
    fn output_path_preserves_existing_x265() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let output = output_path(&file, Codec::X265);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mp4"));
    }

    #[test]
    fn output_path_without_target_codec_label_removes_x265() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let output = file.get_output_path_without_stale_labels(true, false);
        assert_eq!(output, Some(PathBuf::from("/videos/movie.mkv")));
    }

    #[test]
    fn output_path_without_target_codec_label_removes_av1() {
        let file = VideoFile::new(Path::new("/videos/movie.av1.mkv"), 0);
        let output = file.get_output_path_without_stale_labels(true, false);
        assert_eq!(output, Some(PathBuf::from("/videos/movie.mkv")));
    }

    #[test]
    fn output_path_without_target_codec_label_collapses_separators() {
        let file = VideoFile::new(Path::new("/videos/movie..x265..1080p.mkv"), 0);
        let output = file.get_output_path_without_stale_labels(true, false);
        assert_eq!(output, Some(PathBuf::from("/videos/movie.1080p.mkv")));
    }

    #[test]
    fn output_path_without_target_codec_label_returns_none_without_label() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let output = file.get_output_path_without_stale_labels(true, false);
        assert_eq!(output, None);
    }

    #[test]
    fn output_path_without_10bit_label_removes_stale_label() {
        let file = VideoFile::new(Path::new("/videos/movie.10bit.mkv"), 0);
        let output = file.get_output_path_without_stale_labels(false, true);
        assert_eq!(output, Some(PathBuf::from("/videos/movie.mkv")));
    }

    #[test]
    fn output_path_without_stale_labels_removes_codec_and_10bit_labels() {
        let file = VideoFile::new(Path::new("/videos/movie.10bit.x265.mkv"), 0);
        let output = file.get_output_path_without_stale_labels(true, true);
        assert_eq!(output, Some(PathBuf::from("/videos/movie.mkv")));
    }

    #[test]
    fn output_path_for_10bit_adds_label_before_codec_suffix() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let output = file.get_output_path_for_mode_and_bit_depth(Codec::X265, true, false, 10);
        assert_eq!(output, PathBuf::from("/videos/movie.10bit.x265.mkv"));
    }

    #[test]
    fn output_path_for_10bit_does_not_duplicate_existing_label() {
        let file = VideoFile::new(Path::new("/videos/movie.10bit.mkv"), 0);
        let output = file.get_output_path_for_mode_and_bit_depth(Codec::X265, true, false, 10);
        assert_eq!(output, PathBuf::from("/videos/movie.10bit.x265.mkv"));
    }

    #[test]
    fn output_path_adds_av1_suffix() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let output = output_path(&file, Codec::Av1);
        assert_eq!(output, PathBuf::from("/videos/movie.av1.mp4"));
    }

    #[test]
    fn movie_mode_output_path_keeps_mkv_container() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let output = output_path_for_mode(&file, Codec::X265, true, false);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn movie_mode_output_path_preserves_existing_x265() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let output = output_path_for_mode(&file, Codec::X265, true, false);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn movie_mode_output_path_replaces_existing_x264() {
        let file = VideoFile::new(Path::new("/videos/Movie.Title.2024.1080p.x264.mkv"), 0);
        let output = output_path_for_mode(&file, Codec::X265, true, false);
        assert_eq!(output, PathBuf::from("/videos/Movie.Title.2024.1080p.x265.mkv"));
    }

    #[test]
    fn output_path_replaces_existing_x264() {
        let file = VideoFile::new(Path::new("/videos/movie.x264.mkv"), 0);
        let output = output_path(&file, Codec::X265);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mp4"));
    }

    #[test]
    fn movie_mode_output_path_keeps_mp4_for_mp4_input() {
        let file = VideoFile::new(Path::new("/videos/movie.mp4"), 0);
        let output = output_path_for_mode(&file, Codec::X265, true, false);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mp4"));
    }

    #[test]
    fn movie_mode_output_path_uses_mkv_for_external_subtitles() {
        let file = VideoFile::new(Path::new("/videos/movie.mp4"), 0);
        let output = output_path_for_mode(&file, Codec::X265, true, true);
        assert_eq!(output, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn output_path_preserves_existing_av1() {
        let file = VideoFile::new(Path::new("/videos/movie.av1.mkv"), 0);
        let output = output_path(&file, Codec::Av1);
        assert_eq!(output, PathBuf::from("/videos/movie.av1.mp4"));
    }

    #[test]
    fn display_shows_path() {
        let file = VideoFile::new(Path::new("/path/to/video.mp4"), 0);
        assert_eq!(format!("{file}"), "/path/to/video.mp4");
    }
}

#[cfg(test)]
mod subtitle_match_tests {
    use super::*;

    #[test]
    fn matches_subtitle_with_extra_language_token() {
        let score = movie_subtitle_match_score(
            "Last.Night.in.Soho.2021.1080p.x265",
            "Last.Night.in.Soho.2021.English.1080p.x265",
        );
        assert!(score.is_some());
    }

    #[test]
    fn matches_multiple_language_subtitles_to_same_movie() {
        let english =
            movie_subtitle_match_score("Dangerous.Liasons.1988.1080p.x264", "Dangerous.Liasons.1988.1080p.x264");
        let finnish = movie_subtitle_match_score(
            "Dangerous.Liasons.1988.1080p.x264",
            "Dangerous.Liasons.1988.Finnish.1080p.x264",
        );
        assert!(english.is_some());
        assert!(finnish.is_some());
    }

    #[test]
    fn rejects_unrelated_subtitle() {
        let score = movie_subtitle_match_score("Movie.Title.2024.1080p.x265", "Different.Movie.2024.English");
        assert!(score.is_none());
    }
}

#[cfg(test)]
mod video_info_tests {
    use super::*;

    fn sample_ffprobe_output() -> &'static str {
        "codec_name=h264\n\
         bit_rate=7345573\n\
         duration=120.5\n\
         size=110000000\n\
         width=1920\n\
         height=1080\n\
         r_frame_rate=30/1\n"
    }

    #[test]
    fn from_ffprobe_output_parses_correctly() {
        let info = VideoInfo::from_ffprobe_output(sample_ffprobe_output(), "", Path::new("test.mp4")).unwrap();
        assert_eq!(info.codec, "h264");
        assert_eq!(info.bitrate_kbps, 7345);
        assert!((info.duration - 120.5).abs() < 0.01);
        assert_eq!(info.size_bytes, 110_000_000);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert!((info.frames_per_second - 30.0).abs() < 0.01);
        assert_eq!(info.bit_depth, 8);
        assert!(info.warning.is_none());
    }

    #[test]
    fn from_ffprobe_output_reports_the_displayed_size_of_a_rotated_video() {
        for rotation_line in ["rotation=-90", "TAG:rotate=90", "rotation=270"] {
            let output = format!("{}\n{rotation_line}\n", sample_ffprobe_output());

            let info = VideoInfo::from_ffprobe_output(&output, "", Path::new("portrait.mp4")).unwrap();

            assert_eq!((info.width, info.height), (1080, 1920), "{rotation_line}");
        }
    }

    #[test]
    fn from_ffprobe_output_keeps_the_size_of_an_upside_down_video() {
        let output = format!("{}\nrotation=180\n", sample_ffprobe_output());

        let info = VideoInfo::from_ffprobe_output(&output, "", Path::new("upside down.mp4")).unwrap();

        assert_eq!((info.width, info.height), (1920, 1080));
    }

    #[test]
    fn from_ffprobe_output_captures_warning() {
        let info =
            VideoInfo::from_ffprobe_output(sample_ffprobe_output(), "some warning", Path::new("test.mp4")).unwrap();
        assert_eq!(info.warning, Some("some warning".to_string()));
    }

    #[test]
    fn from_ffprobe_output_fails_without_codec() {
        let output = "bit_rate=7345573\nduration=120.5\nwidth=1920\nheight=1080\nr_frame_rate=30/1\n";
        let result = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("codec"));
    }

    #[test]
    fn from_ffprobe_output_fails_without_bitrate() {
        let output = "codec_name=h264\nduration=120.5\nwidth=1920\nheight=1080\nr_frame_rate=30/1\n";
        let result = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("bitrate"));
    }

    #[test]
    fn from_ffprobe_output_fails_without_duration() {
        let output = "codec_name=h264\nbit_rate=7345573\nwidth=1920\nheight=1080\nr_frame_rate=30/1\n";
        let result = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("duration"));
    }

    #[test]
    fn from_ffprobe_output_parses_10bit_from_pixel_format() {
        let output = "codec_name=hevc\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      pix_fmt=yuv420p10le\n\
                      r_frame_rate=24000/1001\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mkv")).unwrap();
        assert_eq!(info.bit_depth, 10);
    }

    #[test]
    fn from_ffprobe_output_prefers_raw_sample_bit_depth() {
        let output = "codec_name=hevc\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      bits_per_raw_sample=10\n\
                      pix_fmt=yuv420p\n\
                      r_frame_rate=24000/1001\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mkv")).unwrap();
        assert_eq!(info.bit_depth, 10);
    }

    #[test]
    fn from_ffprobe_output_parses_fractional_framerate() {
        let output = "codec_name=h264\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=30000/1001\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4")).unwrap();
        assert!((info.frames_per_second - 29.97).abs() < 0.01);
    }

    #[test]
    fn from_ffprobe_output_rejects_zero_framerate() {
        let output = "codec_name=h264\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=0/1\n";
        let result = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("framerate"));
    }

    #[test]
    fn from_ffprobe_output_rejects_timebase_framerate() {
        let output = "codec_name=h264\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=90000/1\n";
        let result = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("framerate"));
    }

    #[test]
    fn from_ffprobe_output_falls_back_to_average_framerate_for_timebase() {
        let output = "codec_name=h264\n\
                      bit_rate=2380277\n\
                      duration=2618.119\n\
                      width=1280\n\
                      height=720\n\
                      r_frame_rate=16000/1\n\
                      avg_frame_rate=75113000/2618119\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4")).unwrap();
        assert!((info.frames_per_second - 28.69).abs() < 0.01);
    }

    #[test]
    fn from_ffprobe_output_prefers_r_framerate_over_average() {
        let output = "codec_name=h264\n\
                      bit_rate=2380277\n\
                      duration=120.5\n\
                      width=1280\n\
                      height=720\n\
                      avg_frame_rate=25/1\n\
                      r_frame_rate=30/1\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4")).unwrap();
        assert!((info.frames_per_second - 30.0).abs() < 0.01);
    }

    #[test]
    fn from_ffprobe_output_takes_first_video_metadata_when_later_stream_is_cover_art() {
        let output = "codec_name=hevc\n\
                      bit_rate=N/A\n\
                      BPS=55592880\n\
                      duration=7675.877\n\
                      size=53340514337\n\
                      width=3840\n\
                      height=1504\n\
                      pix_fmt=yuv420p10le\n\
                      r_frame_rate=24000/1001\n\
                      codec_name=mjpeg\n\
                      width=4050\n\
                      height=6000\n\
                      r_frame_rate=90000/1\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mkv")).unwrap();
        assert_eq!(info.codec, "hevc");
        assert_eq!(info.width, 3840);
        assert_eq!(info.height, 1504);
        assert_eq!(info.bit_depth, 10);
        assert!((info.frames_per_second - 23.98).abs() < 0.01);
    }

    #[test]
    fn from_ffprobe_output_takes_first_valid_framerate() {
        let output = "codec_name=h264\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=24/1\n\
                      r_frame_rate=0/1\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4")).unwrap();
        assert!((info.frames_per_second - 24.0).abs() < 0.01);
    }

    #[test]
    fn from_ffprobe_output_skips_bogus_takes_valid_framerate() {
        let output = "codec_name=h264\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=90000/1\n\
                      r_frame_rate=25/1\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("test.mp4")).unwrap();
        assert!((info.frames_per_second - 25.0).abs() < 0.01);
    }

    #[test]
    fn display_formats_correctly() {
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_073_741_824,
            duration: 3661.5,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let display = format!("{info}");
        assert!(display.contains("hevc"));
        assert!(display.contains("1.00 GB"));
        assert!(display.contains("8.00 Mbps @ 24 FPS"));
        assert!(display.contains("1920x1080"));
        assert!(display.contains("1h 01m 01s"));
    }
}

#[cfg(test)]
mod skip_reason_tests {
    use super::*;

    #[test]
    fn display_already_converted() {
        let reason = SkipReason::AlreadyConverted;
        assert_eq!(format!("{reason}"), "Already target codec in target container");
    }

    #[test]
    fn display_bitrate_below_threshold() {
        let reason = SkipReason::BitrateBelowThreshold {
            bitrate: 5000,
            threshold: 8000,
        };
        let display = format!("{reason}");
        assert!(display.contains("5000"));
        assert!(display.contains("8000"));
        assert!(display.contains("below"));
    }

    #[test]
    fn display_bitrate_above_threshold() {
        let reason = SkipReason::BitrateAboveThreshold {
            bitrate: 50000,
            threshold: 40000,
        };
        let display = format!("{reason}");
        assert!(display.contains("50000"));
        assert!(display.contains("40000"));
        assert!(display.contains("above"));
    }

    #[test]
    fn display_duration_below_threshold() {
        let reason = SkipReason::DurationBelowThreshold {
            duration: 30.0,
            threshold: 60.0,
        };
        let display = format!("{reason}");
        assert!(display.contains("30.0"));
        assert!(display.contains("60.0"));
    }

    #[test]
    fn display_duration_above_threshold() {
        let reason = SkipReason::DurationAboveThreshold {
            duration: 7200.0,
            threshold: 3600.0,
        };
        let display = format!("{reason}");
        assert!(display.contains("7200.0"));
        assert!(display.contains("3600.0"));
    }

    #[test]
    fn display_resolution_below_limit() {
        let reason = SkipReason::ResolutionBelowLimit {
            width: 854,
            height: 480,
            limit: 1000,
        };
        let display = format!("{reason}");
        assert!(display.contains("854"));
        assert!(display.contains("480"));
        assert!(display.contains("1000"));
        assert!(display.contains("below"));
    }

    #[test]
    fn display_output_exists() {
        let reason = SkipReason::OutputExists {
            path: PathBuf::from("/path/to/output.mp4"),
            source_duration: 120.0,
        };
        let display = format!("{reason}");
        assert!(display.contains("output.mp4"));
        assert!(display.contains("already exists"));
    }

    #[test]
    fn display_analysis_failed() {
        let reason = SkipReason::AnalysisFailed {
            error: "ffprobe failed".to_string(),
        };
        let display = format!("{reason}");
        assert!(display.contains("ffprobe failed"));
    }

    #[test]
    fn display_file_missing() {
        let reason = SkipReason::FileMissing;
        assert_eq!(format!("{reason}"), "File no longer exists");
    }
}

#[cfg(test)]
mod process_result_tests {
    use super::*;

    #[test]
    fn converted_creates_stats() {
        let result = ProcessResult::converted(1_000_000, 8000, 500_000, 4000);
        match result {
            ProcessResult::Converted { stats } => {
                let display = format!("{stats}");
                assert!(display.contains("8.00 Mbps"));
                assert!(display.contains("4.00 Mbps"));
            }
            _ => panic!("Expected Converted variant"),
        }
    }
}

#[cfg(test)]
mod analysis_filter_tests {
    use super::*;

    #[test]
    fn filter_debug_format() {
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(8000),
            max_bitrate: Some(50000),
            min_duration: Some(60.0),
            max_duration: Some(7200.0),
            min_resolution: Some(1000),
            overwrite: false,
        };
        let debug = format!("{filter:?}");
        assert!(debug.contains("8000"));
        assert!(debug.contains("50000"));
        assert!(debug.contains("60.0"));
        assert!(debug.contains("7200.0"));
        assert!(debug.contains("1000"));
    }
}

#[cfg(test)]
mod processable_file_creation_tests {
    use super::*;

    fn video_info(bit_depth: u8) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_000,
            duration: 60.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth,
            warning: None,
        }
    }

    #[test]
    fn for_mode_resolves_output_path_and_preserves_inputs() {
        let file = VideoFile::new(Path::new("movies/movie.mp4"), 1_000);
        let subtitle = SubtitleFile::new(Path::new("movies/movie.srt"), None);

        let processable = ProcessableFile::for_mode(file.clone(), video_info(10), vec![subtitle.clone()], true);

        assert_eq!(processable.file, file);
        assert_eq!(processable.info.bit_depth, 10);
        assert_eq!(processable.output_path, PathBuf::from("movies/movie.10bit.x265.mkv"));
        assert_eq!(processable.subtitle_files, vec![subtitle]);
    }
}

#[cfg(test)]
mod processable_file_sort_tests {
    use super::*;

    fn processable_file(
        name: &str,
        bitrate_kbps: u64,
        size_bytes: u64,
        duration: f64,
        width: u32,
        height: u32,
        frames_per_second: f64,
    ) -> ProcessableFile {
        let file = VideoFile::new(Path::new(name), size_bytes);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps,
            size_bytes,
            duration,
            width,
            height,
            frames_per_second,
            bit_depth: 8,
            warning: None,
        };
        ProcessableFile::new(file, info, PathBuf::from("output.mp4"), Vec::new())
    }

    fn names(files: &[ProcessableFile]) -> Vec<&str> {
        files.iter().map(|file| file.file.name.as_str()).collect()
    }

    #[test]
    fn bitrate_sort_orders_files_descending() {
        let mut files = vec![
            processable_file("medium.mkv", 5_000, 20, 20.0, 1280, 720, 24.0),
            processable_file("low.mkv", 1_000, 10, 10.0, 640, 480, 24.0),
            processable_file("high.mkv", 9_000, 30, 30.0, 1920, 1080, 24.0),
        ];

        files.sort_by_order(SortOrder::Bitrate);

        assert_eq!(names(&files), ["high", "medium", "low"]);
    }

    #[test]
    fn size_sorts_support_both_directions() {
        let mut files = vec![
            processable_file("medium.mkv", 1, 20, 1.0, 1, 1, 1.0),
            processable_file("low.mkv", 1, 10, 1.0, 1, 1, 1.0),
            processable_file("high.mkv", 1, 30, 1.0, 1, 1, 1.0),
        ];

        files.sort_by_order(SortOrder::SizeAsc);
        assert_eq!(names(&files), ["low", "medium", "high"]);

        files.sort_by_order(SortOrder::Size);
        assert_eq!(names(&files), ["high", "medium", "low"]);
    }

    #[test]
    fn duration_sorts_support_both_directions() {
        let mut files = vec![
            processable_file("medium.mkv", 1, 1, 20.0, 1, 1, 1.0),
            processable_file("low.mkv", 1, 1, 10.0, 1, 1, 1.0),
            processable_file("high.mkv", 1, 1, 30.0, 1, 1, 1.0),
        ];

        files.sort_by_order(SortOrder::DurationAsc);
        assert_eq!(names(&files), ["low", "medium", "high"]);

        files.sort_by_order(SortOrder::Duration);
        assert_eq!(names(&files), ["high", "medium", "low"]);
    }

    #[test]
    fn resolution_sorts_use_total_pixel_count_in_both_directions() {
        let mut files = vec![
            processable_file("medium.mkv", 1, 1, 1.0, 1280, 720, 1.0),
            processable_file("low.mkv", 1, 1, 1.0, 640, 480, 1.0),
            processable_file("high.mkv", 1, 1, 1.0, 720, 1920, 1.0),
        ];

        files.sort_by_order(SortOrder::ResolutionAsc);
        assert_eq!(names(&files), ["low", "medium", "high"]);

        files.sort_by_order(SortOrder::Resolution);
        assert_eq!(names(&files), ["high", "medium", "low"]);
    }

    #[test]
    fn impact_sort_uses_bitrate_framerate_and_duration() {
        let mut files = vec![
            processable_file("medium.mkv", 1_000, 1, 10.0, 1, 1, 10.0),
            processable_file("high.mkv", 2_000, 1, 20.0, 1, 1, 20.0),
            processable_file("low.mkv", 9_000, 1, 3.0, 1, 1, 30.0),
        ];

        files.sort_by_order(SortOrder::Impact);

        assert_eq!(names(&files), ["high", "medium", "low"]);
    }

    #[test]
    fn name_sort_orders_files_by_path() {
        let mut files = vec![
            processable_file("charlie.mkv", 1, 1, 1.0, 1, 1, 1.0),
            processable_file("alpha.mkv", 1, 1, 1.0, 1, 1, 1.0),
            processable_file("bravo.mkv", 1, 1, 1.0, 1, 1, 1.0),
        ];

        files.sort_by_order(SortOrder::Name);

        assert_eq!(names(&files), ["alpha", "bravo", "charlie"]);
    }
}

#[cfg(test)]
mod subtitle_file_helper_tests {
    use super::*;

    #[test]
    fn new_extracts_extension_and_retains_paired_path() {
        let paired_path = PathBuf::from("/videos/movie.sub");
        let subtitle = SubtitleFile::new(Path::new("/videos/movie.idx"), Some(paired_path.clone()));

        assert_eq!(subtitle.extension, "idx");
        assert_eq!(subtitle.paired_sub_path, Some(paired_path));
    }

    #[test]
    fn supported_extension_accepts_only_configured_lowercase_formats() {
        for extension in ["idx", "srt", "sub"] {
            assert!(SubtitleFile::is_supported_extension(extension));
        }
        for extension in ["ass", "IDX", ""] {
            assert!(!SubtitleFile::is_supported_extension(extension));
        }
    }

    #[test]
    fn paths_to_delete_includes_primary_and_paired_files() {
        let primary_path = PathBuf::from("/videos/movie.idx");
        let paired_path = PathBuf::from("/videos/movie.sub");
        let subtitle = SubtitleFile::new(&primary_path, Some(paired_path.clone()));

        assert_eq!(
            subtitle.paths_to_delete(),
            [primary_path.as_path(), paired_path.as_path()]
        );
    }

    #[test]
    fn paths_to_delete_contains_only_primary_for_unpaired_subtitle() {
        let primary_path = PathBuf::from("/videos/movie.srt");
        let subtitle = SubtitleFile::new(&primary_path, None);

        assert_eq!(subtitle.paths_to_delete(), [primary_path.as_path()]);
    }
}

#[cfg(test)]
mod video_file_metadata_tests {
    use super::*;

    #[test]
    fn new_with_metadata_reads_size_and_defaults_missing_file_to_zero() {
        let temp_directory = tempfile::TempDir::new().expect("Failed to create temporary directory");
        let existing_path = temp_directory.path().join("video.mkv");
        std::fs::write(&existing_path, [1, 2, 3, 4]).expect("Failed to create video file");

        let existing_file = VideoFile::new_with_metadata(&existing_path);
        let missing_file = VideoFile::new_with_metadata(&temp_directory.path().join("missing.mkv"));

        assert_eq!(existing_file.size_bytes, 4);
        assert_eq!(missing_file.size_bytes, 0);
    }
}

#[cfg(test)]
mod video_info_quality_tests {
    use super::*;

    fn video_info(width: u32, height: u32, bitrate_kbps: u64) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps,
            size_bytes: 1,
            duration: 1.0,
            width,
            height,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn quality_level_selects_expected_value_for_each_resolution_band() {
        let cases = [
            (3840, 2160, 35_000, 28),
            (3840, 2160, 27_000, 29),
            (3840, 2160, 19_000, 30),
            (3840, 2160, 13_000, 31),
            (3840, 2160, 12_000, 32),
            (1920, 1080, 21_000, 26),
            (1920, 1080, 17_000, 27),
            (1920, 1080, 13_000, 28),
            (1920, 1080, 7_000, 29),
            (1920, 1080, 6_000, 30),
            (1280, 720, 9_000, 29),
            (1280, 720, 7_000, 30),
            (1280, 720, 4_000, 31),
            (1280, 720, 3_000, 32),
        ];

        for (width, height, bitrate_kbps, expected_quality) in cases {
            let info = video_info(width, height, bitrate_kbps);
            assert_eq!(
                info.quality_level(),
                expected_quality,
                "Unexpected quality for {width}x{height} at {bitrate_kbps} kbps"
            );
        }
    }

    #[test]
    fn codec_and_bit_depth_helpers_distinguish_supported_values() {
        let mut info = video_info(1920, 1080, 8_000);
        assert!(!info.is_target_codec());
        assert!(!info.is_10_bit());
        assert_eq!(info.codec_suffix(), Codec::X265);

        info.codec = "h265".to_string();
        info.bit_depth = 10;
        assert!(info.is_target_codec());
        assert!(info.is_10_bit());
        assert_eq!(info.codec_suffix(), Codec::X265);

        info.codec = "av1".to_string();
        assert!(info.is_target_codec());
        assert_eq!(info.codec_suffix(), Codec::Av1);
    }

    #[test]
    fn pixel_format_bit_depth_recognizes_supported_formats() {
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("yuv420p12le"), Some(12));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("gbrp16le"), Some(16));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("rgb48le"), Some(16));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("rgba64be"), Some(16));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("yuv420p"), Some(8));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("nv12"), Some(8));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("yuv410p"), Some(8));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("nv16"), Some(8));
        assert_eq!(VideoInfo::bit_depth_from_pixel_format("unknown"), None);
    }

    #[test]
    fn parses_tag_bps_and_rejects_non_positive_or_non_finite_durations() {
        let output = "codec_name=hevc\n\
                      bit_rate=N/A\n\
                      TAG:BPS=8000000\n\
                      bit_rate=9500000\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=24/1\n";
        let info = VideoInfo::from_ffprobe_output(output, "", Path::new("movie.mkv")).expect("parse TAG:BPS");
        assert_eq!(info.bitrate_kbps, 8000);

        for bad_duration in ["-5.0", "0.0", "NaN", "inf"] {
            let bad = format!(
                "codec_name=h264\nbit_rate=5000000\nduration={bad_duration}\nwidth=1920\nheight=1080\nr_frame_rate=24/1\n"
            );
            assert!(
                VideoInfo::from_ffprobe_output(&bad, "", Path::new("movie.mkv")).is_err(),
                "duration={bad_duration} must be rejected"
            );
        }
    }
}

#[cfg(test)]
mod video_info_metadata_fallback_tests {
    use super::*;

    #[test]
    fn from_ffprobe_output_uses_file_metadata_when_size_is_absent() {
        let temp_directory = tempfile::TempDir::new().expect("Failed to create temporary directory");
        let video_path = temp_directory.path().join("video.mkv");
        std::fs::write(&video_path, [1, 2, 3, 4, 5]).expect("Failed to create video file");
        let output = "codec_name=h264\n\
                      bit_rate=7345573\n\
                      duration=120.5\n\
                      width=1920\n\
                      height=1080\n\
                      r_frame_rate=24/1\n";

        let info = VideoInfo::from_ffprobe_output(output, "", &video_path).expect("Expected valid video info");

        assert_eq!(info.size_bytes, 5);
    }
}

#[cfg(test)]
mod movie_subtitle_match_score_tests {
    use super::*;

    #[test]
    fn exact_normalized_match_receives_highest_score() {
        let score = movie_subtitle_match_score("Movie.Title.2024.1080p.x265", "movie-title-2024-English");

        assert_eq!(score, Some(10_003));
    }

    #[test]
    fn subtitle_with_additional_title_tokens_receives_containment_score() {
        let score = movie_subtitle_match_score("Alien.1979", "Alien.1979.Directors.Cut");

        assert_eq!(score, Some(5_002));
    }

    #[test]
    fn multi_token_subtitle_contained_in_video_receives_partial_score() {
        let score = movie_subtitle_match_score("Alien.Directors.Cut.1979", "Directors.Cut");

        assert_eq!(score, Some(2_002));
    }

    #[test]
    fn single_token_subtitle_does_not_partially_match_longer_video_name() {
        let score = movie_subtitle_match_score("Alien.Directors.Cut.1979", "Alien");

        assert_eq!(score, None);
    }

    #[test]
    fn stems_containing_only_ignored_tokens_do_not_match() {
        let score = movie_subtitle_match_score("1080p.x265", "English.x265");

        assert_eq!(score, None);
    }
}

#[cfg(test)]
mod test_movie_subtitle_token_scores {
    use super::*;

    /// Video and subtitle stem pairs from the scoring tests, covering every score tier and no match.
    const SCORING_CASES: [(&str, &str); 10] = [
        ("Movie.Title.2024.1080p.x265", "movie-title-2024-English"),
        ("Alien.1979", "Alien.1979.Directors.Cut"),
        ("Alien.Directors.Cut.1979", "Directors.Cut"),
        ("Alien.Directors.Cut.1979", "Alien"),
        ("1080p.x265", "English.x265"),
        (
            "Last.Night.in.Soho.2021.1080p.x265",
            "Last.Night.in.Soho.2021.English.1080p.x265",
        ),
        (
            "Dangerous.Liasons.1988.1080p.x264",
            "Dangerous.Liasons.1988.Finnish.1080p.x264",
        ),
        ("Movie.Title.2024.1080p.x265", "Different.Movie.2024.English"),
        ("Film.H.264.2020", "film.h264.2020"),
        ("", "Movie"),
    ];

    #[test]
    fn token_scores_agree_with_string_scores() {
        for (video_stem, subtitle_stem) in SCORING_CASES {
            let video_tokens = normalized_movie_tokens(video_stem);
            let subtitle_tokens = normalized_movie_tokens(subtitle_stem);

            assert_eq!(
                movie_subtitle_match_score_for_tokens(&video_tokens, &subtitle_tokens),
                movie_subtitle_match_score(video_stem, subtitle_stem),
                "{video_stem} against {subtitle_stem}"
            );
        }
    }

    #[test]
    fn token_scores_keep_the_score_tiers() {
        let tokens = |stem: &str| normalized_movie_tokens(stem);

        assert_eq!(
            movie_subtitle_match_score_for_tokens(&tokens("Alien.1979"), &tokens("Alien.1979.English")),
            Some(10_002)
        );
        assert_eq!(
            movie_subtitle_match_score_for_tokens(&tokens("Alien.1979"), &tokens("Alien.1979.Directors.Cut")),
            Some(5_002)
        );
        assert_eq!(
            movie_subtitle_match_score_for_tokens(&tokens("Alien.Directors.Cut.1979"), &tokens("Directors.Cut")),
            Some(2_002)
        );
        assert_eq!(movie_subtitle_match_score_for_tokens(&[], &tokens("Alien")), None);
    }
}

#[cfg(test)]
mod test_types_mutation_gaps {
    use super::*;

    fn info_with(width: u32, height: u32, bitrate_kbps: u64) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps,
            duration: 120.0,
            width,
            height,
            frames_per_second: 24.0,
            bit_depth: 8,
            size_bytes: 1_000_000,
            warning: None,
        }
    }

    #[test]
    fn quality_level_uses_strict_greater_than_at_every_bitrate_boundary() {
        // 4K tier boundaries: 34, 26, 18, 12 Mbps.
        assert_eq!(info_with(3840, 2160, 34_001).quality_level(), 28);
        assert_eq!(info_with(3840, 2160, 34_000).quality_level(), 29);
        assert_eq!(info_with(3840, 2160, 26_000).quality_level(), 30);
        assert_eq!(info_with(3840, 2160, 18_000).quality_level(), 31);
        assert_eq!(info_with(3840, 2160, 12_000).quality_level(), 32);

        // 1080p tier boundaries: 20, 16, 12, 6 Mbps.
        assert_eq!(info_with(1920, 1080, 20_001).quality_level(), 26);
        assert_eq!(info_with(1920, 1080, 20_000).quality_level(), 27);
        assert_eq!(info_with(1920, 1080, 16_000).quality_level(), 28);
        assert_eq!(info_with(1920, 1080, 12_000).quality_level(), 29);
        assert_eq!(info_with(1920, 1080, 6_000).quality_level(), 30);

        // 720p and below boundaries: 8, 6, 3 Mbps.
        assert_eq!(info_with(1280, 720, 8_001).quality_level(), 29);
        assert_eq!(info_with(1280, 720, 8_000).quality_level(), 30);
        assert_eq!(info_with(1280, 720, 6_000).quality_level(), 31);
        assert_eq!(info_with(1280, 720, 3_000).quality_level(), 32);
    }

    #[test]
    fn stale_labels_swedish_subtitle_resolution_sort_and_outcome_display() {
        let plain = VideoFile::new(Path::new("/media/movie.mp4"), 100);
        assert!(!plain.has_target_codec_label());
        assert_eq!(plain.name_without_stale_labels(true, false), None);
        assert_eq!(plain.name_without_stale_labels(false, true), None);

        let labeled = VideoFile::new(Path::new("/media/movie.10bit.x265.mp4"), 100);
        assert!(labeled.has_target_codec_label());
        assert_eq!(
            labeled.name_without_stale_labels(true, false).as_deref(),
            Some("movie.10bit")
        );
        assert_eq!(
            labeled.name_without_stale_labels(false, true).as_deref(),
            Some("movie.x265")
        );

        let swedish = SubtitleFile::new(Path::new("/media/movie.swe.srt"), None);
        assert_eq!(swedish.language(), Some("swe"));
        assert_eq!(
            SubtitleFile::new(Path::new("/media/movie.svenska.srt"), None).language(),
            Some("swe")
        );

        // Resolution sort compares width * height (not width + height or width / height).
        let tall = ProcessableFile::new(
            VideoFile::new(Path::new("/media/tall.mp4"), 100),
            info_with(1000, 1000, 5000),
            PathBuf::from("/media/tall.x265.mp4"),
            Vec::new(),
        );
        let wide_low_area = ProcessableFile::new(
            VideoFile::new(Path::new("/media/wide.mp4"), 100),
            info_with(2000, 100, 5000),
            PathBuf::from("/media/wide.x265.mp4"),
            Vec::new(),
        );
        let mut files = [wide_low_area, tall];
        files.sort_by_order(SortOrder::Resolution);
        assert_eq!(files[0].file.name, "tall");

        assert_eq!(ProcessingOutcome::Completed.to_string(), "");
        assert_ne!(ProcessingOutcome::Aborted.to_string(), "");
        assert_ne!(ProcessingOutcome::OutOfDiskSpace.to_string(), "");
    }
}
