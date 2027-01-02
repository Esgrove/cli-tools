//! The progress on the taskbar button of the window and its flashing, which only Windows has.

#[cfg(windows)]
use gpui_kit::Window;
#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
#[cfg(windows)]
use windows::Win32::Foundation::HWND;
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
#[cfg(windows)]
use windows::Win32::UI::Shell::{
    ITaskbarList3, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx};

use crate::overall::OverallProgress;
#[cfg(windows)]
use crate::overall::ProgressKind;

/// Steps of the progress bar on the button.
#[cfg(windows)]
const STEPS: u64 = 1000;

/// Flashes before the button keeps its color.
#[cfg(windows)]
const FLASH_COUNT: u32 = 3;

/// The taskbar button of one window.
pub struct TaskbarButton {
    /// The window and the interface of the taskbar. There is none when the system does not offer it.
    #[cfg(windows)]
    button: Option<(HWND, ITaskbarList3)>,
    /// What the button shows.
    shown: OverallProgress,
}

impl TaskbarButton {
    /// Find the button of a window.
    #[cfg(windows)]
    pub fn new(window: &Window) -> Self {
        Self {
            button: find_button(window),
            shown: OverallProgress::default(),
        }
    }

    /// Other systems have no such button.
    #[cfg(not(windows))]
    pub fn new(_: &gpui_kit::Window) -> Self {
        Self {
            shown: OverallProgress::default(),
        }
    }

    /// Flash the button until the window comes to the front.
    #[cfg(windows)]
    #[expect(unsafe_code, reason = "calling the Win32 window API")]
    pub fn flash(&self) {
        let Some((window, _)) = &self.button else {
            return;
        };
        let flash = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32,
            hwnd: *window,
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: FLASH_COUNT,
            // The rate at which the cursor blinks.
            dwTimeout: 0,
        };
        // SAFETY: the structure is complete, and a handle of a closed window only makes the call fail.
        // The result is the earlier state of the window and not an error.
        let _ = unsafe { FlashWindowEx(&raw const flash) };
    }

    /// Show the progress of the jobs, and return whether it differs from the shown one.
    pub fn show(&mut self, progress: OverallProgress) -> bool {
        if progress == self.shown {
            return false;
        }
        self.shown = progress;
        #[cfg(windows)]
        if let Some((window, taskbar)) = &self.button {
            draw(*window, taskbar, progress);
        }
        true
    }
}

/// Get the taskbar interface for a window. A test window has no handle.
#[cfg(windows)]
#[expect(unsafe_code, reason = "creating the taskbar object of the shell through COM")]
fn find_button(window: &Window) -> Option<(HWND, ITaskbarList3)> {
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw() else {
        return None;
    };
    // SAFETY: GPUI initialized COM on this thread, which creates the windows.
    let taskbar = unsafe {
        CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            .and_then(|taskbar| taskbar.HrInit().map(|()| taskbar))
    };
    match taskbar {
        Ok(taskbar) => Some((HWND(handle.hwnd.get() as *mut _), taskbar)),
        Err(error) => {
            tracing::warn!("Progress on the taskbar button is not available: {error}");
            None
        }
    }
}

/// Set the color and the length of the bar. The progress is only an addition, so an error changes nothing else.
#[cfg(windows)]
#[expect(unsafe_code, reason = "calling the taskbar object of the shell")]
fn draw(window: HWND, taskbar: &ITaskbarList3, progress: OverallProgress) {
    let state = match (progress.kind, progress.fraction) {
        (ProgressKind::Idle, _) => TBPF_NOPROGRESS,
        (ProgressKind::Running, None) => TBPF_INDETERMINATE,
        (ProgressKind::Running, Some(_)) => TBPF_NORMAL,
        (ProgressKind::Paused, _) => TBPF_PAUSED,
        (ProgressKind::Failing, _) => TBPF_ERROR,
    };
    // SAFETY: the window belongs to this thread, and a handle of a closed window only makes the calls fail.
    let result = unsafe {
        taskbar.SetProgressState(window, state).and_then(|()| {
            progress.fraction.map_or(Ok(()), |fraction| {
                let done = (f64::from(fraction) * STEPS as f64) as u64;
                taskbar.SetProgressValue(window, done, STEPS)
            })
        })
    };
    if let Err(error) = result {
        tracing::debug!("Failed to show the progress on the taskbar button: {error}");
    }
}
