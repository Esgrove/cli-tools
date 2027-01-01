//! Video classification rules for the conversion pipeline.
//!
//! Determines whether files should be skipped, renamed, remuxed, or converted,
//! and selects movie-mode streams.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;

use cli_tools_common::{NameFilter, TargetReservations};
use cli_tools_media::file_hash::fingerprint_file;

use crate::ffmpeg::{MovieStreamState, probe_movie_stream_state, probe_video_info};
use crate::options::ConvertOptions;
use crate::types::{
    AnalysisFilter, AnalysisResult, ProcessableFile, SkipReason, SubtitleFile, VideoFile, VideoInfo, VideoInfoCache,
};

/// Regex to match x265 codec identifier in filenames (case-insensitive, word boundary).
pub static RE_X265: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bx265\b").expect("Invalid x265 regex"));

/// Regex to match AV1 codec identifier in filenames (case-insensitive, word boundary).
pub static RE_AV1: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bav1\b").expect("Invalid av1 regex"));

/// Regex to match 10-bit labels in filenames.
pub static RE_10BIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b10[.\-_\s]*bit\b").expect("Invalid 10-bit regex"));

/// Regex to match source codec identifiers that should be replaced in output filenames.
pub static RE_SOURCE_CODEC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:x264|h\.?264)\b").expect("Invalid source codec regex"));

/// Context required to determine the next processing action for a video file.
///
/// Combines analysis filters, probed video metadata, movie-mode settings, and matched subtitle sidecars.
/// Classification uses this context to skip, rename, remux, or convert the file.
/// In movie mode, it also determines whether audio and subtitle streams need filtering.
pub struct ClassificationRequest<'a> {
    filter: &'a AnalysisFilter,
    info: &'a VideoInfo,
    movie_mode: bool,
    subtitle_files: Vec<SubtitleFile>,
    movie_stream_state: Option<MovieStreamState>,
}

impl<'a> ClassificationRequest<'a> {
    /// Create a classification request using the selected mode.
    pub(crate) const fn new(
        filter: &'a AnalysisFilter,
        info: &'a VideoInfo,
        movie_mode: bool,
        subtitle_files: Vec<SubtitleFile>,
    ) -> Self {
        Self {
            filter,
            info,
            movie_mode,
            subtitle_files,
            movie_stream_state: None,
        }
    }

    /// Classify one video file using this request.
    pub(crate) fn classify(self, file: VideoFile) -> AnalysisResult {
        let is_target_codec = self.info.is_target_codec();
        let target_stream_state = match self.target_codec_movie_stream_state(&file, is_target_codec) {
            Ok(state) => state,
            Err(error) => return AnalysisResult::analysis_failed(file, error.to_string()),
        };

        if let Some(result) = self.stale_label_result(&file, is_target_codec) {
            return result;
        }
        if let Some(output_path) = self.movie_stream_output_path(&file, is_target_codec, target_stream_state) {
            return self.process_movie_streams_result(file, output_path);
        }
        if let Some(result) = self.already_converted_result(&file, is_target_codec, target_stream_state) {
            return result;
        }
        if !is_target_codec && let Some(reason) = self.conversion_skip_reason() {
            return AnalysisResult::Skip { file, reason };
        }

        let has_retained_subtitles = if is_target_codec {
            target_stream_state.has_retained_subtitles
        } else {
            match self.conversion_has_retained_subtitles(&file) {
                Ok(retained) => retained,
                Err(error) => return AnalysisResult::analysis_failed(file, error.to_string()),
            }
        };

        self.processing_result(file, is_target_codec, has_retained_subtitles)
    }

    /// Resolve movie-mode stream state for target-codec files.
    fn target_codec_movie_stream_state(&self, file: &VideoFile, is_target_codec: bool) -> Result<MovieStreamState> {
        if !self.movie_mode || !is_target_codec {
            return Ok(MovieStreamState::default());
        }
        self.movie_stream_state
            .map_or_else(|| probe_movie_stream_state(&file.path), Ok)
    }

    /// Resolve whether a non-MKV, non-MP4 conversion input has retained embedded subtitles in movie mode.
    fn conversion_has_retained_subtitles(&self, file: &VideoFile) -> Result<bool> {
        if !self.movie_mode || !self.subtitle_files.is_empty() || !file.needs_mkv_for_embedded_subtitles(true) {
            return Ok(false);
        }
        Ok(self
            .movie_stream_state
            .map_or_else(|| probe_movie_stream_state(&file.path), Ok)?
            .has_retained_subtitles)
    }

    /// Return a rename result when stale codec or bit-depth labels are present.
    ///
    /// Stale-label renames never overwrite an existing file, even when `overwrite` is enabled,
    /// and report `OutputConflict` so duplicate deletion never treats a label collision as a converted duplicate.
    fn stale_label_result(&self, file: &VideoFile, is_target_codec: bool) -> Option<AnalysisResult> {
        let remove_target_codec_label = !is_target_codec && file.has_target_codec_label();
        let remove_10bit_label = !self.info.is_10_bit() && file.has_10bit_label();
        let output_path = file.get_output_path_without_stale_labels(remove_target_codec_label, remove_10bit_label)?;
        if std::fs::symlink_metadata(&output_path).is_ok()
            && !cli_tools_common::paths_refer_to_same_entry(&output_path, &file.path)
        {
            return Some(AnalysisResult::Skip {
                file: file.clone(),
                reason: SkipReason::OutputConflict { path: output_path },
            });
        }
        Some(AnalysisResult::NeedsRename(ProcessableFile::new(
            file.clone(),
            self.info.clone(),
            output_path,
            Vec::new(),
        )))
    }

    /// Resolve the movie-stream output path when stream processing is required.
    fn movie_stream_output_path(
        &self,
        file: &VideoFile,
        is_target_codec: bool,
        stream_state: MovieStreamState,
    ) -> Option<PathBuf> {
        let has_external_subtitles = !self.subtitle_files.is_empty();
        if !self.movie_mode || !is_target_codec || (!has_external_subtitles && !stream_state.processing_required) {
            return None;
        }
        let has_mkv_subtitles =
            has_external_subtitles || file.needs_mkv_for_embedded_subtitles(stream_state.has_retained_subtitles);
        Some(file.get_output_path_for_mode_and_bit_depth(
            self.info.codec_suffix(),
            true,
            has_mkv_subtitles,
            self.info.bit_depth,
        ))
    }

