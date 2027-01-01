//! End to end tests for the `vconvert` binary with fake `ffmpeg` and `ffprobe` tools.
//!
//! The fake tools are put first on the child process `PATH` and `HOME` points at a temporary directory,
//! so the tests never touch real media, the user config, or the user database.
use std::fs;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::process::{Command, Output};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::time::Duration;

use cli_tools_common::test_support::{fake_tool, unstartable_tool};
use filefind_common::test_support::IndexFixture;
use tempfile::TempDir;

/// Fake `ffprobe` that reports HEVC for files containing "hevc" and fails for empty files.
const FAKE_FFPROBE: &str = r#"#!/bin/sh
for argument; do last="$argument"; done
[ -s "$last" ] || { echo "empty or missing file" >&2; exit 1; }
codec=h264; /usr/bin/grep -q hevc "$last" && codec=hevc
case "$*" in *csv=p=0*) exit 0;; esac
echo "codec_name=$codec"; echo "width=1920"; echo "height=1080"; echo "r_frame_rate=24/1"; echo "pix_fmt=yuv420p"
echo "bit_rate=99000000"
duration=$(/usr/bin/awk -F= '/^duration=/ {print $2; exit}' "$last")
echo "duration=${duration:-100.0}"
"#;

/// Fake `ffmpeg` that exits successfully but writes an empty output file.
const FAKE_FFMPEG_EMPTY_OUTPUT: &str = r#"#!/bin/sh
for argument; do last="$argument"; done
: > "$last"
"#;

/// Fake `ffmpeg` that writes a complete HEVC output.
const FAKE_FFMPEG: &str = r#"#!/bin/sh
for argument; do last="$argument"; done
echo "hevc converted video data" > "$last"
"#;

/// Fake tool fixture that represents subtitle tracks as `subtitle=LANG` or `subtitle=LANG:CODEC` lines.
const MOVIE_FFPROBE: &str = r#"#!/bin/sh
for argument; do last="$argument"; done
[ -s "$last" ] || exit 1
case "$*" in
    *'stream=index,codec_name:stream_tags=language'*)
        /usr/bin/awk -F= '/^subtitle=/ {
            n = split($2, parts, ":");
            codec = (n > 1) ? parts[2] : "subrip";
            printf "%d,%s,%s\n", NR, codec, parts[1];
        }' "$last"
        exit 0;;
    *'-select_streams s '*)
        /usr/bin/awk -F= '/^subtitle=/ {
            split($2, parts, ":");
            printf "%d,%s\n", NR, parts[1];
        }' "$last"
        exit 0;;
    *'stream=index,codec_type:stream_tags=language'*)
        printf '0,video\n'
        /usr/bin/awk -F= '/^subtitle=/ {
            split($2, parts, ":");
            printf "%d,subtitle,%s\n", NR, parts[1];
        }' "$last"
        exit 0;;
    *csv=p=0*) exit 0;;
esac
codec=h264; /usr/bin/grep -q hevc "$last" && codec=hevc
printf 'codec_name=%s\nwidth=1920\nheight=1080\nr_frame_rate=24/1\npix_fmt=yuv420p\nbit_rate=99000000\nduration=100.0\n' "$codec"
"#;

/// Fake ffmpeg that only writes subtitle tracks actually mapped by the command.
const MOVIE_FFMPEG: &str = r#"#!/bin/sh
previous=; input=; internal=; external=0; languages=; disable=0
for argument; do
    case "$previous" in
        -i) [ -n "$input" ] || input=$argument;;
        -map) case "$argument" in
            0:s:m:language:*) internal="$internal ${argument##*:}";;
            [1-9]*:s*) external=$((external+1));;
        esac;;
        -metadata:s:s:*) languages="$languages ${argument#language=}";;
    esac
    [ "$argument" != -sn ] || disable=1
    previous=$argument
done
printf 'hevc\n' > "$previous"
if [ "$disable" = 0 ]; then
    for language in $internal; do
        /usr/bin/grep "^subtitle=$language$" "$input" >> "$previous"
    done
    set -- $languages
    while [ "$external" -gt 0 ]; do
        printf 'subtitle=%s\n' "${1-}" >> "$previous"
        [ "$#" = 0 ] || shift
        external=$((external-1))
    done
fi
"#;

/// Temporary home, bin, and video directories for one run.
struct Sandbox {
    root: TempDir,
}

impl Sandbox {
    /// Create the sandbox with the given fake `ffmpeg` script.
    fn new(ffmpeg: &str) -> Self {
        // A visible name, since the file walker skips hidden directories such as the default ".tmp" prefix.
        let root = tempfile::Builder::new()
            .prefix("vconvert-test")
            .tempdir()
            .expect("temporary directory");
        for directory in ["home", "bin", "videos"] {
            fs::create_dir(root.path().join(directory)).expect("create directory");
        }
        let sandbox = Self { root };
        sandbox.write_script("ffprobe", FAKE_FFPROBE);
        sandbox.write_script("ffmpeg", ffmpeg);
        sandbox
    }

    /// Return the path to the sandbox videos directory.
    fn videos(&self) -> PathBuf {
        self.root.path().join("videos")
    }

    /// Install a fake executable script under the sandbox `bin/` directory.
    fn write_script(&self, name: &str, contents: &str) {
        fake_tool(&self.root.path().join("bin"), name, contents);
    }

