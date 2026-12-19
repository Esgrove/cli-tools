//! Fuzz the Serato crate file parser of track-rename.
//!
//! Parsing arbitrary bytes must not panic,
//! and a crate that parses must read back the same after it is written again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use track_rename::serato::SeratoCrate;

fuzz_target!(|data: &[u8]| {
    let Ok(serato_crate) = SeratoCrate::from_bytes(String::from("Fuzz"), data) else {
        return;
    };
    let reparsed = SeratoCrate::from_bytes(String::from("Fuzz"), &serato_crate.to_bytes())
        .expect("a written crate parses");
    assert_eq!(reparsed, serato_crate);
});