    /// Build the result for a required movie-stream processing pass.
    fn process_movie_streams_result(self, file: VideoFile, output_path: PathBuf) -> AnalysisResult {
        if self.output_exists(&file, &output_path) {
            return self.output_exists_result(file, output_path);
        }
        AnalysisResult::NeedsSubtitleMux(
            ProcessableFile::new(file, self.info.clone(), output_path, self.subtitle_files)
                .with_movie_mode(self.movie_mode),
        )
    }

    /// Return the target-container result when the file is already in a target codec.
    fn already_converted_result(
        &self,
        file: &VideoFile,
        is_target_codec: bool,
        stream_state: MovieStreamState,
    ) -> Option<AnalysisResult> {
        let suffix = self.info.codec_suffix();
        let has_mkv_subtitles = file.needs_mkv_for_embedded_subtitles(stream_state.has_retained_subtitles);
        let target_extension = file.target_extension(self.movie_mode, has_mkv_subtitles);
        if !is_target_codec || file.extension != target_extension {
            return None;
        }
        if !suffix.regex().is_match(&file.name) || (self.info.is_10_bit() && !file.has_10bit_label()) {
            let output_path = file.get_output_path_for_mode_and_bit_depth(
                suffix,
                self.movie_mode,
                has_mkv_subtitles,
                self.info.bit_depth,
            );
            return Some(self.rename_result(file.clone(), output_path));
        }
        Some(AnalysisResult::Skip {
            file: file.clone(),
            reason: SkipReason::AlreadyConverted,
        })
    }

    /// Return the first conversion filter that rejects the file.
    fn conversion_skip_reason(&self) -> Option<SkipReason> {
        let info = self.info;
        let filter = self.filter;
        let min_bitrate = filter
            .min_bitrate
            .threshold(info.width, info.height, info.frames_per_second);
        if info.bitrate_kbps < min_bitrate {
            return Some(SkipReason::BitrateBelowThreshold {
                bitrate: info.bitrate_kbps,
                threshold: min_bitrate,
            });
        }
        if let Some(threshold) = filter.max_bitrate
            && info.bitrate_kbps > threshold
        {
            return Some(SkipReason::BitrateAboveThreshold {
                bitrate: info.bitrate_kbps,
                threshold,
            });
        }
        if let Some(threshold) = filter.min_duration
            && info.duration < threshold
        {
            return Some(SkipReason::DurationBelowThreshold {
                duration: info.duration,
                threshold,
            });
        }
        if let Some(threshold) = filter.max_duration
            && info.duration > threshold
        {
            return Some(SkipReason::DurationAboveThreshold {
                duration: info.duration,
                threshold,
            });
        }
        if let Some(limit) = filter.min_resolution
            && crate::bitrate_limit::equivalent_height(info.width, info.height) < u64::from(limit)
        {
            return Some(SkipReason::ResolutionBelowLimit {
                width: info.width,
                height: info.height,
                limit,
            });
        }
        None
    }

    /// Build the final conversion or remux result.
    fn processing_result(self, file: VideoFile, is_target_codec: bool, has_retained_subtitles: bool) -> AnalysisResult {
        let has_mkv_subtitles =
            !self.subtitle_files.is_empty() || file.needs_mkv_for_embedded_subtitles(has_retained_subtitles);
        let output_path = file.get_output_path_for_mode_and_bit_depth(
            self.info.codec_suffix(),
            self.movie_mode,
            has_mkv_subtitles,
            self.info.bit_depth,
        );
        if cli_tools_common::paths_refer_to_same_file(&output_path, &file.path) {
            return AnalysisResult::analysis_failed(
                file,
                "Output path resolves to the input file, refusing in-place conversion/remux".to_string(),
            );
        }
        if self.output_exists(&file, &output_path) {
            return self.output_exists_result(file, output_path);
        }

        let processable = ProcessableFile::new(file, self.info.clone(), output_path, self.subtitle_files)
            .with_movie_mode(self.movie_mode);
        if is_target_codec {
            AnalysisResult::NeedsRemux(processable)
        } else {
            AnalysisResult::NeedsConversion(processable)
        }
    }

    /// Build a rename or output-exists result.
    fn rename_result(&self, file: VideoFile, output_path: PathBuf) -> AnalysisResult {
        if self.output_exists(&file, &output_path) {
            self.output_exists_result(file, output_path)
        } else {
            AnalysisResult::NeedsRename(ProcessableFile::new(file, self.info.clone(), output_path, Vec::new()))
        }
    }

    /// Return whether an output path blocks processing.
    fn output_exists(&self, file: &VideoFile, output_path: &Path) -> bool {
        output_path.exists()
            && !cli_tools_common::paths_refer_to_same_file(output_path, &file.path)
            && !self.filter.overwrite
    }

    /// Build an output-exists result.
    const fn output_exists_result(&self, file: VideoFile, output_path: PathBuf) -> AnalysisResult {
        AnalysisResult::Skip {
            file,
            reason: SkipReason::OutputExists {
                path: output_path,
                source_duration: self.info.duration,
            },
        }
    }
}

/// Skip results whose output path targets another batch input or an output already claimed in the same run.
///
/// Results are ordered by input path first, so the same file wins on every run.
/// Outputs differing only by case also collide, since they are the same file on case-insensitive file systems.
/// An in-place movie mux whose output path is its own input path is permitted unless another batch item shares it.
#[must_use]
pub fn resolve_output_collisions(mut results: Vec<AnalysisResult>) -> Vec<AnalysisResult> {
    results.sort_by(|left, right| input_path(left).cmp(input_path(right)));
    let mut unique_inputs = TargetReservations::new();
    let mut duplicate_inputs = TargetReservations::new();
    for result in &results {
        let path = input_path(result);
        if !unique_inputs.reserve(path) {
            duplicate_inputs.reserve(path);
        }
    }
    let mut reservations = TargetReservations::new();
    results
        .into_iter()
        .map(
            |result| match processable(&result).map(|file| (file.file.path.clone(), file.output_path.clone())) {
                Some((source_path, output_path))
                    if targets_other_batch_input(&source_path, &output_path, &unique_inputs, &duplicate_inputs)
                        || !reservations.reserve(&output_path) =>
                {
                    into_output_conflict(result, output_path)
                }
                _ => result,
            },
        )
        .collect()
}

/// Check whether a file loaded from the database can safely write its output.
///
/// Returns the reason to skip it when the output is the input file,
/// when the output already exists and overwriting is off,
/// or when another file in the same run already claims the output.
pub fn database_output_conflict(
    processable: &ProcessableFile,
    overwrite: bool,
    reservations: &mut TargetReservations,
) -> Option<SkipReason> {
    database_output_conflict_with_mode(processable, overwrite, false, reservations)
}

