//! Mapping changed paths onto the stored index roots while touching only the drives a change is on.
//!
//! [`RootResolver`] answers which stored root spelling a changed path belongs to.
//! A path that textually lies inside a stored root resolves with string checks only, and no root is touched.
//! Otherwise it compares the canonical directories of the changed path with the roots,
//! first against the roots' own spellings and then against their canonical spellings.
//! A root is only canonicalized when it is on a local drive or on the same network volume as the changed path,
//! so a disconnected network share that the change is not on is never contacted.
//! Every canonical lookup is cached for the life of the resolver, which spans one batch of changes.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::scope::is_path_within_root;

/// File system queries the resolver makes, replaceable in tests to record which paths get touched.
pub(super) trait RootProbe {
    /// Return the canonical spelling of an existing `path`, following every link.
    fn canonical_path(&self, path: &Path) -> Option<PathBuf>;

    /// Return whether `path` is on a network drive or UNC share, without contacting it.
    fn is_remote(&self, path: &Path) -> bool;

    /// Return whether `path` is a directory itself, not a link to one.
    fn is_real_directory(&self, path: &Path) -> bool;

    /// Return the UNC share a mapped network drive letter points to, without contacting it.
    fn mapped_share(&self, drive_letter: char) -> Option<String>;
}

/// The real file system behind [`RootProbe`].
pub(super) struct FileSystemProbe;

/// Candidate mapping of an incoming path onto a stored index root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RootMatch {
    /// Mapped path preserving the stored root spelling.
    pub(super) mapped_path: String,
    /// Number of relative path components after the matched root.
    pub(super) relative_depth: usize,
    /// Whether the incoming path already matched the stored root textually.
    pub(super) exact_textual: bool,
}

/// Resolves changed paths onto stored roots, caching every file system answer for one batch of changes.
pub(super) struct RootResolver<P: RootProbe = FileSystemProbe> {
    /// Stored root spellings, configured roots first and then volume mount points.
    roots: Vec<String>,
    /// Comparison keys of the root spellings, computed without touching the roots.
    root_spelling_keys: Vec<String>,
    /// File system queries.
    probe: P,
    /// Canonical comparison key of each root, filled the first time a root is eligible for a lookup.
    canonical_root_keys: RefCell<HashMap<usize, Option<String>>>,
    /// Canonical comparison key of each directory of a changed path.
    canonical_directory_keys: RefCell<HashMap<PathBuf, Option<String>>>,
    /// Volume names of each root, its own and the share a mapped drive letter points to.
    root_volumes: RefCell<HashMap<usize, HashSet<String>>>,
}

/// One directory of a changed path that may be identical to a stored root.
struct DirectoryCandidate<'path> {
    /// The directory, which is the changed path itself or one of its ancestors.
    directory: &'path Path,
    /// Canonical comparison key of the directory, or `None` when it does not exist.
    canonical_key: Option<String>,
}

impl RootProbe for FileSystemProbe {
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        fs::canonicalize(path).ok()
    }

    fn is_remote(&self, path: &Path) -> bool {
        crate::is_network_path(path)
    }

    fn is_real_directory(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
    }

    fn mapped_share(&self, drive_letter: char) -> Option<String> {
        crate::get_unc_for_drive(drive_letter)
    }
}

impl RootResolver<FileSystemProbe> {
    /// Create a resolver for `roots` that queries the real file system.
    pub(super) fn new(roots: Vec<String>) -> Self {
        Self::with_probe(roots, FileSystemProbe)
    }
}

impl<P: RootProbe> RootResolver<P> {
    /// Create a resolver for `roots` that sends its file system queries to `probe`.
    pub(super) fn with_probe(roots: Vec<String>, probe: P) -> Self {
        let root_spelling_keys = roots.iter().map(|root| comparison_key(root)).collect();
        Self {
            roots,
            root_spelling_keys,
            probe,
            canonical_root_keys: RefCell::new(HashMap::new()),
            canonical_directory_keys: RefCell::new(HashMap::new()),
            root_volumes: RefCell::new(HashMap::new()),
        }
    }