    /// Run `vconvert` with the fake tools first on `PATH`.
    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().expect("vconvert should run")
    }

    /// Build a command whose media tools, config, and database are isolated from the host.
    fn command(&self, arguments: &[&str]) -> Command {
        let path = self.root.path().join("bin");
        let mut command = Command::new(env!("CARGO_BIN_EXE_vconvert"));
        command.args(arguments);
        if !arguments.contains(&"--from-db") {
            command.arg(self.videos());
        }
        command
            .env("PATH", path)
            .env("HOME", self.root.path().join("home"))
            // Skip the user config, since Windows resolves the home directory without HOME.
            .env("CLI_TOOLS_CONFIG", "")
            // Windows resolves the data directory from the known folder API and ignores HOME.
            .env("CLI_TOOLS_DB", self.root.path().join("home/cli-tools.redb"))
            .env("FILEFIND_DB", self.root.path().join("home/filefind.db"))
            .env("FILEFIND_CONFIG", self.root.path().join("home/filefind.toml"))
            .env("VCONVERT_LOG_DIR", self.root.path().join("home/logs"))
            // The shared config lookup treats a set manifest directory as a test run and reads a fixture config.
            .env_remove("CARGO_MANIFEST_DIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME");
        command
    }
}

/// Names of the files in a directory, sorted.
fn file_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("directory should be readable")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn all_conversion_attempts_fail_in_scan_and_database_modes() {
    let sandbox = Sandbox::new("#!/bin/sh\necho 'test conversion failure' >&2\nexit 1\n");
    let original = sandbox.videos().join("show.mkv");
    fs::write(&original, "h264 video data").unwrap();

    let skipped = sandbox.run(&["--skip-convert"]);
    assert!(skipped.status.success(), "{skipped:?}");
    let scan = sandbox.run(&["--delete"]);
    let replay = sandbox.run(&["--delete", "--from-db"]);
    for output in [scan, replay] {
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("test conversion failure"),
            "{output:?}"
        );
        assert!(!output.status.success(), "{output:?}");
    }
    assert!(original.is_file());
}

#[test]
fn all_analysis_attempts_fail() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    fs::write(sandbox.videos().join("empty.mkv"), []).unwrap();

    let output = sandbox.run(&[]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("empty or missing file"));
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn a_failed_probe_does_not_fail_a_partially_successful_scan() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    fs::write(sandbox.videos().join("empty.mkv"), []).unwrap();
    fs::write(
        sandbox.videos().join("show.mkv"),
        "h264 original video payload larger than fake output",
    )
    .unwrap();

    let output = sandbox.run(&["--delete"]);
    assert!(output.status.success(), "{output:?}");
    assert!(sandbox.videos().join("show.x265.mp4").is_file());
}

#[test]
fn a_reconversion_still_larger_than_input_keeps_the_original() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let original = sandbox.videos().join("tiny.mkv");
    fs::write(&original, "h264 tiny").unwrap();

    let output = sandbox.run(&["--delete"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(original.is_file(), "original must be kept when reconversion is larger");
    assert!(!sandbox.videos().join("tiny.x265.mp4").exists());
}

#[test]
fn a_remux_with_an_empty_output_keeps_the_original() {
    let sandbox = Sandbox::new(FAKE_FFMPEG_EMPTY_OUTPUT);
    let original = sandbox.videos().join("show.mkv");
    fs::write(&original, "hevc video data").expect("write video");

    let output = sandbox.run(&["-d"]);

    assert!(
        original.is_file(),
        "the original was deleted, files left: {:?}\nstdout:\n{}\nstderr:\n{}",
        file_names(&sandbox.videos()),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_to_string(&original).expect("read original"), "hevc video data");
}

#[test]
fn a_forced_remux_that_cannot_start_preserves_the_existing_output() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    unstartable_tool(&sandbox.root.path().join("bin"), "ffmpeg");
    let original = sandbox.videos().join("show.mkv");
    let prior_output = sandbox.videos().join("show.x265.mp4");
    fs::write(&original, b"hevc new source").unwrap();
    fs::write(&prior_output, b"hevc prior output").unwrap();

    sandbox.run(&["--force", "--delete"]);
    assert_eq!(fs::read(&original).unwrap(), b"hevc new source");
    assert_eq!(
        fs::read(&prior_output).ok().as_deref(),
        Some(b"hevc prior output".as_slice())
    );
    assert_eq!(file_names(&sandbox.videos()), ["show.mkv", "show.x265.mp4"]);
}

#[test]
fn a_valid_remux_replaces_the_original() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let original = sandbox.videos().join("show.mkv");
    fs::write(&original, "hevc video data").expect("write video");

    sandbox.run(&["-d"]);

    assert_eq!(file_names(&sandbox.videos()), vec!["show.x265.mp4"]);
}

#[test]
fn deleting_a_duplicate_clears_its_pending_row() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let source = sandbox.videos().join("show.mkv");
    fs::write(&source, "h264 video data").unwrap();
    let pending_count = || {
        cli_tools_vconvert::Database::open_at(&sandbox.root.path().join("home/cli-tools.redb"))
            .unwrap()
            .get_stats()
            .unwrap()
            .total_files
    };
    sandbox.run(&["--skip-convert"]);
    assert_eq!(pending_count(), 1);

    fs::write(sandbox.videos().join("show.x265.mp4"), "hevc video data").unwrap();
    let output = sandbox.run(&["--delete-duplicates", "--delete"]);

    assert!(!source.exists(), "{output:?}");
    assert_eq!(pending_count(), 0);
}

#[test]
fn a_file_changed_after_the_probe_is_probed_again() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let probe_log = sandbox.root.path().join("home/probes.log");
    // The change keeps the size, so only the modification time shows it.
    let probe = format!(
        "{FAKE_FFPROBE}echo probe >> '{}'\n/usr/bin/touch -t 200102030405.06 \"$last\"\n",
        probe_log.to_string_lossy().replace('\\', "/")
    );
    sandbox.write_script("ffprobe", &probe);
    fs::write(sandbox.videos().join("show.mkv"), "h264 video data").unwrap();
    let probe_count = || fs::read_to_string(&probe_log).unwrap().lines().count();

    sandbox.run(&["--skip-convert"]);
    assert_eq!(probe_count(), 1);
    sandbox.run(&["--skip-convert"]);
    assert_eq!(probe_count(), 2, "the result of the changed file must not be reused");
    sandbox.run(&["--skip-convert"]);
    assert_eq!(probe_count(), 2, "the result of the unchanged file must be reused");
}

