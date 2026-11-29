//! Directory path cache of the daemon, keyed by MFT reference and indexed by path.
//!
//! The daemon resolves USN journal changes through the path of each indexed NTFS directory.
//! `DirectoryPathCache` keeps that path by drive letter and MFT reference,
//! plus a sorted index by drive letter and path,
//! so removing or rebasing a directory subtree only visits the entries inside it.

use std::collections::{BTreeSet, HashMap};

/// Cache key identifying an indexed NTFS directory by drive letter and MFT reference number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DirectoryCacheKey {
    /// Uppercase Windows drive letter.
    pub drive_letter: char,
    /// MFT file reference number on that drive.
    pub mft_reference: u64,
}

/// Cached directory paths by key, with a sorted path index for subtree updates.
#[derive(Debug, Default)]
pub struct DirectoryPathCache {
    /// Directory path by drive letter and MFT reference.
    by_key: HashMap<DirectoryCacheKey, String>,
    /// Every cached entry ordered by drive letter, then path, then MFT reference.
    by_path: BTreeSet<PathIndexEntry>,
}

/// One cached directory in the sorted path index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PathIndexEntry {
    /// Uppercase Windows drive letter of the cache key.
    drive_letter: char,
    /// Cached directory path.
    path: String,
    /// MFT file reference number of the cache key.
    mft_reference: u64,
}

impl DirectoryPathCache {
    /// Return the cached path of the directory `key`.
    pub fn get(&self, key: &DirectoryCacheKey) -> Option<&str> {
        self.by_key.get(key).map(String::as_str)
    }

    /// Cache `path` for `key`, replacing the path the key had before.
    pub fn insert(&mut self, key: DirectoryCacheKey, path: String) {
        if let Some(old_path) = self.by_key.get(&key) {
            self.by_path.remove(&PathIndexEntry {
                drive_letter: key.drive_letter,
                path: old_path.clone(),
                mft_reference: key.mft_reference,
            });
        }
        self.by_path.insert(PathIndexEntry {
            drive_letter: key.drive_letter,
            path: path.clone(),
            mft_reference: key.mft_reference,
        });
        self.by_key.insert(key, path);
    }

    /// Remove every cached directory on `drive_letter` that is `path` or lies under it.
    pub fn remove_subtree(&mut self, drive_letter: char, path: &str) {
        for entry in self.subtree_entries(drive_letter, path) {
            self.by_path.remove(&entry);
            self.by_key.remove(&DirectoryCacheKey {
                drive_letter,
                mft_reference: entry.mft_reference,
            });
        }
    }

    /// Move every cached directory on `drive_letter` under `old_path` to the same place under `new_path`.
    pub fn rebase_subtree(&mut self, drive_letter: char, old_path: &str, new_path: &str) {
        let moved = self.subtree_entries(drive_letter, old_path);
        for entry in &moved {
            self.by_path.remove(entry);
        }
        for entry in moved {
            let suffix = entry.path.get(old_path.len()..).unwrap_or_default();
            let rebased_path = format!("{new_path}{suffix}");
            self.by_key.insert(
                DirectoryCacheKey {
                    drive_letter,
                    mft_reference: entry.mft_reference,
                },
                rebased_path.clone(),
            );
            self.by_path.insert(PathIndexEntry {
                drive_letter,
                path: rebased_path,
                mft_reference: entry.mft_reference,
            });
        }
    }

    /// Remove every cached directory.
    pub fn clear(&mut self) {
        self.by_key.clear();
        self.by_path.clear();
    }

