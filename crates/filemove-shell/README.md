# filemove-shell

The part of [filemove](../filemove) that runs inside Explorer.
`filemove_shell.dll` is a drop handler, which Explorer asks about every paste and every drop on a folder.
It hands the ones it takes to [`filemove-gui`](../filemove-gui) and leaves all others to Explorer.

`filemove register` registers it for the current user, and `filemove unregister` removes it again.
See [`docs/filemove-explorer.md`](../../docs/filemove-explorer.md) for what it takes and how to bypass it.
