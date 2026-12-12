//! Builders shared by the unit tests of the interactive view.

use super::*;

use super::render::render_ui;
use super::state::TuiState;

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

/// Render the interface into a test buffer and return it as one string per row.
pub fn render(
    files: &[&DupeFileInfo],
    state: &TuiState,
    metadata: &HashMap<PathBuf, VideoInfo>,
    width: u16,
    height: u16,
) -> Vec<String> {
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("the test terminal should be created");
    let mut list_state = ListState::default();
    terminal
        .draw(|frame| render_ui(frame, "group-key", files, state, &mut list_state, 1, 3, metadata))
        .expect("the interface should render");
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|row| {
            (0..buffer.area.width)
                .map(|column| buffer.cell((column, row)).map_or(" ", ratatui::buffer::Cell::symbol))
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}