    /// Number of cached directories.
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether no directory is cached.
    #[cfg_attr(not(test), expect(dead_code, reason = "the daemon only logs the cache length"))]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// Collect the index entries on `drive_letter` whose path is `path` or continues it with "\\" or "/".
    ///
    /// Paths compare case-sensitively by bytes, so the descendants form two contiguous ranges,
    /// from `path` and "\\" up to `path` and "]", and from `path` and "/" up to `path` and "0".
    fn subtree_entries(&self, drive_letter: char, path: &str) -> Vec<PathIndexEntry> {
        let bound = |suffix: &str, mft_reference: u64| PathIndexEntry {
            drive_letter,
            path: format!("{path}{suffix}"),
            mft_reference,
        };
        let mut entries: Vec<PathIndexEntry> = self
            .by_path
            .range(bound("", u64::MIN)..=bound("", u64::MAX))
            .cloned()
            .collect();
        entries.extend(self.by_path.range(bound("\\", u64::MIN)..bound("]", u64::MIN)).cloned());
        entries.extend(self.by_path.range(bound("/", u64::MIN)..bound("0", u64::MIN)).cloned());
        entries
    }
}

#[cfg(test)]
mod test_directory_path_cache {
    use super::*;

    fn key(drive_letter: char, mft_reference: u64) -> DirectoryCacheKey {
        DirectoryCacheKey {
            drive_letter,
            mft_reference,
        }
    }

    fn cache_with(entries: &[(char, u64, &str)]) -> DirectoryPathCache {
        let mut cache = DirectoryPathCache::default();
        for &(drive_letter, mft_reference, path) in entries {
            cache.insert(key(drive_letter, mft_reference), path.to_string());
        }
        cache
    }

    /// Every cached path sorted by key, checked against the path index.
    fn snapshot(cache: &DirectoryPathCache) -> Vec<(char, u64, String)> {
        let mut by_key: Vec<(char, u64, String)> = cache
            .by_key
            .iter()
            .map(|(key, path)| (key.drive_letter, key.mft_reference, path.clone()))
            .collect();
        by_key.sort();
        let mut by_path: Vec<(char, u64, String)> = cache
            .by_path
            .iter()
            .map(|entry| (entry.drive_letter, entry.mft_reference, entry.path.clone()))
            .collect();
        by_path.sort();
        assert_eq!(by_key, by_path, "the path index is out of sync");
        by_key
    }

