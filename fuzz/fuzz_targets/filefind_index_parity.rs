//! Fuzz filefind index operation sequences and verify strict parity between `Database` and `MemoryIndex`.
//!
//! Exercises repeated batch upserts, MFT reference remapping, hard links, deletes by path and reference,
//! scope-aware directory moves, literal backslashes, and Unicode case folding (`ΟΣ`/`ος`)
//! against an in-memory `redb` database and `MemoryIndex` side by side.

#![no_main]

use filefind_common::{Database, FileEntry, IndexScope, IndexedVolume, MemoryIndex, VolumeType};
use libfuzzer_sys::fuzz_target;

/// Maximum fuzz input bytes processed per iteration.
const MAX_INPUT_BYTES: usize = 1024;
/// Maximum operations executed per fuzz iteration.
const MAX_OPERATIONS: usize = 16;

/// Path segment vocabulary covering normal, mixed-case, backslash, excluded, and Greek Unicode cases.
const SEGMENTS: &[&str] = &[
    "Alpha",
    "alpha",
    "Old",
    r"Old\sibling",
    "New",
    "Published",
    "secret",
    "ΟΣ",
    "ος",
    "report.txt",
    "notes.md",
    "sub",
];

/// Query vocabulary checked for exact `Database` vs `MemoryIndex` parity.
const QUERIES: &[&str] = &["alpha", "old", r"old\sibling", "ος", "ΟΣ", "report", "secret", "sub"];

/// Construct a deterministic [`FileEntry`] under `/root`.
fn build_entry(volume_id: i64, path: String, is_directory: bool, mft_reference: Option<u64>, size: u64) -> FileEntry {
    let name = path.rsplit('/').next().unwrap_or(&path).to_string();
    FileEntry {
        id: None,
        volume_id,
        parent_id: None,
        name,
        full_path: path,
        is_directory,
        size,
        created_time: None,
        modified_time: None,
        mft_reference,
    }
}

/// Build a path under `/root` from two selector bytes.
fn pick_path(first: u8, second: u8, use_two_segments: bool) -> String {
    let seg_a = SEGMENTS[usize::from(first) % SEGMENTS.len()];
    if use_two_segments {
        let seg_b = SEGMENTS[usize::from(second) % SEGMENTS.len()];
        format!("/root/{seg_a}/{seg_b}")
    } else {
        format!("/root/{seg_a}")
    }
}