/// Check whether a pending database file can safely write its output, optionally allowing in-place replacement.
///
/// Movie-mode subtitle muxing writes through a temporary file before replacing the input in place,
/// so `allow_in_place` permits `output_path` resolving to the input file.
pub(crate) fn database_output_conflict_with_mode(
    processable: &ProcessableFile,
    overwrite: bool,
    allow_in_place: bool,
    reservations: &mut TargetReservations,
) -> Option<SkipReason> {
    let output_path = &processable.output_path;
    let same_file = cli_tools_common::paths_refer_to_same_file(output_path, &processable.file.path);
    if same_file && !allow_in_place {
        return Some(SkipReason::AnalysisFailed {
            error: "Output path resolves to the input file, refusing in-place conversion/remux".to_string(),
        });
    }
    if !same_file && !overwrite && output_path.exists() {
        return Some(SkipReason::OutputExists {
            path: output_path.clone(),
            source_duration: processable.info.duration,
        });
    }
    if !reservations.reserve(output_path) {
        return Some(SkipReason::OutputConflict {
            path: output_path.clone(),
        });
    }
    None
}

/// Return whether a video file should be included for analysis.
#[must_use]
pub fn should_include_file(options: &ConvertOptions, file: &VideoFile) -> bool {
    let name_filter = NameFilter::new(&options.include, &options.exclude).ok();
    should_include_file_with_filter(options, name_filter.as_ref(), file)
}

/// Return whether `path` has one of the extensions in `options.extensions`.
///
/// This is the extension check of `should_include_file`,
/// which lets discovery skip other files before reading their metadata.
pub(crate) fn has_included_extension(options: &ConvertOptions, path: &Path) -> bool {
    let extension = cli_tools_common::path_to_file_extension_string(path);
    options.extensions.iter().any(|included| included == &extension)
}

/// Return whether a video file should be included for analysis, with a prebuilt name filter.
///
/// `name_filter` is the `NameFilter` of `options.include` and `options.exclude`,
/// or `None` when those patterns do not compile.
/// The patterns then match as case-sensitive substrings of the file stem.
pub(crate) fn should_include_file_with_filter(
    options: &ConvertOptions,
    name_filter: Option<&NameFilter>,
    file: &VideoFile,
) -> bool {
    // In normal mode, skip files already marked with a target codec suffix.
    // Movie mode still analyzes them because loose subtitle sidecars may need muxing.
    if !options.movie_mode
        && (RE_X265.is_match(&file.name) || RE_AV1.is_match(&file.name))
        && file.extension == file.target_extension(false, false)
    {
        return false;
    }

    if !options.extensions.iter().any(|extension| extension == &file.extension) {
        return false;
    }

    if let Some(filter) = name_filter {
        let filename = cli_tools_common::path_to_filename_string(&file.path);
        return filter.matches_name(&filename);
    }

    if options.exclude.iter().any(|pattern| file.name.contains(pattern)) {
        return false;
    }

    options.include.is_empty() || options.include.iter().any(|pattern| file.name.contains(pattern))
}

/// Run ffprobe on a file and classify the result.
///
/// Returns a `VideoInfoCache` containing the analysis result, the file path,
/// and the `VideoInfo` to write back to the scan cache (`None` only when ffprobe failed).
#[must_use]
pub fn probe_and_classify(
    file: VideoFile,
    subtitle_files: Vec<SubtitleFile>,
    filter: &AnalysisFilter,
    movie_mode: bool,
) -> VideoInfoCache {
    let path = file.path.clone();
    if !path.exists() {
        return VideoInfoCache {
            result: AnalysisResult::Skip {
                file,
                reason: SkipReason::FileMissing,
            },
            path,
            info: None,
            fingerprint: None,
        };
    }
    let fingerprint = fingerprint_file(&file.path).ok();
    match probe_video_info(&file.path) {
        Ok(info) => {
            let result = ClassificationRequest::new(filter, &info, movie_mode, subtitle_files).classify(file);
            VideoInfoCache {
                result,
                path,
                info: Some(info),
                fingerprint,
            }
        }
        Err(error) => VideoInfoCache {
            result: AnalysisResult::Skip {
                file,
                reason: SkipReason::AnalysisFailed {
                    error: error.to_string(),
                },
            },
            path,
            info: None,
            fingerprint,
        },
    }
}

/// Input file path of an analysis result.
fn input_path(result: &AnalysisResult) -> &Path {
    match result {
        AnalysisResult::NeedsConversion(processable)
        | AnalysisResult::NeedsRemux(processable)
        | AnalysisResult::NeedsRename(processable)
        | AnalysisResult::NeedsSubtitleMux(processable) => &processable.file.path,
        AnalysisResult::Skip { file, .. } => &file.path,
    }
}

/// The file to process for a result that writes an output, or `None` for a skipped file.
const fn processable(result: &AnalysisResult) -> Option<&ProcessableFile> {
    match result {
        AnalysisResult::NeedsConversion(processable)
        | AnalysisResult::NeedsRemux(processable)
        | AnalysisResult::NeedsRename(processable)
        | AnalysisResult::NeedsSubtitleMux(processable) => Some(processable),
        AnalysisResult::Skip { .. } => None,
    }
}

/// Return whether `output_path` collides with the input path of a different item in the batch.
fn targets_other_batch_input(
    source_path: &Path,
    output_path: &Path,
    unique_inputs: &TargetReservations,
    duplicate_inputs: &TargetReservations,
) -> bool {
    if !unique_inputs.contains(output_path) {
        return false;
    }
    if duplicate_inputs.contains(output_path) {
        return true;
    }
    let mut own = TargetReservations::new();
    own.reserve(source_path);
    !own.contains(output_path)
}

/// Turn a result into a skip caused by an output path conflict.
fn into_output_conflict(result: AnalysisResult, path: PathBuf) -> AnalysisResult {
    match result {
        AnalysisResult::NeedsConversion(processable)
        | AnalysisResult::NeedsRemux(processable)
        | AnalysisResult::NeedsRename(processable)
        | AnalysisResult::NeedsSubtitleMux(processable) => AnalysisResult::Skip {
            file: processable.file,
            reason: SkipReason::OutputConflict { path },
        },
        skip @ AnalysisResult::Skip { .. } => skip,
    }
}

#[cfg(test)]
mod classification_test_helpers {
    use super::*;

    pub(super) fn classify_video_file(file: VideoFile, filter: &AnalysisFilter, info: &VideoInfo) -> AnalysisResult {
        ClassificationRequest {
            filter,
            info,
            movie_mode: false,
            subtitle_files: Vec::new(),
            movie_stream_state: Some(MovieStreamState::default()),
        }
        .classify(file)
    }

