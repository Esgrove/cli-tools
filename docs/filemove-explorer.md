# filemove in Explorer

filemove can perform the copies and moves that you start in Windows Explorer.
The integration is registered for the current user only and needs no administrator rights.

## Setup

Install the tools with `./install.sh`, and then turn the integration on:

```shell
filemove register
```

The settings of the window have the same switch under "Explorer".
Folder windows that are open keep their old behavior until they are opened again.
`filemove unregister` turns everything off and leaves nothing in the registry.

Turn off the Explorer integration of TeraCopy or a similar program first.
Explorer has only one default item per drop, and the last handler that sets it wins.

## What it adds

- **Paste, drag, and drop.**
  Ctrl+V, Shift+Insert, "Paste" in the context menu, and a left button drag go to the queue of the window.
  A right button drag offers "Copy with Filemove" or "Move with Filemove" in its menu.
- **"Paste with Filemove"** in the context menu of folders, drives, and the desktop.
- **"Filemove..."** in the context menu of files and folders, which opens the window with them and asks where they go.

`filemove register --menu-only` adds only the entries of the context menu.
They show in the classic context menu, not in the short one of Windows 11.

## What stays with Explorer

- Anything while the bypass key is held, which is Scroll Lock unless the config says otherwise.
- Zip folders, phones, and other items that are not files.
- Files that another program offers, such as an archive tool that deletes its temporary files after the drop.
- Shortcuts, and a paste into the folder that already holds the files, where Explorer makes a numbered copy.
- Everything, when the window program is missing.

## Limits

- The undo list of Explorer does not know what filemove did.
- A move that was stopped leaves its empty source folders until it is continued.
- A link to a folder, such as a junction, is not copied. It fails with a reason, and the folder that it points to stays.
  A move on the same drive renames the link.
- A target that needs administrator rights fails with access denied.
  Hold the bypass key for those, so Explorer asks for the rights and copies by itself.
- Programs that call the copy engine of Windows themselves are not affected.
- A program that runs as administrator ignores the integration.

## How it works

Explorer performs a paste and a left button drop as a drop on the target folder.
It builds the drop menu with the handlers registered under `shellex\DragDropHandlers`
and then runs the default item of that menu without showing it.
`filemove_shell.dll` puts its own item into that menu and makes it the default.
Windows documents these handlers only for the menu of a right button drag.

The library runs inside Explorer. It writes the list of files to a temporary file,
starts `filemove-gui` with it, and returns at once.
The program and the bypass key are in the registry under `HKEY_CURRENT_USER\Software\filemove`.

After a cut the library reports that nothing is left to do for the source.
It never writes the format "Paste Succeeded", which the
[documentation](https://learn.microsoft.com/en-us/windows/win32/shell/datascenarios) asks for.
The data objects of the shell delete the files as soon as they get it,
and the transfer may not even have started then.

## Development

Explorer keeps the library loaded until it restarts.
The install script therefore renames the old file, and `crates/filemove-shell/restart-explorer.sh` restarts Explorer.
