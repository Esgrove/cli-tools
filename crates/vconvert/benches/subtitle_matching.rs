//! Benchmarks for matching movie subtitle sidecars to videos.
//!
//! Matches 500 generated subtitles against 5000 generated video stems spread over 100 directories,
//! and scores single video and subtitle stem pairs.

use std::hint::black_box;
use std::path::{Path, PathBuf};

use criterion::{Criterion, criterion_group, criterion_main};

use cli_tools_vconvert::types::{VideoFile, match_subtitles_to_videos, movie_subtitle_match_score};

/// Number of generated directories.
const DIRECTORY_COUNT: usize = 100;
/// Number of generated videos in each directory.
const VIDEOS_PER_DIRECTORY: usize = 50;
/// Number of generated subtitles in each directory.
const SUBTITLES_PER_DIRECTORY: usize = 5;
/// Title words combined into the generated movie titles.
const TITLE_WORDS: [&str; 12] = [
    "Night", "River", "Last", "Return", "Shadow", "Empire", "Winter", "Garden", "Silent", "Storm", "Glass", "Harbor",
];

/// Generated videos and the subtitle paths matched against them.
struct MatchingFixture {
    videos: Vec<VideoFile>,
    subtitle_paths: Vec<PathBuf>,
}

/// A generated movie title stem for one video of one directory.
fn movie_stem(directory: usize, video: usize) -> String {
    let first = title_word(directory + video);
    let second = title_word(directory * 7 + video * 3);
    let year = 1950 + (directory * VIDEOS_PER_DIRECTORY + video) % 75;
    format!("{first}.{second}.Part.{video}.{year}.1080p.BluRay.x265")
}

/// The title word at `index`, wrapping around the word list.
fn title_word(index: usize) -> &'static str {
    TITLE_WORDS.get(index % TITLE_WORDS.len()).copied().unwrap_or_default()
}

/// Build the videos and subtitles, with matched, extended, ambiguous, and unmatched subtitles in every directory.
fn matching_fixture() -> MatchingFixture {
    let mut videos = Vec::with_capacity(DIRECTORY_COUNT * VIDEOS_PER_DIRECTORY);
    let mut subtitle_paths = Vec::with_capacity(DIRECTORY_COUNT * SUBTITLES_PER_DIRECTORY);
    for directory in 0..DIRECTORY_COUNT {
        let root = PathBuf::from(format!("library/collection{directory}"));
        for video in 0..VIDEOS_PER_DIRECTORY {
            videos.push(VideoFile::new(
                &root.join(format!("{}.mkv", movie_stem(directory, video))),
                0,
            ));
        }
        let ambiguous = movie_stem(directory, 3).replace(".1080p", ".2160p");
        videos.push(VideoFile::new(&root.join(format!("{ambiguous}.mp4")), 0));

        let matched = movie_stem(directory, 1).replace(".1080p.BluRay.x265", "");
        subtitle_paths.push(root.join(format!("{matched}.English.srt")));
        subtitle_paths.push(root.join(format!("{matched}.Finnish.srt")));
        subtitle_paths.push(root.join(format!("{}.Directors.Cut.srt", movie_stem(directory, 2))));
        subtitle_paths.push(root.join(format!("{}.English.srt", movie_stem(directory, 3))));
        subtitle_paths.push(root.join(format!("Unrelated.Feature.{directory}.srt")));
    }
    MatchingFixture { videos, subtitle_paths }
}

/// Benchmark matching every generated subtitle to the generated videos.
fn bench_match_subtitles(c: &mut Criterion) {
    let fixture = matching_fixture();
    c.bench_function("subtitle_matching/match_500_subtitles_5000_videos", |b| {
        b.iter(|| {
            black_box(match_subtitles_to_videos(
                black_box(&fixture.videos),
                fixture.subtitle_paths.iter().map(PathBuf::as_path),
            ))
        });
    });
}

/// Benchmark scoring single video and subtitle stem pairs.
fn bench_score_pair(c: &mut Criterion) {
    let video_stem = movie_stem(4, 1);
    let subtitle = Path::new("Night.Storm.Part.1.2004.English.srt");
    let subtitle_stem = subtitle.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
    c.bench_function("subtitle_matching/score_pair", |b| {
        b.iter(|| {
            black_box(movie_subtitle_match_score(
                black_box(&video_stem),
                black_box(subtitle_stem),
            ))
        });
    });
}

criterion_group!(benches, bench_match_subtitles, bench_score_pair);
criterion_main!(benches);