/// Permission bits of a file.
#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    fs::metadata(path).expect("file should exist").permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn a_new_output_has_the_mode_of_any_new_file() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let remuxed = sandbox.videos().join("remuxed.mkv");
    let converted = sandbox.videos().join("converted.mkv");
    fs::write(&remuxed, "hevc video data").unwrap();
    fs::write(&converted, "h264 video data, longer than the converted output").unwrap();
    let expected = file_mode(&remuxed);

    sandbox.run(&["-d"]);

    for name in ["remuxed.x265.mp4", "converted.x265.mp4"] {
        assert_eq!(file_mode(&sandbox.videos().join(name)), expected, "{name}");
    }
}

#[cfg(unix)]
#[test]
fn an_output_in_place_of_its_input_keeps_the_mode() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let video = sandbox.videos().join("Film.x265.mkv");
    fs::write(&video, b"hevc original video\nsubtitle=eng\nsubtitle=ger\n").unwrap();
    fs::set_permissions(&video, fs::Permissions::from_mode(0o640)).unwrap();

    sandbox.run(&["--movie", "--delete"]);

    assert_eq!(fs::read_to_string(&video).unwrap(), "hevc\nsubtitle=eng\n");
    assert_eq!(file_mode(&video), 0o640);
}

#[test]
fn a_movie_sidecar_remains_embedded_after_a_second_run() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let original = sandbox.videos().join("Film.mkv");
    let sidecar = sandbox.videos().join("Film.English.srt");
    let final_output = sandbox.videos().join("Film.x265.mkv");
    fs::write(&original, b"hevc original video").unwrap();
    fs::write(&sidecar, b"English subtitles").unwrap();

    sandbox.run(&["--movie", "--delete"]);
    assert_eq!(file_names(&sandbox.videos()), ["Film.x265.mkv"]);
    sandbox.run(&["--movie", "--delete"]);
    assert_eq!(fs::read_to_string(final_output).unwrap(), "hevc\nsubtitle=eng\n");
}

#[test]
fn a_movie_mux_that_omits_a_mapped_sidecar_keeps_the_inputs() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let original = sandbox.videos().join("Film.mkv");
    let sidecar = sandbox.videos().join("Film.English.srt");
    fs::write(&original, b"hevc original video").unwrap();
    fs::write(&sidecar, b"English subtitles").unwrap();

    sandbox.run(&["--movie", "--delete"]);
    assert_eq!(file_names(&sandbox.videos()), ["Film.English.srt", "Film.mkv"]);
}

#[test]
fn non_movie_conversion_in_mixed_database_queue_keeps_its_sidecars() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let movie = sandbox.videos().join("Film.mkv");
    let movie_sidecar = sandbox.videos().join("Film.English.srt");
    let conversion = sandbox.videos().join("Show.mkv");
    let english = sandbox.videos().join("Show.English.srt");
    let finnish = sandbox.videos().join("Show.Finnish.srt");
    fs::write(&movie, b"hevc original video").unwrap();
    fs::write(&conversion, b"h264 original video").unwrap();
    for sidecar in [&movie_sidecar, &english, &finnish] {
        fs::write(sidecar, b"unembedded subtitle data").unwrap();
    }
    let movie_scan = sandbox.run(&["--movie", "--skip-remux", "--skip-convert", "--include", "Film"]);
    assert!(movie_scan.status.success(), "{movie_scan:?}");
    let normal_scan = sandbox.run(&["--skip-remux", "--skip-convert", "--include", "Show"]);
    assert!(normal_scan.status.success(), "{normal_scan:?}");

    // Each row keeps the mode of the scan that saved it, whatever the replay command line says.
    let replay = sandbox.run(&["--from-db", "--movie", "--delete"]);
    assert!(replay.status.success(), "{replay:?}");
    assert!(sandbox.videos().join("Show.x265.mp4").exists());
    assert_eq!(
        fs::read(english).ok().as_deref(),
        Some(b"unembedded subtitle data".as_slice())
    );
    assert_eq!(
        fs::read(finnish).ok().as_deref(),
        Some(b"unembedded subtitle data".as_slice())
    );
    assert!(!movie_sidecar.exists());
    assert_eq!(
        fs::read_to_string(sandbox.videos().join("Film.x265.mkv")).unwrap(),
        "hevc\nsubtitle=eng\n"
    );
}

#[test]
fn a_saved_movie_conversion_embeds_its_sidecars_in_a_database_run() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let original = sandbox.videos().join("Film.mkv");
    let english = sandbox.videos().join("Film.English.srt");
    let finnish = sandbox.videos().join("Film.Finnish.srt");
    fs::write(&original, b"h264 original video with plenty of data to compress").unwrap();
    fs::write(&english, b"English subtitles").unwrap();
    fs::write(&finnish, b"Finnish subtitles").unwrap();
    let scan = sandbox.run(&["--movie", "--skip-remux", "--skip-convert"]);
    assert!(scan.status.success(), "{scan:?}");

    let replay = sandbox.run(&["--from-db", "--delete"]);

    assert!(replay.status.success(), "{replay:?}");
    assert_eq!(file_names(&sandbox.videos()), ["Film.x265.mkv"]);
    assert_eq!(
        fs::read_to_string(sandbox.videos().join("Film.x265.mkv")).unwrap(),
        "hevc\nsubtitle=eng\nsubtitle=fin\n"
    );
}

#[test]
fn movie_remux_keeps_compatible_embedded_subtitles() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let original = sandbox.videos().join("Film.x265.m4v");
    let final_output = sandbox.videos().join("Film.x265.mp4");
    fs::write(&original, b"hevc original video\nsubtitle=eng\n").unwrap();

    sandbox.run(&["--all", "--movie", "--delete"]);
    assert!(final_output.exists());
    assert!(!original.exists());
    assert_eq!(fs::read_to_string(final_output).unwrap(), "hevc\nsubtitle=eng\n");
}

