//! Video thumbnail sheet discovery, metadata formatting, and ffmpeg command construction.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use cli_tools_common::{OverwritePolicy, StagedFile, print_error, print_yellow};
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};
use cli_tools_media::file_hash::{FileFingerprint, fingerprint_file};
use cli_tools_media::scan_cache::{CachedVideoInfo, ScanCache};
use cli_tools_media::video_info::{VideoInfo, VideoStats, ffmpeg_input_path};
use colored::Colorize;
use rayon::prelude::*;

use crate::ThumbnailArgs;
use crate::config::Config;

/// Default font file path for macOS.
#[cfg(target_os = "macos")]
const DEFAULT_FONT_FILE: &str = "/System/Library/Fonts/Supplemental/Arial.ttf";

/// Default font file path for Windows.
#[cfg(target_os = "windows")]
const DEFAULT_FONT_FILE: &str = "C:/Windows/Fonts/arial.ttf";

/// Default font file path for Linux.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const DEFAULT_FONT_FILE: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";

/// Maximum length for metadata text in the thumbnail.
const MAX_METADATA_LENGTH: usize = 128;

/// Name of the output directory for thumbnails.
const SCREENS_DIR_NAME: &str = "Screens";

/// Thumbnail creator that processes video files and creates thumbnail sheets.
pub struct ThumbnailCreator {
    /// Thumbnail sheet options.
    config: Config,
    /// Input directory or video file.
    root: PathBuf,
    /// Pre-escaped font path for ffmpeg drawtext filter.
    escaped_font: String,
    /// Pre-computed quality string for ffmpeg.
    quality_str: String,
}

/// Scheduled thumbnail job pairing a video input with its output path and display index.
struct ThumbnailJob<'a> {
    /// Zero-based position in the run queue.
    index: usize,
    /// Video file to render thumbnails for.
    video_file: &'a PathBuf,
    /// Target thumbnail image path.
    output_path: &'a PathBuf,
}

/// Completed outcome for one thumbnail job.
struct ThumbnailJobResult {
    /// Input video file path.
    video_file: PathBuf,
    /// Formatted progress prefix for error reporting.
    progress_prefix: String,
    /// Outcome or failure error of generating the thumbnail.
    outcome: Result<ThumbnailOutcome>,
}

/// Freshly probed video metadata waiting to be persisted in the shared scan cache.
struct ProbedCacheEntry {
    /// Video file path.
    path: PathBuf,
    /// Probed video metadata.
    info: VideoInfo,
    /// File fingerprint captured at probe time.
    fingerprint: FileFingerprint,
}

/// Parameters for creating a thumbnail.
#[derive(Debug)]
struct ThumbnailParams {
    /// Interval between frames in seconds.
    interval: f64,
    /// Number of columns in the grid.
    cols: u32,
    /// Number of rows in the grid.
    rows: u32,
    /// Padding between tiles in pixels.
    padding: u32,
    /// Font size for text overlays.
    font_size: u32,
    /// Metadata text to display.
    metadata_text: String,
}

/// Result of attempting to create a thumbnail.
enum ThumbnailOutcome {
    CreatedOrPreviewed(Option<VideoInfo>),
    SkippedExisting,
    SkippedLocked,
}

impl ThumbnailCreator {
    /// Create a new thumbnail creator from command line arguments.
    ///
    /// # Errors
    /// Returns an error if required media tools are missing, the input path cannot be resolved,
    /// or configuration loading fails.
    pub fn new(args: &ThumbnailArgs) -> Result<Self> {
        Self::check_dependencies()?;

        let input_path = cli_tools_common::resolve_input_path(args.path.as_deref())?;
        let config = Config::from_args(args)?;
        let font_path = config.font.as_deref().map_or_else(
            || DEFAULT_FONT_FILE.to_string(),
            |path| path.to_string_lossy().into_owned(),
        );
        let escaped_font = Self::escape_for_drawtext(&font_path);
        let quality_str = config.quality.to_string();

        Ok(Self {
            config,
            root: input_path,
            escaped_font,
            quality_str,
        })
    }

    /// Run the thumbnail creation process without an external abort flag.
    #[cfg(test)]
    pub fn run(&self) -> Result<()> {
        self.run_with_abort(&AtomicBool::new(false))
    }

    /// Run the thumbnail creation process, stopping before new files when `abort_flag` is set.
    ///
    /// # Errors
    /// Returns an error if input files cannot be discovered or if thumbnail creation fails.
    pub fn run_with_abort(&self, abort_flag: &AtomicBool) -> Result<()> {
        let video_files = self.gather_video_files()?;

        if video_files.is_empty() {
            print_yellow!("No video files found in: {}", self.root.display());
            return Ok(());
        }

        println!(
            "{}",
            format!(
                "Found {}",
                cli_tools_common::count_label(video_files.len(), "video file", "video files")
            )
            .green()
            .bold()
        );

        let lock_store = if self.config.dryrun {
            None
        } else {
            ActiveLockStore::open_default_optional("thumbs")?
        };
        let mut cache = if self.config.no_cache {
            None
        } else {
            ScanCache::open_default_optional()?
        };
        let cached_entries: HashMap<String, CachedVideoInfo> = cache
            .as_ref()
            .and_then(|scan_cache| scan_cache.get_all().ok())
            .unwrap_or_default();

        let total_count = video_files.len();
        let progress_width = total_count.to_string().len();
        let output_paths = self.output_paths(&video_files)?;
        let items: Vec<ThumbnailJob<'_>> = video_files
            .iter()
            .zip(&output_paths)
            .enumerate()
            .map(|(index, (video_file, output_path))| ThumbnailJob {
                index,
                video_file,
                output_path,
            })
            .collect();

        let newly_probed: Mutex<Vec<ProbedCacheEntry>> = Mutex::new(Vec::new());
        let process_item = |job: ThumbnailJob<'_>| {
            if abort_flag.load(Ordering::SeqCst) {
                return None;
            }
            let progress_prefix = Self::format_progress_prefix(job.index + 1, total_count, progress_width);
            let outcome = self.create_thumbnail(
                job.video_file,
                job.output_path,
                &cached_entries,
                &newly_probed,
                lock_store.as_ref(),
                &progress_prefix,
            );
            Some(ThumbnailJobResult {
                video_file: job.video_file.clone(),
                progress_prefix,
                outcome,
            })
        };