    /// Translate `destination` into the most specific unambiguous stored root spelling.
    ///
    /// Returns `destination` unchanged when no root matches or the best matches disagree.
    pub(super) fn resolve_destination(&self, destination: &str) -> String {
        let mut matches = self.matches(destination);
        if matches.is_empty() {
            return destination.to_string();
        }

        matches.sort_by_key(|candidate| (candidate.relative_depth, !candidate.exact_textual));
        let Some(best_depth) = matches.first().map(|candidate| candidate.relative_depth) else {
            return destination.to_string();
        };
        let best_tier: Vec<&RootMatch> = matches
            .iter()
            .take_while(|candidate| candidate.relative_depth == best_depth)
            .collect();

        if let Some(exact) = best_tier.iter().find(|candidate| candidate.exact_textual) {
            return exact.mapped_path.clone();
        }
        if let [single] = best_tier.as_slice() {
            return single.mapped_path.clone();
        }
        destination.to_string()
    }

    /// Return non-identical aliased spellings of `path` ordered from most specific to least specific.
    ///
    /// A path that textually lies inside a stored root has no aliases, since its location is already known.
    pub(super) fn alias_candidates(&self, path: &str) -> Vec<RootMatch> {
        let mut seen = HashSet::new();
        let mut candidates: Vec<RootMatch> = self
            .matches(path)
            .into_iter()
            .filter(|candidate| !candidate.exact_textual && candidate.mapped_path != path)
            .filter(|candidate| seen.insert(candidate.mapped_path.clone()))
            .collect();
        candidates.sort_by_key(|candidate| candidate.relative_depth);
        candidates
    }

    /// Match `path` against the roots, using only the textual matches when there are any.
    fn matches(&self, path: &str) -> Vec<RootMatch> {
        let textual: Vec<RootMatch> = self
            .roots
            .iter()
            .filter(|root| is_path_within_root(path, root))
            .map(|root| RootMatch {
                mapped_path: path.to_string(),
                relative_depth: textual_relative_depth(path, root),
                exact_textual: true,
            })
            .collect();
        if !textual.is_empty() || self.roots.is_empty() {
            return textual;
        }
        self.alias_matches(path)
    }

    /// Match a path that is not textually inside any root through the canonical spellings of its directories.
    fn alias_matches(&self, path_str: &str) -> Vec<RootMatch> {
        let path = Path::new(path_str);
        let candidates = self.directory_candidates(path);
        if candidates.iter().all(|candidate| candidate.canonical_key.is_none()) {
            return Vec::new();
        }

        let by_spelling = self.match_directories(path, &candidates, |root_index| {
            self.root_spelling_keys.get(root_index).cloned()
        });
        if !by_spelling.is_empty() {
            return by_spelling;
        }

        let path_volumes = self.path_volumes(path_str, &candidates);
        self.match_directories(path, &candidates, |root_index| {
            self.is_eligible_root(root_index, &path_volumes)
                .then(|| self.canonical_root_key(root_index))
                .flatten()
        })
    }

