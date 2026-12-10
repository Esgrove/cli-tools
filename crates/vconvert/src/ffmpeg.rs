//! `FFmpeg` and ffprobe command handling for video conversion.
//!
//! Builds media processing commands, probes stream metadata,
//! runs child processes in isolation, and validates muxed output.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::options::{
    HardwareEncoder, MOVIE_AUDIO_LANGUAGES, MOVIE_SUBTITLE_LANGUAGES, ResolvedEncoder, TARGET_EXTENSION,
};
use crate::types::{Codec, SubtitleFile, VideoInfo};

/// Arguments included in every ffmpeg invocation.
const FFMPEG_DEFAULT_ARGS: &[&str] = &["-hide_banner", "-nostdin", "-stats", "-loglevel", "info", "-y"];

/// Number of additional hardware frames allocated for CUDA filtering.
const CUDA_EXTRA_HARDWARE_FRAMES: &str = "64";

/// Number of frames used by NVENC rate-control lookahead.
const NVENC_LOOKAHEAD_FRAMES: &str = "48";

/// NVENC quality and speed preset used for HEVC conversion.
const NVENC_PRESET: &str = "p5";

/// Minimum ratio of muxed output duration to input duration before deleting any source files.
const MIN_MUX_DURATION_RATIO: f64 = 0.99;

/// Windows API constant for creating a new process group.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Flag set on a forced abort (second Ctrl+C) so any active isolated ffmpeg child is terminated.
static FORCE_ABORT: AtomicBool = AtomicBool::new(false);

/// Count of isolated child commands currently running.
static ACTIVE_COMMANDS: AtomicUsize = AtomicUsize::new(0);

/// Staged temporary output files currently alive in this process, cleaned up on forced abort.
static ACTIVE_STAGED_PATHS: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Active lock store owners `(db_path, owner_id)` released on forced abort.
static ACTIVE_LOCK_OWNERS: LazyLock<Mutex<Vec<(PathBuf, String)>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Polling interval while waiting on an isolated child process.
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Options used to build an ffmpeg HEVC conversion command.
#[derive(Debug, Clone, Copy)]
pub struct ConversionOptions<'a> {
    input: &'a Path,
    output: &'a Path,
    quality_level: u8,
    copy_audio: bool,
    use_cuda_filters: bool,
    movie_mode: bool,
    subtitle_files: &'a [SubtitleFile],
    bit_depth: u8,
    encoder: ResolvedEncoder,
}

/// Summary of internal audio and subtitle streams for movie-mode classification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MovieStreamState {
    /// Whether movie-mode stream filtering would drop any internal audio or subtitle tracks.
    pub(crate) processing_required: bool,
    /// Whether movie-mode stream mapping retains at least one embedded subtitle track.
    pub(crate) has_retained_subtitles: bool,
}

/// Unique language tags of the audio and subtitle streams of one file.
#[derive(Debug, Default, PartialEq, Eq)]
struct MovieStreamLanguages {
    /// Lowercased audio stream language tags, with "und" for untagged streams.
    audio: BTreeSet<String>,
    /// Lowercased subtitle stream language tags, with "und" for untagged streams.
    subtitle: BTreeSet<String>,
}

/// Probed stream language counts and exact raw tag spellings grouped by canonical lowercase tag.
#[derive(Debug, Default, PartialEq, Eq)]
struct ProbedStreamLanguages {
    /// Number of streams per canonical lowercase language tag, with "und" for untagged streams.
    counts: BTreeMap<String, usize>,
    /// Exact raw non-empty language tag spellings present for each canonical lowercase tag.
    raw_tags: BTreeMap<String, BTreeSet<String>>,
}

/// One probed embedded subtitle stream in input stream order.
#[derive(Debug, PartialEq, Eq)]
struct ProbedSubtitleStream {
    /// Lowercased `FFmpeg` subtitle codec name (for example `mov_text`, `subrip`, `ass`, or `hdmv_pgs_subtitle`).
    codec_name: String,
    /// Exact raw non-empty language tag spelling on the stream, if present.
    raw_language: Option<String>,
}

/// Probed embedded subtitle streams together with their grouped language metadata.
#[derive(Debug, Default, PartialEq, Eq)]
struct ProbedSubtitleStreams {
    /// Grouped language counts and exact raw tag spellings for `-map` construction.
    languages: ProbedStreamLanguages,
    /// Subtitle streams in input stream order.
    streams: Vec<ProbedSubtitleStream>,
}

impl<'a> ConversionOptions<'a> {
    /// Create conversion command options using `Nvenc` with CUDA filtering enabled.
    #[cfg(test)]
    pub(crate) const fn new(
        input: &'a Path,
        output: &'a Path,
        quality_level: u8,
        copy_audio: bool,
        movie_mode: bool,
        subtitle_files: &'a [SubtitleFile],
        bit_depth: u8,
    ) -> Self {
        Self::with_encoder(
            input,
            output,
            quality_level,
            copy_audio,
            movie_mode,
            subtitle_files,
            bit_depth,
            HardwareEncoder::Nvenc,
        )
    }

    /// Return options using a different encoder quality level.
    pub(crate) const fn with_quality_level(mut self, quality_level: u8) -> Self {
        self.quality_level = quality_level;
        self
    }

    /// Create conversion command options for a specific hardware encoder selection.
    #[expect(
        clippy::too_many_arguments,
        reason = "the encoder command takes every encoding parameter"
    )]
    pub(crate) const fn with_encoder(
        input: &'a Path,
        output: &'a Path,
        quality_level: u8,
        copy_audio: bool,
        movie_mode: bool,
        subtitle_files: &'a [SubtitleFile],
        bit_depth: u8,
        encoder: HardwareEncoder,
    ) -> Self {
        let resolved = encoder.resolve();
        Self {
            input,
            output,
            quality_level,
            copy_audio,
            use_cuda_filters: matches!(resolved, ResolvedEncoder::Nvenc),
            movie_mode,
            subtitle_files,
            bit_depth,
            encoder: resolved,
        }
    }

    /// Return the resolved hardware encoder for these options.
    pub(crate) const fn encoder(&self) -> ResolvedEncoder {
        self.encoder
    }

    /// Return whether audio stream copy is currently enabled.
    pub(crate) const fn copy_audio(&self) -> bool {
        self.copy_audio
    }

    /// Return whether the conversion keeps the movie mode streams.
    pub(crate) const fn movie_mode(&self) -> bool {
        self.movie_mode
    }

    /// Return options configured for CPU filtering instead of CUDA filtering.
    pub(crate) const fn without_cuda_filters(mut self) -> Self {
        self.use_cuda_filters = false;
        self
    }

    /// Return options transcoding audio to AAC instead of stream-copying.
    pub(crate) const fn without_copy_audio(mut self) -> Self {
        self.copy_audio = false;
        self
    }
}