        let results: Vec<ThumbnailJobResult> = if self.config.jobs > 1 && items.len() > 1 {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(self.config.jobs)
                .build()
                .context("Failed to create thumbnail worker pool")?;
            pool.install(|| items.into_par_iter().filter_map(process_item).collect())
        } else {
            items.into_iter().filter_map(process_item).collect()
        };

        if let Some(ref mut scan_cache) = cache
            && let Ok(probed) = newly_probed.into_inner()
            && !probed.is_empty()
        {
            let batch: Vec<(&Path, &VideoInfo, FileFingerprint)> = probed
                .iter()
                .map(|entry| (entry.path.as_path(), &entry.info, entry.fingerprint))
                .collect();
            let _ = scan_cache.batch_upsert_with_fingerprints(&batch);
        }

        self.report_run_summary(results)
    }

    /// Print summary statistics for all thumbnail outcomes and return an error if every job failed.
    fn report_run_summary(&self, results: Vec<ThumbnailJobResult>) -> Result<()> {
        let mut success_count = 0usize;
        let mut skipped_count = 0usize;
        let mut error_count = 0usize;
        let mut stats = VideoStats::new();

        for job_result in results {
            match job_result.outcome {
                Ok(ThumbnailOutcome::CreatedOrPreviewed(video_info)) => {
                    if let Some(info) = video_info {
                        stats.add(&info);
                    }
                    success_count += 1;
                }
                Ok(ThumbnailOutcome::SkippedExisting | ThumbnailOutcome::SkippedLocked) => {
                    skipped_count += 1;
                }
                Err(error) => {
                    print_error!(
                        "Failed to create thumbnail for {} {}: {error:#}",
                        job_result.progress_prefix,
                        job_result.video_file.display()
                    );
                    error_count += 1;
                }
            }
        }

        let skipped = if skipped_count > 0 {
            format!(", {} skipped", skipped_count.to_string().yellow())
        } else {
            String::new()
        };
        println!(
            "Finished: {} successful, {} failed{skipped}",
            success_count.to_string().green(),
            error_count.to_string().red()
        );

        stats.print_summary(self.config.verbose);

        anyhow::ensure!(
            error_count == 0 || success_count > 0,
            "No thumbnail generation succeeded"
        );
        Ok(())
    }

    /// Gather all video files from the input path.
    fn gather_video_files(&self) -> Result<Vec<PathBuf>> {
        if self.root.is_dir() {
            if self.config.recurse {
                println!(
                    "{}",
                    format!("Searching recursively for video files in: {}", self.root.display()).magenta()
                );
            } else {
                println!(
                    "{}",
                    format!("Searching for video files in: {}", self.root.display()).magenta()
                );
            }
        }
        cli_tools_media::discover_video_files(&self.root, self.config.recurse)
    }

    /// Choose thumbnail paths based on all video siblings, even for a single file invocation.
    fn output_paths(&self, video_files: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let [video] = video_files else {
            return Ok(thumbnail_paths(video_files));
        };
        if self.root != *video {
            return Ok(thumbnail_paths(video_files));
        }

        let parent = video.parent().context("Video has no parent directory")?;
        let include_hidden = cli_tools_common::is_hidden_path(video);
        let mut siblings = vec![video.clone()];
        for entry in std::fs::read_dir(parent).with_context(|| format!("Reading {}", parent.display()))? {
            let entry = entry?;
            let path = entry.path();
            if path != *video
                && Self::is_video_file(&path)
                && (include_hidden || !cli_tools_common::is_hidden_path(&path))
                && entry.file_type()?.is_file()
            {
                siblings.push(path);
            }
        }
        let mut paths = thumbnail_paths(&siblings);
        paths.truncate(1);
        Ok(paths)
    }

    /// Create a thumbnail for a single video file, staging atomically through a hidden temp file.
    ///
    /// Returns an error without creating anything when the lock of the file cannot be checked.
    fn create_thumbnail(
        &self,
        video_path: &Path,
        output_path: &Path,
        cached_entries: &HashMap<String, CachedVideoInfo>,
        newly_probed: &Mutex<Vec<ProbedCacheEntry>>,
        lock_store: Option<&ActiveLockStore>,
        progress_prefix: &str,
    ) -> Result<ThumbnailOutcome> {
        let filename = video_path
            .file_name()
            .and_then(|name| name.to_str())
            .context("Invalid filename")?;

        let screens_dir = output_path.parent().context("No thumbnail directory")?;

        if output_path.exists() && !self.config.overwrite {
            print_yellow!(
                "Thumbnail already exists for {progress_prefix} {filename}: {}",
                output_path.display()
            );
            return Ok(ThumbnailOutcome::SkippedExisting);
        }

        let _lock_guard = if let Some(store) = lock_store {
            match store.try_acquire(&[video_path.to_path_buf(), output_path.to_path_buf()], "thumbnail") {
                Ok(AcquireOutcome::Acquired(guard)) => Some(guard),
                Ok(AcquireOutcome::AlreadyLocked(holder)) => {
                    print_yellow!(
                        "Skipping locked file (held by {} pid {}): {progress_prefix} {filename}",
                        holder.tool,
                        holder.pid,
                    );
                    return Ok(ThumbnailOutcome::SkippedLocked);
                }
                Err(error) => return Err(error.context("Active lock could not be acquired")),
            }
        } else {
            None
        };

        println!(
            "{}",
            format!("Creating thumbnail for: {progress_prefix} {filename}")
                .magenta()
                .bold()
        );

        let fingerprint = fingerprint_file(video_path).ok();
        let video_info = if let (Some(path_str), Some(fingerprint)) = (video_path.to_str(), fingerprint)
            && let Some(cached) = cached_entries.get(path_str)
            && cached.is_current(&fingerprint)
        {
            cached.to_video_info()
        } else {
            let info = VideoInfo::from_path(video_path)?;
            if let Some(fingerprint) = fingerprint
                && let Ok(mut pending) = newly_probed.lock()
            {
                pending.push(ProbedCacheEntry {
                    path: video_path.to_path_buf(),
                    info: info.clone(),
                    fingerprint,
                });
            }
            info
        };

        Self::print_missing_video_info_warnings(&video_info, filename, progress_prefix);
        self.print_verbose_video_info(&video_info);

        let params = self.thumbnail_params(filename, &video_info);

        if self.config.verbose {
            println!("  interval: {:.2}s", params.interval);
        }

        if self.config.dryrun {
            let text_file = Self::write_text_file(&params.metadata_text)?;
            let command = self.build_ffmpeg_command(video_path, output_path, &params, text_file.path());
            println!("[DRYRUN] {command:#?}");
            return Ok(ThumbnailOutcome::CreatedOrPreviewed(Some(video_info)));
        }

        std::fs::create_dir_all(screens_dir)?;

        let staged = StagedFile::create_in(screens_dir, ".thumbs-", ".jpg")
            .context("Failed to stage temporary thumbnail output")?;

        // The header holds the file name, which can contain any character,
        // so it is read from a file instead of being quoted into the filter graph.
        let text_file = Self::write_text_file(&params.metadata_text)?;
        let mut command = self.build_ffmpeg_command(video_path, staged.path(), &params, text_file.path());

        let output = command.output().context("Failed to execute ffmpeg")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("ffmpeg failed: {}", stderr.trim());
        }

        Self::ensure_nonempty_staged_thumbnail(staged.path(), &output.stderr)?;

        let policy = if self.config.overwrite {
            OverwritePolicy::Overwrite
        } else {
            OverwritePolicy::Error
        };
        staged
            .publish(output_path, policy)
            .context("Failed to install thumbnail output")?;

        if self.config.verbose {
            println!("  output: {}", output_path.display());
        }

        Ok(ThumbnailOutcome::CreatedOrPreviewed(Some(video_info)))
    }

    /// Choose the grid, frame interval, font size, and header text for one video.
    ///
    /// The landscape grid is used when the resolution is unknown,
    /// and a one second interval when the duration is unknown or zero.
    fn thumbnail_params(&self, filename: &str, video_info: &VideoInfo) -> ThumbnailParams {
        let is_landscape = video_info.resolution.is_none_or(|resolution| resolution.is_landscape());
        let (cols, rows, padding) = if is_landscape {
            (
                self.config.cols_landscape,
                self.config.rows_landscape,
                self.config.padding_landscape,
            )
        } else {
            (
                self.config.cols_portrait,
                self.config.rows_portrait,
                self.config.padding_portrait,
            )
        };

        let num_shots = cols.saturating_mul(rows).max(1);
        let interval = match video_info.duration {
            Some(duration) if duration > 0.0 => duration / f64::from(num_shots),
            _ => 1.0,
        };

        ThumbnailParams {
            interval,
            cols,
            rows,
            padding,
            font_size: self.calculate_font_size(video_info),
            metadata_text: Self::build_metadata_text(filename, video_info),
        }
    }

    /// Print detected video metadata when verbose output is enabled.
    fn print_verbose_video_info(&self, video_info: &VideoInfo) {
        if !self.config.verbose {
            return;
        }

        let mut info_parts = Vec::new();
        if let Some(resolution) = video_info.resolution {
            info_parts.push(format!("resolution: {resolution}"));
        }
        if let Some(duration) = video_info.duration {
            info_parts.push(format!("duration: {duration:.2}s"));
        }
        if let Some(ref codec) = video_info.codec {
            info_parts.push(format!("codec: {codec}"));
        }
        if let Some(bitrate_kbps) = video_info.bitrate_kbps {
            info_parts.push(format!("bitrate: {:.2} Mbps", bitrate_kbps as f64 / 1000.0));
        }
        if !info_parts.is_empty() {
            println!("  {}", info_parts.join(", "));
        }
    }

    /// Use the explicit font size, or choose one based on the video aspect ratio.
    fn calculate_font_size(&self, video_info: &VideoInfo) -> u32 {
        const DEFAULT_FONT_SIZE: u32 = 20;

        if let Some(font_size) = self.config.font_size {
            return font_size;
        }
        let Some(resolution) = video_info.resolution else {
            return DEFAULT_FONT_SIZE;
        };
        if resolution.width == 0 || resolution.height == 0 {
            return DEFAULT_FONT_SIZE;
        }

        let ratio = resolution.aspect_ratio();
        if ratio < 0.75 {
            36
        } else if ratio < 1.25 {
            28
        } else {
            DEFAULT_FONT_SIZE
        }
    }

    /// Build the ffmpeg command for creating a thumbnail.
    ///
    /// The header text is read from `text_file` with expansion turned off, so it is drawn exactly as written.
    fn build_ffmpeg_command(
        &self,
        input_path: &Path,
        output_path: &Path,
        params: &ThumbnailParams,
        text_file: &Path,
    ) -> Command {
        let escaped_text_file = Self::escape_for_drawtext(&text_file.to_string_lossy());

        let filter = format!(
            "fps=1/{interval},\
            scale={width}:-1,\
            drawtext=fontfile='{font}':text='%{{pts\\:hms}}':x=10:y=h-th-10:\
            fontsize={font_size}:fontcolor=white:box=1:boxcolor=black@0.5:boxborderw=5,\
            tile={cols}x{rows}:margin=0:padding={padding},\
            drawtext=fontfile='{font}':\
            textfile='{text_file}':expansion=none:x=10:y=10:fontsize={font_size}:fontcolor=white:box=1:boxcolor=black@0.9:boxborderw=5",
            interval = params.interval,
            width = self.config.scale_width,
            font = self.escaped_font,
            font_size = params.font_size,
            cols = params.cols,
            rows = params.rows,
            padding = params.padding,
            text_file = escaped_text_file,
        );

        let mut command = Command::new("ffmpeg");
        let safe_input = ffmpeg_input_path(input_path);
        command
            .args(["-hide_banner", "-nostats", "-loglevel", "warning", "-nostdin", "-y"])
            .arg("-i")
            .arg(&safe_input)
            .args(["-map", "0:V:0"])
            .arg("-vf")
            .arg(&filter)
            .args(["-frames:v", "1"])
            .arg("-q:v")
            .arg(&self.quality_str)
            .args(["-update", "1"])
            .arg(output_path);

        command
    }

    /// Check that required dependencies (ffmpeg, ffprobe) are available on `PATH`.
    fn check_dependencies() -> Result<()> {
        cli_tools_media::require_media_tool("ffprobe")?;
        cli_tools_media::require_media_tool("ffmpeg")
    }

    /// Ensure ffmpeg wrote a non-empty regular image to the staged path before publishing it.
    fn ensure_nonempty_staged_thumbnail(staged: &Path, stderr: &[u8]) -> Result<()> {
        let metadata =
            std::fs::symlink_metadata(staged).context("ffmpeg succeeded without leaving a staged thumbnail file")?;
        if metadata.is_file() && metadata.len() > 0 {
            return Ok(());
        }
        let details = String::from_utf8_lossy(stderr);
        let details = details.trim();
        if details.is_empty() {
            anyhow::bail!("ffmpeg produced an empty thumbnail image");
        }
        anyhow::bail!("ffmpeg produced an empty thumbnail image: {details}");
    }

    /// Check if a file is a video file based on the canonical video extensions.
    fn is_video_file(path: &Path) -> bool {
        cli_tools_media::is_video_file(path)
    }

    /// Format a progress prefix with current index aligned to the total digit width.
    fn format_progress_prefix(index: usize, total: usize, width: usize) -> String {
        format!("[{index:>width$} / {total}]")
    }

    /// Print warnings for video metadata that could not be detected.
    fn print_missing_video_info_warnings(video_info: &VideoInfo, filename: &str, progress_prefix: &str) {
        if video_info.resolution.is_none() {
            print_yellow!("Could not detect video resolution for: {progress_prefix} {filename}");
        }
        if video_info.duration.is_none() {
            print_yellow!("Could not detect duration for: {progress_prefix} {filename}");
        }
        if video_info.codec.is_none() {
            print_yellow!("Could not detect codec for: {progress_prefix} {filename}");
        }
        if video_info.bitrate_kbps.is_none() {
            print_yellow!("Could not detect bitrate for: {progress_prefix} {filename}");
        }
    }

    /// Build metadata text for the thumbnail header.
    fn build_metadata_text(filename: &str, video_info: &VideoInfo) -> String {
        let mut parts = Vec::new();

        if let Some(duration) = video_info.duration {
            parts.push(cli_tools_common::format_duration_seconds(duration));
        }
        if let Some(resolution) = video_info.resolution {
            parts.push(resolution.to_string());
        }
        if let Some(ref codec) = video_info.codec {
            parts.push(codec.clone());
        }
        if let Some(bitrate_kbps) = video_info.bitrate_kbps {
            parts.push(format!("{:.1} Mbps", bitrate_kbps as f64 / 1000.0));
        }
        parts.push(filename.to_string());

        let mut metadata = parts.join(" | ");

        // Crop if too long
        if metadata.len() > MAX_METADATA_LENGTH {
            let truncate_at = metadata.floor_char_boundary(MAX_METADATA_LENGTH - 3);
            metadata.truncate(truncate_at);
            metadata.push_str("...");
        }

        metadata
    }

    /// Write the header text to a temporary file that is removed when the returned handle is dropped.
    fn write_text_file(text: &str) -> Result<tempfile::NamedTempFile> {
        let mut file = tempfile::Builder::new()
            .prefix("thumbs-header")
            .suffix(".txt")
            .tempfile()
            .context("Failed to create header text file")?;
        file.write_all(text.as_bytes())
            .context("Failed to write header text file")?;
        Ok(file)
    }

    /// Escape a path or option value for placement inside single quotes in an ffmpeg drawtext filter.
    ///
    /// Filtergraph strings go through two `av_get_token` passes (graph splitting then option parsing).
    /// Inside single quotes, `\\` passes through level 1 and yields a literal `\` at level 2,
    /// `\:` yields a literal `:`, and `'\\\''` closes the level-1 quote, emits `\'` for level 2,
    /// and reopens the level-1 quote so a literal `'` survives both passes without breaking out.
    fn escape_for_drawtext(text: &str) -> String {
        text.replace('\\', "\\\\")
            .replace(':', "\\:")
            .replace('\'', r"'\\\''")
            .replace('|', "\\|")
    }
}

