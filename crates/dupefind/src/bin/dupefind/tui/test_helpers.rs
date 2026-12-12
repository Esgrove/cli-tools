//! Builders shared by the unit tests of the interactive view.

use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::widgets::TableState;

use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};
use cli_tools_media::video_info::VideoInfo;

use super::render::render_ui;
use super::session::{FileFacts, GroupView, InteractiveOptions, ReviewSession};
use super::state::TuiState;
use super::theme::{ColorDepth, ThemeMode, TuiTheme};

/// A review of three groups whose middle group holds the files under test.
pub struct SessionFixture {
    /// The groups, the middle one holding the files under test.
    pub duplicates: Vec<DuplicateGroup>,
    /// Probed video metadata by path.
    pub metadata: HashMap<PathBuf, VideoInfo>,
    /// File system facts by path.
    pub facts: HashMap<PathBuf, FileFacts>,
    /// Options of the review.
    pub options: InteractiveOptions,
    /// True color dark theme, so tests can check colors.
    pub theme: TuiTheme,
}

impl SessionFixture {
    /// Review with `files` as the second of three groups, each of the others holding two files.
    pub fn new(files: &[&DupeFileInfo]) -> Self {
        let other_group = |name: &str| {
            DuplicateGroup::new(
                name.to_string(),
                vec![
                    file(&format!("/other/a/{name}.mp4")),
                    file(&format!("/other/b/{name}.mp4")),
                ],
            )
        };
        Self {
            duplicates: vec![
                other_group("first-group"),
                DuplicateGroup::new(
                    "group-key".to_string(),
                    files.iter().map(|file| (*file).clone()).collect(),
                ),
                other_group("last-group"),
            ],
            metadata: HashMap::new(),
            facts: HashMap::new(),
            options: InteractiveOptions::default(),
            theme: TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor),
        }
    }

    /// The review session built from the fixture.
    pub fn session(&self) -> ReviewSession<'_> {
        ReviewSession::with_facts(
            &self.duplicates,
            &self.metadata,
            &self.options,
            self.theme,
            self.facts.clone(),
        )
    }

    /// The group under test.
    pub fn group(&self) -> GroupView<'_> {
        GroupView::new(1, &self.duplicates[1], &self.metadata)
    }

    /// Render the interface into a test buffer.
    pub fn render_buffer(&self, state: &TuiState, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("the test terminal should be created");
        let session = self.session();
        let group = self.group();
        let mut table_state = TableState::default();
        terminal
            .draw(|frame| render_ui(frame, &session, &group, state, &mut table_state))
            .expect("the interface should render");
        terminal.backend().buffer().clone()
    }

    /// Render the interface and return it as one string per row.
    pub fn render(&self, state: &TuiState, width: u16, height: u16) -> Vec<String> {
        let buffer = self.render_buffer(state, width, height);
        (0..buffer.area.height)
            .map(|row| row_text(&buffer, row).trim_end().to_string())
            .collect()
    }
}

/// File info for a path, with the extension taken from the name.
pub fn file(path: &str) -> DupeFileInfo {
    let extension = std::path::Path::new(path)
        .extension()
        .map_or_default(|value| value.to_string_lossy().to_lowercase());
    DupeFileInfo::new(PathBuf::from(path), extension)
}

/// Video info with the given dimensions, duration, and codec.
pub fn video_info(width: u32, height: u32, codec: &str) -> VideoInfo {
    VideoInfo {
        size_bytes: Some(1024 * 1024),
        resolution: Some(cli_tools_media::Resolution::new(width, height)),
        duration: Some(120.0),
        codec: Some(codec.to_string()),
        bitrate_kbps: Some(4000),
        ..Default::default()
    }
}

/// Column and row of the first cell where `text` starts.
pub fn find_text(buffer: &Buffer, text: &str) -> Option<(u16, u16)> {
    (0..buffer.area.height).find_map(|row| {
        let symbols: Vec<&str> = (0..buffer.area.width)
            .map(|column| buffer.cell((column, row)).map_or(" ", ratatui::buffer::Cell::symbol))
            .collect();
        let line = symbols.concat();
        let byte_index = line.find(text)?;
        let mut consumed = 0;
        let column = symbols.iter().position(|symbol| {
            let starts_here = consumed == byte_index;
            consumed += symbol.len();
            starts_here
        })?;
        Some((u16::try_from(column).ok()?, row))
    })
}

/// The symbols of one buffer row.
fn row_text(buffer: &Buffer, row: u16) -> String {
    (0..buffer.area.width)
        .map(|column| buffer.cell((column, row)).map_or(" ", ratatui::buffer::Cell::symbol))
        .collect()
}