/// Build the ffmpeg command for an HEVC hardware-accelerated conversion.
///
/// Supports NVIDIA `hevc_nvenc` (with optional CUDA filtering) and Apple Silicon `hevc_videotoolbox`.
/// Movie mode maps selected internal streams and external subtitles.
///
/// # Errors
/// Returns an error if the movie mode stream languages cannot be probed.
pub fn build_conversion_command(options: &ConversionOptions<'_>) -> Result<Command> {
    let mut command = Command::new("ffmpeg");
    command
        .args(FFMPEG_DEFAULT_ARGS)
        .args(["-probesize", "50M", "-analyzeduration", "1M"]);

    let use_cuda = matches!(options.encoder, ResolvedEncoder::Nvenc) && options.use_cuda_filters;
    if use_cuda {
        command.args(["-extra_hw_frames", CUDA_EXTRA_HARDWARE_FRAMES]);
    }

    command.arg("-i").arg(safe_ffmpeg_path(options.input));
    let mut retained_subtitles = Vec::new();
    let probed_subtitles = if options.movie_mode {
        for subtitle_file in options.subtitle_files {
            command.arg("-i").arg(safe_ffmpeg_path(&subtitle_file.path));
        }
        let audio_languages = probe_probed_stream_languages(options.input, "a")?;
        let subtitle_streams = probe_probed_subtitle_streams(options.input)?;
        add_movie_mode_stream_maps(&mut command, &audio_languages, &subtitle_streams.languages);
        add_external_subtitle_maps(
            &mut command,
            options.subtitle_files,
            selected_subtitle_count(&subtitle_streams.languages.counts),
        );
        Some(subtitle_streams)
    } else {
        command.args(["-map", "0:V:0", "-map", "0:a?", "-sn"]);
        None
    };
    if let Some(ref subtitle_streams) = probed_subtitles {
        retained_subtitles = retained_subtitle_streams_in_output_order(subtitle_streams);
    }

    match options.encoder {
        ResolvedEncoder::Nvenc => {
            if use_cuda {
                let pixel_format = if options.bit_depth > 8 { "p010le" } else { "nv12" };
                command.args(["-vf", &format!("hwupload_cuda,scale_cuda=format={pixel_format}")]);
            }
            command
                .args(["-c:v", "hevc_nvenc"])
                .args(["-rc:v", "vbr"])
                .args(["-cq:v", &options.quality_level.to_string()])
                .args(["-preset", NVENC_PRESET])
                .args(["-b:v", "0"])
                .args(["-rc-lookahead", NVENC_LOOKAHEAD_FRAMES])
                .args(["-spatial-aq", "1", "-temporal-aq", "1"]);
            if options.bit_depth > 8 {
                command.args(["-profile:v", "main10", "-pix_fmt", "p010le"]);
            }
        }
        ResolvedEncoder::VideoToolbox => {
            command
                .args(["-c:v", "hevc_videotoolbox"])
                .args(["-q:v", &videotoolbox_quality(options.quality_level).to_string()]);
            if options.bit_depth > 8 {
                command.args(["-profile:v", "main10", "-pix_fmt", "p010le"]);
            } else {
                command.args(["-pix_fmt", "yuv420p"]);
            }
        }
    }

    let is_mp4 = cli_tools_common::path_to_file_extension_string(options.output) == TARGET_EXTENSION;
    if is_mp4 {
        command.args(["-tag:v", "hvc1"]);
        if !options.movie_mode {
            command.args(["-movflags", "+faststart"]);
        }
    }

    if options.movie_mode {
        add_movie_mode_passthrough_codecs(&mut command);
        add_matroska_subtitle_codec_overrides(&mut command, options.output, &retained_subtitles);
    } else if options.copy_audio {
        command.args(["-c:a", "copy"]);
    } else {
        command.args(["-c:a", "aac", "-b:a", "128k"]);
    }

    command.arg(safe_ffmpeg_path(options.output));
    Ok(command)
}

/// Map NVENC constant-quality value (lower = better, 1..51) to `VideoToolbox` `-q:v` (higher = better, 1..100).
#[must_use]
pub fn videotoolbox_quality(cq_level: u8) -> u8 {
    let mapped = f64::from(cq_level).mul_add(-1.4, 100.0);
    mapped.round().clamp(1.0, 100.0) as u8
}

/// Build an ffmpeg command that embeds external subtitles without converting video.
///
/// # Errors
/// Returns an error if the stream languages of the input cannot be probed.
pub fn build_subtitle_mux_command(input: &Path, output: &Path, subtitle_files: &[SubtitleFile]) -> Result<Command> {
    build_movie_mux_command(input, output, subtitle_files, false, None)
}

/// Build a movie stream copy, optionally transcoding audio when remuxing to MP4.
pub(crate) fn build_movie_mux_command(
    input: &Path,
    output: &Path,
    subtitle_files: &[SubtitleFile],
    transcode_audio: bool,
    codec: Option<Codec>,
) -> Result<Command> {
    let mut command = Command::new("ffmpeg");
    command.args(FFMPEG_DEFAULT_ARGS).arg("-i").arg(safe_ffmpeg_path(input));
    for subtitle_file in subtitle_files {
        command.arg("-i").arg(safe_ffmpeg_path(&subtitle_file.path));
    }

    let audio_languages = probe_probed_stream_languages(input, "a")?;
    let subtitle_streams = probe_probed_subtitle_streams(input)?;
    let retained_subtitles = retained_subtitle_streams_in_output_order(&subtitle_streams);
    add_movie_mode_stream_maps(&mut command, &audio_languages, &subtitle_streams.languages);
    add_external_subtitle_maps(
        &mut command,
        subtitle_files,
        selected_subtitle_count(&subtitle_streams.languages.counts),
    );
    command.args(["-c", "copy"]);
    add_matroska_subtitle_codec_overrides(&mut command, output, &retained_subtitles);
    if transcode_audio {
        command.args(["-c:a", "aac", "-b:a", "128k"]);
    }
    if cli_tools_common::path_to_file_extension_string(output) == TARGET_EXTENSION {
        command.args(["-movflags", "+faststart"]);
        if codec == Some(Codec::X265) {
            command.args(["-tag:v", "hvc1"]);
        }
    }
    command.arg(safe_ffmpeg_path(output));
    Ok(command)
}

/// Build an ffmpeg command that remuxes the primary video and all audio streams.
#[must_use]
pub fn build_remux_command(input: &Path, output: &Path, transcode_audio: bool, codec: Codec) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(FFMPEG_DEFAULT_ARGS)
        .arg("-i")
        .arg(safe_ffmpeg_path(input))
        .args([
            "-map", "0:v:0", "-map", "0:a?", "-map", "-0:t", "-map", "-0:d", "-sn", "-c:v", "copy",
        ]);

    if transcode_audio {
        command.args(["-c:a", "aac", "-b:a", "128k"]);
    } else {
        command.args(["-c:a", "copy"]);
    }

    command.args(["-movflags", "+faststart"]);
    if codec == Codec::X265 {
        command.args(["-tag:v", "hvc1"]);
    }
    command.arg(safe_ffmpeg_path(output));
    command
}

/// Request immediate termination of any active isolated ffmpeg child process.
pub fn request_force_abort() {
    FORCE_ABORT.store(true, Ordering::SeqCst);
}

/// Return whether any isolated ffmpeg child process is still running.
#[must_use]
pub fn has_active_command() -> bool {
    ACTIVE_COMMANDS.load(Ordering::SeqCst) > 0
}

/// Register a staged temporary output path for removal if a forced abort skips normal `Drop` cleanup.
pub(crate) fn register_staged_path(path: PathBuf) {
    let mut paths = ACTIVE_STAGED_PATHS.lock().unwrap_or_else(PoisonError::into_inner);
    paths.push(path);
}

/// Unregister a staged temporary output path once it has been published or dropped normally.
pub(crate) fn unregister_staged_path(path: &Path) {
    let mut paths = ACTIVE_STAGED_PATHS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(pos) = paths.iter().position(|existing| existing == path) {
        paths.swap_remove(pos);
    }
}

/// Register a lock owner so forced abort releases its `active_locks` rows before exiting.
pub(crate) fn register_lock_owner(db_path: PathBuf, owner_id: String) {
    let mut owners = ACTIVE_LOCK_OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
    owners.push((db_path, owner_id));
}

/// Unregister a lock owner once its conversion run has exited cleanly.
pub(crate) fn unregister_lock_owner(owner_id: &str) {
    let mut owners = ACTIVE_LOCK_OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
    owners.retain(|(_, existing)| existing != owner_id);
}

/// Remove any registered staged temporary outputs and release active locks before a forced exit.
pub fn cleanup_registered_resources() {
    let staged_paths: Vec<PathBuf> = {
        let mut paths = ACTIVE_STAGED_PATHS.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *paths)
    };
    for path in staged_paths {
        let _ = std::fs::remove_file(&path);
    }

    let owners: Vec<(PathBuf, String)> = {
        let mut list = ACTIVE_LOCK_OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *list)
    };
    for (db_path, owner_id) in owners {
        let _ = cli_tools_db::locks::release_owner_in_db(&db_path, &owner_id);
        let _ = crate::database::Database::release_all_pending_claims_in_db(&db_path, &owner_id);
    }
}