/// Thumbnail path for each video, in the same order.
///
/// A thumbnail is named after the video stem
/// unless that name collides with another video's thumbnail in the same directory (case-insensitively),
/// in which case the colliding videos keep their full file names.
fn thumbnail_paths(video_files: &[PathBuf]) -> Vec<PathBuf> {
    let mut use_full_name = vec![false; video_files.len()];
    loop {
        let mut counts: HashMap<(PathBuf, String), usize> = HashMap::new();
        for (video, full_name) in video_files.iter().zip(&use_full_name) {
            let parent = video.parent().map_or_default(Path::to_path_buf);
            let candidate = if *full_name {
                video.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
            } else {
                video.file_stem().unwrap_or_default().to_string_lossy().to_lowercase()
            };
            *counts.entry((parent, candidate)).or_default() += 1;
        }

        let mut promoted = false;
        for (video, full_name) in video_files.iter().zip(&mut use_full_name) {
            if *full_name {
                continue;
            }
            let parent = video.parent().map_or_default(Path::to_path_buf);
            let candidate = video.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
            if counts.get(&(parent, candidate)).is_some_and(|count| *count > 1) {
                *full_name = true;
                promoted = true;
            }
        }
        if !promoted {
            break;
        }
    }

    video_files
        .iter()
        .zip(&use_full_name)
        .map(|(video, full_name)| {
            let parent = video.parent().unwrap_or_else(|| Path::new(""));
            let name = if *full_name {
                video.file_name().unwrap_or_default().to_string_lossy()
            } else {
                video.file_stem().unwrap_or_default().to_string_lossy()
            };
            parent.join(SCREENS_DIR_NAME).join(format!("{name}.jpg"))
        })
        .collect()
}

