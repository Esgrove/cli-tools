# filemove-gui agent notes

The window of `filemove`, built on gpui-kit. The engine and its queue are in `crates/filemove`.
See the root `AGENTS.md` for the general workspace rules, and `/update-gpui-kit` for updating the framework.

## Modules

- `main.rs` - Command line arguments, logging, and opening the window
- `app.rs` - The state behind the main window, and the message shown when the queue cannot be opened
- `session.rs` - The queue of this process, and the messages from its threads to the UI thread
- `launch.rs` - What the arguments of a launch ask for, and handing it to the process that owns the queue
- `selection.rs` - Files chosen in Explorer, dropped, or pasted that wait for their target
- `overall.rs` - The progress of all jobs together, for the title bar and the taskbar button
- `all_jobs.rs` - The menu of the window with the commands for all jobs
- `attention.rs` - Deciding when a job needs the user, without any drawing
- `taskbar.rs` - The progress on the taskbar button and its flashing, which only Windows has
- `job_row.rs` - What a row of the job list shows, with its formatters and speed history, without any drawing
- `job_paths.rs` - The paths in the file list, relative to the directories of the job, without any drawing
- `job_list.rs` - Drawing the rows of the job list
- `choices.rs` - The menus that choose a value, and the names that the settings and the jobs share
- `job_controls.rs` - The buttons and the options of a job
- `file_manager.rs` - Opening the target of a job and showing its files in the file manager
- `file_table.rs` - The files of one job as a table below its row
- `conflict_panel.rs` - The question about a file whose target exists
- `job_removal.rs` - Removing a job that ended, with a question when it could still continue
- `job_order.rs` - Moving waiting jobs by dragging, and the menu and the keys of a row
- `speed_graph.rs` - The speed history and the progress line that are painted behind a row
- `closing.rs` - The close button, quitting with its question, and finishing the last files
- `settings_window.rs` - The window with the settings
- `explorer_settings.rs` - The settings about Explorer, which go to the registry
- `settings_store.rs` - Applying changed settings to the queue and saving them to the user config file
- `window_state.rs` - The size and position of the main window between two starts
- `snapshot.rs` - Saving an image of the window for layout checks, behind the `snapshot` feature
- `control_ids.rs` - The ids of the controls, shared by the views and the tests
- `test_helpers.rs` - `Fixture`, a window with a real queue on temporary files
- `window_tests.rs` - Tests that drive the window
- `text_tooltip.rs` - The tooltip with the whole text of something that is cut off
- `theme.rs` - The gpui-kit themes, made from `cli_tools_web::palette`
- `build.rs` - The icon and version information of the Windows executable

## Rules

- This is the only crate that depends on gpui-kit.
- The UI thread never touches the file system, since a dead share can block a single metadata call for half a minute.
- `assets/icon.ico` is generated from `assets/icon.svg` with
  `magick -background none icon.svg -define icon:auto-resize=256,128,64,48,32,24,16 icon.ico`.
- Actions the window does not run in tests, minimizing, quitting, and starting the file manager,
  go through `closing::WindowActions`.

## Checking the layout

The `snapshot` feature saves an image of the window and quits, see `snapshot.rs` for its environment variables.
Point the storage away from the queue of the user, or the window only shows the running one:

```shell
FILEMOVE_IPC_PATH='\\.\pipe\filemove-snapshot' CLI_TOOLS_DB=target/snapshot/cli-tools.redb CLI_TOOLS_CONFIG= \
    FILEFIND_DB=target/snapshot/filefind.redb FILEMOVE_GUI_SNAPSHOT=target/snapshot/window.png \
    cargo run -p cli-tools-filemove-gui --features snapshot
```

No workspace command enables the feature,
so check a change to it with `cargo clippy -p cli-tools-filemove-gui --features snapshot --all-targets -- -Dwarnings`.
