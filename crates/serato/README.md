# cli-tools-serato

Parsers for the Serato DJ tags that Serato stores as `GEOB` frames in audio file tags:
the analysis version, autotags with BPM and gain, the beatgrid, the cue, loop, color, and BPM lock markers,
including the legacy `Serato Markers_` frame, and the waveform overview raster with its palette colours.
`native` decodes the Base64 values that FLAC and MP4 files store the same tags in.

The parsers take the raw frame bytes, so they work with any tag library,
and they print nothing, so any front end can present the data.

```rust
let frames = [("Serato Autotags", autotags_bytes.as_slice())];
if let Some(serato_data) = cli_tools_serato::SeratoData::parse(frames) {
    println!("{serato_data}");
}
```

track-rename in this repository and [AudioBatch](https://github.com/Esgrove/AudioBatch) use this crate.
AudioBatch pins it by git revision and fuzzes it with the corpus it shares with its C++ parser.
The C++ parser follows the same bounds and frame selection rules,
so a change in behavior here needs the matching change in AudioBatch.
