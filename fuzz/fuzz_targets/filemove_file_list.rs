//! Fuzz the parsing of the file lists that other programs put on the clipboard.
//!
//! No input may panic, and every path that is read must be usable.

#![no_main]

use cli_tools_filemove::file_list::{parse_drop_effect, parse_file_list};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parse_drop_effect(data);
    // A valid header lets the fuzzer reach the paths at once.
    for is_wide in [0, 1] {
        let mut list = 20_u32.to_le_bytes().to_vec();
        list.extend([0; 12]);
        list.extend(u32::from(is_wide == 1).to_le_bytes());
        list.extend_from_slice(data);
        if let Ok(paths) = parse_file_list(&list) {
            assert!(paths.iter().all(|path| !path.as_os_str().is_empty()));
        }
    }
    let _ = parse_file_list(data);
});