    pub(super) fn classify_movie_file(
        file: VideoFile,
        filter: &AnalysisFilter,
        info: &VideoInfo,
        subtitle_files: Vec<SubtitleFile>,
    ) -> AnalysisResult {
        classify_movie_file_with_stream_state(file, filter, info, subtitle_files, false)
    }

    pub(super) fn classify_movie_file_with_stream_state(
        file: VideoFile,
        filter: &AnalysisFilter,
        info: &VideoInfo,
        subtitle_files: Vec<SubtitleFile>,
        movie_stream_processing_required: bool,
    ) -> AnalysisResult {
        ClassificationRequest {
            filter,
            info,
            movie_mode: true,
            subtitle_files,
            movie_stream_state: Some(MovieStreamState {
                processing_required: movie_stream_processing_required,
                has_retained_subtitles: false,
            }),
        }
        .classify(file)
    }
}

#[cfg(test)]
mod test_classify_already_converted {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, VideoFile, VideoInfo};

    fn default_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    fn hevc_info() -> VideoInfo {
        VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn hevc_mp4_with_x265_suffix_is_already_converted() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mp4"), 0);
        let info = hevc_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::AlreadyConverted,
                    ..
                }
            ),
            "Expected AlreadyConverted skip, got: {result:?}"
        );
    }

    #[test]
    fn hevc_mp4_with_x265_suffix_uppercase_is_already_converted() {
        let file = VideoFile::new(Path::new("/videos/movie.X265.mp4"), 0);
        let info = hevc_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::AlreadyConverted,
                    ..
                }
            ),
            "Expected AlreadyConverted skip, got: {result:?}"
        );
    }

    #[test]
    fn av1_mp4_with_av1_suffix_is_already_converted() {
        let file = VideoFile::new(Path::new("/videos/movie.av1.mp4"), 0);
        let info = VideoInfo {
            codec: "av1".to_string(),
            bitrate_kbps: 3000,
            size_bytes: 300_000_000,
            duration: 1800.0,
            width: 3840,
            height: 2160,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::AlreadyConverted,
                    ..
                }
            ),
            "Expected AlreadyConverted skip, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_needs_rename {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, VideoFile, VideoInfo};

    fn default_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    #[test]
    fn hevc_mp4_without_suffix_needs_rename() {
        let file = VideoFile::new(Path::new("/videos/movie.mp4"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRename(..)),
            "Expected NeedsRename, got: {result:?}"
        );
    }

    #[test]
    fn av1_mp4_without_suffix_needs_rename() {
        let file = VideoFile::new(Path::new("/videos/movie.mp4"), 0);
        let info = VideoInfo {
            codec: "av1".to_string(),
            bitrate_kbps: 3000,
            size_bytes: 300_000_000,
            duration: 1800.0,
            width: 3840,
            height: 2160,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRename(..)),
            "Expected NeedsRename, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_needs_conversion {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, VideoFile, VideoInfo};

    fn default_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    fn h264_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn h264_mkv_needs_conversion() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = h264_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion, got: {result:?}"
        );
    }

    #[test]
    fn h264_mkv_movie_mode_converts_to_mkv() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = h264_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsConversion(processable) = result else {
            panic!("Expected NeedsConversion");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn h264_file_already_named_x265_renames_to_remove_stale_label() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let info = h264_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsRename(processable) = result else {
            panic!("Expected NeedsRename");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.mkv"));
    }

    #[test]
    fn h264_8bit_file_named_10bit_renames_to_remove_stale_label() {
        let file = VideoFile::new(Path::new("/videos/movie.10bit.mkv"), 0);
        let info = h264_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsRename(processable) = result else {
            panic!("Expected NeedsRename");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.mkv"));
    }

    #[test]
    fn h264_10bit_file_converts_to_output_with_10bit_label() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let mut info = h264_info();
        info.bit_depth = 10;
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsConversion(processable) = result else {
            panic!("Expected NeedsConversion");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.10bit.x265.mkv"));
    }

    #[test]
    fn h264_mp4_needs_conversion() {
        let file = VideoFile::new(Path::new("/videos/movie.mp4"), 0);
        let info = h264_info();
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion, got: {result:?}"
        );
    }

    #[test]
    fn mpeg4_avi_needs_conversion() {
        let file = VideoFile::new(Path::new("/videos/movie.avi"), 0);
        let info = VideoInfo {
            codec: "mpeg4".to_string(),
            bitrate_kbps: 15000,
            size_bytes: 2_000_000_000,
            duration: 7200.0,
            width: 1280,
            height: 720,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_needs_remux {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, VideoFile, VideoInfo};

    fn default_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    #[test]
    fn hevc_mkv_needs_remux() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRemux(..)),
            "Expected NeedsRemux, got: {result:?}"
        );
    }

    #[test]
    fn av1_mkv_needs_remux() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "av1".to_string(),
            bitrate_kbps: 3000,
            size_bytes: 300_000_000,
            duration: 1800.0,
            width: 3840,
            height: 2160,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRemux(..)),
            "Expected NeedsRemux, got: {result:?}"
        );
    }

    #[test]
    fn hevc_mkv_movie_mode_with_suffix_is_already_converted() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::AlreadyConverted,
                    ..
                }
            ),
            "Expected AlreadyConverted skip, got: {result:?}"
        );
    }

    #[test]
    fn hevc_mkv_movie_mode_with_disallowed_streams_processes_movie_streams() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result =
            classification_test_helpers::classify_movie_file_with_stream_state(file, &filter, &info, Vec::new(), true);

        let AnalysisResult::NeedsSubtitleMux(processable) = result else {
            panic!("Expected NeedsSubtitleMux");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn hevc_10bit_mkv_movie_mode_without_10bit_label_needs_rename() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 10,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsRename(processable) = result else {
            panic!("Expected NeedsRename");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.10bit.x265.mkv"));
    }

    #[test]
    fn hevc_8bit_mkv_movie_mode_with_10bit_label_needs_rename() {
        let file = VideoFile::new(Path::new("/videos/movie.10bit.x265.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsRename(processable) = result else {
            panic!("Expected NeedsRename");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn hevc_mkv_movie_mode_without_suffix_needs_rename() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, Vec::new());

        let AnalysisResult::NeedsRename(processable) = result else {
            panic!("Expected NeedsRename");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.x265.mkv"));
    }

    #[test]
    fn hevc_mkv_movie_mode_with_external_subtitle_needs_subtitle_mux() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();
        let subtitles = vec![SubtitleFile::new(Path::new("/videos/movie.English.x265.srt"), None)];

        let result = classification_test_helpers::classify_movie_file(file, &filter, &info, subtitles);

        let AnalysisResult::NeedsSubtitleMux(processable) = result else {
            panic!("Expected NeedsSubtitleMux");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.x265.mkv"));
        assert_eq!(processable.subtitle_files.len(), 1);
    }

    #[test]
    fn hevc_avi_needs_remux() {
        let file = VideoFile::new(Path::new("/videos/movie.avi"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 800_000_000,
            duration: 5400.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = default_filter();

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRemux(..)),
            "Expected NeedsRemux, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_bitrate_filtering {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, SkipReason, VideoFile, VideoInfo};

    fn h264_info_with_bitrate(bitrate_kbps: u64) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn below_min_bitrate_is_skipped() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = h264_info_with_bitrate(5000);
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(8000),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::BitrateBelowThreshold {
                        bitrate: 5000,
                        threshold: 8000
                    },
                    ..
                }
            ),
            "Expected BitrateBelowThreshold skip, got: {result:?}"
        );
    }

    #[test]
    fn above_max_bitrate_is_skipped() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = h264_info_with_bitrate(60000);
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: Some(50000),
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::BitrateAboveThreshold {
                        bitrate: 60000,
                        threshold: 50000
                    },
                    ..
                }
            ),
            "Expected BitrateAboveThreshold skip, got: {result:?}"
        );
    }

    #[test]
    fn bitrate_at_min_threshold_is_not_skipped() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = h264_info_with_bitrate(8000);
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(8000),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion at exact min threshold, got: {result:?}"
        );
    }

    #[test]
    fn bitrate_at_max_threshold_is_not_skipped() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = h264_info_with_bitrate(50000);
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: Some(50000),
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion at exact max threshold, got: {result:?}"
        );
    }

    #[test]
    fn bitrate_filter_does_not_apply_to_remux() {
        // hevc in mkv needs remux. Bitrate limits should not block it
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 500,
            size_bytes: 100_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(8000),
            max_bitrate: Some(50000),
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRemux(..)),
            "Expected NeedsRemux (bitrate filter should not apply to remux), got: {result:?}"
        );
    }

    #[test]
    fn tiered_limit_converts_720p_file_below_1080p_limit() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            width: 1280,
            height: 720,
            ..h264_info_with_bitrate(5000)
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::default(),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion for 720p above its tier limit, got: {result:?}"
        );
    }

    #[test]
    fn tiered_limit_skips_high_frame_rate_1080p_file() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            frames_per_second: 59.94,
            ..h264_info_with_bitrate(10000)
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::default(),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::BitrateBelowThreshold {
                        bitrate: 10000,
                        threshold: 12000
                    },
                    ..
                }
            ),
            "Expected BitrateBelowThreshold with high framerate tier limit, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_duration_filtering {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, SkipReason, VideoFile, VideoInfo};

    fn h264_info_with_duration(duration: f64) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1_000_000_000,
            duration,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn below_min_duration_is_skipped() {
        let file = VideoFile::new(Path::new("/videos/clip.mkv"), 0);
        let info = h264_info_with_duration(30.0);
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: Some(60.0),
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::DurationBelowThreshold { .. },
                    ..
                }
            ),
            "Expected DurationBelowThreshold skip, got: {result:?}"
        );
    }

    #[test]
    fn above_max_duration_is_skipped() {
        let file = VideoFile::new(Path::new("/videos/long.mkv"), 0);
        let info = h264_info_with_duration(14400.0);
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: Some(7200.0),
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::DurationAboveThreshold { .. },
                    ..
                }
            ),
            "Expected DurationAboveThreshold skip, got: {result:?}"
        );
    }

    #[test]
    fn duration_filter_does_not_apply_to_remux() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 10.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: Some(60.0),
            max_duration: Some(7200.0),
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRemux(..)),
            "Expected NeedsRemux (duration filter should not apply to remux), got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_resolution_filtering {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, SkipReason, VideoFile, VideoInfo};

    #[test]
    fn below_min_resolution_is_skipped() {
        let file = VideoFile::new(Path::new("/videos/low_res.mkv"), 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 640,
            height: 480,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: Some(720),
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::ResolutionBelowLimit {
                        width: 640,
                        height: 480,
                        limit: 720
                    },
                    ..
                }
            ),
            "Expected ResolutionBelowLimit skip, got: {result:?}"
        );
    }

    #[test]
    fn at_min_resolution_is_not_skipped() {
        let file = VideoFile::new(Path::new("/videos/hd.mkv"), 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1280,
            height: 720,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: Some(720),
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion at exact min resolution, got: {result:?}"
        );
    }

    #[test]
    fn vertical_video_uses_smaller_dimension() {
        // 1080x720 vertical. Smaller dimension is 720 which is below 1080 min
        let file = VideoFile::new(Path::new("/videos/vertical.mkv"), 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 720,
            height: 1280,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: Some(1080),
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::ResolutionBelowLimit { .. },
                    ..
                }
            ),
            "Expected ResolutionBelowLimit for vertical video, got: {result:?}"
        );
    }

    #[test]
    fn resolution_filter_does_not_apply_to_remux() {
        let file = VideoFile::new(Path::new("/videos/small_hevc.mkv"), 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 100_000_000,
            duration: 3600.0,
            width: 640,
            height: 480,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: Some(1080),
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRemux(..)),
            "Expected NeedsRemux (resolution filter should not apply to remux), got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_output_exists {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, SkipReason, VideoFile, VideoInfo};

    fn filter_no_overwrite() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    fn filter_with_overwrite() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: true,
        }
    }

    #[test]
    fn skips_when_output_exists_no_overwrite() {
        // Use a real path whose output (*.x265.mp4) exists.
        // We create a temp dir with both source and output files.
        let temp_dir = tempfile::TempDir::new().expect("Failed to create temp dir");
        let source = temp_dir.path().join("video.mkv");
        let output = temp_dir.path().join("video.x265.mp4");
        std::fs::write(&source, "").expect("Failed to create source");
        std::fs::write(&output, "").expect("Failed to create output");

        let file = VideoFile::new(&source, 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter_no_overwrite(), &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::OutputExists { .. },
                    ..
                }
            ),
            "Expected OutputExists skip, got: {result:?}"
        );
    }

    #[test]
    fn converts_when_output_exists_with_overwrite() {
        let temp_dir = tempfile::TempDir::new().expect("Failed to create temp dir");
        let source = temp_dir.path().join("video.mkv");
        let output = temp_dir.path().join("video.x265.mp4");
        std::fs::write(&source, "").expect("Failed to create source");
        std::fs::write(&output, "").expect("Failed to create output");

        let file = VideoFile::new(&source, 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter_with_overwrite(), &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion with overwrite, got: {result:?}"
        );
    }

    #[test]
    fn rename_skipped_when_output_exists_no_overwrite() {
        // hevc in mp4 without suffix. Rename target already exists
        let temp_dir = tempfile::TempDir::new().expect("Failed to create temp dir");
        let source = temp_dir.path().join("video.mp4");
        let output = temp_dir.path().join("video.x265.mp4");
        std::fs::write(&source, "").expect("Failed to create source");
        std::fs::write(&output, "").expect("Failed to create output");

        let file = VideoFile::new(&source, 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter_no_overwrite(), &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::OutputExists { .. },
                    ..
                }
            ),
            "Expected OutputExists skip for rename target, got: {result:?}"
        );
    }

    #[test]
    fn rename_proceeds_when_output_exists_with_overwrite() {
        let temp_dir = tempfile::TempDir::new().expect("Failed to create temp dir");
        let source = temp_dir.path().join("video.mp4");
        let output = temp_dir.path().join("video.x265.mp4");
        std::fs::write(&source, "").expect("Failed to create source");
        std::fs::write(&output, "").expect("Failed to create output");

        let file = VideoFile::new(&source, 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter_with_overwrite(), &info);

        assert!(
            matches!(result, AnalysisResult::NeedsRename(..)),
            "Expected NeedsRename with overwrite, got: {result:?}"
        );
    }

    #[test]
    fn remux_skipped_when_output_exists_no_overwrite() {
        let temp_dir = tempfile::TempDir::new().expect("Failed to create temp dir");
        let source = temp_dir.path().join("video.mkv");
        let output = temp_dir.path().join("video.x265.mp4");
        std::fs::write(&source, "").expect("Failed to create source");
        std::fs::write(&output, "").expect("Failed to create output");

        let file = VideoFile::new(&source, 0);
        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter_no_overwrite(), &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::OutputExists { .. },
                    ..
                }
            ),
            "Expected OutputExists skip for remux, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classify_combined_filters {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, SkipReason, VideoFile, VideoInfo};

    #[test]
    fn first_failing_filter_wins_bitrate_before_duration() {
        // Both bitrate and duration fail. Bitrate check comes first
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 500,
            size_bytes: 100_000_000,
            duration: 10.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(8000),
            max_bitrate: None,
            min_duration: Some(60.0),
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::BitrateBelowThreshold { .. },
                    ..
                }
            ),
            "Expected BitrateBelowThreshold (first filter checked), got: {result:?}"
        );
    }

    #[test]
    fn passes_all_filters_gets_converted() {
        let file = VideoFile::new(Path::new("/videos/movie.mkv"), 0);
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(8000),
            max_bitrate: Some(50000),
            min_duration: Some(60.0),
            max_duration: Some(7200.0),
            min_resolution: Some(720),
            overwrite: false,
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        assert!(
            matches!(result, AnalysisResult::NeedsConversion(..)),
            "Expected NeedsConversion with all filters passing, got: {result:?}"
        );
    }
}

