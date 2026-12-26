//! The trackrename run.
//!
//! `TrackRenamer` gathers the audio files, formats their tags and file names,
//! asks before writing changes, renames the files, and collects duplicates into a Serato crate.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use cli_tools_common::{
    OverwritePolicy, PathChange, RenameOutcome, file_name_problem, get_user_confirmation, print_bold, print_error,
    print_green, print_yellow, windows_file_name_problem, write_atomically,
};
use colored::{ColoredString, Colorize};
use itertools::Itertools;
use rayon::prelude::*;

use crate::RenamerArgs;
use crate::config::Config;
use crate::statistics::Statistics;

use track_rename::file_format::FileFormat;
use track_rename::genre::GENRE_MAPPINGS;
use track_rename::output::{print_divider, print_stacked_diff};
use track_rename::serato;
use track_rename::serato::SeratoCrate;
use track_rename::serato::serato_crate;
use track_rename::state::State;
use track_rename::tags;
use track_rename::tags::{FileTags, ReadTags};
use track_rename::track::{DJ_MUSIC_PATH, Track};
use track_rename::utils;

/// Number of tracks whose tags are read in parallel before processing them in order.
const PREFETCH_CHUNK_SIZE: usize = 128;

/// Audio track tag and filename formatting.
#[derive(Debug, Default)]
pub struct TrackRenamer {
    /// Input directory or audio file.
    root: PathBuf,
    /// Run options from the command line and the user config.
    config: Config,
    /// Stored state of the tracks processed on earlier runs.
    state: State,
    /// Counters for the summary.
    stats: Statistics,
    /// The gathered tracks.
    tracks: Vec<Track>,
    /// Number of gathered tracks.
    tracks_count: usize,
    /// Paths of the tracks whose tags could not be read or walked, for the failure log.
    failed_files: Vec<String>,
    /// The processed tracks by lowercase formatted name, for duplicate detection.
    processed_files: HashMap<String, Vec<ProcessedFile>>,
    /// Paths of files that a renamed track replaced. The tracks gathered at these paths are gone.
    overwritten_paths: Vec<PathBuf>,
    /// Number of tracks per genre.
    genres: HashMap<String, usize>,
    /// Number of tracks per tag version.
    tag_versions: HashMap<String, usize>,
    /// Directories whose genre mappings have already been checked.
    checked_genre_mappings: HashSet<String>,
    /// Directory of the previously processed track, for printing directory changes.
    current_path: PathBuf,
    /// Completed renames and removals, queued for the filefind index after the run.
    path_changes: Vec<PathChange>,
    /// Old paths of the renamed and converted tracks, whose state entries are removed after the run.
    replaced_paths: Vec<PathBuf>,
}

/// A processed track in the list of duplicate names.
#[derive(Debug)]
struct ProcessedFile {
    /// Index of the track.
    index: usize,
    /// Its path after processing.
    path: PathBuf,
}

/// Terminal output settings shared by all tracks during processing.
struct OutputHeaders {
    fix_tags: ColoredString,
    write_tags: ColoredString,
    rename_file: ColoredString,
    max_index_width: usize,
}

/// Track data read ahead of the sequential processing loop.
#[derive(Default)]
struct Prefetch {
    status: FileStatus,
    needs_processing: Option<bool>,
    file_tags: Option<FileTags>,
}

/// File system status of a track.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum FileStatus {
    /// Not checked yet.
    #[default]
    Unknown,
    /// File no longer exists.
    Missing,
    /// File exists but is empty, for example a Dropbox online-only placeholder.
    Empty,
    /// File exists and has content.
    Present,
}

/// Outcome of attempting to update a track's tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagWriteOutcome {
    Unchanged,
    Written,
    Preview,
    Declined,
    Failed,
}

impl TrackRenamer {
    /// Create Renamer from command line arguments.
    ///
    /// # Errors
    /// Returns an error if the input path cannot be resolved or the user config cannot be read.
    pub fn new(args: &RenamerArgs) -> Result<Self> {
        let root = utils::resolve_input_path(args.path.as_deref())?;
        Ok(Self {
            root,
            config: Config::from_args(args)?,
            state: State::open()?,
            ..Default::default()
        })
    }

    /// Create Renamer with config directly. Used in tests.
    #[cfg(test)]
    pub fn new_with_config(path: PathBuf, config: Config) -> Self {
        Self {
            root: path,
            config,
            ..Default::default()
        }
    }

    /// Gather and process supported audio files.
    ///
    /// # Errors
    /// Returns an error if ffmpeg is missing for `--convert`, or gathering, processing, or updating the state fails.
    pub fn run(&mut self) -> Result<()> {
        if self.config.debug {
            println!("{}", self.config);
            println!("State: {}", self.state.len().unwrap_or(0));
        }

        if self.config.convert_failed && !cli_tools_common::command_exists("ffmpeg") {
            anyhow::bail!("Convert failed specified but ffmpeg command was not found!")
        }

        self.gather_files()?;
        let processed = self.process_tracks();
        self.queue_index_changes();
        // The tracks finished before a fatal error are stored, so the next run does not process them again.
        let state_updated = self.update_state();
        processed?;
        state_updated
    }

    /// Gather audio files recursively from the root path.
    ///
    /// # Errors
    /// Returns an error if no supported audio files are found.
    pub fn gather_files(&mut self) -> Result<()> {
        let start_instant = Instant::now();
        let mut track_list: Vec<Track> = if self.root.is_file() {
            if let Some(mut track) = Track::try_from_path(&self.root) {
                track.number = 1;
                vec![track]
            } else {
                Vec::new()
            }
        } else {
            self.get_tracks_from_root_directory()
        };

        if track_list.is_empty() {
            anyhow::bail!("no supported audio files found");
        }

        // Assign track numbers for nice print output
        for (number, track) in track_list.iter_mut().enumerate() {
            track.number = number + 1;
        }

        self.tracks_count = track_list.len();
        self.tracks = track_list;

        if self.config.verbose {
            if self.tracks_count < 100 {
                let index_width: usize = self.tracks_count.checked_ilog10().unwrap_or(0) as usize + 1;
                for track in &self.tracks {
                    println!("{:>width$}: {}", track.number, track, width = index_width);
                }
            }
            self.print_extension_counts();
        }
        if self.config.debug {
            let duration = start_instant.elapsed();
            println!("Time taken: {:.3}s", duration.as_secs_f64());
        }
        Ok(())
    }