#[cfg(test)]
mod thumbnail_progress_prefix_tests {
    use super::*;

    #[test]
    fn right_aligns_index_to_total_width() {
        assert_eq!(ThumbnailCreator::format_progress_prefix(12, 100, 3), "[ 12 / 100]");
        assert_eq!(ThumbnailCreator::format_progress_prefix(1, 100, 3), "[  1 / 100]");
    }
}

#[cfg(test)]
mod test_thumbnail_helpers {
    use clap::Parser;
    use cli_tools_media::Resolution;

    use super::*;

    fn config() -> Config {
        Config {
            cols_landscape: 3,
            cols_portrait: 4,
            dryrun: false,
            font: None,
            font_size: None,
            jobs: 1,
            no_cache: true,
            overwrite: false,
            padding_landscape: 8,
            padding_portrait: 16,
            quality: 2,
            recurse: false,
            rows_landscape: 4,
            rows_portrait: 3,
            scale_width: 480,
            verbose: false,
        }
    }

    fn creator(root: PathBuf, config: Config) -> ThumbnailCreator {
        ThumbnailCreator {
            quality_str: config.quality.to_string(),
            config,
            root,
            escaped_font: "font.ttf".to_string(),
        }
    }

    #[test]
    fn recognizes_supported_video_extensions_case_insensitively() {
        assert!(ThumbnailCreator::is_video_file(Path::new("video.mp4")));
        assert!(ThumbnailCreator::is_video_file(Path::new("video.MKV")));
        assert!(!ThumbnailCreator::is_video_file(Path::new("notes.txt")));
        assert!(!ThumbnailCreator::is_video_file(Path::new("README")));
    }