#[cfg(test)]
mod test_classification_short_circuits {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;

    fn default_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    fn h264_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10_000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn missing_file_is_skipped_without_video_info() {
        let temp_directory = tempfile::TempDir::new().expect("Failed to create temporary directory");
        let missing_path = temp_directory.path().join("missing.mkv");
        let file = VideoFile::new(&missing_path, 0);

        let cache = probe_and_classify(file, Vec::new(), &default_filter(), false);

        assert_eq!(cache.path, missing_path);
        assert!(cache.info.is_none());
        assert!(
            matches!(
                cache.result,
                AnalysisResult::Skip {
                    reason: SkipReason::FileMissing,
                    ..
                }
            ),
            "Expected FileMissing skip"
        );
    }

    #[test]
    fn stale_codec_label_is_removed_before_conversion_filters_apply() {
        let file = VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0);
        let info = h264_info();
        let filter = AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(20_000),
            ..default_filter()
        };

        let result = classification_test_helpers::classify_video_file(file, &filter, &info);

        let AnalysisResult::NeedsRename(processable) = result else {
            panic!("Expected NeedsRename before bitrate filtering");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.mkv"));
    }
}

#[cfg(test)]
mod test_classification_with_subtitles {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;

    fn default_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(0),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    fn video_info(codec: &str) -> VideoInfo {
        VideoInfo {
            codec: codec.to_string(),
            bitrate_kbps: 10_000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn external_subtitles_are_preserved_for_movie_conversion() {
        let file = VideoFile::new(Path::new("/videos/movie.mp4"), 0);
        let subtitle = SubtitleFile::new(Path::new("/videos/movie.English.srt"), None);
        let info = video_info("h264");

        let result =
            classification_test_helpers::classify_movie_file(file, &default_filter(), &info, vec![subtitle.clone()]);

        let AnalysisResult::NeedsConversion(processable) = result else {
            panic!("Expected NeedsConversion");
        };
        assert_eq!(processable.output_path, PathBuf::from("/videos/movie.x265.mkv"));
        assert_eq!(processable.subtitle_files, vec![subtitle]);
    }

    #[test]
    fn existing_movie_stream_output_is_skipped() {
        let temp_directory = tempfile::TempDir::new().expect("Failed to create temporary directory");
        let source = temp_directory.path().join("movie.x265.mp4");
        let output = temp_directory.path().join("movie.x265.mkv");
        std::fs::write(&source, []).expect("Failed to create source file");
        std::fs::write(&output, []).expect("Failed to create output file");
        let file = VideoFile::new(&source, 0);
        let subtitle = SubtitleFile::new(&temp_directory.path().join("movie.srt"), None);
        let info = video_info("hevc");

        let result = classification_test_helpers::classify_movie_file(file, &default_filter(), &info, vec![subtitle]);

        assert!(
            matches!(
                result,
                AnalysisResult::Skip {
                    reason: SkipReason::OutputExists { path, source_duration: 3600.0 },
                    ..
                } if path == output
            ),
            "Expected OutputExists skip"
        );
    }
}

#[cfg(test)]
mod test_file_inclusion {
    use super::*;

    fn options_with_extensions(extensions: &[&str]) -> ConvertOptions {
        ConvertOptions {
            extensions: extensions.iter().map(ToString::to_string).collect(),
            ..ConvertOptions::default()
        }
    }

    #[test]
    fn includes_allowed_extensions() {
        let options = options_with_extensions(&["mp4", "mkv"]);

        assert!(should_include_file(
            &options,
            &VideoFile::new(Path::new("Movie.mp4"), 0)
        ));
        assert!(should_include_file(
            &options,
            &VideoFile::new(Path::new("Movie.mkv"), 0)
        ));
    }

    #[test]
    fn rejects_extensions_outside_the_allowlist() {
        let options = options_with_extensions(&["mp4", "mkv"]);
        let file = VideoFile::new(Path::new("Movie.avi"), 0);

        assert!(!should_include_file(&options, &file));
    }

    #[test]
    fn applies_include_and_exclude_patterns() {
        let mut options = options_with_extensions(&["mp4"]);
        options.include = vec!["Director".to_string(), "Extended".to_string()];
        options.exclude = vec!["Sample".to_string()];

        assert!(should_include_file(
            &options,
            &VideoFile::new(Path::new("Movie.Director.Cut.mp4"), 0)
        ));
        assert!(!should_include_file(
            &options,
            &VideoFile::new(Path::new("Movie.Theatrical.mp4"), 0)
        ));
        assert!(!should_include_file(
            &options,
            &VideoFile::new(Path::new("Movie.Director.Sample.mp4"), 0)
        ));
    }

    #[test]
    fn skips_labeled_target_files_only_in_normal_mode() {
        let mut options = options_with_extensions(&["mp4", "mkv"]);
        let converted_mp4 = VideoFile::new(Path::new("Movie.x265.mp4"), 0);
        let remux_candidate = VideoFile::new(Path::new("Movie.av1.mkv"), 0);

        assert!(!should_include_file(&options, &converted_mp4));
        assert!(should_include_file(&options, &remux_candidate));

        options.movie_mode = true;
        assert!(should_include_file(&options, &converted_mp4));
    }
}

#[cfg(test)]
mod test_resolve_output_collisions {
    use super::*;
    use crate::types::{ProcessableFile, SkipReason, VideoFile, VideoInfo};

    fn h264_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    fn conversion(input: &str, output: &str) -> AnalysisResult {
        AnalysisResult::NeedsConversion(ProcessableFile::new(
            VideoFile::new(Path::new(input), 0),
            h264_info(),
            PathBuf::from(output),
            Vec::new(),
        ))
    }

    fn rename(input: &str, output: &str) -> AnalysisResult {
        AnalysisResult::NeedsRename(ProcessableFile::new(
            VideoFile::new(Path::new(input), 0),
            h264_info(),
            PathBuf::from(output),
            Vec::new(),
        ))
    }

    fn processable_outputs(results: &[AnalysisResult]) -> Vec<PathBuf> {
        results
            .iter()
            .filter_map(|result| match result {
                AnalysisResult::NeedsConversion(file)
                | AnalysisResult::NeedsRemux(file)
                | AnalysisResult::NeedsRename(file)
                | AnalysisResult::NeedsSubtitleMux(file) => Some(file.output_path.clone()),
                AnalysisResult::Skip { .. } => None,
            })
            .collect()
    }

    #[test]
    fn two_inputs_with_the_same_output_keep_only_the_first() {
        let results = resolve_output_collisions(vec![
            conversion("/videos/movie.mp4", "/videos/movie.x265.mp4"),
            conversion("/videos/movie.mkv", "/videos/movie.x265.mp4"),
        ]);

        assert_eq!(
            processable_outputs(&results),
            vec![PathBuf::from("/videos/movie.x265.mp4")]
        );
        assert!(results.iter().any(|result| matches!(
            result,
            AnalysisResult::Skip {
                file,
                reason: SkipReason::OutputConflict { .. }
            } if file.path == Path::new("/videos/movie.mp4")
        )));
    }

    #[test]
    fn renames_onto_the_same_name_keep_only_one() {
        let results = resolve_output_collisions(vec![
            rename("/videos/show.x265.mkv", "/videos/show.mkv"),
            rename("/videos/show.av1.mkv", "/videos/show.mkv"),
        ]);

        assert_eq!(processable_outputs(&results).len(), 1);
    }

    #[test]
    fn outputs_differing_only_by_case_collide() {
        let results = resolve_output_collisions(vec![
            conversion("/videos/a.mkv", "/videos/Movie.x265.mp4"),
            conversion("/videos/b.mkv", "/videos/movie.x265.mp4"),
        ]);

        assert_eq!(processable_outputs(&results).len(), 1);
    }

    #[test]
    fn distinct_outputs_are_kept() {
        let results = resolve_output_collisions(vec![
            conversion("/videos/a.mkv", "/videos/a.x265.mp4"),
            conversion("/videos/b.mkv", "/videos/b.x265.mp4"),
        ]);

        assert_eq!(processable_outputs(&results).len(), 2);
    }

    #[test]
    fn output_cannot_target_another_batch_input_file() {
        let results = resolve_output_collisions(vec![
            rename("/videos/movie.x265.mkv", "/videos/movie.mkv"),
            conversion("/videos/movie.mkv", "/videos/movie.x265.mkv"),
        ]);

        assert!(processable_outputs(&results).is_empty(), "{results:?}");
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(
                    result,
                    AnalysisResult::Skip {
                        reason: SkipReason::OutputConflict { .. },
                        ..
                    }
                ))
                .count(),
            2
        );
    }

