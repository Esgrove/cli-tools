//! The size and the position of the main window, kept in the data directory between two starts.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use cli_tools_common::write_atomically;
use cli_tools_db::store::database_path;
use gpui_kit::{App, Bounds, Pixels, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};

/// Name of the file.
const FILE_NAME: &str = "filemove-window.toml";

/// Where the window was.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    /// Left edge.
    left: f32,
    /// Top edge.
    top: f32,
    /// Width.
    width: f32,
    /// Height.
    height: f32,
    /// Whether it filled the screen. The other values are from before that.
    is_maximized: bool,
}

impl WindowState {
    /// Read the stored state. Without a readable one the window opens in its default place.
    pub fn load() -> Option<Self> {
        let content = fs::read_to_string(state_path().ok()?).ok()?;
        toml::from_str(&content).ok()
    }

    /// Store the state for the next start.
    pub fn save(&self) -> Result<()> {
        write(&state_path()?, self)
    }

    /// The place to open the window at, unless no display shows it anymore.
    pub fn visible_bounds(&self, cx: &App) -> Option<WindowBounds> {
        let bounds = self.bounds();
        let is_visible = cx
            .displays()
            .iter()
            .any(|display| display.bounds().contains(&bounds.center()));
        is_visible.then_some(if self.is_maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        })
    }

    /// The place without knowing whether anything shows it.
    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(
            point(px(self.left), px(self.top)),
            size(px(self.width), px(self.height)),
        )
    }
}

impl From<WindowBounds> for WindowState {
    fn from(window_bounds: WindowBounds) -> Self {
        let bounds = window_bounds.get_bounds();
        Self {
            left: bounds.left().into(),
            top: bounds.top().into(),
            width: bounds.size.width.into(),
            height: bounds.size.height.into(),
            is_maximized: !matches!(window_bounds, WindowBounds::Windowed(_)),
        }
    }
}

/// Write the state to a file.
fn write(path: &Path, state: &WindowState) -> Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    write_atomically(path, toml::to_string(state)?.as_bytes())?;
    Ok(())
}

/// Path to the file, next to the database of the tools.
fn state_path() -> Result<PathBuf> {
    Ok(database_path()?.with_file_name(FILE_NAME))
}

#[cfg(test)]
mod test_window_state {
    use gpui_kit::TestAppContext;

    use super::*;

    fn state(left: f32, is_maximized: bool) -> WindowState {
        WindowState {
            left,
            top: 20.0,
            width: 800.0,
            height: 600.0,
            is_maximized,
        }
    }

    #[test]
    fn the_state_is_the_same_after_a_restart() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let path = tree.join("data/window.toml");
        write(&path, &state(-10.5, true)).unwrap();
        let read: WindowState = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(read, state(-10.5, true));
    }

    #[gpui_kit::test]
    fn only_a_place_on_a_display_is_used_again(cx: &TestAppContext) {
        cx.update(|cx| {
            let bounds = state(10.0, false).visible_bounds(cx).unwrap();
            assert_eq!(WindowState::from(bounds), state(10.0, false));
            let bounds = state(10.0, true).visible_bounds(cx).unwrap();
            assert_eq!(WindowState::from(bounds), state(10.0, true));
            assert!(state(-100_000.0, false).visible_bounds(cx).is_none());
        });
    }
}