    #[test]
    fn cli_font_size_overrides_portrait_and_square_defaults() {
        let args = ThumbnailArgs::try_parse_from(["thumbs", "--fontsize", "12"]).unwrap();
        let creator = creator(PathBuf::new(), Config::from_args(&args).unwrap());
        let sizes = [(720, 1280), (1080, 1080), (1920, 1080)].map(|(width, height)| {
            creator
                .thumbnail_params(
                    "clip.mp4",
                    &VideoInfo {
                        resolution: Some(Resolution::new(width, height)),
                        ..VideoInfo::default()
                    },
                )
                .font_size
        });

        assert_eq!(sizes, [12, 12, 12]);
    }

    #[test]
    fn calculates_font_size_for_missing_vertical_square_and_landscape_resolutions() {
        let creator = creator(PathBuf::new(), config());
        assert_eq!(creator.calculate_font_size(&VideoInfo::default()), 20);
        assert_eq!(
            creator.calculate_font_size(&VideoInfo {
                resolution: Some(Resolution::new(0, 1080)),
                ..Default::default()
            }),
            20
        );
        assert_eq!(
            creator.calculate_font_size(&VideoInfo {
                resolution: Some(Resolution::new(720, 1280)),
                ..Default::default()
            }),
            36
        );
        assert_eq!(
            creator.calculate_font_size(&VideoInfo {
                resolution: Some(Resolution::new(1080, 1080)),
                ..Default::default()
            }),
            28
        );
        assert_eq!(
            creator.calculate_font_size(&VideoInfo {
                resolution: Some(Resolution::new(1920, 1080)),
                ..Default::default()
            }),
            20
        );
    }