#[test]
fn movie_mode_reprocesses_a_converted_file_only_for_unwanted_embedded_subtitles() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let kept = sandbox.videos().join("Kept.x265.mkv");
    let cleaned = sandbox.videos().join("Cleaned.x265.mkv");
    fs::write(&kept, b"hevc original video\nsubtitle=eng\nsubtitle=FIN\n").unwrap();
    fs::write(&cleaned, b"hevc original video\nsubtitle=eng\nsubtitle=ger\n").unwrap();

    let output = sandbox.run(&["--movie", "--delete"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(file_names(&sandbox.videos()), ["Cleaned.x265.mkv", "Kept.x265.mkv"]);
    assert_eq!(
        fs::read_to_string(kept).unwrap(),
        "hevc original video\nsubtitle=eng\nsubtitle=FIN\n"
    );
    assert_eq!(fs::read_to_string(cleaned).unwrap(), "hevc\nsubtitle=eng\n");
}

#[test]
fn a_cache_hit_and_a_probed_file_wanting_one_output_resolve_by_input_path() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let cached = sandbox.videos().join("show.mkv");
    let probed = sandbox.videos().join("show.mp4");
    fs::write(&cached, b"h264 cached video with plenty of data to compress").unwrap();
    let scan = sandbox.run(&["--skip-convert"]);
    assert!(scan.status.success(), "{scan:?}");
    fs::write(&probed, b"h264 probed video with plenty of data to compress").unwrap();

    let output = sandbox.run(&["--delete"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(file_names(&sandbox.videos()), ["show.mp4", "show.x265.mp4"]);
    assert_eq!(
        fs::read(probed).unwrap(),
        b"h264 probed video with plenty of data to compress"
    );
}

#[test]
fn movie_mode_classifies_cached_converted_files_by_their_embedded_subtitles() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let kept = sandbox.videos().join("Kept.x265.mkv");
    let cleaned = sandbox.videos().join("Cleaned.x265.mkv");
    fs::write(&kept, b"hevc original video\nsubtitle=eng\nsubtitle=FIN\n").unwrap();
    fs::write(&cleaned, b"hevc original video\nsubtitle=eng\nsubtitle=ger\n").unwrap();
    let scan = sandbox.run(&["--skip-remux"]);
    assert!(scan.status.success(), "{scan:?}");

    let output = sandbox.run(&["--movie", "--delete"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(file_names(&sandbox.videos()), ["Cleaned.x265.mkv", "Kept.x265.mkv"]);
    assert_eq!(
        fs::read_to_string(kept).unwrap(),
        "hevc original video\nsubtitle=eng\nsubtitle=FIN\n"
    );
    assert_eq!(fs::read_to_string(cleaned).unwrap(), "hevc\nsubtitle=eng\n");
}

#[test]
fn opt_in_duplicate_deletion_accepts_a_closely_matching_duration_and_refuses_truncated() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let close_original = sandbox.videos().join("Interview.mkv");
    let close_output = sandbox.videos().join("Interview.x265.mp4");
    fs::write(&close_original, b"h264\nduration=3600\n").unwrap();
    fs::write(&close_output, b"hevc\nduration=3550\n").unwrap();

    let truncated_original = sandbox.videos().join("Truncated.mkv");
    let truncated_output = sandbox.videos().join("Truncated.x265.mp4");
    fs::write(&truncated_original, b"h264\nduration=3600\n").unwrap();
    fs::write(&truncated_output, b"hevc\nduration=3300\n").unwrap();

    sandbox.run(&["--delete-duplicates", "--delete"]);
    assert!(!close_original.exists());
    assert_eq!(fs::read(close_output).unwrap(), b"hevc\nduration=3550\n");
    assert!(
        truncated_original.exists(),
        "duplicate differing by more than 2% must not delete the original"
    );
}

#[test]
fn truncated_video_stream_with_full_length_audio_keeps_source_across_all_disposal_paths() {
    let probe = r#"#!/bin/sh
for argument; do last="$argument"; done
[ -s "$last" ] || { echo "empty or missing file" >&2; exit 1; }
codec=h264; /usr/bin/grep -q hevc "$last" && codec=hevc
container_duration=$(/usr/bin/awk -F= '/^duration=/ {print $2; exit}' "$last")
video_duration=$(/usr/bin/awk -F= '/^video_duration=/ {print $2; exit}' "$last")
case "$*" in
    *packet=pts_time*)
        /usr/bin/awk '/^packet=/ {sub(/^packet=/, ""); print}' "$last"
        exit 0;;
    *stream=index*)
        echo "1"
        exit 0;;
    *stream=duration:stream_tags=DURATION*)
        if [ -n "$video_duration" ]; then
            echo "duration=$video_duration"
        else
            echo "duration=N/A"
        fi
        exit 0;;
esac
echo "codec_name=$codec"; echo "width=1920"; echo "height=1080"; echo "r_frame_rate=24/1"; echo "pix_fmt=yuv420p"
echo "bit_rate=99000000"
echo "duration=${container_duration:-3600.0}"
"#;
    let truncated_ffmpeg = r#"#!/bin/sh
