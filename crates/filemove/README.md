# cli-tools-filemove

Copy and move files in parallel with verification, a job queue, and error recovery.

The library is the transfer engine.
A `TransferJob` names the sources, the target directory, and the `TransferOptions`.
The library reads no command line arguments and prints nothing.

```shell
cargo test -p cli-tools-filemove
```