    /// Return the changed path itself when it is a real directory, followed by its ancestors, deepest first.
    ///
    /// A final component that is a link is never followed into a root, so it only counts through its parent.
    fn directory_candidates<'path>(&self, path: &'path Path) -> Vec<DirectoryCandidate<'path>> {
        let include_self = self.probe.is_real_directory(path);
        path.ancestors()
            .skip(usize::from(!include_self))
            .filter(|directory| !directory.as_os_str().is_empty())
            .map(|directory| DirectoryCandidate {
                directory,
                canonical_key: self.canonical_directory_key(directory),
            })
            .collect()
    }

    /// Match each root to the deepest directory candidate whose canonical key equals the key `root_key` gives.
    fn match_directories(
        &self,
        path: &Path,
        candidates: &[DirectoryCandidate<'_>],
        root_key: impl Fn(usize) -> Option<String>,
    ) -> Vec<RootMatch> {
        let mut matches = Vec::new();
        for (root_index, root) in self.roots.iter().enumerate() {
            let Some(key) = root_key(root_index) else {
                continue;
            };
            let Some(matching_candidate) = candidates
                .iter()
                .find(|candidate| candidate.canonical_key.as_deref() == Some(key.as_str()))
            else {
                continue;
            };
            let Ok(relative) = path.strip_prefix(matching_candidate.directory) else {
                continue;
            };
            matches.push(RootMatch {
                mapped_path: join_stored_root(root, relative),
                relative_depth: relative.components().count(),
                exact_textual: false,
            });
        }
        matches
    }

    /// Return whether the root at `root_index` may be canonicalized for a path on `path_volumes`.
    ///
    /// Local roots are always eligible.
    /// A network root is only eligible on the same volume as the path, so other shares are never contacted.
    fn is_eligible_root(&self, root_index: usize, path_volumes: &HashSet<String>) -> bool {
        let Some(root) = self.roots.get(root_index) else {
            return false;
        };
        if !self.probe.is_remote(Path::new(root)) {
            return true;
        }
        let mut root_volumes = self.root_volumes.borrow_mut();
        let volumes = root_volumes.entry(root_index).or_insert_with(|| self.volumes_of(root));
        !volumes.is_disjoint(path_volumes)
    }

    /// Return the volume names of a changed path, from its spelling and from the canonical spelling of its directories.
    fn path_volumes(&self, path: &str, candidates: &[DirectoryCandidate<'_>]) -> HashSet<String> {
        let mut volumes = self.volumes_of(path);
        if let Some(canonical_key) = candidates
            .iter()
            .find_map(|candidate| candidate.canonical_key.as_deref())
        {
            volumes.extend(crate::get_volume_prefix(canonical_key));
        }
        volumes
    }

    /// Return the volume name of `path` and, for a mapped network drive letter, the share it points to.
    fn volumes_of(&self, path: &str) -> HashSet<String> {
        let key = comparison_key(path);
        let mut volumes: HashSet<String> = crate::get_volume_prefix(&key).into_iter().collect();
        if let Some(drive_letter) = crate::extract_drive_letter_from_str(&key)
            && self.probe.is_remote(Path::new(path))
            && let Some(share) = self.probe.mapped_share(drive_letter)
        {
            volumes.extend(crate::get_volume_prefix(&comparison_key(&share)));
        }
        volumes
    }

    /// Return the cached canonical comparison key of the root at `root_index`.
    fn canonical_root_key(&self, root_index: usize) -> Option<String> {
        if let Some(cached) = self.canonical_root_keys.borrow().get(&root_index) {
            return cached.clone();
        }
        let root = self.roots.get(root_index)?;
        let key = self
            .probe
            .canonical_path(&crate::normalize_drive_root(Path::new(root)))
            .map(|canonical| comparison_key(&canonical.to_string_lossy()));
        self.canonical_root_keys.borrow_mut().insert(root_index, key.clone());
        key
    }

    /// Return the cached canonical comparison key of `directory`.
    fn canonical_directory_key(&self, directory: &Path) -> Option<String> {
        if let Some(cached) = self.canonical_directory_keys.borrow().get(directory) {
            return cached.clone();
        }
        let key = self
            .probe
            .canonical_path(&crate::normalize_drive_root(directory))
            .map(|canonical| comparison_key(&canonical.to_string_lossy()));
        self.canonical_directory_keys
            .borrow_mut()
            .insert(directory.to_path_buf(), key.clone());
        key
    }
}

/// Count the path components in `path` after a textual `root` prefix.
pub(super) fn textual_relative_depth(path: &str, root: &str) -> usize {
    let separator = if cfg!(windows) { '\\' } else { '/' };
    let normalize = |value: &str| {
        if cfg!(windows) {
            value.replace('/', "\\").to_lowercase()
        } else {
            value.to_string()
        }
    };
    let normalized_path = normalize(path);
    let normalized_root = normalize(root);
    let trimmed_root = normalized_root.trim_end_matches(separator);
    let remainder = normalized_path
        .strip_prefix(trimmed_root)
        .unwrap_or_default()
        .trim_start_matches(separator);
    if remainder.is_empty() {
        0
    } else {
        remainder.split(separator).filter(|part| !part.is_empty()).count()
    }
}

/// Normalize a path spelling so two spellings of one location compare equal as strings.
///
/// Windows spellings lose their verbatim prefix, use backslashes, compare in lowercase,
/// and drop trailing separators. Unix spellings only drop trailing slashes.
fn comparison_key(path: &str) -> String {
    let is_windows_style =
        cfg!(windows) || path.starts_with(r"\\") || crate::extract_drive_letter_from_str(path).is_some();
    if !is_windows_style {
        let trimmed = path.trim_end_matches('/');
        return if trimmed.is_empty() && path.starts_with('/') {
            "/".to_string()
        } else {
            trimmed.to_string()
        };
    }

    let backslashed = path.replace('/', "\\");
    let without_verbatim = strip_prefix_ignore_ascii_case(&backslashed, r"\\?\UNC\").map_or_else(
        || {
            backslashed
                .strip_prefix(r"\\?\")
                .map_or_else(|| backslashed.clone(), str::to_string)
        },
        |share| format!(r"\\{share}"),
    );
    without_verbatim.trim_end_matches('\\').to_lowercase()
}

/// Strip an ASCII prefix from `text` ignoring letter case.
fn strip_prefix_ignore_ascii_case<'text>(text: &'text str, prefix: &str) -> Option<&'text str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| text.get(prefix.len()..))
        .flatten()
}