for argument; do last="$argument"; done
printf 'hevc\nduration=3600.0\nvideo_duration=600.0\n' > "$last"
"#;

    // 1. Duplicate deletion: full-length audio (3600s container) with 600s video must keep original.
    let dup_sandbox = Sandbox::new(truncated_ffmpeg);
    dup_sandbox.write_script("ffprobe", probe);
    let dup_source = dup_sandbox.videos().join("Feature.mkv");
    let dup_target = dup_sandbox.videos().join("Feature.x265.mp4");
    fs::write(&dup_source, b"h264\nduration=3600.0\nvideo_duration=3600.0\n").unwrap();
    fs::write(&dup_target, b"hevc\nduration=3600.0\nvideo_duration=600.0\n").unwrap();
    dup_sandbox.run(&["--delete-duplicates", "--delete"]);
    assert!(
        dup_source.exists(),
        "duplicate with truncated video stream must not delete original"
    );

    // 2. Conversion: ffmpeg output has 3600s container duration but only 600s video stream.
    let conv_sandbox = Sandbox::new(truncated_ffmpeg);
    conv_sandbox.write_script("ffprobe", probe);
    let conv_source = conv_sandbox.videos().join("Episode.mkv");
    fs::write(
        &conv_source,
        b"h264 source payload long enough to be larger than output\nduration=3600.0\nvideo_duration=3600.0\n",
    )
    .unwrap();
    conv_sandbox.run(&["--delete"]);
    assert!(
        conv_source.exists(),
        "conversion output with truncated video stream must not delete original"
    );

    // 3. Remux: HEVC MKV remuxed to MP4 with truncated video stream must keep original.
    let remux_sandbox = Sandbox::new(truncated_ffmpeg);
    remux_sandbox.write_script("ffprobe", probe);
    let remux_source = remux_sandbox.videos().join("Remux.x265.mkv");
    fs::write(&remux_source, b"hevc\nduration=3600.0\nvideo_duration=3600.0\n").unwrap();
    remux_sandbox.run(&["--delete"]);
    assert!(
        remux_source.exists(),
        "remux output with truncated video stream must not delete original"
    );

    // 4. Subtitle mux (movie mode): output with truncated video stream must keep original and sidecar.
    let mux_sandbox = Sandbox::new(truncated_ffmpeg);
    mux_sandbox.write_script("ffprobe", probe);
    let mux_source = mux_sandbox.videos().join("Film.x265.mkv");
    let mux_sub = mux_sandbox.videos().join("Film.x265.English.srt");
    fs::write(&mux_source, b"hevc\nduration=3600.0\nvideo_duration=3600.0\n").unwrap();
    fs::write(&mux_sub, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
    mux_sandbox.run(&["--movie", "--delete"]);
    assert!(
        mux_source.exists(),
        "mux output with truncated video stream must keep original"
    );
    assert!(
        mux_sub.exists(),
        "mux output with truncated video stream must keep sidecar"
    );

    // 5. Complete control + packet-timing fallback when stream duration is N/A.
    let complete_ffmpeg = r#"#!/bin/sh
for argument; do last="$argument"; done
printf 'hevc\nduration=3600.0\npacket=pts_time=0.0|dts_time=0.0|duration_time=0.04\npacket=pts_time=3599.96|dts_time=3599.96|duration_time=0.04\n' > "$last"
"#;
    let ok_sandbox = Sandbox::new(complete_ffmpeg);
    ok_sandbox.write_script("ffprobe", probe);
    let ok_source = ok_sandbox.videos().join("Complete.x265.mkv");
    let ok_output = ok_sandbox.videos().join("Complete.x265.mp4");
    fs::write(&ok_source, b"hevc\nduration=3600.0\nvideo_duration=3600.0\n").unwrap();
    ok_sandbox.run(&["--delete"]);
    assert!(
        !ok_source.exists(),
        "complete video timeline should allow source disposal"
    );
    assert!(ok_output.exists());
}

/// Sends SIGINT with `kill`, which has no Windows counterpart for a child process.
#[cfg(unix)]
#[test]
fn forced_abort_during_retry_leaves_pending_work_retryable() {
    let sandbox = Sandbox::new(
        r#"#!/bin/sh
for argument; do last=$argument; done
case $* in *hwupload_cuda*) exit 1;; esac
printf 'partial hevc header' > "$last"
echo 'retry wrote header'
exec /bin/sleep 15
"#,
    );
    let original = sandbox.videos().join("show.mkv");
    let final_output = sandbox.videos().join("show.x265.mp4");
    fs::write(&original, b"h264 source and plenty of video data").unwrap();
    let mut child = sandbox
        .command(&["--delete"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (sender, receiver) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("retry wrote header") || line.contains("Received Ctrl+C") {
                let _ = sender.send(line);
            }
        }
    });
    let abort = || {
        Command::new("/bin/kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    };
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
        "retry wrote header"
    );
    assert!(abort());
    assert!(
        receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .contains("Received Ctrl+C")
    );
    assert!(abort());
    child.wait().unwrap();
    reader.join().unwrap();

    assert!(original.exists());
    assert!(!final_output.exists(), "retry published an unvalidated header");

    sandbox.write_script("ffmpeg", FAKE_FFMPEG);
    let replay = sandbox.run(&["--from-db", "--delete"]);
    assert!(replay.status.success());
    assert!(!original.exists(), "pending conversion was not retried");
    assert_eq!(fs::read_to_string(final_output).unwrap(), "hevc converted video data\n");
}

#[test]
fn partial_success_flushes_filefind_index_changes_and_dryrun_leaves_index_unchanged() {
    let sandbox = Sandbox::new(
        r#"#!/bin/sh
for argument; do last=$argument; done
case "$*" in
    *broken.mkv*) exit 1;;
esac
printf 'hevc converted video data\n' > "$last"
"#,
    );
    let already_hevc = sandbox.videos().join("Clip.mp4");
    let to_convert = sandbox.videos().join("alpha.mkv");
    let broken = sandbox.videos().join("broken.mkv");
    fs::write(&already_hevc, b"hevc already encoded stream\n").unwrap();
    fs::write(&to_convert, b"h264 source and plenty of video data to compress").unwrap();
    fs::write(&broken, b"h264 broken source and plenty of video data to compress").unwrap();

    let index = IndexFixture::create(
        &sandbox.root.path().join("home/filefind.db"),
        sandbox.root.path(),
        &[already_hevc, to_convert.clone(), broken.clone()],
    );

    // Dry-run must not alter the seeded index.
    let dryrun = sandbox.run(&["--all", "--print", "--delete"]);
    assert!(dryrun.status.success());
    assert_eq!(index.pending_change_count(), 0, "a dry run queues nothing");
    assert_eq!(
        index.indexed_paths(),
        vec!["videos/Clip.mp4", "videos/alpha.mkv", "videos/broken.mkv"]
    );

    // Real run: Clip.mp4 is renamed to Clip.x265.mp4, alpha.mkv is converted and deleted, broken.mkv fails.
    let output = sandbox.run(&["--all", "--delete"]);
    assert!(output.status.success(), "{output:?}");
    assert!(sandbox.videos().join("Clip.x265.mp4").exists());
    assert!(!to_convert.exists());
    assert!(sandbox.videos().join("alpha.x265.mp4").exists());
    assert!(broken.exists());
    assert!(!sandbox.videos().join("broken.x265.mp4").exists());
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
    assert_eq!(index.indexed_paths(), vec!["videos/Clip.x265.mp4", "videos/broken.mkv"]);
}