/// Probe video metadata from the first real video stream in a media file.
///
/// # Errors
/// Returns an error if ffprobe cannot be run or its output has no usable video stream.
pub fn probe_video_info(path: &Path) -> Result<VideoInfo> {
    let input_path = ffmpeg_input_path(path);
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=codec_name,bit_rate,width,height,r_frame_rate,avg_frame_rate,pix_fmt,bits_per_raw_sample:stream_tags=BPS,BPS-eng,rotate:stream_side_data=rotation:format=bit_rate,size,duration",
            "-output_format",
            "default=nokey=0:noprint_wrappers=1",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!("ffprobe failed: {}", stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    VideoInfo::from_ffprobe_output(&stdout, &stderr, path)
}

/// Probe the primary video stream (`V:0`) duration in seconds, never falling back to container duration.
///
/// Checks `stream=duration` and `TAG:DURATION` / `TAG:DURATION-eng` first,
/// then falls back to scanning video packet timestamps (`packet=pts_time,dts_time,duration_time`)
/// when the container omits stream duration.
///
/// # Errors
/// Returns an error if `ffprobe` fails or no finite positive primary video duration can be established.
pub(crate) fn probe_video_stream_duration(path: &Path) -> Result<f64> {
    let input_path = ffmpeg_input_path(path);
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=duration:stream_tags=DURATION,DURATION-eng",
            "-output_format",
            "default=nokey=0:noprint_wrappers=1",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe for primary video duration")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!("ffprobe failed while probing video stream duration: {}", stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(duration) = parse_stream_duration_output(&stdout) {
        return Ok(duration);
    }

    let packet_output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "V:0",
            "-show_entries",
            "packet=pts_time,dts_time,duration_time",
            "-output_format",
            "compact=p=0",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe for video packet timing")?;

    let packet_stderr = String::from_utf8_lossy(&packet_output.stderr);
    if !packet_output.status.success() {
        anyhow::bail!(
            "ffprobe failed while probing video packet timing: {}",
            packet_stderr.trim()
        );
    }

    let packet_stdout = String::from_utf8_lossy(&packet_output.stdout);
    parse_packet_timeline_duration(&packet_stdout)
        .ok_or_else(|| anyhow::anyhow!("Could not verify primary video stream duration for {}", path.display()))
}

/// Check that an output is not shorter than its input beyond the allowed ratio and allowance.
///
/// An input or output without a finite positive duration fails, since a truncated output could not be told apart.
///
/// # Errors
/// Returns an error describing the unknown duration or the shortfall.
pub(crate) fn check_output_duration(
    input_duration: f64,
    output_duration: f64,
    min_ratio: f64,
    allowance_secs: f64,
) -> Result<()> {
    if !input_duration.is_finite() || input_duration <= 0.0 {
        anyhow::bail!("Original duration is unknown, so the output length cannot be validated");
    }
    if !output_duration.is_finite() || output_duration <= 0.0 {
        anyhow::bail!("Output video duration is unknown, so the output length cannot be validated");
    }
    if output_duration + allowance_secs < input_duration * min_ratio {
        anyhow::bail!(
            "Output duration {output_duration:.1}s is less than {:.0}% of original {input_duration:.1}s",
            min_ratio * 100.0
        );
    }
    Ok(())
}

/// Probe unique language tags for one ffmpeg stream type.
///
/// # Errors
/// Returns an error if ffprobe cannot be run or fails.
pub fn probe_stream_languages(input: &Path, stream_type: &str) -> Result<BTreeSet<String>> {
    Ok(probe_stream_language_counts(input, stream_type)?.into_keys().collect())
}

/// Return whether applying movie-mode stream maps would remove any internal tracks.
///
/// # Errors
/// Returns an error if the stream languages cannot be probed.
pub fn movie_stream_processing_required(input: &Path) -> Result<bool> {
    Ok(probe_movie_stream_state(input)?.processing_required)
}

/// Probe internal audio and subtitle streams to determine movie-mode filtering and container needs.
///
/// # Errors
/// Returns an error if the stream languages cannot be probed.
pub(crate) fn probe_movie_stream_state(input: &Path) -> Result<MovieStreamState> {
    let languages = probe_movie_stream_languages(input)?;
    let processing_required = stream_languages_require_movie_processing(&languages.audio, &languages.subtitle);
    let has_retained_subtitles = languages
        .subtitle
        .iter()
        .any(|language| MOVIE_SUBTITLE_LANGUAGES.contains(&language.as_str()));
    Ok(MovieStreamState {
        processing_required,
        has_retained_subtitles,
    })
}

/// Validate subtitle mux output before deleting or replacing any source files.
///
/// Returns the probed [`VideoInfo`] of the validated output so callers can cache it.
///
/// # Errors
/// Returns an error describing why the output cannot replace the input.
pub fn validate_mux_output(input: &Path, output: &Path, _input_info: &VideoInfo) -> Result<VideoInfo> {
    let output_info = probe_video_info(output).context("Failed to get subtitle mux output info")?;
    let input_video_duration =
        probe_video_stream_duration(input).context("Failed to verify original primary video stream duration")?;
    let output_video_duration =
        probe_video_stream_duration(output).context("Failed to verify muxed primary video stream duration")?;
    check_output_duration(input_video_duration, output_video_duration, MIN_MUX_DURATION_RATIO, 0.0)
        .context("Muxed output failed duration validation")?;

    let input_audio_streams = probe_stream_count(input, "a")?;
    if input_audio_streams > 0 {
        let output_audio_streams = probe_stream_count(output, "a")?;
        if output_audio_streams == 0 {
            anyhow::bail!(
                "Muxed output has no audio streams, but input has {}",
                cli_tools_common::count_label(input_audio_streams, "audio stream", "audio streams")
            );
        }
    }

    Ok(output_info)
}

/// Run a command in a new process group so Ctrl+C remains under the parent process's control.
///
/// When [`request_force_abort`] is called while the child is running, the child is killed cleanly
/// before returning an `Interrupted` error so callers can remove partial output files.
///
/// # Errors
/// Returns an error if the command cannot be started, is aborted, or cannot be waited on.
pub fn run_command_isolated(command: &mut Command) -> std::io::Result<ExitStatus> {
    #[cfg(windows)]
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.stdout(child_output()).stderr(child_output()).spawn()?;
    ACTIVE_COMMANDS.fetch_add(1, Ordering::SeqCst);
    let result = loop {
        if FORCE_ABORT.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            break Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Command terminated by forced abort",
            ));
        }
        if let Some(status) = child.try_wait()? {
            break Ok(status);
        }
        std::thread::sleep(CHILD_POLL_INTERVAL);
    };
    ACTIVE_COMMANDS.fetch_sub(1, Ordering::SeqCst);
    result
}

/// Verify that if `input` has audio streams, `output` also preserves at least one audio stream.
///
/// # Errors
/// Returns an error if probing fails or if audio streams were lost.
pub(crate) fn validate_audio_preserved(input: &Path, output: &Path) -> Result<()> {
    let input_audio_streams = probe_stream_count(input, "a")?;
    if input_audio_streams > 0 {
        let output_audio_streams = probe_stream_count(output, "a")?;
        if output_audio_streams == 0 {
            anyhow::bail!(
                "Output has no audio streams, but input has {}",
                cli_tools_common::count_label(input_audio_streams, "audio stream", "audio streams")
            );
        }
    }
    Ok(())
}

/// Probe how many streams of one ffmpeg stream type exist in a file.
pub(crate) fn probe_stream_count(input: &Path, stream_type: &str) -> Result<usize> {
    let input_path = ffmpeg_input_path(input);
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            stream_type,
            "-show_entries",
            "stream=index",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!("ffprobe failed while counting {stream_type} streams: {}", stderr.trim());
    }

    Ok(count_stream_lines(&String::from_utf8_lossy(&output.stdout)))
}

/// Verify the output contains the expected retained embedded subtitles and every muxed sidecar.
pub(crate) fn validate_movie_subtitles(input: &Path, output: &Path, sidecars: &[SubtitleFile]) -> Result<()> {
    let mut expected_named = probe_stream_language_counts(input, "s")?;
    expected_named.retain(|language, _| MOVIE_SUBTITLE_LANGUAGES.contains(&language.as_str()));
    let retained_embedded_total: usize = expected_named.values().sum();
    let mut expected_sidecar_tracks = 0usize;
    for sidecar in sidecars {
        let track_count = external_subtitle_stream_count(sidecar);
        expected_sidecar_tracks += track_count;
        if track_count == 1
            && let Some(language) = sidecar.language()
        {
            *expected_named.entry(language.to_owned()).or_default() += 1;
        }
    }

    let actual = probe_stream_language_counts(output, "s")?;
    let actual_total: usize = actual.values().sum();
    let expected_min_total = retained_embedded_total + expected_sidecar_tracks;
    if actual_total < expected_min_total {
        anyhow::bail!("Output has {actual_total} subtitle tracks, expected at least {expected_min_total}");
    }
    for (language, count) in expected_named {
        if actual.get(&language).copied().unwrap_or_default() < count {
            anyhow::bail!("Output is missing expected {language} subtitle tracks");
        }
    }
    Ok(())
}

