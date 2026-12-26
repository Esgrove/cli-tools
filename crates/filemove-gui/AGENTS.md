# filemove-gui agent notes

The window of `filemove`, built on gpui-kit. The engine and its queue are in `crates/filemove`.
See the root `AGENTS.md` for the general workspace rules, and `/update-gpui-kit` for updating the framework.

## Modules

- `main.rs` - Command line arguments, logging, and opening the window
- `app.rs` - The state behind the main window, and the message shown when the queue cannot be opened
- `session.rs` - The queue of this process, and the messages from its threads to the UI thread
- `theme.rs` - The gpui-kit themes, made from `cli_tools_web::palette`
- `build.rs` - The icon and version information of the Windows executable

## Rules

- This is the only crate that depends on gpui-kit.
- The UI thread never touches the file system, since a dead share can block a single metadata call for half a minute.
- `assets/icon.ico` is generated from `assets/icon.svg` with
  `magick -background none icon.svg -define icon:auto-resize=256,128,64,48,32,24,16 icon.ico`.