/// Remove a fake tool from the sandbox, including its Windows launcher.
fn remove_tool(sandbox: &Sandbox, name: &str) {
    for file in [name.to_string(), format!("{name}.exe")] {
        let _ = fs::remove_file(sandbox.root.path().join("bin").join(file));
    }
}

#[test]
fn a_missing_ffprobe_stops_scan_and_database_runs() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    remove_tool(&sandbox, "ffprobe");
    let original = sandbox.videos().join("show.mkv");
    fs::write(&original, "h264 video data").unwrap();

    for arguments in [&["--delete"][..], &["--delete", "--from-db"][..]] {
        let output = sandbox.run(arguments);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ffprobe not found"),
            "{output:?}"
        );
    }
    assert_eq!(file_names(&sandbox.videos()), ["show.mkv"]);
}

#[test]
fn a_missing_ffmpeg_stops_a_real_run_but_not_a_dry_run() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    remove_tool(&sandbox, "ffmpeg");
    fs::write(sandbox.videos().join("show.mkv"), "h264 video data").unwrap();

    let dry_run = sandbox.run(&["--print"]);
    assert!(
        !String::from_utf8_lossy(&dry_run.stderr).contains("not found"),
        "{dry_run:?}"
    );

    let output = sandbox.run(&["--delete"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("ffmpeg not found"),
        "{output:?}"
    );
    assert_eq!(file_names(&sandbox.videos()), ["show.mkv"]);
}

#[test]
fn movie_mode_preserves_uppercase_and_mixed_case_subtitle_language_tags() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let movie = sandbox.videos().join("MixedCase.x265.mkv");
    fs::write(
        &movie,
        b"hevc original video\nsubtitle=ENG\nsubtitle=eng\nsubtitle=FIN\nsubtitle=ger\n",
    )
    .unwrap();

    let output = sandbox.run(&["--movie", "--delete"]);

    assert!(output.status.success(), "{output:?}");
    let contents = fs::read_to_string(&movie).unwrap();
    assert!(contents.contains("subtitle=ENG\n"), "lost ENG track: {contents}");
    assert!(contents.contains("subtitle=eng\n"), "lost eng track: {contents}");
    assert!(contents.contains("subtitle=FIN\n"), "lost FIN track: {contents}");
    assert!(!contents.contains("subtitle=ger\n"), "kept ger track: {contents}");
}

#[test]
fn movie_mode_uses_mkv_container_for_non_mkv_input_with_embedded_subtitles() {
    let sandbox = Sandbox::new(MOVIE_FFMPEG);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);
    let broadcast = sandbox.videos().join("Broadcast.ts");
    fs::write(
        &broadcast,
        b"h264 original broadcast with plenty of payload data\nsubtitle=eng\n",
    )
    .unwrap();

    let output = sandbox.run(&["--movie", "--all", "--delete"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(file_names(&sandbox.videos()), ["Broadcast.x265.mkv"]);
}

#[test]
fn log_dir_env_var_redirects_run_log_files() {
    let sandbox = Sandbox::new(FAKE_FFMPEG);
    let custom_logs = sandbox.root.path().join("custom-logs");
    fs::write(
        sandbox.videos().join("show.mkv"),
        b"h264 original video payload larger than fake output",
    )
    .unwrap();

    let output = sandbox
        .command(&["--delete"])
        .env("VCONVERT_LOG_DIR", &custom_logs)
        .output()
        .expect("vconvert should run");

    assert!(output.status.success(), "{output:?}");
    assert!(custom_logs.is_dir(), "expected custom log dir to be created");
    let log_files = file_names(&custom_logs);
    assert!(
        log_files.iter().any(|name| {
            name.starts_with("video_convert_")
                && Path::new(name)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("log"))
        }),
        "expected log file in custom log dir, got: {log_files:?}"
    );
}