    /// Format tags and rename files if needed.
    ///
    /// # Errors
    /// Returns an error if processing a track fails, for example when a renamed test file cannot be removed,
    /// or when writing a log fails.
    pub fn process_tracks(&mut self) -> Result<()> {
        if self.config.verbose {
            if self.tracks_count == 0 {
                print_green!("No tracks to process");
                return Ok(());
            } else if self.tracks_count == 1 {
                print_bold!("Processing 1 track...");
            } else {
                print_bold!("Processing {} tracks...", self.tracks_count);
            }
        }

        let dryrun_header = if self.config.print_only {
            println!("{}", "Running in print-only mode".yellow().bold());
            " (dryrun)"
        } else {
            ""
        };
        let headers = OutputHeaders {
            fix_tags: format!("Fix tags{dryrun_header}:").blue().bold(),
            write_tags: format!("Write tags{dryrun_header}:").blue().bold(),
            rename_file: format!("Rename file{dryrun_header}:").cyan().bold(),
            max_index_width: self.tracks_count.checked_ilog10().unwrap_or(0) as usize + 1,
        };

        self.current_path = self.root.clone();

        let start_instant = Instant::now();
        let mut tracks = std::mem::take(&mut self.tracks);
        let result = self.process_in_chunks(&mut tracks, &headers);
        self.tracks = tracks;
        result?;

        self.print_summary(start_instant)
    }

    /// Process tracks in order, reading tags for each chunk in parallel beforehand.
    fn process_in_chunks(&mut self, tracks: &mut [Track], headers: &OutputHeaders) -> Result<()> {
        for (chunk_index, chunk) in tracks.chunks_mut(PREFETCH_CHUNK_SIZE).enumerate() {
            let prefetched = self.prefetch(chunk);
            for ((offset, track), prefetch) in chunk.iter_mut().enumerate().zip(prefetched) {
                self.process_track(chunk_index * PREFETCH_CHUNK_SIZE + offset, track, prefetch, headers)?;
            }
        }
        Ok(())
    }

    /// Check state and read tags in parallel for tracks that will be processed.
    ///
    /// Nothing is printed here: any failure is left for the sequential loop to handle and report.
    fn prefetch(&self, chunk: &[Track]) -> Vec<Prefetch> {
        // Overwriting renames can replace files later in the same chunk after their tags were read.
        if self.config.overwrite_existing {
            return std::iter::repeat_with(Prefetch::default).take(chunk.len()).collect();
        }

        let needs_processing: Vec<Option<bool>> = chunk
            .iter()
            .map(|track| {
                if self.is_excluded(track) {
                    None
                } else {
                    self.check_state(track).ok()
                }
            })
            .collect();

        chunk
            .par_iter()
            .zip(needs_processing)
            .map(|(track, needs_processing)| {
                let status = FileStatus::check(&track.path);
                let file_tags = if status == FileStatus::Present && needs_processing == Some(true) {
                    FileTags::read_quiet(track)
                } else {
                    None
                };
                Prefetch {
                    status,
                    needs_processing,
                    file_tags,
                }
            })
            .collect()
    }

    /// Check state, fix tags and rename the file for a single track.
    fn process_track(
        &mut self,
        index: usize,
        track: &mut Track,
        prefetch: Prefetch,
        headers: &OutputHeaders,
    ) -> Result<()> {
        if self.is_overwritten(&track.path) {
            // Another track has this path now, and is the one to store and to report.
            track.not_processed = true;
            return Ok(());
        }
        self.print_directory_change(track);
        self.check_genre_mapping(track);

        if !self.config.silent {
            Self::print_running_index(self.tracks_count, track.number, headers.max_index_width);
        }

        if self.should_skip(track, prefetch.status, headers.max_index_width) {
            return Ok(());
        }

        let needs_processing = prefetch
            .needs_processing
            .unwrap_or_else(|| self.needs_processing(track));
        if !needs_processing {
            self.record_processed(track.name.to_lowercase(), index, &track.path);
            return Ok(());
        }

        let read = prefetch
            .file_tags
            .map(ReadTags::from)
            .or_else(|| self.read_tags_or_convert(track));
        let Some(read) = read else {
            track.not_processed = true;
            return Ok(());
        };
        if read.walk_error.is_some() {
            // lofty's whole-file read may have lost the frames after the damage,
            // so writing the tag back or renaming from it could lose data.
            track.not_processed = true;
            self.stats.unreadable_tags += 1;
            if self.config.log_failures {
                self.failed_files.push(utils::path_to_string(&track.path));
            }
            return Ok(());
        }
        let repaired_frames = read.repairs();
        let mut file_tags = read.tags;

        *self.tag_versions.entry(file_tags.version_label()).or_insert(0) += 1;

        if self.config.debug && self.config.verbose {
            println!();
            tags::print_tag_data(&file_tags);
            serato::print_serato_tags(&file_tags);
        }

        track.format_tags(&file_tags);
        track.tags.repaired_frames = repaired_frames;
        let formatted_name = track.formatted_filename();
        if formatted_name.is_empty() {
            print_error!("\nFormatted name should never be empty: {}", track.path.display());
            track.not_processed = true;
            return Ok(());
        }

        let tag_outcome = self.fix_tags(track, &mut file_tags, headers);

        if !track.tags.formatted_genre.is_empty() {
            *self.genres.entry(track.tags.formatted_genre.clone()).or_insert(0) += 1;
        }

        let formatted_name_lower = formatted_name.to_lowercase();
        if self.config.tags_only && track.formatted_filename_with_extension() != track.filename() {
            track.not_processed = true;
        } else if !self.config.tags_only && tag_outcome.allows_rename() {
            self.rename_file(track, &formatted_name, &formatted_name_lower, headers)?;
        }
        self.record_processed(formatted_name_lower, index, &track.path);
        Ok(())
    }

    /// Print the current directory when iterating in directory order.
    fn print_directory_change(&mut self, track: &Track) {
        if !self.config.silent && !self.config.sort_files && self.current_path != track.root {
            self.current_path.clone_from(&track.root);
            let path = utils::path_to_string_relative(&self.current_path);
            if !path.is_empty() {
                println!("\n{}", path.magenta());
            }
        }
    }

    /// Warn once per DJ music subdirectory that is missing a genre mapping.
    fn check_genre_mapping(&mut self, track: &Track) {
        if !self.checked_genre_mappings.contains(track.directory.as_str())
            && utils::contains_subpath(&track.root, DJ_MUSIC_PATH.as_path())
        {
            if !GENRE_MAPPINGS.contains_key(track.directory.as_str()) {
                print_yellow!("\nWARNING: DJ music folder missing genre mapping: {}", track.directory);
            } else if GENRE_MAPPINGS.get(track.directory.as_str()).unwrap_or(&"").is_empty() {
                print_yellow!("\nWARNING: Empty genre mapping for: {}", track.directory);
            }
            self.checked_genre_mappings.insert(track.directory.clone());
        }
    }