    #[test]
    fn builds_metadata_in_display_order_and_truncates_long_ascii_text() {
        let info = VideoInfo {
            size_bytes: None,
            resolution: Some(Resolution::new(1920, 1080)),
            duration: Some(90.0),
            codec: Some("hevc".to_string()),
            bitrate_kbps: Some(5_000),
            ..Default::default()
        };

        assert_eq!(
            ThumbnailCreator::build_metadata_text("video.mp4", &info),
            "1m 30s | 1920x1080 | hevc | 5.0 Mbps | video.mp4"
        );
        assert_eq!(
            ThumbnailCreator::build_metadata_text("video.mp4", &VideoInfo::default()),
            "video.mp4"
        );

        let long_name = format!("{}.mp4", "a".repeat(MAX_METADATA_LENGTH));
        let truncated = ThumbnailCreator::build_metadata_text(&long_name, &VideoInfo::default());
        assert_eq!(truncated.len(), MAX_METADATA_LENGTH);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn escapes_all_drawtext_special_characters() {
        assert_eq!(
            ThumbnailCreator::escape_for_drawtext(r"C:\font:path's|name"),
            r"C\:\\font\:path'\\\''s\|name"
        );
    }

    #[test]
    fn renders_thumbnail_when_textfile_path_contains_apostrophe_comma_and_colon() {
        if !cli_tools_common::command_exists("ffmpeg") {
            return;
        }
        let filters = Command::new("ffmpeg")
            .args(["-hide_banner", "-filters"])
            .output()
            .ok()
            .map_or_default(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        if !filters.contains("drawtext") {
            return;
        }

        let temp_dir = tempfile::tempdir().expect("temp dir");
        // Windows forbids ":" in file names, but its absolute paths still carry the drive colon and backslashes.
        let tricky_name = if cfg!(windows) {
            "O'Brien,Jr;a b"
        } else {
            "O'Brien,Jr;a:b"
        };
        let tricky_dir = temp_dir.path().join(tricky_name);
        std::fs::create_dir_all(&tricky_dir).expect("create tricky dir");
        let video_path = temp_dir.path().join("clip.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=128x128:d=1",
                "-c:v",
                "libx264",
                "-y",
            ])
            .arg(&video_path)
            .status()
            .expect("generate clip");
        assert!(status.success(), "ffmpeg should generate tiny test clip");

        let text_file = tricky_dir.join("header's,1.txt");
        std::fs::write(&text_file, "clip.mp4\n128x128").expect("write header text");
        let output_path = temp_dir.path().join("out.jpg");

        let mut creator = creator(temp_dir.path().to_path_buf(), config());
        creator.escaped_font = ThumbnailCreator::escape_for_drawtext(DEFAULT_FONT_FILE);
        let params = ThumbnailParams {
            interval: 1.0,
            cols: 1,
            rows: 1,
            padding: 0,
            font_size: 16,
            metadata_text: "clip.mp4".to_string(),
        };

        let mut command = creator.build_ffmpeg_command(&video_path, &output_path, &params, &text_file);
        let output = command.output().expect("run ffmpeg drawtext");
        assert!(
            output.status.success(),
            "ffmpeg drawtext failed with tricky textfile path: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output_path.is_file(), "thumbnail jpg should be written");
    }

    #[test]
    fn header_text_never_appears_inside_the_filter_graph() {
        let creator = creator(PathBuf::new(), config());
        let params = ThumbnailParams {
            interval: 10.0,
            cols: 3,
            rows: 4,
            padding: 8,
            font_size: 20,
            metadata_text: "Don't, Stop [100%]; now.mp4".to_string(),
        };

        let command = creator.build_ffmpeg_command(
            Path::new("input.mp4"),
            Path::new("output.jpg"),
            &params,
            Path::new("header.txt"),
        );
        let filter = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .skip_while(|argument| argument != "-vf")
            .nth(1)
            .expect("the command should have a filter");

        assert!(
            !filter.contains("Stop"),
            "the header text is quoted into the filter: {filter}"
        );
    }

    #[test]
    fn builds_expected_ffmpeg_command_without_executing_it() {
        let creator = creator(PathBuf::new(), config());
        let params = ThumbnailParams {
            interval: 10.0,
            cols: 3,
            rows: 4,
            padding: 8,
            font_size: 20,
            metadata_text: "video: sample".to_string(),
        };

        let command = creator.build_ffmpeg_command(
            Path::new("input.mp4"),
            Path::new("output.jpg"),
            &params,
            Path::new("header.txt"),
        );
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(command.get_program(), "ffmpeg");
        assert!(arguments.contains(&"-nostdin".to_string()));
        let expected_input = Path::new(".").join("input.mp4");
        assert!(arguments.contains(&expected_input.to_string_lossy().into_owned()));
        assert!(arguments.contains(&"output.jpg".to_string()));
        assert!(arguments.contains(&"2".to_string()));
        assert!(arguments.iter().any(|argument| argument.contains("tile=3x4")));
        assert!(
            arguments
                .iter()
                .any(|argument| argument.contains("textfile='header.txt'"))
        );
    }

    #[test]
    fn maps_first_non_cover_video_stream_matching_video_info_probe() {
        let creator = creator(PathBuf::new(), config());
        let params = ThumbnailParams {
            interval: 10.0,
            cols: 3,
            rows: 4,
            padding: 8,
            font_size: 20,
            metadata_text: "video.mkv".to_string(),
        };

        let command = creator.build_ffmpeg_command(
            Path::new("input.mkv"),
            Path::new("output.jpg"),
            &params,
            Path::new("header.txt"),
        );
        let arguments: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();

        assert!(
            arguments.windows(2).any(|pair| pair == ["-map", "0:V:0"]),
            "ffmpeg command must explicitly map 0:V:0: {arguments:?}"
        );
    }

    #[test]
    fn renders_probed_v0_stream_on_multi_track_and_cover_art_inputs() {
        if !cli_tools_common::command_exists("ffmpeg") || !cli_tools_common::command_exists("ffprobe") {
            return;
        }
        let filters = Command::new("ffmpeg")
            .args(["-hide_banner", "-filters"])
            .output()
            .ok()
            .map_or_default(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        if !filters.contains("drawtext") {
            return;
        }

        let temp_dir = tempfile::tempdir().expect("temp dir");

        // 1. Two-track MKV where V:0 is portrait 120x160 and V:1 is higher-res landscape 320x180.
        // Without `-map 0:V:0`, FFmpeg auto-selection picks the higher-resolution landscape V:1.
        let multi_track = temp_dir.path().join("multi.mkv");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "color=c=red:s=120x160:d=1"])
            .args(["-f", "lavfi", "-i", "color=c=blue:s=320x180:d=1"])
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:v:0",
                "-disposition:v:0",
                "0",
                "-c:v",
                "libx264",
            ])
            .arg(&multi_track)
            .status()
            .expect("generate two-track mkv");
        assert!(status.success(), "ffmpeg should generate two-track mkv");