#[test]
fn show_db_and_list_extensions_run_without_media_tools_or_creating_the_database() {
    let temp = TempDir::new().unwrap();
    let redb_path = temp.path().join("cli-tools.redb");
    let empty_bin = temp.path().join("empty_bin");
    fs::create_dir_all(&empty_bin).unwrap();

    let run_vconvert = |flag: &str| {
        Command::new(env!("CARGO_BIN_EXE_vconvert"))
            .arg(flag)
            .env("CLI_TOOLS_CONFIG", "")
            .env("CLI_TOOLS_DB", &redb_path)
            .env("FILEFIND_DB", temp.path().join("filefind.redb"))
            .env("FILEFIND_CONFIG", temp.path().join("filefind.toml"))
            .env("PATH", &empty_bin)
            .env("NO_COLOR", "1")
            .output()
            .expect("vconvert should run")
    };

    for flag in ["-S", "-E"] {
        let output = run_vconvert(flag);
        assert!(
            output.status.success(),
            "vconvert {flag} on a missing database failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!redb_path.exists(), "vconvert {flag} must not create cli-tools.redb");
    }

    let db = cli_tools_vconvert::Database::open_at(&redb_path).unwrap();
    let sample_info = cli_tools_vconvert::VideoInfo {
        codec: "h264".to_string(),
        bitrate_kbps: 9000,
        size_bytes: 5000,
        duration: 120.0,
        width: 1920,
        height: 1080,
        frames_per_second: 24.0,
        bit_depth: 8,
        warning: None,
    };
    db.upsert_pending_file(
        Path::new("/videos/pending.mkv"),
        "mkv",
        &sample_info,
        cli_tools_vconvert::PendingAction::Convert,
    )
    .unwrap();
    drop(db);

    let show = run_vconvert("-S");
    assert!(show.status.success(), "{show:?}");
    let show_stdout = String::from_utf8_lossy(&show.stdout);
    assert!(show_stdout.contains("pending.mkv"), "{show_stdout}");

    let extensions = run_vconvert("-E");
    assert!(extensions.status.success(), "{extensions:?}");
    let extensions_stdout = String::from_utf8_lossy(&extensions.stdout);
    assert!(extensions_stdout.contains(".mkv"), "{extensions_stdout}");
}

#[test]
fn mutating_database_modes_are_rejected_in_preview_without_touching_database() {
    let temp = TempDir::new().unwrap();
    let redb_path = temp.path().join("cli-tools.redb");
    let config_path = temp.path().join("cli-tools.toml");
    fs::write(&config_path, "[video_convert]\ndryrun = true\n").unwrap();

    // 1. Absent database: preview mutating commands must fail without creating cli-tools.redb.
    for flag in ["--clear-db", "--clean-cache"] {
        let cli_preview = Command::new(env!("CARGO_BIN_EXE_vconvert"))
            .args(["--print", flag])
            .env("CLI_TOOLS_CONFIG", "")
            .env("CLI_TOOLS_DB", &redb_path)
            .env("FILEFIND_DB", temp.path().join("filefind.redb"))
            .env("FILEFIND_CONFIG", temp.path().join("filefind.toml"))
            .env("NO_COLOR", "1")
            .output()
            .expect("vconvert should run");
        assert!(
            !cli_preview.status.success(),
            "vconvert --print {flag} must fail in preview mode"
        );
        assert!(
            !redb_path.exists(),
            "vconvert --print {flag} must not create cli-tools.redb"
        );

        let config_preview = Command::new(env!("CARGO_BIN_EXE_vconvert"))
            .arg(flag)
            .env("CLI_TOOLS_CONFIG", &config_path)
            .env("CLI_TOOLS_DB", &redb_path)
            .env("FILEFIND_DB", temp.path().join("filefind.redb"))
            .env("FILEFIND_CONFIG", temp.path().join("filefind.toml"))
            .env("NO_COLOR", "1")
            .output()
            .expect("vconvert should run");
        assert!(
            !config_preview.status.success(),
            "vconvert {flag} with config dryrun=true must fail"
        );
        assert!(
            !redb_path.exists(),
            "vconvert {flag} with config dryrun=true must not create cli-tools.redb"
        );
    }

    // 2. Seeded database: pending row and stale scan cache entry must survive preview calls,
    // while read-only display modes still succeed under --print.
    let mut db = cli_tools_vconvert::Database::open_at(&redb_path).unwrap();
    let missing_file = temp.path().join("missing.mkv");
    fs::write(&missing_file, b"seed").unwrap();
    let sample_info = cli_tools_vconvert::VideoInfo {
        codec: "h264".to_string(),
        bitrate_kbps: 9000,
        size_bytes: 5000,
        duration: 120.0,
        width: 1920,
        height: 1080,
        frames_per_second: 24.0,
        bit_depth: 8,
        warning: None,
    };
    db.upsert_pending_file(
        &missing_file,
        "mkv",
        &sample_info,
        cli_tools_vconvert::PendingAction::Convert,
    )
    .unwrap();
    db.upsert_scanned_file(&missing_file, &sample_info).unwrap();
    fs::remove_file(&missing_file).unwrap();
    drop(db);

    for flag in ["--clear-db", "--clean-cache"] {
        let output = Command::new(env!("CARGO_BIN_EXE_vconvert"))
            .args(["--print", flag])
            .env("CLI_TOOLS_CONFIG", "")
            .env("CLI_TOOLS_DB", &redb_path)
            .env("FILEFIND_DB", temp.path().join("filefind.redb"))
            .env("FILEFIND_CONFIG", temp.path().join("filefind.toml"))
            .env("NO_COLOR", "1")
            .output()
            .expect("vconvert should run");
        assert!(!output.status.success(), "vconvert --print {flag} must fail");
    }

    let db = cli_tools_vconvert::Database::open_at(&redb_path).unwrap();
    assert_eq!(db.get_stats().unwrap().total_files, 1, "pending row must survive");
    assert_eq!(
        db.scan_cache().scanned_file_count().unwrap(),
        1,
        "stale scan cache row must survive"
    );
    drop(db);

    for readonly_flag in ["--show-db", "--list-extensions"] {
        let output = Command::new(env!("CARGO_BIN_EXE_vconvert"))
            .args(["--print", readonly_flag])
            .env("CLI_TOOLS_CONFIG", "")
            .env("CLI_TOOLS_DB", &redb_path)
            .env("FILEFIND_DB", temp.path().join("filefind.redb"))
            .env("FILEFIND_CONFIG", temp.path().join("filefind.toml"))
            .env("NO_COLOR", "1")
            .output()
            .expect("vconvert readonly mode should run");
        assert!(
            output.status.success(),
            "vconvert --print {readonly_flag} should still succeed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn movie_conversion_and_mux_preserve_sidecars_replaced_during_ffmpeg() {
    // Fake ffmpeg that writes mapped subtitle tracks and atomically replaces any sidecar named *Edited*.
    let editing_ffmpeg = r#"#!/bin/sh
PATH="${PATH}:/bin:/usr/bin"
previous=; input=; external=0; languages=
for argument; do
    case "$previous" in
        -i)
            if [ -z "$input" ]; then
                input=$argument
            else
                case "$argument" in
                    *Edited.English.srt)
                        printf 'edited during encode\n' > "${argument}.tmp"
                        mv "${argument}.tmp" "$argument"
                        ;;
                    *Pair.English.idx)
                        sub="${argument%.idx}.sub"
                        printf 'edited sub payload\n' > "${sub}.tmp"
                        mv "${sub}.tmp" "$sub"
                        ;;
                esac
            fi
            ;;
        -map) case "$argument" in
            [1-9]*:s*) external=$((external+1));;
        esac;;
        -metadata:s:s:*) languages="$languages ${argument#language=}";;
    esac
    previous=$argument