    fn expected(entries: &[(char, u64, &str)]) -> Vec<(char, u64, String)> {
        let mut entries: Vec<(char, u64, String)> = entries
            .iter()
            .map(|&(drive_letter, mft_reference, path)| (drive_letter, mft_reference, path.to_string()))
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn get_insert_len_and_clear() {
        let mut cache = cache_with(&[('C', 1, "C:\\a"), ('D', 1, "D:\\b")]);
        assert_eq!(cache.get(&key('C', 1)), Some("C:\\a"));
        assert_eq!(cache.get(&key('D', 1)), Some("D:\\b"));
        assert_eq!(cache.get(&key('E', 1)), None);
        assert_eq!(cache.len(), 2);
        assert!(!cache.is_empty());
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(snapshot(&cache), Vec::new());
    }

    #[test]
    fn remove_subtree_keeps_sibling_prefixes() {
        let mut cache = cache_with(&[
            ('C', 1, "C:\\a"),
            ('C', 2, "C:\\a\\x"),
            ('C', 3, "C:\\ab"),
            ('C', 4, "C:\\a.b"),
            ('C', 5, "C:\\a]"),
        ]);
        cache.remove_subtree('C', "C:\\a");
        assert_eq!(
            snapshot(&cache),
            expected(&[('C', 3, "C:\\ab"), ('C', 4, "C:\\a.b"), ('C', 5, "C:\\a]")])
        );
    }

    #[test]
    fn remove_subtree_handles_mixed_separators() {
        let mut cache = cache_with(&[
            ('C', 1, "C:\\a"),
            ('C', 2, "C:\\a/x"),
            ('C', 3, "C:\\a\\y/z"),
            ('C', 4, "C:\\a0"),
            ('C', 5, "C:/a/q"),
        ]);
        cache.remove_subtree('C', "C:\\a");
        assert_eq!(snapshot(&cache), expected(&[('C', 4, "C:\\a0"), ('C', 5, "C:/a/q")]));
    }

    #[test]
    fn remove_subtree_is_case_sensitive() {
        let mut cache = cache_with(&[('C', 1, "C:\\Data\\x"), ('C', 2, "C:\\data\\y")]);
        cache.remove_subtree('C', "C:\\Data");
        assert_eq!(snapshot(&cache), expected(&[('C', 2, "C:\\data\\y")]));
    }

    #[test]
    fn same_path_on_another_drive_is_untouched() {
        let mut cache = cache_with(&[
            ('C', 1, "X:\\shared"),
            ('D', 2, "X:\\shared"),
            ('D', 3, "X:\\shared\\in"),
        ]);
        cache.remove_subtree('C', "X:\\shared");
        assert_eq!(
            snapshot(&cache),
            expected(&[('D', 2, "X:\\shared"), ('D', 3, "X:\\shared\\in")])
        );
        cache.rebase_subtree('C', "X:\\shared", "X:\\moved");
        assert_eq!(
            snapshot(&cache),
            expected(&[('D', 2, "X:\\shared"), ('D', 3, "X:\\shared\\in")])
        );
    }

    #[test]
    fn rebase_subtree_moves_nested_paths() {
        let mut cache = cache_with(&[
            ('C', 1, "C:\\old"),
            ('C', 2, "C:\\old\\sub"),
            ('C', 3, "C:\\old\\sub\\deep"),
            ('C', 4, "C:\\old/fwd"),
            ('C', 5, "C:\\older"),
        ]);
        cache.rebase_subtree('C', "C:\\old", "C:\\new\\place");
        assert_eq!(
            snapshot(&cache),
            expected(&[
                ('C', 1, "C:\\new\\place"),
                ('C', 2, "C:\\new\\place\\sub"),
                ('C', 3, "C:\\new\\place\\sub\\deep"),
                ('C', 4, "C:\\new\\place/fwd"),
                ('C', 5, "C:\\older"),
            ])
        );
        assert_eq!(cache.get(&key('C', 3)), Some("C:\\new\\place\\sub\\deep"));
    }

    #[test]
    fn rebase_subtree_into_its_own_descendant() {
        let mut cache = cache_with(&[('C', 1, "C:\\a"), ('C', 2, "C:\\a\\b")]);
        cache.rebase_subtree('C', "C:\\a", "C:\\a\\inner");
        assert_eq!(
            snapshot(&cache),
            expected(&[('C', 1, "C:\\a\\inner"), ('C', 2, "C:\\a\\inner\\b")])
        );
    }

    #[test]
    fn rebase_onto_an_existing_path_keeps_both_keys() {
        let mut cache = cache_with(&[('C', 1, "C:\\src"), ('C', 2, "C:\\src\\x"), ('C', 3, "C:\\dst")]);
        cache.rebase_subtree('C', "C:\\src", "C:\\dst");
        assert_eq!(
            snapshot(&cache),
            expected(&[('C', 1, "C:\\dst"), ('C', 2, "C:\\dst\\x"), ('C', 3, "C:\\dst")])
        );
        cache.remove_subtree('C', "C:\\dst");
        assert!(cache.is_empty());
        assert_eq!(snapshot(&cache), Vec::new());
    }

    #[test]
    fn reinserting_a_key_drops_its_old_path() {
        let mut cache = cache_with(&[('C', 1, "C:\\first")]);
        cache.insert(key('C', 1), "C:\\second".to_string());
        assert_eq!(snapshot(&cache), expected(&[('C', 1, "C:\\second")]));
        cache.remove_subtree('C', "C:\\first");
        assert_eq!(cache.get(&key('C', 1)), Some("C:\\second"));
        cache.insert(key('C', 1), "C:\\second".to_string());
        assert_eq!(cache.len(), 1);
        assert_eq!(snapshot(&cache), expected(&[('C', 1, "C:\\second")]));
    }

    #[test]
    fn empty_path_subtree_covers_rooted_paths() {
        let mut cache = cache_with(&[('C', 1, ""), ('C', 2, "\\x"), ('C', 3, "/y"), ('C', 4, "C:\\z")]);
        cache.remove_subtree('C', "");
        assert_eq!(snapshot(&cache), expected(&[('C', 4, "C:\\z")]));
    }
}