/// Output stream for an isolated child process.
///
/// The child shares the terminal, so ffmpeg can show its progress.
/// Unit tests discard the output instead, since the test harness cannot capture a child's output.
fn child_output() -> Stdio {
    if cfg!(test) { Stdio::null() } else { Stdio::inherit() }
}

/// Normalize a local file path for passing to `ffmpeg` or `ffprobe` when it could be misread as an option or protocol.
///
/// Relative paths starting with `-` or containing `:` get a `./` prefix.
/// Plain relative and absolute paths stay unchanged.
#[must_use]
fn safe_ffmpeg_path(path: &Path) -> PathBuf {
    if path.is_relative() && !path.starts_with(".") {
        let text = path.to_string_lossy();
        if text.starts_with('-') || text.contains(':') {
            return Path::new(".").join(path);
        }
    }
    path.to_path_buf()
}

/// Normalize a local file path for passing to `ffprobe` as an input argument.
#[must_use]
fn ffmpeg_input_path(path: &Path) -> PathBuf {
    cli_tools_media::video_info::ffmpeg_input_path(path)
}

/// Probe stream language counts and exact raw spellings for one ffmpeg stream type.
fn probe_probed_stream_languages(input: &Path, stream_type: &str) -> Result<ProbedStreamLanguages> {
    let input_path = ffmpeg_input_path(input);
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            stream_type,
            "-show_entries",
            "stream=index:stream_tags=language",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!(
            "ffprobe failed while probing {stream_type} stream languages: {}",
            stderr.trim()
        );
    }

    Ok(parse_probed_stream_languages(&String::from_utf8_lossy(&output.stdout)))
}

/// Count each language separately, including multiple tracks with the same tag.
fn probe_stream_language_counts(input: &Path, stream_type: &str) -> Result<BTreeMap<String, usize>> {
    Ok(probe_probed_stream_languages(input, stream_type)?.counts)
}

/// Probe embedded subtitle codecs and language tags in input stream order.
fn probe_probed_subtitle_streams(input: &Path) -> Result<ProbedSubtitleStreams> {
    let input_path = ffmpeg_input_path(input);
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream=index,codec_name:stream_tags=language",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!("ffprobe failed while probing subtitle streams: {}", stderr.trim());
    }

    Ok(parse_probed_subtitle_streams(&String::from_utf8_lossy(&output.stdout)))
}

/// Parse `index,codec_name,language` lines from ffprobe into ordered subtitle streams and grouped languages.
fn parse_probed_subtitle_streams(stdout: &str) -> ProbedSubtitleStreams {
    let mut probed = ProbedSubtitleStreams::default();
    for line in stdout.lines().map(str::trim) {
        let mut fields = line.splitn(3, ',');
        let index = fields.next().unwrap_or_default();
        if index.trim().parse::<usize>().is_err() {
            continue;
        }
        let codec_name = fields.next().unwrap_or_default().trim().to_ascii_lowercase();
        let raw_language = fields.next().unwrap_or_default().trim();
        let canonical = normalized_language_tag(raw_language);
        *probed.languages.counts.entry(canonical.clone()).or_default() += 1;
        let raw_language = if raw_language.is_empty() {
            None
        } else {
            probed
                .languages
                .raw_tags
                .entry(canonical)
                .or_default()
                .insert(raw_language.to_owned());
            Some(raw_language.to_owned())
        };
        probed.streams.push(ProbedSubtitleStream {
            codec_name,
            raw_language,
        });
    }
    probed
}

/// Parse `index,language` lines from ffprobe into canonical counts and exact raw tag spellings.
fn parse_probed_stream_languages(stdout: &str) -> ProbedStreamLanguages {
    let mut probed = ProbedStreamLanguages::default();
    for line in stdout.lines().map(str::trim) {
        let (index, raw_language) = line.split_once(',').unwrap_or((line, ""));
        if index.trim().parse::<usize>().is_err() {
            continue;
        }
        let trimmed = raw_language.trim();
        let canonical = normalized_language_tag(trimmed);
        *probed.counts.entry(canonical.clone()).or_default() += 1;
        if !trimmed.is_empty() {
            probed.raw_tags.entry(canonical).or_default().insert(trimmed.to_owned());
        }
    }
    probed
}

/// Parse `index,language` lines from ffprobe, lowercasing tags and using `"und"` for untagged streams.
#[cfg(test)]
fn parse_stream_language_counts(stdout: &str) -> BTreeMap<String, usize> {
    parse_probed_stream_languages(stdout).counts
}

/// Probe the audio and subtitle stream languages with one ffprobe run.
fn probe_movie_stream_languages(input: &Path) -> Result<MovieStreamLanguages> {
    let input_path = ffmpeg_input_path(input);
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=index,codec_type:stream_tags=language",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(&input_path)
        .output()
        .context("Failed to execute ffprobe")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "ffprobe failed while probing audio and subtitle stream languages: {}",
            stderr.trim()
        );
    }

    Ok(parse_movie_stream_languages(&String::from_utf8_lossy(&output.stdout)))
}

/// Parse `index,codec_type,language` lines from ffprobe into the audio and subtitle languages.
///
/// Tags are lowercased and untagged streams are "und", the same as `parse_stream_language_counts`.
/// Lines without a numeric index and streams of other types are ignored.
fn parse_movie_stream_languages(stdout: &str) -> MovieStreamLanguages {
    let mut languages = MovieStreamLanguages::default();
    for line in stdout.lines().map(str::trim) {
        let mut fields = line.splitn(3, ',');
        let index = fields.next().unwrap_or_default();
        if index.trim().parse::<usize>().is_err() {
            continue;
        }
        let stream_languages = match fields.next().unwrap_or_default().trim() {
            "audio" => &mut languages.audio,
            "subtitle" => &mut languages.subtitle,
            _ => continue,
        };
        stream_languages.insert(normalized_language_tag(fields.next().unwrap_or_default()));
    }
    languages
}

/// Lowercase a stream language tag, using "und" for an empty tag.
fn normalized_language_tag(language: &str) -> String {
    let language = language.trim();
    if language.is_empty() {
        "und".to_owned()
    } else {
        language.to_ascii_lowercase()
    }
}

/// Count the non-empty stream index lines in ffprobe output.
fn count_stream_lines(stdout: &str) -> usize {
    stdout.lines().filter(|line| !line.trim().is_empty()).count()
}

/// Return whether movie-mode stream maps would remove any internal audio or subtitle tracks.
fn stream_languages_require_movie_processing(
    audio_languages: &BTreeSet<String>,
    subtitle_languages: &BTreeSet<String>,
) -> bool {
    let has_preferred_audio = audio_languages
        .iter()
        .any(|language| MOVIE_AUDIO_LANGUAGES.contains(&language.as_str()));

    let removes_audio = has_preferred_audio
        && audio_languages
            .iter()
            .any(|language| !MOVIE_AUDIO_LANGUAGES.contains(&language.as_str()));

    let removes_subtitles = subtitle_languages
        .iter()
        .any(|language| !MOVIE_SUBTITLE_LANGUAGES.contains(&language.as_str()));

    removes_audio || removes_subtitles
}

/// Add movie-mode stream mapping for real video streams and selected language tracks.
///
/// Each preferred language maps every exact raw tag spelling found in the input,
/// since `ffmpeg` metadata stream specifiers compare tag values case-sensitively.
fn add_movie_mode_stream_maps(
    command: &mut Command,
    audio_languages: &ProbedStreamLanguages,
    subtitle_languages: &ProbedStreamLanguages,
) {
    command.args(["-map", "0:V"]);

    let mut mapped_audio = false;
    for &language in MOVIE_AUDIO_LANGUAGES {
        if let Some(raw_tags) = audio_languages.raw_tags.get(language) {
            for raw_tag in raw_tags {
                command.arg("-map").arg(format!("0:a:m:language:{raw_tag}"));
                mapped_audio = true;
            }
        }
    }
    if !mapped_audio {
        command.args(["-map", "0:a?"]);
    }

    for &language in MOVIE_SUBTITLE_LANGUAGES {
        if let Some(raw_tags) = subtitle_languages.raw_tags.get(language) {
            for raw_tag in raw_tags {
                command.arg("-map").arg(format!("0:s:m:language:{raw_tag}"));
            }
        }
    }

    command.args(["-map_metadata", "0", "-map_chapters", "0"]);
}