    /// Return true for excluded, missing, or zero-size tracks, printing the reason.
    fn should_skip(&self, track: &mut Track, status: FileStatus, max_index_width: usize) -> bool {
        if self.is_excluded(track) {
            if self.config.verbose {
                track.show(self.tracks_count, max_index_width);
                let message = format!("Skipping track in exclude list: {track}");
                print_yellow!("{message}");
                print_divider(&message, 0);
            }
            return true;
        }

        let status = if status == FileStatus::Unknown {
            FileStatus::check(&track.path)
        } else {
            status
        };
        match status {
            // File might have been deleted between gathering files and now,
            // for example when handling duplicates.
            FileStatus::Missing => {
                track.show(self.tracks_count, max_index_width);
                let message = format!("Track no longer exists: {track}");
                print_error!("{message}");
                print_divider(&message, 0);
                true
            }
            FileStatus::Empty => {
                track.not_processed = true;
                track.show(self.tracks_count, max_index_width);
                track.print_zero_size_warning();
                track.print_divider(self.tracks_count, max_index_width);
                true
            }
            FileStatus::Unknown | FileStatus::Present => false,
        }
    }

    /// Return true if the track is in the user config exclude list.
    fn is_excluded(&self, track: &Track) -> bool {
        self.config
            .excluded_tracks
            .iter()
            .any(|excluded_file| excluded_file == track)
    }

    /// Return true if the track has changed or has not been processed with this version.
    fn needs_processing(&self, track: &Track) -> bool {
        self.check_state(track).unwrap_or_else(|error| {
            eprintln!("Failed to read state for {}: {error}", track.path.display());
            true
        })
    }

    /// Compare the track against the stored state without printing errors.
    fn check_state(&self, track: &Track) -> Result<bool> {
        if self.config.no_state || self.config.rename_files || self.config.write_all_tags {
            return Ok(true);
        }
        Ok(self
            .state
            .get(&track.path)?
            .is_none_or(|state| state.modified != track.metadata.modified || state.version != track.metadata.version))
    }

    /// Read tags, converting unreadable MP3 files to AIF if enabled.
    fn read_tags_or_convert(&mut self, track: &mut Track) -> Option<ReadTags> {
        let verbose = self.config.verbose || self.config.debug;
        // Zero-size files have already been skipped, so read directly without checking the size again.
        let mut tag_result = FileTags::read_reporting(track, verbose);
        if tag_result.is_none() && self.config.convert_failed && track.format == FileFormat::Mp3 {
            tag_result = self.convert_to_aif(track, verbose);
        }
        if tag_result.is_none() {
            self.stats.failed += 1;
            if self.config.log_failures {
                self.failed_files.push(utils::path_to_string(&track.path));
            }
        }
        tag_result
    }

    /// Convert an MP3 whose tags cannot be read to AIF and read the tags of the result.
    ///
    /// Print mode only reports the conversion, and without `--force` the user confirms it first,
    /// since the MP3 is moved to the trash afterwards.
    fn convert_to_aif(&mut self, track: &mut Track, verbose: bool) -> Option<ReadTags> {
        if self.config.print_only {
            println!("{}", format!("Would convert MP3 to AIF: {track}").yellow());
            return None;
        }
        println!("Convert MP3 to AIF: {track}");
        if !self.config.force && !confirm() {
            return None;
        }
        println!("Converting MP3 to AIF...");
        match track.convert_mp3_to_aif() {
            Ok(aif_track) => {
                self.stats.converted += 1;
                // The index entry of the MP3 moves to the AIF file that replaces it.
                self.path_changes
                    .push(PathChange::moved_file(&track.path, &aif_track.path));
                self.replaced_paths.push(track.path.clone());
                *track = aif_track;
                FileTags::read_reporting(track, verbose)
            }
            Err(error) => {
                eprintln!("{error}");
                None
            }
        }
    }

    /// Show tag changes and write them to the file if confirmed.
    fn fix_tags(&mut self, track: &mut Track, file_tags: &mut FileTags, headers: &OutputHeaders) -> TagWriteOutcome {
        let tags_changed = track.tags.changed();
        if !tags_changed && !self.config.write_all_tags {
            return TagWriteOutcome::Unchanged;
        }
        // `--all-tags` rewrites an unchanged tag, and a prompt for it must name the file it is about.
        let shown = tags_changed || !(self.config.force || self.config.print_only);
        if shown {
            track.show(self.tracks_count, headers.max_index_width);
        }
        if tags_changed {
            self.stats.tags += 1;
            println!("{}", headers.fix_tags);
            track.tags.show_diff();
        } else if shown {
            println!("{}", headers.write_tags);
        }
        let outcome = if self.config.print_only {
            track.not_processed = true;
            TagWriteOutcome::Preview
        } else if !self.config.force && !confirm() {
            track.not_processed = true;
            TagWriteOutcome::Declined
        } else if Self::write_tags(track, file_tags) {
            if tags_changed {
                track.tags_updated = true;
                self.stats.tags_fixed += 1;
            }
            match utils::get_file_modified_time(&track.path) {
                Ok(modified) => track.metadata.modified = modified,
                Err(error) => {
                    print_error!("Failed to read modified time for {}: {error}", track.path.display());
                    track.not_processed = true;
                }
            }
            TagWriteOutcome::Written
        } else {
            track.not_processed = true;
            TagWriteOutcome::Failed
        };
        if shown {
            track.print_divider(self.tracks_count, headers.max_index_width);
        }
        outcome
    }

