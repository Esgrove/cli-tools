//! Ranking the files of a duplicate group to suggest the one to keep.

use std::collections::HashMap;
use std::path::PathBuf;

use cli_tools_dupefind::DupeFileInfo;
use cli_tools_media::video_info::VideoInfo;

use super::actions::is_in_duplicates_directory;

/// Find the index of the best file to preselect using filename heuristics only.
#[cfg(test)]
pub fn find_best_file_index(files: &[&DupeFileInfo]) -> usize {
    find_best_file_index_with_metadata(files, &HashMap::new())
}

/// Find the index of the best file to keep using probed [`VideoInfo`] metadata when available,
/// falling back to filename resolution and codec labels when metadata is absent.
///
/// Files outside any `Duplicates` directory are always preferred over copies already inside `Duplicates`.
pub fn find_best_file_index_with_metadata(files: &[&DupeFileInfo], metadata: &HashMap<PathBuf, VideoInfo>) -> usize {
    files
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            let left_outside = !is_in_duplicates_directory(&left.path);
            let right_outside = !is_in_duplicates_directory(&right.path);

            let left_score = rank_file(left, metadata.get(&left.path));
            let right_score = rank_file(right, metadata.get(&right.path));

            left_outside
                .cmp(&right_outside)
                .then_with(|| left_score.cmp(&right_score))
        })
        .map_or(0, |(idx, _)| idx)
}

/// Composite quality rank for one duplicate candidate.
pub(super) fn rank_file(file: &DupeFileInfo, info: Option<&VideoInfo>) -> (u64, u8, u64, u64, u8, u8) {
    let (filename_res, filename_codec) = score_file(file);
    info.map_or_else(
        || {
            (
                u64::from(filename_res),
                filename_codec,
                0,
                0,
                filename_res,
                filename_codec,
            )
        },
        |info| {
            let pixels = info
                .resolution
                .map_or_else(|| u64::from(filename_res), |res| res.pixel_count());
            let codec_rank = info.codec.as_deref().map_or(filename_codec, codec_quality_rank);
            let bitrate = info.bitrate_kbps.unwrap_or(0);
            let size = info.size_bytes.unwrap_or(0);
            (pixels, codec_rank, bitrate, size, filename_res, filename_codec)
        },
    )
}

/// Rank codecs for duplicate selection: modern HEVC/AV1 > H.264/AVC > other/unknown.
pub(super) fn codec_quality_rank(codec: &str) -> u8 {
    match codec.to_ascii_lowercase().as_str() {
        "av1" | "hevc" | "h265" | "x265" => 2,
        "h264" | "avc" | "x264" | "vp9" => 1,
        _ => 0,
    }
}

/// Score a file based on resolution and codec labels when video metadata is unavailable.
pub(super) fn score_file(file: &DupeFileInfo) -> (u8, u8) {
    let filename_lower = file.filename.to_lowercase();

    let resolution_score = if filename_lower.contains("2160p") || filename_lower.contains(".4k") {
        4
    } else if filename_lower.contains("1440p") {
        3
    } else if filename_lower.contains("1080p") {
        2
    } else {
        u8::from(filename_lower.contains("720p"))
    };

    let codec_score = if filename_lower.contains("x265")
        || filename_lower.contains("hevc")
        || filename_lower.contains("h265")
        || filename_lower.contains("av1")
    {
        2
    } else {
        u8::from(filename_lower.contains("x264") || filename_lower.contains("h264"))
    };

    (resolution_score, codec_score)
}

#[cfg(test)]
mod test_file_scoring {
    use std::path::PathBuf;

    use super::*;

    fn make_file(filename: &str) -> DupeFileInfo {
        DupeFileInfo::new(PathBuf::from(filename), "mp4".to_string())
    }

    #[test]
    fn prefers_higher_resolution_then_x265() {
        let lower_resolution = make_file("movie.720p.x265.mp4");
        let high_resolution_x264 = make_file("movie.1080p.x264.mp4");
        let high_resolution_x265 = make_file("movie.1080p.x265.mp4");
        let files = vec![&lower_resolution, &high_resolution_x264, &high_resolution_x265];

        assert_eq!(find_best_file_index(&files), 2);
    }

    #[test]
    fn empty_file_list_defaults_to_first_index() {
        assert_eq!(find_best_file_index(&[]), 0);
    }

    #[test]
    fn prefers_probed_metadata_over_misleading_filename_labels() {
        let low_actual = make_file("movie.2160p.x265.mp4");
        let high_actual = make_file("movie_plain.mp4");
        let mut metadata = HashMap::new();
        metadata.insert(
            low_actual.path.clone(),
            VideoInfo {
                resolution: Some(cli_tools_media::Resolution::new(1280, 720)),
                codec: Some("h264".to_string()),
                bitrate_kbps: Some(2000),
                size_bytes: Some(100_000),
                ..Default::default()
            },
        );
        metadata.insert(
            high_actual.path.clone(),
            VideoInfo {
                resolution: Some(cli_tools_media::Resolution::new(3840, 2160)),
                codec: Some("hevc".to_string()),
                bitrate_kbps: Some(15_000),
                size_bytes: Some(500_000),
                ..Default::default()
            },
        );

        let files = vec![&low_actual, &high_actual];
        assert_eq!(find_best_file_index_with_metadata(&files, &metadata), 1);
    }
}