/// Configure movie-mode audio and subtitle streams for passthrough.
fn add_movie_mode_passthrough_codecs(command: &mut Command) {
    command.args(["-c:a", "copy", "-c:s", "copy"]);
}

/// Return retained embedded subtitle streams in the exact output order produced by movie-mode `-map` arguments.
fn retained_subtitle_streams_in_output_order(probed: &ProbedSubtitleStreams) -> Vec<&ProbedSubtitleStream> {
    let mut retained = Vec::new();
    for &language in MOVIE_SUBTITLE_LANGUAGES {
        if let Some(raw_tags) = probed.languages.raw_tags.get(language) {
            for raw_tag in raw_tags {
                for stream in &probed.streams {
                    if stream.raw_language.as_deref() == Some(raw_tag.as_str()) {
                        retained.push(stream);
                    }
                }
            }
        }
    }
    retained
}

/// Transcode retained embedded subtitle streams whose codec Matroska cannot copy.
///
/// Only incompatible text streams such as MP4 `mov_text` are transcoded to `srt` by output subtitle index,
/// leaving compatible embedded text or image subtitles and external sidecars stream-copied.
fn add_matroska_subtitle_codec_overrides(
    command: &mut Command,
    output: &Path,
    retained_subtitles: &[&ProbedSubtitleStream],
) {
    if cli_tools_common::path_to_file_extension_string(output) != "mkv" {
        return;
    }
    for (output_index, stream) in retained_subtitles.iter().enumerate() {
        if matches!(stream.codec_name.as_str(), "mov_text" | "tx3g") {
            command.arg(format!("-c:s:{output_index}")).arg("srt");
        }
    }
}

/// Count retained embedded subtitle tracks to locate the first sidecar output stream.
fn selected_subtitle_count(subtitle_counts: &BTreeMap<String, usize>) -> usize {
    MOVIE_SUBTITLE_LANGUAGES
        .iter()
        .filter_map(|language| subtitle_counts.get(*language))
        .sum()
}

/// Count how many subtitle tracks an external sidecar contributes to the output.
///
/// Single-track text subtitles contribute one stream.
/// `VobSub` `.idx` files can declare multiple `id:` tracks, falling back to `ffprobe` and then 1.
fn external_subtitle_stream_count(subtitle_file: &SubtitleFile) -> usize {
    let is_vobsub = subtitle_file.paired_sub_path.is_some() || subtitle_file.extension == "idx";
    if !is_vobsub {
        return 1;
    }
    if let Ok(bytes) = std::fs::read(&subtitle_file.path) {
        let idx_tracks = count_vobsub_idx_tracks(&String::from_utf8_lossy(&bytes));
        if idx_tracks > 0 {
            return idx_tracks;
        }
        if let Ok(probed) = probe_stream_count(&subtitle_file.path, "s")
            && probed > 0
        {
            return probed;
        }
    }
    1
}

/// Count track header lines (`id: ...`) in a `VobSub` `.idx` file.
fn count_vobsub_idx_tracks(contents: &str) -> usize {
    contents
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.len() >= 3
                && trimmed
                    .get(..3)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("id:"))
        })
        .count()
}

/// Map external subtitle sidecars and set inferred output languages.
///
/// Paired `VobSub` `.idx`/`.sub` files may contain multiple language tracks, so all tracks are mapped with `:s`
/// and subsequent output subtitle indices advance by each sidecar's stream count.
/// Single-track text subtitles map `:s:0` and tag their inferred language when known.
fn add_external_subtitle_maps(command: &mut Command, subtitle_files: &[SubtitleFile], first_output_index: usize) {
    let mut next_output_index = first_output_index;
    for (offset, subtitle_file) in subtitle_files.iter().enumerate() {
        let is_vobsub = subtitle_file.paired_sub_path.is_some() || subtitle_file.extension == "idx";
        let stream_count = external_subtitle_stream_count(subtitle_file);
        if is_vobsub {
            command.arg("-map").arg(format!("{}:s", offset + 1));
        } else {
            command.arg("-map").arg(format!("{}:s:0", offset + 1));
        }
        if stream_count == 1
            && let Some(language) = subtitle_file.language()
        {
            command
                .arg(format!("-metadata:s:s:{next_output_index}"))
                .arg(format!("language={language}"));
        }
        next_output_index += stream_count;
    }
}

/// Parse primary video stream duration from `ffprobe` `default=nokey=0:noprint_wrappers=1` output.
///
/// Prefers explicit numeric `duration=` over `TAG:DURATION*=` (`HH:MM:SS.frac`), ignoring `N/A`,
/// non-finite, or non-positive values.
fn parse_stream_duration_output(stdout: &str) -> Option<f64> {
    let mut numeric_duration: Option<f64> = None;
    let mut tag_duration: Option<f64> = None;

    for line in stdout.lines() {
        let Some((key, raw_value)) = line.trim().split_once('=') else {
            continue;
        };
        let value = raw_value.trim();
        if key == "duration" {
            if let Ok(seconds) = value.parse::<f64>()
                && seconds.is_finite()
                && seconds > 0.0
            {
                numeric_duration = Some(seconds);
            }
        } else if key.to_ascii_uppercase().starts_with("TAG:DURATION")
            && tag_duration.is_none()
            && let Some(seconds) = parse_hms_duration(value)
        {
            tag_duration = Some(seconds);
        }
    }

    numeric_duration.or(tag_duration)
}

/// Parse an `HH:MM:SS(.frac)` Matroska `TAG:DURATION` string into seconds.
fn parse_hms_duration(text: &str) -> Option<f64> {
    let mut parts = text.trim().split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if !(hours.is_finite() && minutes.is_finite() && seconds.is_finite())
        || hours < 0.0
        || minutes < 0.0
        || seconds < 0.0
    {
        return None;
    }
    let total = hours.mul_add(3600.0, minutes.mul_add(60.0, seconds));
    (total.is_finite() && total > 0.0).then_some(total)
}

/// Derive the primary video stream timeline duration from `ffprobe` `compact=p=0` packet timing output.
fn parse_packet_timeline_duration(stdout: &str) -> Option<f64> {
    let mut min_start: Option<f64> = None;
    let mut max_end: Option<f64> = None;
    let mut duration_sum = 0.0_f64;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut pts_time: Option<f64> = None;
        let mut dts_time: Option<f64> = None;
        let mut duration_time: Option<f64> = None;

        for field in trimmed.split('|') {
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            let parsed = value.trim().parse::<f64>().ok().filter(|number| number.is_finite());
            match key.trim() {
                "pts_time" => pts_time = parsed,
                "dts_time" => dts_time = parsed,
                "duration_time" => duration_time = parsed.filter(|number| *number > 0.0),
                _ => {}
            }
        }

        if let Some(duration) = duration_time {
            duration_sum += duration;
        }
        if let Some(start) = pts_time.or(dts_time) {
            min_start = Some(min_start.map_or(start, |current| current.min(start)));
            let end = start + duration_time.unwrap_or(0.0);
            max_end = Some(max_end.map_or(end, |current| current.max(end)));
        }
    }

    if let (Some(start), Some(end)) = (min_start, max_end) {
        let span = end - start;
        if span.is_finite() && span > 0.0 {
            return Some(span);
        }
    }

    (duration_sum.is_finite() && duration_sum > 0.0).then_some(duration_sum)
}

#[cfg(test)]
mod test_helpers {
    use super::*;

    /// Collect a command's arguments as owned strings for assertions.
    pub fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    /// Return whether adjacent command arguments contain an option and value pair.
    pub fn has_arg_pair(args: &[String], option: &str, value: &str) -> bool {
        args.windows(2).any(|pair| pair[0] == option && pair[1] == value)
    }
}

#[cfg(test)]
mod test_output_duration {
    use super::*;