done
printf 'hevc\n' > "$previous"
set -- $languages
while [ "$external" -gt 0 ]; do
    printf 'subtitle=%s\n' "${1-}" >> "$previous"
    [ "$#" = 0 ] || shift
    external=$((external-1))
done
"#;

    let sandbox = Sandbox::new(editing_ffmpeg);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);

    // 1. Conversion path: Edited sidecar survives while unchanged sidecar is deleted.
    let conv_video = sandbox.videos().join("Edited.mkv");
    let conv_edited_srt = sandbox.videos().join("Edited.English.srt");
    let conv_unchanged_srt = sandbox.videos().join("Edited.Finnish.srt");
    fs::write(
        &conv_video,
        b"h264 source video with plenty of payload data to compress cleanly into hevc output",
    )
    .unwrap();
    fs::write(&conv_edited_srt, b"original english subtitles").unwrap();
    fs::write(&conv_unchanged_srt, b"original finnish subtitles").unwrap();

    // 2. Subtitle-mux path with paired .idx/.sub: editing .sub keeps BOTH .idx and .sub usable.
    let mux_video = sandbox.videos().join("Pair.x265.mkv");
    let pair_idx = sandbox.videos().join("Pair.English.idx");
    let pair_sub = sandbox.videos().join("Pair.English.sub");
    fs::write(&mux_video, b"hevc already encoded").unwrap();
    fs::write(&pair_idx, b"idx header").unwrap();
    fs::write(&pair_sub, b"original sub payload").unwrap();

    let output = sandbox.run(&["--movie", "--delete"]);
    assert!(
        output.status.success(),
        "vconvert --movie should succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Completed outputs exist.
    assert!(sandbox.videos().join("Edited.x265.mkv").is_file());
    assert!(sandbox.videos().join("Pair.x265.mkv").is_file());

    // Edited .srt survived with the new contents.
    // Unchanged .srt was removed.
    assert_eq!(
        fs::read_to_string(&conv_edited_srt).ok().as_deref(),
        Some("edited during encode\n"),
        "sidecar edited during conversion must survive"
    );
    assert!(!conv_unchanged_srt.exists(), "unchanged sidecar should be removed");

    // Paired .idx/.sub both survived so the edited VobSub pair stays usable.
    assert_eq!(
        fs::read_to_string(&pair_idx).ok().as_deref(),
        Some("idx header"),
        "paired .idx must survive when .sub changed during muxing"
    );
    assert_eq!(
        fs::read_to_string(&pair_sub).ok().as_deref(),
        Some("edited sub payload\n"),
        "edited .sub must survive"
    );
}

#[test]
fn movie_mode_transcodes_only_retained_mov_text_subtitles_when_muxing_mp4_to_mkv() {
    let args_log_dir = TempDir::new().unwrap();
    let args_log = args_log_dir.path().join("ffmpeg-args.txt");
    let logging_ffmpeg = format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
previous=; input=; internal=; external=0; languages=
for argument; do
    case "$previous" in
        -i) [ -n "$input" ] || input=$argument;;
        -map) case "$argument" in
            0:s:m:language:*) internal="$internal ${{argument##*:}}";;
            [1-9]*:s*) external=$((external+1));;
        esac;;
        -metadata:s:s:*) languages="$languages ${{argument#language=}}";;
    esac
    previous=$argument
done
printf 'hevc\n' > "$previous"
for language in $internal; do
    /usr/bin/grep "^subtitle=$language\(:.*\)\?$" "$input" >> "$previous"
done
set -- $languages
while [ "$external" -gt 0 ]; do
    printf 'subtitle=%s\n' "${{1-}}" >> "$previous"
    [ "$#" = 0 ] || shift
    external=$((external-1))
done
"#,
        args_log.display()
    );

    let sandbox = Sandbox::new(&logging_ffmpeg);
    sandbox.write_script("ffprobe", MOVIE_FFPROBE);

    let input_mp4 = sandbox.videos().join("Movie.x265.mp4");
    let external_srt = sandbox.videos().join("Movie.English.srt");
    fs::write(
        &input_mp4,
        "hevc\nsubtitle=spa:mov_text\nsubtitle=eng:mov_text\nsubtitle=fin:subrip\n",
    )
    .unwrap();
    fs::write(&external_srt, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();

    let output = sandbox.run(&["--movie"]);
    assert!(
        output.status.success(),
        "vconvert --movie should succeed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(sandbox.videos().join("Movie.x265.mkv").is_file());

    let logged = fs::read_to_string(&args_log).unwrap();
    let args: Vec<&str> = logged.lines().collect();
    assert!(args.windows(2).any(|pair| pair == ["-c:s:0", "srt"]), "{args:?}");
    assert!(
        !args.contains(&"-c:s:1"),
        "compatible fin subrip must stay copied: {args:?}"
    );
    assert!(!args.contains(&"-c:s:2"), "external srt must stay copied: {args:?}");
    assert!(
        args.windows(2).any(|pair| pair == ["-metadata:s:s:2", "language=eng"]),
        "{args:?}"
    );
}