    /// Rename the file to match the formatted name if needed.
    fn rename_file(
        &mut self,
        track: &mut Track,
        formatted_name: &str,
        formatted_name_lower: &str,
        headers: &OutputHeaders,
    ) -> Result<()> {
        let formatted_file_name = format!("{formatted_name}.{}", track.format);
        let formatted_path = track.path_with_new_name(&formatted_file_name);

        // Compare the paths, not their display strings,
        // which drop the bytes of a name that are not valid UTF-8 and would hide the rename that removes them.
        if formatted_path == track.path {
            return Ok(());
        }

        // Music libraries are often synced between computers,
        // so a name that Windows cannot hold is refused on every platform.
        if let Some(problem) =
            file_name_problem(&formatted_file_name).or_else(|| windows_file_name_problem(&formatted_file_name))
        {
            track.not_processed = true;
            track.show(self.tracks_count, headers.max_index_width);
            print_error!("Not renaming to \"{formatted_file_name}\", since the name {problem}");
            track.print_divider(self.tracks_count, headers.max_index_width);
            return Ok(());
        }

        let formatted_path_string = utils::path_to_string_relative(&formatted_path);
        let original_path_string = utils::path_to_string_relative(&track.path);

        // The formatted path can name the track file itself under another spelling,
        // such as a capitalization only change on a case-insensitive file system,
        // which renames the file instead of colliding with it.
        let target_exists = formatted_path.is_file();
        let same_file = target_exists && cli_tools_common::paths_refer_to_same_entry(&track.path, &formatted_path);
        if target_exists && !same_file && !self.config.overwrite_existing {
            // The duplicate stays out of the state, so it is reported again until it is resolved.
            track.not_processed = true;
            self.report_duplicate(track, &original_path_string, &formatted_path_string, headers);
            return Ok(());
        }

        // Rename files if the flag was given or if tags were not changed
        if !self.config.rename_files && track.tags_updated {
            track.not_processed = true;
            return Ok(());
        }

        track.show(self.tracks_count, headers.max_index_width);
        println!("{}", headers.rename_file);
        print_stacked_diff(&track.filename(), &formatted_file_name);
        self.stats.to_rename += 1;
        if self.config.print_only || !(self.config.force || confirm()) {
            track.not_processed = true;
            track.print_divider(self.tracks_count, headers.max_index_width);
            return Ok(());
        }

        let is_overwrite = target_exists && !same_file;
        let policy = if self.config.overwrite_existing {
            OverwritePolicy::Overwrite
        } else {
            OverwritePolicy::Skip
        };
        if is_overwrite {
            print_yellow!("Overwriting existing file: {formatted_path_string}");
        }
        let outcome = match cli_tools_common::safe_rename(&track.path, &formatted_path, policy) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.report_rename_failure(track, &original_path_string, &error, headers);
                return Ok(());
            }
        };
        match outcome {
            RenameOutcome::Renamed | RenameOutcome::CaseRenamed => {}
            RenameOutcome::Unchanged => {
                track.print_divider(self.tracks_count, headers.max_index_width);
                return Ok(());
            }
            RenameOutcome::SkippedExisting => {
                track.not_processed = true;
                self.report_duplicate(track, &original_path_string, &formatted_path_string, headers);
                return Ok(());
            }
        }
        self.path_changes
            .push(PathChange::moved_file(&track.path, &formatted_path));
        self.replaced_paths.push(track.path.clone());
        if self.config.test_mode && formatted_path.exists() {
            fs::remove_file(formatted_path).context("Failed to remove renamed file")?;
        } else {
            // Update track data with the renamed path
            match track.renamed_track(formatted_path.clone(), formatted_name.to_string()) {
                Ok(renamed) => *track = renamed,
                Err(error) => {
                    // The file was renamed, but its new metadata cannot be read for the state,
                    // so the track keeps its new path and is processed again on the next run.
                    track.path = formatted_path;
                    self.report_rename_failure(track, &original_path_string, &error, headers);
                    return Ok(());
                }
            }
        }
        self.stats.renamed += 1;
        if is_overwrite {
            self.stats.overwritten += 1;
            // The replaced track is not a duplicate, unlike one of the same name in another place.
            if let Some(files) = self.processed_files.get_mut(formatted_name_lower) {
                files.retain(|file| !is_same_path(&file.path, &track.path));
            }
            self.overwritten_paths.push(track.path.clone());
        }
        track.print_divider(self.tracks_count, headers.max_index_width);
        Ok(())
    }

    /// Print why a file could not be renamed, count it, and leave the track out of the state.
    fn report_rename_failure(
        &mut self,
        track: &mut Track,
        original_path_string: &str,
        error: &dyn std::fmt::Display,
        headers: &OutputHeaders,
    ) {
        track.not_processed = true;
        print_error!("Failed to rename file: {original_path_string}\n{error}");
        track.print_divider(self.tracks_count, headers.max_index_width);
        self.stats.rename_failed += 1;
    }

    /// Print that a different file already has the formatted name and count it as a duplicate.
    fn report_duplicate(
        &mut self,
        track: &mut Track,
        original_path_string: &str,
        formatted_path_string: &str,
        headers: &OutputHeaders,
    ) {
        track.show(self.tracks_count, headers.max_index_width);
        println!("{}", "Duplicate:".bright_red().bold());
        println!("Rename:   {original_path_string}");
        println!("Existing: {formatted_path_string}");
        track.print_divider(self.tracks_count, headers.max_index_width);
        self.stats.duplicates += 1;
    }

    /// Remember a processed track under its lowercase name for duplicate detection.
    fn record_processed(&mut self, name: String, index: usize, path: &Path) {
        self.processed_files.entry(name).or_default().push(ProcessedFile {
            index,
            path: path.to_path_buf(),
        });
    }

    /// Whether a renamed track replaced the file at this path.
    fn is_overwritten(&self, path: &Path) -> bool {
        self.overwritten_paths
            .iter()
            .any(|overwritten| is_same_path(overwritten, path))
    }

    /// Print statistics, logs and duplicates after all tracks have been processed.
    fn print_summary(&self, start_instant: Instant) -> Result<()> {
        print_green!("\nFinished");
        if self.config.debug {
            let duration = start_instant.elapsed();
            println!("Time taken: {:.3}s", duration.as_secs_f64());
        }
        println!("{}", self.stats);
        if self.config.log_failures && !self.failed_files.is_empty() {
            utils::write_log_for_failed_files(&self.failed_files)?;
        }
        if self.config.verbose {
            self.print_tag_version_counts();
        }
        if self.config.genre_statistics {
            println!("{}", format!("Genres ({}):", self.genres.len()).cyan().bold());
            let mut genre_list: Vec<(&String, &usize)> = self
                .genres
                .iter()
                .sorted_unstable_by(|(_, first_count), (_, second_count)| second_count.cmp(first_count))
                .collect();

            Self::print_top_genres(&genre_list);
            genre_list.sort_unstable();
            Self::write_genre_log(&genre_list)?;
        }
        self.print_all_duplicates();

        Ok(())
    }

    /// Find and return a list of audio tracks from the root directory.
    fn get_tracks_from_root_directory(&self) -> Vec<Track> {
        if self.config.verbose || self.config.debug {
            println!(
                "Getting audio files from: {}",
                format!("{}", self.root.display()).cyan()
            );
        }

        let mut track_list = utils::collect_tracks(&self.root);

        if self.config.sort_files {
            // Sort by filename, ignoring parent directory
            track_list.par_sort_unstable();
        } else {
            // Sort by full path so directories are in sorted order
            track_list.par_sort_unstable_by(|first, second| first.path.cmp(&second.path));
        }

        track_list
    }

    /// Count and print the total number of each file extension in the file list.
    fn print_extension_counts(&self) {
        print_bold!("File format counts:");
        self.tracks
            .iter()
            .map(|track| track.format.to_string())
            .counts()
            .into_iter()
            .sorted_unstable_by(|(_, first_count), (_, second_count)| second_count.cmp(first_count))
            .for_each(|(format, count)| println!("{format}: {count}"));
    }

    /// Queue the completed renames and removals for the filefind daemon to apply to the user's index.
    ///
    /// Unit tests run in process, where the user's index must not be touched, so they skip it.
    fn queue_index_changes(&mut self) {
        let changes = std::mem::take(&mut self.path_changes);
        if cfg!(test) || changes.is_empty() {
            return;
        }
        for warning in filefind_common::enqueue_default(&changes) {
            print_yellow!("Could not update the filefind index: {warning}");
        }
    }

    /// Insert processed tracks into the state database,
    /// and remove the entries of the old paths of renamed and converted tracks.
    fn update_state(&self) -> Result<()> {
        let entries: Vec<_> = self
            .tracks
            .iter()
            .filter(|track| !track.not_processed)
            .map(|track| (track.path.as_path(), &track.metadata))
            .collect();
        let removed: Vec<&Path> = self.replaced_paths.iter().map(PathBuf::as_path).collect();

        let (added_count, updated_count) = self.state.update(&entries, &removed)?;

        if self.config.debug || self.config.verbose {
            println!(
                "State updated: {} new tracks added, {} existing tracks updated. Total: {}",
                added_count,
                updated_count,
                self.state.len().unwrap_or(0)
            );
        }

        Ok(())
    }

    /// The names that more than one track has, with these tracks, sorted by name.
    fn duplicate_tracks(&self) -> Vec<(&String, Vec<&Track>)> {
        let mut duplicate_tracks: Vec<(&String, Vec<&Track>)> = self
            .processed_files
            .iter()
            .filter_map(|(name, files)| {
                let tracks: Vec<_> = files.iter().filter_map(|file| self.tracks.get(file.index)).collect();
                (tracks.len() > 1).then_some((name, tracks))
            })
            .collect();
        duplicate_tracks.sort_unstable();
        duplicate_tracks
    }

    /// Print all paths for duplicate tracks and create a Serato "Duplicates" crate.
    fn print_all_duplicates(&self) {
        let duplicate_tracks = self.duplicate_tracks();
        if duplicate_tracks.is_empty() {
            return;
        }

        if !self.config.silent {
            println!(
                "{}",
                format!("Duplicates ({}):", duplicate_tracks.len()).magenta().bold()
            );

            for (_, tracks) in &duplicate_tracks {
                if let Some(track) = tracks.first() {
                    print_yellow!("{}", track.name);
                }
                for track in tracks {
                    println!("  {track}");
                }
            }
        }

        self.write_duplicates_crate(&duplicate_tracks);
    }

    /// Create a Serato "Duplicates" crate containing all duplicate track paths.
    fn write_duplicates_crate(&self, duplicate_tracks: &[(&String, Vec<&Track>)]) {
        if duplicate_tracks.is_empty() || self.config.test_mode {
            return;
        }
        if self.config.print_only {
            if !self.config.silent {
                let track_count: usize = duplicate_tracks.iter().map(|(_, tracks)| tracks.len()).sum();
                println!("Serato Duplicates crate (dryrun): {track_count} tracks");
            }
            return;
        }

        let Some(subcrates_directory) = &self.config.serato_subcrates else {
            return;
        };

        if !subcrates_directory.is_dir() {
            if self.config.verbose {
                eprintln!(
                    "{}",
                    format!(
                        "Serato Subcrates directory not found: {}",
                        subcrates_directory.display()
                    )
                    .yellow()
                );
            }
            return;
        }

        let crate_path = subcrates_directory.join(serato_crate::crate_filename_from_name("Duplicates"));
        let new_paths = duplicate_tracks
            .iter()
            .flat_map(|(_, tracks)| tracks.iter().map(|track| track.path.clone()));

        let duplicates_crate = if crate_path.exists() {
            match SeratoCrate::from_file(&crate_path) {
                Ok(mut existing) => {
                    existing.merge_tracks(new_paths);
                    existing
                }
                Err(error) => {
                    if self.config.verbose {
                        eprintln!(
                            "{}",
                            format!("Failed to read existing Duplicates crate, creating new: {error}").yellow()
                        );
                    }
                    let mut new_crate = SeratoCrate::new("Duplicates");
                    new_crate.add_tracks(new_paths);
                    new_crate
                }
            }
        } else {
            let mut new_crate = SeratoCrate::new("Duplicates");
            new_crate.add_tracks(new_paths);
            new_crate
        };

        match duplicates_crate.write_to_file(&crate_path) {
            Ok(()) => {
                if !self.config.silent {
                    println!(
                        "{}",
                        format!(
                            "Updated Serato crate: {} ({} tracks)",
                            dunce::simplified(&crate_path).display(),
                            duplicates_crate.track_count(),
                        )
                        .green()
                    );
                }
            }
            Err(error) => {
                print_error!("Failed to write Duplicates crate: {error}");
            }
        }
    }

    /// Print tag version distribution.
    fn print_tag_version_counts(&self) {
        println!("{}", "Tag versions:".cyan().bold());
        let total: usize = self.tag_versions.values().sum();
        self.tag_versions
            .iter()
            .sorted_unstable_by(|(_, first_count), (_, second_count)| second_count.cmp(first_count))
            .map(|(tag, count)| {
                format!(
                    "{tag}   {count:>width$} ({:.1}%)",
                    *count as f64 / total as f64 * 100.0,
                    width = total.checked_ilog10().unwrap_or(0) as usize + 1
                )
            })
            .for_each(|string| println!("{string}"));
    }

    /// Print running index.
    #[inline]
    fn print_running_index(total_tracks: usize, number: usize, max_index_width: usize) {
        print!("\r{number:>max_index_width$}/{total_tracks}");
        // Progress output is best effort, e.g. stdout may be a closed pipe.
        let _ = io::stdout().flush();
    }

    /// Print the top 20 genres by track count.
    fn print_top_genres(genre_list: &[(&String, &usize)]) {
        let max_length = genre_list
            .iter()
            .take(20)
            .map(|genre_entry| genre_entry.0.chars().count())
            .max()
            .unwrap_or(60);

        for (genre, count) in genre_list.iter().take(20) {
            println!("{genre:<max_length$}   {count}");
        }
    }

    /// Write the sorted genre list to `genres.txt` in the current working directory.
    fn write_genre_log(genres: &[(&String, &usize)]) -> Result<()> {
        let filepath = Path::new("genres.txt");
        let mut contents = genres.iter().map(|(genre, _)| genre.as_str()).join("\n");
        contents.push('\n');
        write_atomically(filepath, contents).context("Failed to write the genre log")?;
        println!("Logged genres to: {}", dunce::canonicalize(filepath)?.display());
        Ok(())
    }

    /// Write updated tags for the current track and report failures.
    fn write_tags(track: &Track, file_tags: &mut FileTags) -> bool {
        if let Err(error) = tags::write_tags(track, file_tags) {
            eprintln!(
                "\n{}",
                format!("Failed to write tags for: {}\n{}", track.path.display(), error).red()
            );
            return false;
        }

        true
    }
}

