# filemove-gui

The window of [filemove](../filemove), with one row per copy or move and a queue that decides from the drives what runs.
It is built on [gpui-kit](https://github.com/longbridge/gpui-kit).

```console
Window with the job queue of filemove

Usage: filemove-gui [COMMAND]

Commands:
  paste       Copy or move the files on the clipboard into a directory, as they were copied or cut
  select      Show files in the window, which asks where they go
  copy-list   Copy the files in a list, one per line, and delete the list
  move-list   Move the files in a list, one per line, and delete the list
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

Files get into the window from Explorer, by dropping them on it,
or on Windows by pressing Ctrl+V after they were copied or cut. The window then asks where they go.

Drag a waiting job by its number to change the order, or use Alt with the arrow keys, Home, and Enter.
Space pauses or continues the focused job, and Delete removes one that ended.
The menu of a row has the same commands.
The close button minimizes the window unless the settings say otherwise,
and Ctrl+Q quits after finishing the files that are being transferred.

Messages go to `~/logs/filemove/`.