    #[test]
    fn in_place_movie_mux_targeting_own_input_is_allowed() {
        let mux = AnalysisResult::NeedsSubtitleMux(ProcessableFile::new(
            VideoFile::new(Path::new("/videos/movie.x265.mkv"), 0),
            h264_info(),
            PathBuf::from("/videos/movie.x265.mkv"),
            Vec::new(),
        ));

        let results = resolve_output_collisions(vec![mux]);

        assert_eq!(
            processable_outputs(&results),
            vec![PathBuf::from("/videos/movie.x265.mkv")]
        );
    }
}

#[cfg(test)]
mod test_stale_label_collisions {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;
    use crate::types::{AnalysisFilter, AnalysisResult, SkipReason, VideoFile, VideoInfo};

    #[test]
    fn stale_label_rename_never_overwrites_existing_file_even_with_overwrite() {
        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let stale = temp_dir.path().join("movie.x265.mkv");
        let existing = temp_dir.path().join("movie.mkv");
        std::fs::write(&stale, b"stale").expect("write stale");
        std::fs::write(&existing, b"existing").expect("write existing");

        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10_000,
            size_bytes: 1_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        for overwrite in [false, true] {
            let filter = AnalysisFilter {
                min_bitrate: MinimumBitrate::Fixed(0),
                max_bitrate: None,
                min_duration: None,
                max_duration: None,
                min_resolution: None,
                overwrite,
            };
            let result =
                classification_test_helpers::classify_movie_file(VideoFile::new(&stale, 5), &filter, &info, Vec::new());
            assert!(
                matches!(
                    result,
                    AnalysisResult::Skip {
                        reason: SkipReason::OutputConflict { ref path },
                        ..
                    } if path == &existing
                ),
                "expected OutputConflict for overwrite={overwrite}, got: {result:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_database_output_conflict {
    use super::*;
    use crate::types::{ProcessableFile, SkipReason, VideoFile, VideoInfo};

    fn info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10000,
            size_bytes: 1024,
            duration: 60.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    fn processable(input: &Path) -> ProcessableFile {
        ProcessableFile::for_mode(VideoFile::new(input, 1024), info(), Vec::new(), false)
    }

    #[test]
    fn an_existing_output_is_skipped_without_overwrite() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let input = directory.path().join("film.mkv");
        std::fs::write(&input, b"source").expect("write input");
        let file = processable(&input);
        std::fs::write(&file.output_path, b"PRECIOUS existing output").expect("write output");

        let reason = database_output_conflict(&file, false, &mut TargetReservations::new());

        assert!(matches!(reason, Some(SkipReason::OutputExists { .. })), "{reason:?}");
    }

    #[test]
    fn an_existing_output_is_allowed_with_overwrite() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let input = directory.path().join("film.mkv");
        std::fs::write(&input, b"source").expect("write input");
        let file = processable(&input);
        std::fs::write(&file.output_path, b"old output").expect("write output");

        assert!(database_output_conflict(&file, true, &mut TargetReservations::new()).is_none());
    }

    #[test]
    fn a_second_file_with_the_same_output_is_skipped() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let first = processable(&directory.path().join("film.mkv"));
        let second = processable(&directory.path().join("film.mp4"));
        let mut reservations = TargetReservations::new();

        assert!(database_output_conflict(&first, false, &mut reservations).is_none());
        let reason = database_output_conflict(&second, false, &mut reservations);

        assert!(matches!(reason, Some(SkipReason::OutputConflict { .. })), "{reason:?}");
    }