        // 2. MP4 with higher-res landscape attached cover art as stream 0 and portrait real video as V:0.
        let cover_jpg = temp_dir.path().join("cover.jpg");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "color=c=green:s=320x180:d=1", "-frames:v", "1"])
            .arg(&cover_jpg)
            .status()
            .expect("generate cover image");
        assert!(status.success(), "ffmpeg should generate cover image");

        let with_cover = temp_dir.path().join("with_cover.mp4");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&cover_jpg)
            .args(["-f", "lavfi", "-i", "color=c=red:s=120x160:d=1"])
            .args(["-map", "0:v:0", "-map", "1:v:0", "-c:v:0", "copy"])
            .args(["-disposition:v:0", "attached_pic", "-c:v:1", "libx264"])
            .arg(&with_cover)
            .status()
            .expect("generate mp4 with cover art");
        assert!(status.success(), "ffmpeg should generate mp4 with cover art");

        let mut test_config = config();
        test_config.cols_portrait = 1;
        test_config.rows_portrait = 1;
        test_config.padding_portrait = 0;
        test_config.scale_width = 120;
        let mut test_creator = creator(temp_dir.path().to_path_buf(), test_config);
        test_creator.escaped_font = ThumbnailCreator::escape_for_drawtext(DEFAULT_FONT_FILE);

        for (label, input_path) in [("multi_track", &multi_track), ("with_cover", &with_cover)] {
            let info = VideoInfo::from_path(input_path).expect("probe video info");
            assert_eq!(
                info.resolution,
                Some(Resolution::new(120, 160)),
                "{label} should probe portrait V:0"
            );
            let params = test_creator.thumbnail_params("sample", &info);
            assert_eq!(
                (params.cols, params.rows),
                (1, 1),
                "{label} should select portrait grid"
            );

            let text_file = ThumbnailCreator::write_text_file(&params.metadata_text).expect("write header");
            let output_jpg = temp_dir.path().join(format!("{label}.jpg"));
            let mut command = test_creator.build_ffmpeg_command(input_path, &output_jpg, &params, text_file.path());
            let output = command.output().expect("run ffmpeg thumbnail");
            assert!(
                output.status.success(),
                "{label} ffmpeg failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );

            let rendered = VideoInfo::from_path(&output_jpg).expect("probe rendered jpg");
            assert_eq!(
                rendered.resolution,
                Some(Resolution::new(120, 160)),
                "{label} rendered thumbnail must match V:0 portrait aspect ratio instead of V:1 landscape"
            );
        }
    }

    #[test]
    fn landscape_video_uses_landscape_grid_and_spreads_frames_over_duration() {
        let creator = creator(PathBuf::new(), config());
        let info = VideoInfo {
            resolution: Some(Resolution::new(1920, 1080)),
            duration: Some(120.0),
            ..Default::default()
        };

        let params = creator.thumbnail_params("video.mp4", &info);

        assert_eq!((params.cols, params.rows, params.padding), (3, 4, 8));
        assert!((params.interval - 10.0).abs() < f64::EPSILON);
        assert_eq!(params.font_size, 20);
        assert!(params.metadata_text.ends_with("video.mp4"));
    }

    #[test]
    fn portrait_video_uses_portrait_grid() {
        let creator = creator(PathBuf::new(), config());
        let info = VideoInfo {
            resolution: Some(Resolution::new(720, 1280)),
            duration: Some(60.0),
            ..Default::default()
        };

        let params = creator.thumbnail_params("clip.mp4", &info);

        assert_eq!((params.cols, params.rows, params.padding), (4, 3, 16));
        assert!((params.interval - 5.0).abs() < f64::EPSILON);
        assert_eq!(params.font_size, 36);
    }

    #[test]
    fn unknown_resolution_and_duration_fall_back_to_landscape_and_one_second() {
        let creator = creator(PathBuf::new(), config());

        let unknown = creator.thumbnail_params("clip.mp4", &VideoInfo::default());
        let zero_duration = creator.thumbnail_params(
            "clip.mp4",
            &VideoInfo {
                duration: Some(0.0),
                ..Default::default()
            },
        );

        assert_eq!((unknown.cols, unknown.rows), (3, 4));
        assert!((unknown.interval - 1.0).abs() < f64::EPSILON);
        assert!((zero_duration.interval - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn prints_video_info_with_and_without_details() {
        let quiet = creator(PathBuf::new(), config());
        let verbose = creator(
            PathBuf::new(),
            Config {
                verbose: true,
                ..config()
            },
        );
        let full = VideoInfo {
            size_bytes: Some(1_000),
            resolution: Some(Resolution::new(1920, 1080)),
            duration: Some(90.0),
            codec: Some("hevc".to_string()),
            bitrate_kbps: Some(5_000),
            ..Default::default()
        };

        ThumbnailCreator::print_missing_video_info_warnings(&VideoInfo::default(), "clip.mp4", "[1 / 1]");
        ThumbnailCreator::print_missing_video_info_warnings(&full, "clip.mp4", "[1 / 1]");
        quiet.print_verbose_video_info(&full);
        verbose.print_verbose_video_info(&full);
        verbose.print_verbose_video_info(&VideoInfo::default());
    }
}

#[cfg(test)]
mod test_thumbnail_run {
    use super::*;

    fn creator(root: PathBuf) -> ThumbnailCreator {
        ThumbnailCreator {
            config: Config {
                cols_landscape: 3,
                cols_portrait: 4,
                dryrun: true,
                font: None,
                font_size: None,
                jobs: 1,
                no_cache: true,
                overwrite: false,
                padding_landscape: 8,
                padding_portrait: 16,
                quality: 2,
                recurse: false,
                rows_landscape: 4,
                rows_portrait: 3,
                scale_width: 480,
                verbose: true,
            },
            root,
            escaped_font: "font.ttf".to_string(),
            quality_str: "2".to_string(),
        }
    }

    #[test]
    fn empty_directory_finishes_without_work() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;

        creator(temp_directory.path().to_path_buf()).run()
    }

    #[test]
    fn existing_thumbnails_are_skipped_for_every_video() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        let root = temp_directory.path().join("videos");
        let screens = root.join(SCREENS_DIR_NAME);
        std::fs::create_dir_all(&screens)?;
        for stem in ["first", "second"] {
            std::fs::write(root.join(format!("{stem}.mp4")), b"not a real video")?;
            std::fs::write(screens.join(format!("{stem}.jpg")), b"existing")?;
        }

        creator(root).run()?;

        assert_eq!(std::fs::read(screens.join("first.jpg"))?, b"existing");
        assert_eq!(std::fs::read(screens.join("second.jpg"))?, b"existing");
        Ok(())
    }

    #[test]
    fn separate_single_file_runs_use_distinct_paths_for_same_stem_siblings() {
        let directory = tempfile::tempdir().unwrap();
        let mp4 = directory.path().join("Film.mp4");
        let mkv = directory.path().join("Film.mkv");
        let dotted_stem = directory.path().join("Film.mp4.mkv");
        for video in [&mp4, &mkv, &dotted_stem] {
            std::fs::write(video, []).unwrap();
        }

        let directory_run = creator(directory.path().to_path_buf());
        let videos = directory_run.gather_video_files().unwrap();
        let directory_paths = directory_run.output_paths(&videos).unwrap();
        assert_eq!(directory_paths.len(), 3);
        for (video, path) in videos.into_iter().zip(directory_paths) {
            let file_run = creator(video.clone());
            let selected = file_run.gather_video_files().unwrap();
            let isolated_paths = file_run.output_paths(&selected).unwrap();
            let name = video.file_name().unwrap().to_str().unwrap();
            assert_eq!(path, directory.path().join(format!("Screens/{name}.jpg")));
            assert_eq!(isolated_paths, [path]);
        }
    }

    #[test]
    fn a_failed_lock_check_creates_no_thumbnail() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let video = tree.file_with("videos/clip.mp4", "not a video");
        let output = tree.join("videos/Screens/clip.jpg");
        let locks = ActiveLockStore::open_at(tree.join("cli-tools.db"), "thumbs")
            .expect("lock store")
            .with_injected_acquire_failure("lock database is unavailable");

        let error = creator(tree.join("videos"))
            .create_thumbnail(
                &video,
                &output,
                &HashMap::new(),
                &Mutex::new(Vec::new()),
                Some(&locks),
                "1/1",
            )
            .err()
            .expect("a file that could not be locked must be reported");

        assert!(
            format!("{error:#}").contains("lock database is unavailable"),
            "{error:#}"
        );
        assert!(!output.exists());
    }

    #[test]
    fn missing_root_is_an_error() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");

        assert!(creator(temp_directory.path().join("missing")).run().is_err());
    }
}