/// Join `relative` onto `stored_root`, expanding a bare Windows drive root before joining.
fn join_stored_root(stored_root: &str, relative: &Path) -> String {
    if relative.as_os_str().is_empty() {
        return stored_root.to_string();
    }
    let base = crate::normalize_drive_root(Path::new(stored_root));
    base.join(relative).to_string_lossy().into_owned()
}

#[cfg(test)]
mod test_is_path_within_root {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn matches_drive_roots_and_directories_case_insensitively() {
        assert!(is_path_within_root(r"Z:\DATA\video.mkv", "Z:"));
        assert!(is_path_within_root(r"Z:\DATA\video.mkv", r"z:\data"));
        assert!(is_path_within_root(r"Z:\DATA\video.mkv", r"Z:\DATA\"));
        assert!(is_path_within_root(r"Z:\DATA", r"Z:\DATA"));
        assert!(is_path_within_root("Z:/DATA/video.mkv", r"Z:\DATA"));
        assert!(!is_path_within_root(r"Z:\DATABASE\video.mkv", r"Z:\DATA"));
        assert!(!is_path_within_root(r"Y:\DATA\video.mkv", "Z:"));
    }

    #[test]
    #[cfg(windows)]
    fn matches_unc_roots() {
        assert!(is_path_within_root(r"\\server\share\dir\file.txt", r"\\server\share"));
        assert!(!is_path_within_root(r"\\server\shared\file.txt", r"\\server\share"));
    }

    #[test]
    #[cfg(not(windows))]
    fn matches_unix_directories_case_sensitively() {
        assert!(is_path_within_root("/data/videos/a.mkv", "/data"));
        assert!(is_path_within_root("/data/videos/a.mkv", "/data/"));
        assert!(is_path_within_root("/data", "/data"));
        assert!(!is_path_within_root("/database/a.mkv", "/data"));
        assert!(!is_path_within_root("/Data/a.mkv", "/data"));
        assert!(is_path_within_root("/anything", "/"));
    }
}

#[cfg(test)]
mod test_comparison_key {
    use super::*;