    #[test]
    fn an_unknown_input_duration_fails_validation() {
        assert!(check_output_duration(0.0, 30.0, 0.98, 0.5).is_err());
    }

    #[test]
    fn a_truncated_output_fails_and_a_complete_one_passes() {
        assert!(check_output_duration(60.0, 30.0, 0.98, 0.5).is_err());
        assert!(check_output_duration(60.0, 59.5, 0.98, 0.5).is_ok());
        assert!(check_output_duration(60.0, f64::NAN, 0.98, 0.5).is_err());
        assert!(check_output_duration(60.0, f64::INFINITY, 0.98, 0.5).is_err());
        assert!(check_output_duration(60.0, 0.0, 0.98, 0.5).is_err());
        assert!(check_output_duration(f64::INFINITY, 60.0, 0.98, 0.5).is_err());
    }

    #[test]
    fn parses_stream_duration_tags_and_packet_timelines() {
        assert_eq!(parse_stream_duration_output("duration=600.25\n"), Some(600.25));
        assert_eq!(
            parse_stream_duration_output("duration=N/A\nTAG:DURATION=00:10:00.500000000\n"),
            Some(600.5)
        );
        assert_eq!(parse_stream_duration_output("duration=N/A\n"), None);
        assert_eq!(
            parse_packet_timeline_duration(
                "pts_time=10.0|dts_time=10.0|duration_time=0.04\n\
                 pts_time=609.96|dts_time=609.96|duration_time=0.04\n"
            ),
            Some(600.0)
        );
        assert_eq!(
            parse_packet_timeline_duration("pts_time=N/A|dts_time=N/A|duration_time=N/A\n"),
            None
        );
    }
}

#[cfg(test)]
mod test_ffprobe_output_parsing {
    use super::*;

    #[test]
    fn collects_unique_languages_and_marks_untagged_streams() {
        let languages = parse_stream_language_counts("1,eng\n2,fin\n3,eng\n4,\n5\n")
            .into_keys()
            .collect::<BTreeSet<_>>();

        assert_eq!(
            languages,
            BTreeSet::from(["eng".to_string(), "fin".to_string(), "und".to_string()])
        );
    }

    #[test]
    fn trims_whitespace_around_language_tags() {
        let languages = parse_stream_language_counts("  1, jpn  \r\n")
            .into_keys()
            .collect::<BTreeSet<_>>();

        assert_eq!(languages, BTreeSet::from(["jpn".to_string()]));
    }

    #[test]
    fn no_streams_gives_no_languages() {
        assert!(parse_stream_language_counts("").is_empty());
    }

    #[test]
    fn counts_only_non_empty_stream_lines() {
        assert_eq!(count_stream_lines("1\n2\n\n  \n3\n"), 3);
        assert_eq!(count_stream_lines(""), 0);
    }

    #[test]
    fn probing_a_rotated_video_reports_the_same_size_as_the_shared_probe() {
        if !cli_tools_common::command_exists("ffmpeg") || !cli_tools_common::command_exists("ffprobe") {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let video = directory.path().join("portrait.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-display_rotation",
                "90",
                "-f",
                "lavfi",
            ])
            .args(["-i", "color=c=black:s=320x180:d=1", "-c:v", "mpeg4", "-y"])
            .arg(&video)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg should generate a rotated sample video");

        let info = probe_video_info(&video).unwrap();
        let shared = cli_tools_media::video_info::VideoInfo::from_path(&video)
            .unwrap()
            .resolution
            .unwrap();

        assert_eq!((info.width, info.height), (shared.width, shared.height));
        assert_eq!((info.width, info.height), (180, 320));
    }
}

#[cfg(test)]
mod test_stream_languages_require_movie_processing {
    use super::*;

    #[test]
    fn allowed_movie_stream_languages_do_not_require_processing() {
        let audio_languages = BTreeSet::from(["eng".to_string(), "fra".to_string()]);
        let subtitle_languages = BTreeSet::from(["eng".to_string(), "fin".to_string()]);

        assert!(!stream_languages_require_movie_processing(
            &audio_languages,
            &subtitle_languages,
        ));
    }

    #[test]
    fn disallowed_movie_stream_languages_require_processing() {
        let audio_languages = BTreeSet::from(["eng".to_string(), "ger".to_string()]);
        let subtitle_languages = BTreeSet::from(["eng".to_string(), "spa".to_string()]);

        assert!(stream_languages_require_movie_processing(
            &audio_languages,
            &subtitle_languages,
        ));
    }

    #[test]
    fn fallback_audio_languages_do_not_require_ineffective_processing() {
        let audio_languages = BTreeSet::from(["ger".to_string(), "und".to_string()]);
        let subtitle_languages = BTreeSet::new();

        assert!(!stream_languages_require_movie_processing(
            &audio_languages,
            &subtitle_languages,
        ));
    }

    #[test]
    fn disallowed_subtitle_language_requires_processing_without_audio_changes() {
        let audio_languages = BTreeSet::from(["eng".to_string()]);
        let subtitle_languages = BTreeSet::from(["spa".to_string()]);

        assert!(stream_languages_require_movie_processing(
            &audio_languages,
            &subtitle_languages,
        ));
    }
}

#[cfg(test)]
mod test_movie_stream_languages {
    use super::*;

    /// A language set from string literals.
    fn languages(tags: &[&str]) -> BTreeSet<String> {
        tags.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn mixed_stream_types_are_split_by_codec_type() {
        let parsed = parse_movie_stream_languages(
            "0,video\n1,audio,eng\n2,audio,fin\n3,subtitle,swe\n4,data\n5,attachment,eng\n6,subtitle,eng\n",
        );

        assert_eq!(parsed.audio, languages(&["eng", "fin"]));
        assert_eq!(parsed.subtitle, languages(&["eng", "swe"]));
    }

    #[test]
    fn missing_tags_are_undetermined() {
        let parsed = parse_movie_stream_languages("0,video\n1,audio\n2,audio,\n3,subtitle, \n");

        assert_eq!(parsed.audio, languages(&["und"]));
        assert_eq!(parsed.subtitle, languages(&["und"]));
    }

    #[test]
    fn uppercase_tags_are_lowercased() {
        let parsed = parse_movie_stream_languages("1,audio,ENG\r\n2,subtitle,Fin\r\n");

        assert_eq!(parsed.audio, languages(&["eng"]));
        assert_eq!(parsed.subtitle, languages(&["fin"]));
    }

    #[test]
    fn empty_output_has_no_languages() {
        assert_eq!(parse_movie_stream_languages(""), MovieStreamLanguages::default());
    }

    #[test]
    fn garbage_lines_are_ignored() {
        let parsed = parse_movie_stream_languages(
            "warning: something\naudio,eng\n,subtitle,fin\nx,audio,swe\n1,Audio,eng\n2,audio,jpn\n",
        );

        assert_eq!(parsed.audio, languages(&["jpn"]));
        assert!(parsed.subtitle.is_empty());
    }

    #[test]
    fn languages_match_the_single_type_parser() {
        let audio_rows = "1,eng\n2\n3,FRA\n";
        let subtitle_rows = "4,fin\n5,eng\n";
        let parsed = parse_movie_stream_languages(
            "0,video\n1,audio,eng\n2,audio\n3,audio,FRA\n4,subtitle,fin\n5,subtitle,eng\n",
        );

        assert_eq!(
            parsed.audio,
            parse_stream_language_counts(audio_rows)
                .into_keys()
                .collect::<BTreeSet<_>>()
        );
        assert_eq!(
            parsed.subtitle,
            parse_stream_language_counts(subtitle_rows)
                .into_keys()
                .collect::<BTreeSet<_>>()
        );
    }
}

#[cfg(test)]
mod test_command_helpers {
    use super::test_helpers::{command_args, has_arg_pair};
    use super::*;

    fn probed_from_tags(tags: &[&str]) -> ProbedStreamLanguages {
        let stdout = tags
            .iter()
            .enumerate()
            .map(|(index, tag)| format!("{index},{tag}"))
            .collect::<Vec<_>>()
            .join("\n");
        parse_probed_stream_languages(&stdout)
    }