impl FileStatus {
    /// Check whether the file exists and has content with a single metadata call.
    fn check(path: &Path) -> Self {
        match path.metadata() {
            Err(_) => Self::Missing,
            Ok(metadata) if metadata.len() == 0 => Self::Empty,
            Ok(_) => Self::Present,
        }
    }
}

impl TagWriteOutcome {
    /// Whether filename processing may continue after handling tags.
    const fn allows_rename(self) -> bool {
        !matches!(self, Self::Declined | Self::Failed)
    }
}

/// Ask the user to confirm a change, where an empty answer, "y", and "yes" confirm it.
///
/// Any other answer, closed input, and a read error decline it,
/// so a run without a terminal never changes files unless forced.
fn confirm() -> bool {
    get_user_confirmation("Proceed?", true).unwrap_or_else(|error| {
        print_error!("Failed to read the answer: {error}");
        false
    })
}

/// Whether two paths name the same file, also when only their capitalization differs.
fn is_same_path(first: &Path, second: &Path) -> bool {
    first == second
        || first.to_string_lossy().to_lowercase() == second.to_string_lossy().to_lowercase()
            && cli_tools_common::paths_refer_to_same_entry(first, second)
}

#[cfg(test)]
mod test_track_renamer {
    use super::*;
    use cli_tools_common::is_hidden_path;