    #[test]
    fn windows_spellings_of_one_location_compare_equal() {
        assert_eq!(comparison_key(r"\\?\G:\Data\"), comparison_key(r"g:\data"));
        assert_eq!(comparison_key("G:/Data"), r"g:\data");
        assert_eq!(comparison_key(r"\\?\UNC\Server\NAS\Data"), r"\\server\nas\data");
        assert_eq!(comparison_key(r"\\?\B:\"), "b:");
        assert_eq!(comparison_key("B:"), "b:");
    }

    #[test]
    #[cfg(unix)]
    fn unix_spellings_only_drop_trailing_slashes() {
        assert_eq!(comparison_key("/media/Disk/"), "/media/Disk");
        assert_eq!(comparison_key("/"), "/");
    }
}

#[cfg(test)]
mod test_root_resolver_touches_only_the_changed_drives {
    use std::cell::RefCell;

    use super::*;

    /// A probe that answers from fixed tables and records every path it is asked about.
    #[derive(Default)]
    struct RecordingProbe {
        /// Canonical spelling of each existing path, keyed by its comparison key.
        canonical: HashMap<String, String>,
        /// Comparison keys of the paths that are real directories.
        directories: HashSet<String>,
        /// Uppercase drive letters that are mapped network drives, with the share each points to.
        mapped_drives: HashMap<char, String>,
        /// Every path passed to `canonical_path`, in call order.
        canonicalized: RefCell<Vec<String>>,
    }

    impl RecordingProbe {
        fn with_path(mut self, path: &str, canonical: &str) -> Self {
            self.canonical.insert(comparison_key(path), canonical.to_string());
            self
        }

        fn with_directory(mut self, path: &str, canonical: &str) -> Self {
            self.directories.insert(comparison_key(path));
            self.with_path(path, canonical)
        }

        fn with_mapped_drive(mut self, drive_letter: char, share: &str) -> Self {
            self.mapped_drives.insert(drive_letter, share.to_string());
            self
        }

        fn canonicalized(&self) -> Vec<String> {
            self.canonicalized.borrow().clone()
        }

        fn touched(&self, path: &str) -> bool {
            let key = comparison_key(path);
            self.canonicalized()
                .iter()
                .any(|touched| comparison_key(touched).starts_with(&key))
        }
    }

    impl RootProbe for &RecordingProbe {
        fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
            let spelling = path.to_string_lossy().into_owned();
            self.canonicalized.borrow_mut().push(spelling.clone());
            self.canonical.get(&comparison_key(&spelling)).map(PathBuf::from)
        }

        fn is_remote(&self, path: &Path) -> bool {
            let spelling = path.to_string_lossy();
            spelling.starts_with(r"\\")
                || crate::extract_drive_letter_from_str(&spelling)
                    .is_some_and(|drive_letter| self.mapped_drives.contains_key(&drive_letter.to_ascii_uppercase()))
        }

        fn is_real_directory(&self, path: &Path) -> bool {
            self.directories.contains(&comparison_key(&path.to_string_lossy()))
        }

        fn mapped_share(&self, drive_letter: char) -> Option<String> {
            self.mapped_drives.get(&drive_letter.to_ascii_uppercase()).cloned()
        }
    }

    fn configured_roots() -> Vec<String> {
        vec![
            "B:".to_string(),
            r"G:\Data".to_string(),
            r"P:\Convert".to_string(),
            "X:".to_string(),
            r"Z:\DATA".to_string(),
        ]
    }

    fn network_drives(probe: RecordingProbe) -> RecordingProbe {
        probe
            .with_mapped_drive('X', r"\\192.168.1.106\Home")
            .with_mapped_drive('Z', r"\\192.168.1.107\NAS")
    }

    #[test]
    fn a_path_inside_a_root_touches_no_root_and_no_directory() {
        let probe = network_drives(RecordingProbe::default());
        let resolver = RootResolver::with_probe(configured_roots(), &probe);

        let destination = r"G:\Data\Show\Show.S01E01.mkv";
        assert_eq!(resolver.resolve_destination(destination), destination);
        assert_eq!(resolver.alias_candidates(destination), Vec::new());

        assert_eq!(probe.canonicalized(), Vec::<String>::new());
    }

    #[test]
    fn a_path_outside_every_root_never_touches_network_roots_on_other_shares() {
        let probe = network_drives(RecordingProbe::default())
            .with_directory(r"C:\Users\me\Videos", r"\\?\C:\Users\me\Videos")
            .with_directory(r"C:\Users\me", r"\\?\C:\Users\me")
            .with_directory(r"C:\Users", r"\\?\C:\Users")
            .with_directory(r"C:\", r"\\?\C:\")
            .with_directory(r"B:\", r"\\?\B:\")
            .with_directory(r"G:\Data", r"\\?\G:\Data")
            .with_directory(r"P:\Convert", r"\\?\P:\Convert");
        let resolver = RootResolver::with_probe(configured_roots(), &probe);

        let destination = r"C:\Users\me\Videos\clip.mp4";
        assert_eq!(resolver.resolve_destination(destination), destination);
        assert_eq!(resolver.alias_candidates(destination), Vec::new());

        assert!(!probe.touched("X:"), "touched X: {:?}", probe.canonicalized());
        assert!(!probe.touched(r"Z:\DATA"), "touched Z: {:?}", probe.canonicalized());
        assert!(
            probe.touched(r"G:\Data"),
            "local roots are checked once: {:?}",
            probe.canonicalized()
        );
    }

    #[test]
    fn canonical_lookups_are_cached_across_changes() {
        let probe = network_drives(RecordingProbe::default())
            .with_directory(r"C:\Media", r"\\?\C:\Media")
            .with_directory(r"C:\", r"\\?\C:\")
            .with_directory(r"B:\", r"\\?\B:\");
        let resolver = RootResolver::with_probe(configured_roots(), &probe);

        resolver.resolve_destination(r"C:\Media\one.mkv");
        let after_first = probe.canonicalized().len();
        resolver.resolve_destination(r"C:\Media\two.mkv");
        resolver.alias_candidates(r"C:\Media\three.mkv");

        assert_eq!(probe.canonicalized().len(), after_first);
    }

    #[test]
    fn a_subst_drive_resolves_onto_the_root_it_points_into_without_touching_roots() {
        let probe = network_drives(RecordingProbe::default())
            .with_directory(r"S:\Show", r"\\?\G:\Data\Show")
            .with_directory(r"S:\", r"\\?\G:\Data");
        let resolver = RootResolver::with_probe(configured_roots(), &probe);

        assert_eq!(
            resolver.resolve_destination(r"S:\Show\clip.mkv"),
            r"G:\Data\Show\clip.mkv"
        );
        assert!(!probe.touched("B:"), "touched B: {:?}", probe.canonicalized());
        assert!(!probe.touched("X:"));
        assert!(!probe.touched(r"Z:\DATA"));
    }

    #[test]
    fn a_unc_spelling_of_a_mapped_drive_only_touches_the_matching_network_root() {
        let probe = network_drives(RecordingProbe::default())
            .with_directory(r"\\192.168.1.107\NAS\DATA\Show", r"\\?\UNC\192.168.1.107\NAS\DATA\Show")
            .with_directory(r"\\192.168.1.107\NAS\DATA", r"\\?\UNC\192.168.1.107\NAS\DATA")
            .with_directory(r"\\192.168.1.107\NAS", r"\\?\UNC\192.168.1.107\NAS")
            .with_directory(r"Z:\DATA", r"\\?\UNC\192.168.1.107\NAS\DATA")
            .with_directory(r"B:\", r"\\?\B:\");
        let resolver = RootResolver::with_probe(configured_roots(), &probe);

        assert_eq!(
            resolver.resolve_destination(r"\\192.168.1.107\NAS\DATA\Show\clip.mkv"),
            r"Z:\DATA\Show\clip.mkv"
        );
        assert!(!probe.touched("X:"), "touched X: {:?}", probe.canonicalized());
    }

    #[test]
    fn a_final_link_is_not_followed_into_a_root() {
        let probe = RecordingProbe::default()
            .with_path(r"C:\outside\link-to-root", r"\\?\G:\Data")
            .with_directory(r"C:\outside", r"\\?\C:\outside")
            .with_directory(r"C:\", r"\\?\C:\")
            .with_directory(r"G:\Data", r"\\?\G:\Data");
        let resolver = RootResolver::with_probe(vec![r"G:\Data".to_string()], &probe);

        let destination = r"C:\outside\link-to-root";
        assert_eq!(resolver.resolve_destination(destination), destination);
    }
}