    #[test]
    fn movie_mode_maps_only_allowed_audio_and_subtitle_languages_that_exist() {
        let mut command = Command::new("ffmpeg");
        let audio_languages = probed_from_tags(&["eng", "fin", "fra", "fre", "jpn", "ger"]);
        let subtitle_languages = probed_from_tags(&["eng", "swe", "spa"]);

        add_movie_mode_stream_maps(&mut command, &audio_languages, &subtitle_languages);
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-map", "0:V"));
        assert!(!has_arg_pair(&args, "-map", "0:v"));
        assert!(!has_arg_pair(&args, "-map", "0"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:eng"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:fin"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:fra"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:fre"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:jpn"));
        assert!(!has_arg_pair(&args, "-map", "0:a?"));
        assert!(!has_arg_pair(&args, "-map", "0:a:m:language:swe"));
        assert!(!has_arg_pair(&args, "-map", "0:a:m:language:ger"));
        assert!(has_arg_pair(&args, "-map", "0:s:m:language:eng"));
        assert!(!has_arg_pair(&args, "-map", "0:s:m:language:fin"));
        assert!(has_arg_pair(&args, "-map", "0:s:m:language:swe"));
        assert!(!has_arg_pair(&args, "-map", "0:s:m:language:spa"));
        assert!(has_arg_pair(&args, "-map_metadata", "0"));
        assert!(has_arg_pair(&args, "-map_chapters", "0"));
        assert!(!has_arg_pair(&args, "-c", "copy"));
    }

    #[test]
    fn movie_mode_maps_exact_raw_case_for_mixed_and_uppercase_tags() {
        let mut command = Command::new("ffmpeg");
        let audio_languages = probed_from_tags(&["ENG", "eng", "FIN", "ger"]);
        let subtitle_languages = probed_from_tags(&["Eng", "FIN", "spa"]);

        add_movie_mode_stream_maps(&mut command, &audio_languages, &subtitle_languages);
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-map", "0:a:m:language:ENG"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:eng"));
        assert!(has_arg_pair(&args, "-map", "0:a:m:language:FIN"));
        assert!(!has_arg_pair(&args, "-map", "0:a:m:language:fin"));
        assert!(has_arg_pair(&args, "-map", "0:s:m:language:Eng"));
        assert!(has_arg_pair(&args, "-map", "0:s:m:language:FIN"));
        assert!(!has_arg_pair(&args, "-map", "0:s:m:language:eng"));
        assert!(!has_arg_pair(&args, "-map", "0:s:m:language:fin"));
    }

    #[test]
    fn movie_mode_falls_back_to_all_audio_when_no_preferred_language_exists() {
        let mut command = Command::new("ffmpeg");
        let audio_languages = probed_from_tags(&[""]);
        let subtitle_languages = ProbedStreamLanguages::default();

        add_movie_mode_stream_maps(&mut command, &audio_languages, &subtitle_languages);
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-map", "0:V"));
        assert!(has_arg_pair(&args, "-map", "0:a?"));
        assert!(!has_arg_pair(&args, "-map", "0:a:m:language:und"));
    }

    #[test]
    fn conversion_uses_8bit_pixel_format_for_8bit_source() {
        let options = ConversionOptions::new(Path::new("input.mkv"), Path::new("output.mp4"), 28, true, false, &[], 8);
        let command = build_conversion_command(&options).expect("conversion command should be constructed");
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-vf", "hwupload_cuda,scale_cuda=format=nv12"));
        assert!(!has_arg_pair(&args, "-profile:v", "main10"));
        assert!(!has_arg_pair(&args, "-pix_fmt", "p010le"));
    }

    #[test]
    fn conversion_preserves_10bit_for_10bit_source() {
        let options = ConversionOptions::new(
            Path::new("input.mkv"),
            Path::new("output.mp4"),
            28,
            true,
            false,
            &[],
            10,
        );
        let command = build_conversion_command(&options).expect("conversion command should be constructed");
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-vf", "hwupload_cuda,scale_cuda=format=p010le"));
        assert!(has_arg_pair(&args, "-profile:v", "main10"));
        assert!(has_arg_pair(&args, "-pix_fmt", "p010le"));
    }

    #[test]
    fn movie_mode_conversion_copies_audio_and_subtitles_without_generic_codec() {
        let mut command = Command::new("ffmpeg");

        add_movie_mode_passthrough_codecs(&mut command);
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-c:a", "copy"));
        assert!(has_arg_pair(&args, "-c:s", "copy"));
        assert!(!has_arg_pair(&args, "-c", "copy"));
    }
}

#[cfg(test)]
mod test_conversion_command {
    use super::test_helpers::{command_args, has_arg_pair};
    use super::*;

    #[test]
    fn cpu_conversion_builds_expected_transcoding_command() {
        let options = ConversionOptions::new(
            Path::new("input.mkv"),
            Path::new("output.mp4"),
            30,
            false,
            false,
            &[],
            8,
        )
        .without_cuda_filters()
        .with_quality_level(24);

        let command = build_conversion_command(&options).expect("conversion command should be constructed");

        assert_eq!(command.get_program(), "ffmpeg");
        assert_eq!(
            command_args(&command),
            [
                "-hide_banner",
                "-nostdin",
                "-stats",
                "-loglevel",
                "info",
                "-y",
                "-probesize",
                "50M",
                "-analyzeduration",
                "1M",
                "-i",
                "input.mkv",
                "-map",
                "0:V:0",
                "-map",
                "0:a?",
                "-sn",
                "-c:v",
                "hevc_nvenc",
                "-rc:v",
                "vbr",
                "-cq:v",
                "24",
                "-preset",
                "p5",
                "-b:v",
                "0",
                "-rc-lookahead",
                "48",
                "-spatial-aq",
                "1",
                "-temporal-aq",
                "1",
                "-tag:v",
                "hvc1",
                "-movflags",
                "+faststart",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "output.mp4",
            ]
        );
    }

    #[test]
    fn non_target_container_copies_audio_without_hevc_tag() {
        let options = ConversionOptions::new(Path::new("input.mp4"), Path::new("output.mkv"), 28, true, false, &[], 8);

        let command = build_conversion_command(&options).expect("conversion command should be constructed");
        let args = command_args(&command);

        assert!(has_arg_pair(&args, "-extra_hw_frames", "64"));
        assert!(has_arg_pair(&args, "-c:a", "copy"));
        assert!(!has_arg_pair(&args, "-tag:v", "hvc1"));
        assert_eq!(args.last().map(String::as_str), Some("output.mkv"));
    }
}

#[cfg(test)]
mod test_remux_command {
    use super::test_helpers::command_args;
    use super::*;

    #[test]
    fn x265_remux_transcodes_audio_and_sets_compatibility_tag() {
        let command = build_remux_command(Path::new("input.mkv"), Path::new("output.mp4"), true, Codec::X265);

        assert_eq!(command.get_program(), "ffmpeg");
        assert_eq!(
            command_args(&command),
            [
                "-hide_banner",
                "-nostdin",
                "-stats",
                "-loglevel",
                "info",
                "-y",
                "-i",
                "input.mkv",
                "-map",
                "0:v:0",
                "-map",
                "0:a?",
                "-map",
                "-0:t",
                "-map",
                "-0:d",
                "-sn",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-movflags",
                "+faststart",
                "-tag:v",
                "hvc1",
                "output.mp4",
            ]
        );
    }

    #[test]
    fn av1_remux_copies_audio_without_hevc_tag() {
        let command = build_remux_command(Path::new("input.mkv"), Path::new("output.mp4"), false, Codec::Av1);

        assert_eq!(
            command_args(&command),
            [
                "-hide_banner",
                "-nostdin",
                "-stats",
                "-loglevel",
                "info",
                "-y",
                "-i",
                "input.mkv",
                "-map",
                "0:v:0",
                "-map",
                "0:a?",
                "-map",
                "-0:t",
                "-map",
                "-0:d",
                "-sn",
                "-c:v",
                "copy",
                "-c:a",
                "copy",
                "-movflags",
                "+faststart",
                "output.mp4",
            ]
        );
    }
}

#[cfg(test)]
mod test_external_subtitle_maps {
    use super::test_helpers::{command_args, has_arg_pair};
    use super::*;