#[cfg(test)]
mod test_thumbnail_file_discovery {
    use super::*;

    fn config_with_recursion(recurse: bool) -> Config {
        Config {
            cols_landscape: 3,
            cols_portrait: 4,
            dryrun: false,
            font: None,
            font_size: None,
            jobs: 1,
            no_cache: true,
            overwrite: false,
            padding_landscape: 8,
            padding_portrait: 16,
            quality: 2,
            recurse,
            rows_landscape: 4,
            rows_portrait: 3,
            scale_width: 480,
            verbose: false,
        }
    }

    fn creator(root: PathBuf, recurse: bool) -> ThumbnailCreator {
        ThumbnailCreator {
            config: config_with_recursion(recurse),
            root,
            escaped_font: "font.ttf".to_string(),
            quality_str: "2".to_string(),
        }
    }

    #[test]
    fn gathers_supported_single_file_and_rejects_unsupported_file() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        let video = temp_directory.path().join("video.mp4");
        let text = temp_directory.path().join("notes.txt");
        std::fs::write(&video, b"video")?;
        std::fs::write(&text, b"notes")?;

        assert_eq!(creator(video.clone(), false).gather_video_files()?, vec![video]);
        assert!(creator(text, false).gather_video_files().is_err());
        Ok(())
    }

    #[test]
    fn recursion_controls_nested_discovery_and_hidden_directories_are_skipped() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        let scan_root = temp_directory.path().join("videos");
        let nested = scan_root.join("nested");
        let hidden = scan_root.join(".hidden");
        std::fs::create_dir_all(&nested)?;
        std::fs::create_dir(&hidden)?;
        let top = scan_root.join("top.mp4");
        let nested_video = nested.join("nested.mkv");
        std::fs::write(&top, b"top")?;
        std::fs::write(&nested_video, b"nested")?;
        std::fs::write(hidden.join("ignored.mp4"), b"hidden")?;

        assert_eq!(
            creator(scan_root.clone(), false).gather_video_files()?,
            vec![top.clone()]
        );
        let mut expected_recursive = vec![top, nested_video];
        expected_recursive.sort();
        assert_eq!(creator(scan_root, true).gather_video_files()?, expected_recursive);
        Ok(())
    }

    #[test]
    fn missing_path_returns_error() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        assert!(
            creator(temp_directory.path().join("missing"), false)
                .gather_video_files()
                .is_err()
        );
    }

    #[test]
    fn existing_thumbnail_returns_before_video_probe() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        let video = temp_directory.path().join("video.mp4");
        let screens = temp_directory.path().join(SCREENS_DIR_NAME);
        std::fs::write(&video, b"not a real video")?;
        std::fs::create_dir(&screens)?;
        std::fs::write(screens.join("video.jpg"), b"existing")?;
        let creator = creator(video.clone(), false);
        let cached = HashMap::new();
        let newly_probed = Mutex::new(Vec::new());

        creator.create_thumbnail(
            &video,
            &screens.join("video.jpg"),
            &cached,
            &newly_probed,
            None,
            "[1 / 1]",
        )?;

        assert_eq!(std::fs::read(screens.join("video.jpg"))?, b"existing");
        Ok(())
    }

    #[test]
    fn non_recursive_discovery_skips_hidden_files_and_symlinks() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        let visible = temp_directory.path().join("visible.mp4");
        let hidden = temp_directory.path().join(".hidden.mp4");
        std::fs::write(&visible, b"visible")?;
        std::fs::write(&hidden, b"hidden")?;
        // Without the symlink privilege on Windows, the hidden file is still checked.
        cli_tools_common::test_support::create_symlink(&visible, &temp_directory.path().join("link.mp4"));

        let found = creator(temp_directory.path().to_path_buf(), false).gather_video_files()?;
        assert_eq!(found, vec![visible]);
        Ok(())
    }
}

#[cfg(test)]
mod test_thumbnail_paths {
    use super::*;

    #[test]
    fn avoids_collision_between_fallback_full_name_and_nested_extension_stem() {
        let videos = vec![
            PathBuf::from("dir/a.mp4"),
            PathBuf::from("dir/a.mkv"),
            PathBuf::from("dir/a.mp4.mkv"),
        ];

        let paths = thumbnail_paths(&videos);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("dir/Screens/a.mp4.jpg"),
                PathBuf::from("dir/Screens/a.mkv.jpg"),
                PathBuf::from("dir/Screens/a.mp4.mkv.jpg"),
            ]
        );
    }

    #[test]
    fn videos_sharing_a_stem_get_separate_thumbnails() {
        let videos = vec![
            PathBuf::from("/videos/a.mp4"),
            PathBuf::from("/videos/A.mkv"),
            PathBuf::from("/videos/b.mp4"),
            PathBuf::from("/other/a.mp4"),
        ];

        let paths = thumbnail_paths(&videos);

        assert_eq!(
            paths,
            vec![
                PathBuf::from("/videos/Screens/a.mp4.jpg"),
                PathBuf::from("/videos/Screens/A.mkv.jpg"),
                PathBuf::from("/videos/Screens/b.jpg"),
                PathBuf::from("/other/Screens/a.jpg"),
            ]
        );
    }
}