    use std::fs::File;
    use std::fs::copy;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::LazyLock;

    use cli_tools_common::test_support::TempTree;

    static NO_TAGS_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| ["tests", "files", "no_tags"].iter().collect());
    static BASIC_TAGS_DIRECTORY: LazyLock<PathBuf> =
        LazyLock::new(|| ["tests", "files", "basic_tags"].iter().collect());
    static EXTENDED_TAGS_DIRECTORY: LazyLock<PathBuf> =
        LazyLock::new(|| ["tests", "files", "extended_tags"].iter().collect());

    #[test]
    fn test_no_tags() {
        run_test_on_files(&NO_TAGS_DIRECTORY, |temp_file| {
            let track = Track::try_from_path(&temp_file).expect("Failed to create Track for temp file");
            let file_tags = track.read_tags(true).expect("Tags should be present");
            assert!(file_tags.artist().is_none());
            assert!(file_tags.title().is_none());
        });
    }

    #[test]
    fn test_basic_tags() {
        run_test_on_files(&BASIC_TAGS_DIRECTORY, |temp_file| {
            let track = Track::try_from_path(&temp_file).expect("Failed to create Track for temp file");
            let file_tags = track.read_tags(true).expect("Tags should be present");
            assert_ne!(file_tags.artist().expect("Artist should be present"), "");
            assert_ne!(file_tags.title().expect("Title should be present"), "");
        });
    }

    #[test]
    fn test_extended_tags() {
        run_test_on_files(&EXTENDED_TAGS_DIRECTORY, |temp_file| {
            let track = Track::try_from_path(&temp_file).expect("Failed to create Track for temp file");
            let file_tags = track.read_tags(true).expect("Tags should be present");
            assert_ne!(file_tags.artist().expect("Artist should be present"), "");
            assert_ne!(file_tags.title().expect("Title should be present"), "");
        });
    }

    #[test]
    fn test_rename_no_tags() {
        run_test_on_files(&NO_TAGS_DIRECTORY, |temp_file| {
            let mut renamer = TrackRenamer::new_with_config(temp_file, Config::new_for_tests());
            renamer.run().expect("Rename failed");
        });
    }

    #[test]
    fn test_rename_basic_tags() {
        run_test_on_files(&BASIC_TAGS_DIRECTORY, |temp_file| {
            let mut renamer = TrackRenamer::new_with_config(temp_file, Config::new_for_tests());
            renamer.run().expect("Rename failed");
        });
    }

    #[test]
    fn test_rename_extended_tags() {
        run_test_on_files(&EXTENDED_TAGS_DIRECTORY, |temp_file| {
            let mut renamer = TrackRenamer::new_with_config(temp_file, Config::new_for_tests());
            renamer.run().expect("Rename failed");
        });
    }

    #[test]
    fn explicit_actions_bypass_unchanged_state() {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&source).expect("Failed to create track");
        let mut renamer = TrackRenamer::new_with_config(source, Config::default());
        renamer
            .state
            .insert(&track.path, &track.metadata)
            .expect("Failed to insert state");

        assert!(!renamer.check_state(&track).expect("Failed to check state"));
        renamer.config.rename_files = true;
        assert!(renamer.check_state(&track).expect("Failed to check rename state"));
        renamer.config.rename_files = false;
        renamer.config.write_all_tags = true;
        assert!(renamer.check_state(&track).expect("Failed to check all-tags state"));
    }

    #[test]
    fn a_file_older_than_its_stored_state_is_processed_again() {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let track = Track::try_from_path(&source).expect("Failed to create track");
        let renamer = TrackRenamer::new_with_config(source, Config::default());
        let mut stored = track.metadata.clone();
        // A file copied over the processed one, for example from a backup, can be older than the stored state.
        stored.modified = track.metadata.modified + 3600;
        renamer
            .state
            .insert(&track.path, &stored)
            .expect("Failed to insert state");

        assert!(renamer.check_state(&track).expect("Failed to check state"));
    }

    #[test]
    fn rename_removes_the_state_of_the_old_path() {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let tree = TempTree::new();
        let old_path = tree.join("old name.mp3");
        copy(&source, &old_path).unwrap();
        let mut config = Config::new_for_tests();
        config.test_mode = false;
        config.silent = true;
        let mut renamer = TrackRenamer::new_with_config(tree.path().to_path_buf(), config);
        let old_track = Track::try_from_path(&old_path).unwrap();
        renamer.state.insert(&old_track.path, &old_track.metadata).unwrap();

        renamer.run().unwrap();

        assert!(tree.join("Basic Tags - Song (16-44).mp3").exists());
        assert!(renamer.state.get(&old_track.path).unwrap().is_none());
        let renamed_track = renamer.tracks.first().unwrap();
        assert!(renamer.state.get(&renamed_track.path).unwrap().is_some());
    }

    #[test]
    fn the_old_paths_of_converted_and_renamed_tracks_leave_the_state() {
        let mut renamer = TrackRenamer::new_with_config(PathBuf::from("/music"), Config::new_for_tests());
        renamer.replaced_paths = vec![
            PathBuf::from("/music/converted.mp3"),
            PathBuf::from("/music/renamed.mp3"),
        ];
        let metadata = track_rename::track::TrackMetadata {
            modified: 1,
            version: String::from("1"),
        };
        for path in &renamer.replaced_paths {
            renamer.state.insert(path, &metadata).unwrap();
        }

        renamer.update_state().unwrap();

        assert!(renamer.state.is_empty().unwrap());
    }

    #[test]
    fn tags_only_does_not_cache_pending_rename() {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let (_tree, temp_file) = temp_test_file(&source);
        copy(&source, &temp_file).expect("Failed to copy fixture");
        let mut config = Config::new_for_tests();
        config.tags_only = true;
        let mut renamer = TrackRenamer::new_with_config(temp_file.clone(), config);
        renamer.run().expect("Failed to process tags-only track");

        assert!(renamer.tracks.first().is_some_and(|track| track.not_processed));
        assert!(renamer.state.get(&temp_file).expect("Failed to read state").is_none());
    }

    #[test]
    fn tag_write_refreshes_cached_modified_time() {
        let source = Path::new("tests/files/missing_title/Missing Title - Song - 16-44.mp3");
        let (_tree, temp_file) = temp_test_file(source);
        copy(source, &temp_file).expect("Failed to copy fixture");
        let previous_modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        File::options()
            .write(true)
            .open(&temp_file)
            .expect("Failed to open temp fixture")
            .set_times(fs::FileTimes::new().set_modified(previous_modified))
            .expect("Failed to set modification time");

        let mut config = Config::new_for_tests();
        config.tags_only = true;
        let mut renamer = TrackRenamer::new_with_config(temp_file.clone(), config);
        renamer.run().expect("Failed to update track tags");

        assert_eq!(renamer.stats.tags_fixed, 1);
        let track = renamer.tracks.first().expect("Processed track should exist");
        assert_eq!(
            track.metadata.modified,
            utils::get_file_modified_time(&temp_file).expect("Failed to read file time")
        );
        assert!(track.metadata.modified > 1_600_000_000);
    }

    #[test]
    fn repaired_frames_are_written_when_other_tags_are_unchanged() {
        let source = NO_TAGS_DIRECTORY.join("No Tags - Song - 16-44.mp3");
        let (_tree, temp_file) = temp_test_file(&source);
        let mut body = Vec::new();
        for (id, text) in [(b"TPE1", "No Tags"), (b"TIT2", "Song"), (b"TDRL", "www.example.com")] {
            body.extend_from_slice(id);
            body.extend_from_slice(&u32::try_from(text.len() + 1).expect("Frame fits in u32").to_be_bytes());
            body.extend_from_slice(&[0, 0, 0]);
            body.extend_from_slice(text.as_bytes());
        }
        let mut contents = b"ID3\x03\x00\x00\x00\x00\x00".to_vec();
        contents.push(u8::try_from(body.len()).expect("Tag fits in one syncsafe byte"));
        contents.extend(body);
        contents.extend(fs::read(&source).expect("Failed to read untagged audio"));
        fs::write(&temp_file, contents).expect("Failed to write tagged audio");

        let mut config = Config::new_for_tests();
        config.tags_only = true;
        let mut renamer = TrackRenamer::new_with_config(temp_file.clone(), config);
        renamer.run().expect("Failed to repair track tags");

        assert_eq!(renamer.stats.tags_fixed, 1);
        let track = Track::try_from_path(&temp_file).expect("Failed to create track");
        let read = FileTags::read_reporting(&track, false).expect("Failed to read repaired tags");
        assert_eq!(read.unreadable, Vec::new());
        assert_eq!(read.tags.title().as_deref(), Some("Song"));
    }

    #[test]
    fn name_that_windows_reserves_is_not_used_for_a_rename() {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let (_tree, temp_file) = temp_test_file(&source);
        copy(&source, &temp_file).expect("Failed to copy fixture");
        let mut track = Track::try_from_path(&temp_file).expect("Failed to create track");
        let mut config = Config::new_for_tests();
        config.rename_files = true;
        let mut renamer = TrackRenamer::new_with_config(temp_file.clone(), config);
        renamer.tracks_count = 1;
        let headers = OutputHeaders {
            fix_tags: "Fix tags:".blue().bold(),
            write_tags: "Write tags:".blue().bold(),
            rename_file: "Rename file:".cyan().bold(),
            max_index_width: 1,
        };

        renamer
            .rename_file(&mut track, "CON", "con", &headers)
            .expect("A refused name should not fail the run");

        assert!(temp_file.is_file(), "The track should keep its name");
        assert!(!temp_file.with_file_name("CON.mp3").exists());
        assert!(track.not_processed);
        assert_eq!(renamer.stats.renamed, 0);
    }

    #[test]
    fn failed_tag_write_does_not_attempt_rename() {
        let source = Path::new("tests/files/missing_title/Missing Title - Song - 16-44.mp3");
        let (_tree, temp_file) = temp_test_file(source);
        copy(source, &temp_file).expect("Failed to copy fixture");
        let mut track = Track::try_from_path(&temp_file).expect("Failed to create track");
        let file_tags = track.read_tags(false).expect("Failed to read tags");
        track.path = temp_file.with_file_name("missing-source.mp3");

        let mut renamer = TrackRenamer::new_with_config(temp_file, Config::new_for_tests());
        renamer.tracks_count = 1;
        let headers = OutputHeaders {
            fix_tags: "Fix tags:".blue().bold(),
            write_tags: "Write tags:".blue().bold(),
            rename_file: "Rename file:".cyan().bold(),
            max_index_width: 1,
        };
        renamer
            .process_track(
                0,
                &mut track,
                Prefetch {
                    status: FileStatus::Present,
                    needs_processing: Some(true),
                    file_tags: Some(file_tags),
                },
                &headers,
            )
            .expect("A failed tag write should not attempt to rename the file");

        assert!(track.not_processed);
        assert_eq!(renamer.stats.to_rename, 0);
    }

    /// Run on two tracks with the same formatted name in different directories.
    fn run_with_duplicates(serato_subcrates: PathBuf) {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let tree = TempTree::new();
        for path in ["A/one.mp3", "B/two.mp3"] {
            copy(&source, tree.file(path)).unwrap();
        }
        let mut config = Config::new_for_tests();
        config.test_mode = false;
        config.no_state = true;
        config.silent = true;
        config.serato_subcrates = Some(serato_subcrates);
        let mut renamer = TrackRenamer::new_with_config(tree.path().to_path_buf(), config);
        renamer.run().unwrap();
        assert!(tree.exists("A/Basic Tags - Song (16-44).mp3") && tree.exists("B/Basic Tags - Song (16-44).mp3"));
    }

    #[test]
    fn duplicates_are_written_to_the_configured_serato_directory() {
        let serato = TempTree::new();
        run_with_duplicates(serato.path().to_path_buf());
        assert_eq!(serato.files(), ["Duplicates.crate"]);
        let duplicates = SeratoCrate::from_file(&serato.join("Duplicates.crate")).unwrap();
        assert_eq!(duplicates.track_count(), 2);
    }

    /// Rename the fixture copies in a tree with overwriting turned on.
    fn run_with_overwrite(paths: &[&str]) -> (TempTree, TrackRenamer) {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let tree = TempTree::new();
        for path in paths {
            copy(&source, tree.file(path)).unwrap();
        }
        let mut config = Config::new_for_tests();
        config.test_mode = false;
        config.no_state = true;
        config.silent = true;
        config.overwrite_existing = true;
        let mut renamer = TrackRenamer::new_with_config(tree.path().to_path_buf(), config);
        renamer.run().unwrap();
        (tree, renamer)
    }

    #[test]
    fn an_overwritten_file_is_not_its_own_duplicate() {
        // The track that is replaced comes after the one that replaces it, and before it.
        for name in ["Basic Tags  - Song (16-44).mp3", "Basic Tags - Song (16-44) .mp3"] {
            let (tree, renamer) = run_with_overwrite(&[name, "Basic Tags - Song (16-44).mp3"]);
            assert_eq!(tree.files(), ["Basic Tags - Song (16-44).mp3"]);
            assert_eq!(renamer.stats.overwritten, 1);
            assert_eq!(renamer.duplicate_tracks(), [], "{name}");
        }
    }

    #[test]
    fn a_track_of_the_same_name_elsewhere_stays_a_duplicate_after_an_overwrite() {
        let (tree, renamer) = run_with_overwrite(&[
            "A/Basic Tags - Song (16-44).mp3",
            "B/Basic Tags - Song (16-44) .mp3",
            "B/Basic Tags - Song (16-44).mp3",
        ]);
        let duplicates = renamer.duplicate_tracks();
        assert_eq!(duplicates.len(), 1);
        let paths: Vec<&Path> = duplicates[0].1.iter().map(|track| track.path.as_path()).collect();
        assert_eq!(
            paths,
            [
                tree.join("A/Basic Tags - Song (16-44).mp3"),
                tree.join("B/Basic Tags - Song (16-44).mp3")
            ]
        );
    }

    /// A file that cannot be renamed is reported and counted, and the tracks after it are still renamed.
    #[cfg(unix)]
    #[test]
    fn failed_rename_does_not_stop_the_following_tracks() {
        use std::os::unix::fs::PermissionsExt;

        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let tree = TempTree::new();
        let locked = tree.join("A/locked.mp3");
        let open = tree.join("B/open.mp3");
        for path in [&locked, &open] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            copy(&source, path).unwrap();
        }
        // Format the tags first, so the run below only renames.
        let mut tags_config = Config::new_for_tests();
        tags_config.tags_only = true;
        tags_config.no_state = true;
        TrackRenamer::new_with_config(tree.path().to_path_buf(), tags_config)
            .run()
            .unwrap();
        let locked_directory = tree.join("A");
        fs::set_permissions(&locked_directory, fs::Permissions::from_mode(0o555)).unwrap();

        let mut config = Config::new_for_tests();
        config.test_mode = false;
        config.no_state = true;
        config.silent = true;
        let mut renamer = TrackRenamer::new_with_config(tree.path().to_path_buf(), config);
        let result = renamer.run();
        fs::set_permissions(&locked_directory, fs::Permissions::from_mode(0o755)).unwrap();

        result.expect("A failed rename should not fail the run");
        assert_eq!(renamer.stats.rename_failed, 1);
        assert_eq!(renamer.stats.renamed, 1);
        assert!(locked.exists());
        assert!(tree.join("B/Basic Tags - Song (16-44).mp3").exists());
        let locked_track = renamer.tracks.iter().find(|track| track.directory == "A").unwrap();
        assert!(locked_track.not_processed);
    }

    #[test]
    fn test_zero_size_file_skips_processing() {
        let (_tree, temp_file) = temp_test_file(Path::new("Dropbox Online - Placeholder.mp3"));
        File::create(&temp_file).expect("Failed to create zero-size temp file");

        let mut config = Config::new_for_tests();
        config.convert_failed = true;
        config.log_failures = true;

        // `run()` checks for ffmpeg when converting is enabled, so the steps after that check run directly.
        let mut renamer = TrackRenamer::new_with_config(temp_file, config);
        renamer.gather_files().expect("Failed to gather files");
        renamer
            .process_tracks()
            .expect("Zero-size file should be skipped without failing");
        renamer.update_state().expect("Failed to update state");

        assert_eq!(renamer.stats.failed, 0, "Zero-size file should not count as failed");
        assert_eq!(renamer.stats.converted, 0, "Zero-size MP3 should not be converted");
        assert!(
            renamer.failed_files.is_empty(),
            "Zero-size file should not be logged as failed"
        );
        assert!(
            renamer.tracks.first().is_some_and(|track| track.not_processed),
            "Zero-size file should not be marked processed"
        );
        assert!(renamer.state.is_empty().expect("Failed to check state"));
    }

    #[test]
    fn test_duplicates_match_processed_and_unprocessed_tracks_ignoring_case() {
        let source = BASIC_TAGS_DIRECTORY.join("Basic Tags - Song - 16-44.mp3");
        let mut probe = Track::try_from_path(&source).expect("Failed to create Track for fixture");
        let file_tags = probe.read_tags(false).expect("Tags should be present");
        probe.format_tags(&file_tags);
        let formatted_name = probe.formatted_filename();

        let (_tree, temp_file) = temp_test_file(&source);
        let root = temp_file
            .parent()
            .expect("Temp file should have a parent")
            .to_path_buf();
        let first_directory = root.join("First");
        let second_directory = root.join("Second");
        fs::create_dir_all(&first_directory).expect("Failed to create first directory");
        fs::create_dir_all(&second_directory).expect("Failed to create second directory");
        copy(&source, first_directory.join("Basic Tags - Song - 16-44.mp3")).expect("Failed to copy test file");
        copy(
            &source,
            second_directory.join(format!("{}.mp3", formatted_name.to_uppercase())),
        )
        .expect("Failed to copy test file");

        let mut config = Config::new_for_tests();
        config.print_only = true;
        config.silent = true;
        let mut renamer = TrackRenamer::new_with_config(root, config);
        renamer.gather_files().expect("Failed to gather files");

        let unprocessed = renamer
            .tracks
            .iter()
            .find(|track| track.directory == "Second")
            .expect("Second directory track should exist");
        renamer
            .state
            .insert(&unprocessed.path, &unprocessed.metadata)
            .expect("Failed to insert state");

        renamer.process_tracks().expect("Processing failed");

        assert_eq!(
            renamer
                .processed_files
                .get(&formatted_name.to_lowercase())
                .map(Vec::len),
            Some(2),
            "Processed and unprocessed tracks with the same name should be detected as duplicates"
        );
    }

    /// Generic test function that takes a function or closure with one `PathBuf` as input argument.
    /// It will create temporary test files and run the test function with them.
    fn run_test_on_files<F: Fn(PathBuf)>(test_dir: &Path, test_func: F) {
        for entry in fs::read_dir(test_dir).expect("Failed to read test directory") {
            let entry = entry.expect("Failed to read entry");
            let path = entry.path();
            if path.is_file() && !is_hidden_path(&path) {
                let (tree, temp_file) = temp_test_file(&path);
                copy(&path, &temp_file).expect("Failed to copy test file");
                assert!(temp_file.exists());
                test_func(temp_file);
                drop(tree);
            }
        }
    }

    /// Return a path for a copy of the given file inside a new temporary tree.
    ///
    /// The name gets a "(test)" suffix, so it differs from the formatted name and the renamer has work to do.
    /// The tree and everything in it are removed when the returned tree is dropped.
    fn temp_test_file(path: &Path) -> (TempTree, PathBuf) {
        let file_stem = path
            .file_stem()
            .expect("Test file should have a stem")
            .to_string_lossy();
        let extension = path
            .extension()
            .expect("Test file should have an extension")
            .to_string_lossy();
        let tree = TempTree::new();
        let temp_file = tree.join(&format!("{file_stem} (test).{extension}"));
        (tree, temp_file)
    }
}
