//! Build script of the `filemove-gui` app.
//!
//! On Windows it embeds the app icon as icon resource 1,
//! which GPUI loads for the window and the taskbar, and which Explorer shows for the executable.
//! It also fills in the version information that Explorer and Task Manager show.

/// The multi-size Windows icon, generated from `assets/icon.svg`.
const WINDOWS_ICON: &str = "assets/icon.ico";

/// Embed the Windows resources, again when the icon changes.
#[cfg_attr(
    not(windows),
    expect(clippy::unnecessary_wraps, reason = "only Windows embeds resources")
)]
fn main() -> std::io::Result<()> {
    println!("cargo::rerun-if-changed={WINDOWS_ICON}");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon(WINDOWS_ICON)
        .set("FileDescription", "Filemove")
        .set("ProductName", "Filemove")
        .set("InternalName", "filemove-gui")
        .set("OriginalFilename", "filemove-gui.exe")
        .compile()?;
    Ok(())
}
