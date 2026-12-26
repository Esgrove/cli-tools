//! Saves a PNG image of the window, for checking the layout without capturing the screen.
//!
//! Built only with the `snapshot` feature, which enables the GPUI test support that renders a frame to an image.
//! `FILEMOVE_GUI_SNAPSHOT=<path>` saves the window after `FILEMOVE_GUI_SNAPSHOT_DELAY` seconds, five by default,
//! and then quits.
//! `FILEMOVE_GUI_SNAPSHOT_ACTIONS` takes a comma separated list of action names, such as `filemove::OpenSettings`,
//! dispatched one second before the image is taken.
//! `FILEMOVE_GUI_SNAPSHOT_SIZE` optionally resizes the main window first, for example `1000x800`.
//! Setting `FILEMOVE_GUI_SNAPSHOT_ACTIVE_WINDOW` saves the active window instead of the main window,
//! for example the settings that `filemove::OpenSettings` opens.

use std::env;
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, Pixels, Size, px, size};

/// Delay before the image is taken when none is set.
const DEFAULT_DELAY: Duration = Duration::from_secs(5);

/// Time between dispatching the actions and taking the image, so their effects are drawn.
const ACTION_SETTLE_TIME: Duration = Duration::from_secs(1);

/// Take the image later, when the environment asks for one.
pub fn schedule(window: AnyWindowHandle, cx: &App) {
    let Some(path) = env::var_os("FILEMOVE_GUI_SNAPSHOT").map(PathBuf::from) else {
        return;
    };
    let delay = env::var("FILEMOVE_GUI_SNAPSHOT_DELAY")
        .ok()
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .unwrap_or(DEFAULT_DELAY);
    let actions = env::var("FILEMOVE_GUI_SNAPSHOT_ACTIONS").unwrap_or_default();
    let window_size = env::var("FILEMOVE_GUI_SNAPSHOT_SIZE")
        .ok()
        .and_then(|value| parse_size(&value));
    let takes_active_window = env::var_os("FILEMOVE_GUI_SNAPSHOT_ACTIVE_WINDOW").is_some();
    cx.spawn(async move |cx| {
        if let Some(window_size) = window_size {
            let _ = window.update(cx, |_, window, _| window.resize(window_size));
        }
        cx.background_executor()
            .timer(delay.saturating_sub(ACTION_SETTLE_TIME))
            .await;
        let _ = window.update(cx, |_, window, cx| {
            for name in actions.split(',').map(str::trim).filter(|name| !name.is_empty()) {
                match cx.build_action(name, None) {
                    Ok(action) => window.dispatch_action(action, cx),
                    Err(error) => tracing::error!("Unknown action {name}: {error}"),
                }
            }
            window.refresh();
        });
        cx.background_executor().timer(ACTION_SETTLE_TIME).await;
        let target = if takes_active_window {
            cx.update(|cx| cx.active_window()).unwrap_or(window)
        } else {
            window
        };
        let _ = target.update(cx, |_, window, cx| {
            match window.render_to_image() {
                Ok(image) => match image.save(&path) {
                    Ok(()) => tracing::info!("Saved an image of the window to {}", path.display()),
                    Err(error) => tracing::error!("Failed to save the image of the window: {error}"),
                },
                Err(error) => tracing::error!("Failed to draw the image of the window: {error:#}"),
            }
            cx.quit();
        });
    })
    .detach();
}

/// Read a size such as "1000x800".
fn parse_size(value: &str) -> Option<Size<Pixels>> {
    let (width, height) = value.split_once('x')?;
    let parse = |length: &str| {
        let length = length.parse::<f32>().ok()?;
        (length.is_finite() && length > 0.0).then_some(px(length))
    };
    Some(size(parse(width)?, parse(height)?))
}

#[cfg(test)]
mod test_parse_size {
    use super::*;

    #[test]
    fn only_two_positive_numbers_are_a_size() {
        assert_eq!(parse_size("1000x800.5"), Some(size(px(1000.0), px(800.5))));
        for value in ["", "1000", "x", "0x10", "10x-1", "10xNaN", "infx10"] {
            assert_eq!(parse_size(value), None, "{value}");
        }
    }
}