    #[test]
    fn an_output_equal_to_the_input_is_skipped() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let input = directory.path().join("film.x265.mp4");
        let file = ProcessableFile::new(VideoFile::new(&input, 1024), info(), input.clone(), Vec::new());

        assert!(database_output_conflict(&file, true, &mut TargetReservations::new()).is_some());
    }
}

#[cfg(test)]
mod test_classification_mutation_gaps {
    use super::*;
    use crate::bitrate_limit::MinimumBitrate;

    fn sample_h264_info(duration: f64, bit_depth: u8) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 15_000,
            duration,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth,
            size_bytes: 1024,
            warning: None,
        }
    }

    fn sample_filter() -> AnalysisFilter {
        AnalysisFilter {
            min_bitrate: MinimumBitrate::Fixed(1_000),
            max_bitrate: None,
            min_duration: None,
            max_duration: None,
            min_resolution: None,
            overwrite: false,
        }
    }

    #[test]
    fn conversion_has_retained_subtitles_checks_movie_mode_sidecars_and_container() {
        let filter = sample_filter();
        let info = sample_h264_info(120.0, 8);
        let avi = VideoFile::new(Path::new("/tmp/film.avi"), 1024);
        let mp4 = VideoFile::new(Path::new("/tmp/film.mp4"), 1024);
        let retained_state = Some(MovieStreamState {
            processing_required: false,
            has_retained_subtitles: true,
        });
        let no_subs_state = Some(MovieStreamState {
            processing_required: false,
            has_retained_subtitles: false,
        });

        let mut request = ClassificationRequest::new(&filter, &info, true, Vec::new());
        request.movie_stream_state = retained_state;
        assert!(request.conversion_has_retained_subtitles(&avi).unwrap());

        let mut no_subs_request = ClassificationRequest::new(&filter, &info, true, Vec::new());
        no_subs_request.movie_stream_state = no_subs_state;
        assert!(!no_subs_request.conversion_has_retained_subtitles(&avi).unwrap());

        let mut non_movie = ClassificationRequest::new(&filter, &info, false, Vec::new());
        non_movie.movie_stream_state = retained_state;
        assert!(!non_movie.conversion_has_retained_subtitles(&avi).unwrap());

        let mut with_sidecar = ClassificationRequest::new(
            &filter,
            &info,
            true,
            vec![SubtitleFile::new(Path::new("/tmp/film.srt"), None)],
        );
        with_sidecar.movie_stream_state = retained_state;
        assert!(!with_sidecar.conversion_has_retained_subtitles(&avi).unwrap());

        let mut mp4_request = ClassificationRequest::new(&filter, &info, true, Vec::new());
        mp4_request.movie_stream_state = retained_state;
        assert!(!mp4_request.conversion_has_retained_subtitles(&mp4).unwrap());
    }

    #[test]
    fn stale_label_result_keeps_valid_ten_bit_label() {
        let filter = sample_filter();
        let ten_bit_info = sample_h264_info(120.0, 10);
        let file = VideoFile::new(Path::new("/tmp/clip.10bit.mp4"), 1024);
        let request = ClassificationRequest::new(&filter, &ten_bit_info, false, Vec::new());

        assert!(request.stale_label_result(&file, false).is_none());
    }

    #[test]
    fn conversion_skip_reason_accepts_exact_min_and_max_duration_boundaries() {
        let filter = AnalysisFilter {
            min_duration: Some(60.0),
            max_duration: Some(300.0),
            ..sample_filter()
        };
        let at_min = sample_h264_info(60.0, 8);
        let at_max = sample_h264_info(300.0, 8);

        assert!(
            ClassificationRequest::new(&filter, &at_min, false, Vec::new())
                .conversion_skip_reason()
                .is_none()
        );
        assert!(
            ClassificationRequest::new(&filter, &at_max, false, Vec::new())
                .conversion_skip_reason()
                .is_none()
        );
    }

    #[test]
    fn has_included_extension_matches_only_configured_extensions() {
        let options = ConvertOptions {
            extensions: vec!["mp4".to_string(), "mkv".to_string()],
            ..ConvertOptions::default()
        };
        assert!(has_included_extension(&options, Path::new("movie.mp4")));
        assert!(has_included_extension(&options, Path::new("movie.MKV")));
        assert!(!has_included_extension(&options, Path::new("notes.txt")));
    }
}