    #[test]
    fn maps_each_external_subtitle_and_indexes_tags_after_embedded_tracks() {
        let subtitle_files = [
            SubtitleFile::new(Path::new("movie.English.srt"), None),
            SubtitleFile::new(Path::new("movie.Finnish.forced.srt"), None),
        ];
        let mut command = Command::new("ffmpeg");

        add_external_subtitle_maps(&mut command, &subtitle_files, 2);

        assert_eq!(
            command_args(&command),
            [
                "-map",
                "1:s:0",
                "-metadata:s:s:2",
                "language=eng",
                "-map",
                "2:s:0",
                "-metadata:s:s:3",
                "language=fin"
            ]
        );
    }

    #[test]
    fn videotoolbox_conversion_builds_hardware_accelerated_command() {
        let options = ConversionOptions::with_encoder(
            Path::new("-dash:clip.mkv"),
            Path::new("output.mp4"),
            28,
            true,
            false,
            &[],
            10,
            HardwareEncoder::VideoToolbox,
        );
        let command = build_conversion_command(&options).expect("build videotoolbox command");
        let args = command_args(&command);

        let expected_input = Path::new(".").join("-dash:clip.mkv");
        assert!(has_arg_pair(&args, "-i", &expected_input.to_string_lossy()));
        assert!(has_arg_pair(&args, "-c:v", "hevc_videotoolbox"));
        assert!(has_arg_pair(&args, "-profile:v", "main10"));
        assert!(has_arg_pair(&args, "-pix_fmt", "p010le"));
        assert!(has_arg_pair(&args, "-tag:v", "hvc1"));
        assert!(has_arg_pair(&args, "-movflags", "+faststart"));
        assert!(!args.iter().any(|arg| arg.contains("cuda")));
    }

    #[test]
    fn uppercase_language_tags_are_lowercased_and_vobsub_maps_all_tracks() {
        let counts = parse_stream_language_counts("1,ENG\n2,Fin\n");
        assert_eq!(counts.get("eng"), Some(&1));
        assert_eq!(counts.get("fin"), Some(&1));

        let vobsub = SubtitleFile::new(Path::new("Movie.idx"), Some(PathBuf::from("Movie.sub")));
        let mut command = Command::new("ffmpeg");
        add_external_subtitle_maps(&mut command, &[vobsub], 0);
        assert_eq!(command_args(&command), ["-map", "1:s"]);
    }

    #[test]
    fn empty_external_subtitle_list_adds_no_arguments() {
        let mut command = Command::new("ffmpeg");

        add_external_subtitle_maps(&mut command, &[], 1);

        assert_eq!(command_args(&command), [] as [String; 0]);
    }

    #[test]
    fn multi_track_vobsub_advances_output_index_for_subsequent_srt() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let idx = temp_dir.path().join("Movie.idx");
        let sub = temp_dir.path().join("Movie.sub");
        let srt = temp_dir.path().join("Movie.Finnish.srt");
        std::fs::write(
            &idx,
            "# VobSub index file, v7\nid: en, index: 0\ntimestamp: 00:00:01:000, filepos: 000000000\nid: sv, index: 1\ntimestamp: 00:00:02:000, filepos: 000000800\n",
        )
        .expect("write idx");
        std::fs::write(&sub, b"subdata").expect("write sub");
        std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nHei\n").expect("write srt");

        let subtitle_files = [SubtitleFile::new(&idx, Some(sub)), SubtitleFile::new(&srt, None)];
        let mut command = Command::new("ffmpeg");
        add_external_subtitle_maps(&mut command, &subtitle_files, 1);

        assert_eq!(
            command_args(&command),
            ["-map", "1:s", "-map", "2:s:0", "-metadata:s:s:3", "language=fin"]
        );
    }
}

#[cfg(test)]
mod test_ffmpeg_input_path {
    use super::*;

    #[test]
    fn prepends_dot_for_relative_paths_and_preserves_absolute_paths() {
        assert_eq!(ffmpeg_input_path(Path::new("-dash.mkv")), PathBuf::from("./-dash.mkv"));
        assert_eq!(
            ffmpeg_input_path(Path::new("foo:bar.mkv")),
            PathBuf::from("./foo:bar.mkv")
        );
        assert_eq!(
            ffmpeg_input_path(Path::new("./already.mkv")),
            PathBuf::from("./already.mkv")
        );
        assert_eq!(
            ffmpeg_input_path(Path::new("/abs/movie.mkv")),
            PathBuf::from("/abs/movie.mkv")
        );
    }
}

#[cfg(test)]
mod test_matroska_mov_text_mux {
    use super::test_helpers::{command_args, has_arg_pair};
    use super::*;

    #[test]
    fn transcodes_only_retained_mov_text_indices_for_mkv_and_keeps_other_codecs_copied() {
        let probed = parse_probed_subtitle_streams(concat!(
            "2,subrip,spa\n",
            "3,mov_text,fin\n",
            "4,ass,eng\n",
            "5,mov_text,ENG\n",
            "6,hdmv_pgs_subtitle,eng\n",
        ));
        let retained = retained_subtitle_streams_in_output_order(&probed);
        // Output order: ENG (mov_text -> 0), eng (ass -> 1, pgs -> 2), fin (mov_text -> 3).
        assert_eq!(retained.len(), 4);
        assert_eq!(retained[0].codec_name, "mov_text");
        assert_eq!(retained[1].codec_name, "ass");
        assert_eq!(retained[2].codec_name, "hdmv_pgs_subtitle");
        assert_eq!(retained[3].codec_name, "mov_text");

        let mut mkv_command = Command::new("ffmpeg");
        mkv_command.args(["-c", "copy"]);
        add_matroska_subtitle_codec_overrides(&mut mkv_command, Path::new("movie.mkv"), &retained);
        let mkv_args = command_args(&mkv_command);
        assert!(has_arg_pair(&mkv_args, "-c:s:0", "srt"));
        assert!(!mkv_args.iter().any(|arg| arg == "-c:s:1"));
        assert!(!mkv_args.iter().any(|arg| arg == "-c:s:2"));
        assert!(has_arg_pair(&mkv_args, "-c:s:3", "srt"));

        let mut mp4_command = Command::new("ffmpeg");
        mp4_command.args(["-c", "copy"]);
        add_matroska_subtitle_codec_overrides(&mut mp4_command, Path::new("movie.mp4"), &retained);
        assert_eq!(command_args(&mp4_command), ["-c", "copy"]);
    }

    #[test]
    fn muxes_hevc_mp4_with_mov_text_and_external_srt_into_mkv() {
        if !cli_tools_common::command_exists("ffmpeg") || !cli_tools_common::command_exists("ffprobe") {
            return;
        }
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let embedded_srt = temp_dir.path().join("embedded.srt");
        let external_srt = temp_dir.path().join("movie.English.srt");
        let input_mp4 = temp_dir.path().join("movie.x265.mp4");
        let output_mkv = temp_dir.path().join("movie.x265.mkv");

        std::fs::write(&embedded_srt, "1\n00:00:00,000 --> 00:00:01,000\nEmbedded\n").unwrap();
        std::fs::write(&external_srt, "1\n00:00:00,000 --> 00:00:01,000\nExternal\n").unwrap();

        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=128x128:d=1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo:d=1",
                "-i",
            ])
            .arg(&embedded_srt)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:s:0",
                "-c:v",
                "libx265",
                "-tag:v",
                "hvc1",
                "-c:a",
                "aac",
                "-c:s",
                "mov_text",
                "-metadata:s:s:0",
                "language=eng",
            ])
            .arg(&input_mp4)
            .status()
            .expect("generate sample mp4");
        assert!(status.success(), "ffmpeg should generate sample hevc mp4 with mov_text");

        let sidecars = [SubtitleFile::new(&external_srt, None)];
        let input_info = probe_video_info(&input_mp4).expect("probe input mp4");
        let mut mux_command =
            build_subtitle_mux_command(&input_mp4, &output_mkv, &sidecars).expect("build subtitle mux command");
        let output = mux_command.output().expect("run subtitle mux");
        assert!(
            output.status.success(),
            "muxing mov_text MP4 with external SRT into MKV failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        validate_mux_output(&input_mp4, &output_mkv, &input_info).expect("validate mux output");
        validate_movie_subtitles(&input_mp4, &output_mkv, &sidecars).expect("validate movie subtitles");
        let subtitle_counts = probe_stream_language_counts(&output_mkv, "s").expect("probe mkv subtitles");
        assert_eq!(subtitle_counts.get("eng"), Some(&2));
    }
}