/// Normalize search output into a sorted vector of comparable entry identities.
fn normalize_entries(entries: Vec<FileEntry>) -> Vec<(String, i64, bool, Option<u64>)> {
    let mut keys: Vec<(String, i64, bool, Option<u64>)> = entries
        .into_iter()
        .map(|entry| {
            (
                entry.full_path,
                entry.volume_id,
                entry.is_directory,
                entry.mft_reference,
            )
        })
        .collect();
    keys.sort();
    keys
}

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > MAX_INPUT_BYTES {
        return;
    }

    let mut database = Database::open_in_memory().expect("in-memory filefind database");
    let mut memory = MemoryIndex::new();

    let volume = IndexedVolume {
        id: None,
        serial_number: "FUZZ-VOL-1".to_string(),
        label: Some("Fuzz".to_string()),
        mount_point: "/root".to_string(),
        volume_type: VolumeType::Local,
        is_online: true,
        last_scan_time: None,
        last_usn: None,
    };
    let volume_id = database.upsert_volume(&volume).expect("upsert volume");
    let mut mem_volume = volume;
    mem_volume.id = Some(volume_id);
    memory.upsert_volume(mem_volume);

    let scope = IndexScope::new(
        vec!["/root".to_string()],
        vec!["/root/Published/secret".to_string()],
        Vec::new(),
    );

    let mut cursor = 0usize;
    let mut operations = 0usize;
    while cursor + 4 <= data.len() && operations < MAX_OPERATIONS {
        let opcode = data[cursor] % 4;
        let arg_a = data[cursor + 1];
        let arg_b = data[cursor + 2];
        let arg_c = data[cursor + 3];
        cursor += 4;
        operations += 1;

        match opcode {
            // Batch upsert (with optional repeated path and updated MFT reference).
            0 => {
                let path_one = pick_path(arg_a, arg_b, (arg_c & 1) != 0);
                let ref_one = if (arg_c & 2) != 0 {
                    Some(u64::from(arg_a % 8) + 10)
                } else {
                    None
                };
                let mut batch = vec![build_entry(
                    volume_id,
                    path_one.clone(),
                    (arg_c & 4) != 0,
                    ref_one,
                    u64::from(arg_b) * 16,
                )];

                if (arg_c & 8) != 0 {
                    let path_two = if (arg_c & 16) != 0 {
                        path_one
                    } else {
                        pick_path(arg_b, arg_c, (arg_a & 1) != 0)
                    };
                    let ref_two = Some(u64::from(arg_b % 8) + 10);
                    batch.push(build_entry(
                        volume_id,
                        path_two,
                        (arg_c & 32) != 0,
                        ref_two,
                        u64::from(arg_a) * 32,
                    ));
                }

                let rev_before = database.index_revision().expect("revision before upsert");
                database.insert_files_batch(&batch).expect("db batch upsert");
                memory.upsert_files(&batch);
                let rev_after = database.index_revision().expect("revision after upsert");
                assert!(
                    rev_after > rev_before,
                    "index_revision must advance on non-empty upsert"
                );
            }
            // Delete by path.
            1 => {
                let path = pick_path(arg_a, arg_b, (arg_c & 1) != 0);
                let db_deleted = database
                    .delete_files_by_paths(std::slice::from_ref(&path))
                    .expect("db delete by path");
                let mem_deleted = memory.delete_files_by_paths(std::slice::from_ref(&path));
                assert_eq!(db_deleted, mem_deleted, "delete_files_by_paths parity for {path}");
            }
            // Delete by MFT reference.
            2 => {
                let mft_ref = u64::from(arg_a % 8) + 10;
                let db_deleted = database
                    .delete_files_by_mft_references(volume_id, &[mft_ref])
                    .expect("db delete by mft ref");
                let mem_deleted = memory.delete_files_by_mft_references(volume_id, &[mft_ref]);
                assert_eq!(
                    db_deleted, mem_deleted,
                    "delete_files_by_mft_references parity for ref {mft_ref}"
                );
            }
            // Scope-aware directory move.
            _ => {
                let old_path = pick_path(arg_a, arg_b, false);
                let new_path = pick_path(arg_b, arg_c, (arg_c & 1) != 0);
                if old_path != new_path {
                    let new_name = new_path.rsplit('/').next().unwrap_or(&new_path);
                    let db_moved = database
                        .reconcile_moved_directory_in_scope(&old_path, &new_path, new_name, &scope)
                        .expect("db reconcile moved dir");
                    let mem_moved = memory.reconcile_moved_directory_in_scope(&old_path, &new_path, new_name, &scope);
                    assert_eq!(
                        db_moved, mem_moved,
                        "reconcile_moved_directory_in_scope parity: {old_path} -> {new_path}"
                    );
                }
            }
        }
    }

    // Verify full search parity across queries and case sensitivity modes.
    for query in QUERIES {
        for case_sensitive in [false, true] {
            let db_name = normalize_entries(
                database
                    .search_by_name_with_case(query, case_sensitive, 100)
                    .expect("db name search"),
            );
            let mem_name = normalize_entries(memory.search_by_name_with_case(query, case_sensitive, 100));
            assert_eq!(
                db_name, mem_name,
                "name search parity mismatch for query={query:?} case={case_sensitive}"
            );

            let db_path = normalize_entries(
                database
                    .search_by_path_with_case(query, case_sensitive, 100)
                    .expect("db path search"),
            );
            let mem_path = normalize_entries(memory.search_by_path_with_case(query, case_sensitive, 100));
            assert_eq!(
                db_path, mem_path,
                "path search parity mismatch for query={query:?} case={case_sensitive}"
            );

            let db_exact = normalize_entries(
                database
                    .search_by_exact_name_with_case(query, case_sensitive, 100)
                    .expect("db exact search"),
            );
            let mem_exact = normalize_entries(memory.search_by_exact_name_with_case(query, case_sensitive, 100));
            assert_eq!(
                db_exact, mem_exact,
                "exact name search parity mismatch for query={query:?} case={case_sensitive}"
            );
        }
    }
});
