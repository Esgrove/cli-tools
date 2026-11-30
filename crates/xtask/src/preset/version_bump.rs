//! Bumping the versions of a Cargo workspace by editing its manifests with `toml_edit`.
//!
//! The bump changes `workspace.package.version` in the root manifest and every member's own `package.version`.
//! Members that inherit the workspace version take the bumped workspace version.
//! The `version` requirement of every path dependency on a bumped package is updated as well,
//! in the member dependency tables, the target specific ones, and `[workspace.dependencies]`.
//! Only the edited values change, so the formatting and comments of the manifests are kept.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use toml_edit::{DocumentMut, Item, TableLike, Value};

use super::cargo_metadata::CargoMetadata;

/// Dependency tables of a manifest, also found below each `[target.<cfg>]` table.
const DEPENDENCY_TABLES: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

/// A semantic version, without build metadata since a bump drops it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Version {
    /// Major version.
    major: u64,
    /// Minor version.
    minor: u64,
    /// Patch version.
    patch: u64,
    /// Pre-release identifiers after the dash, empty for a release.
    pre_release: String,
}

/// A manifest loaded for editing, with its original text to tell whether it changed.
struct ManifestDocument {
    /// The original manifest text.
    original: String,
    /// The editable manifest.
    document: DocumentMut,
}

/// The version part a bump increments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BumpLevel {
    /// Increment the major version and reset the minor and patch versions.
    Major,
    /// Increment the minor version and reset the patch version.
    Minor,
    /// Increment the patch version.
    Patch,
}

impl Version {
    /// Parse `major.minor.patch` with an optional pre-release and build metadata.
    fn parse(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        let without_build = trimmed.split_once('+').map_or(trimmed, |(version, _)| version);
        let (numbers, pre_release) = without_build.split_once('-').unwrap_or((without_build, ""));
        let parts: Vec<&str> = numbers.split('.').collect();
        let [major, minor, patch] = parts.as_slice() else {
            bail!("Version '{text}' is not of the form major.minor.patch");
        };
        let number = |part: &str| {
            part.parse::<u64>()
                .with_context(|| format!("Version '{text}' has an invalid number '{part}'"))
        };
        Ok(Self {
            major: number(major)?,
            minor: number(minor)?,
            patch: number(patch)?,
            pre_release: pre_release.to_owned(),
        })
    }

    /// The next version for `level`.
    ///
    /// A pre-release becomes its release when the release is the version `level` would bump to,
    /// so `1.2.0-beta.1` bumps to `1.2.0` with the minor level and `1.3.0` would skip that release.
    const fn bump(&self, level: BumpLevel) -> Self {
        let is_pre_release = !self.pre_release.is_empty();
        let (major, minor, patch) = match level {
            BumpLevel::Major if is_pre_release && self.minor == 0 && self.patch == 0 => (self.major, 0, 0),
            BumpLevel::Major => (self.major + 1, 0, 0),
            BumpLevel::Minor if is_pre_release && self.patch == 0 => (self.major, self.minor, 0),
            BumpLevel::Minor => (self.major, self.minor + 1, 0),
            BumpLevel::Patch if is_pre_release => (self.major, self.minor, self.patch),
            BumpLevel::Patch => (self.major, self.minor, self.patch + 1),
        };
        Self {
            major,
            minor,
            patch,
            pre_release: String::new(),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre_release.is_empty() {
            write!(formatter, "-{}", self.pre_release)?;
        }
        Ok(())
    }
}

impl ManifestDocument {
    /// Read and parse the manifest at `path`.
    fn load(path: &Path) -> Result<Self> {
        let original = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
        let document = original
            .parse::<DocumentMut>()
            .with_context(|| format!("Failed to parse {}", path.display()))?;
        Ok(Self { original, document })
    }

    /// The manifest text when an edit changed it.
    fn changed_text(&self) -> Option<String> {
        let text = self.document.to_string();
        (text != self.original).then_some(text)
    }
}

impl BumpLevel {
    /// Lowercase name of the version part.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Major => "major",
            Self::Minor => "minor",
            Self::Patch => "patch",
        }
    }
}

/// Bump every version of the workspace described by `metadata` and update the path dependency requirements on them.
///
/// Returns the manifests that changed.
///
/// # Errors
///
/// Returns an error if a manifest cannot be read, parsed, or written, a version does not parse,
/// a member inherits the version from a workspace that sets none, or there is no version to bump.
pub(super) fn bump_workspace(metadata: &CargoMetadata, level: BumpLevel) -> Result<Vec<PathBuf>> {
    let root_manifest = Path::new(&metadata.workspace_root).join("Cargo.toml");
    let mut documents: BTreeMap<PathBuf, ManifestDocument> = BTreeMap::new();
    for path in std::iter::once(root_manifest.clone()).chain(
        metadata
            .packages
            .iter()
            .map(|package| PathBuf::from(&package.manifest_path)),
    ) {
        if let std::collections::btree_map::Entry::Vacant(entry) = documents.entry(path) {
            let document = ManifestDocument::load(entry.key())?;
            entry.insert(document);
        }
    }

    let workspace_version = match documents
        .get_mut(&root_manifest)
        .and_then(|root| workspace_version_item(&mut root.document))
    {
        Some(item) => Some(bump_version_item(item, level)?),
        None => None,
    };

    let mut bumped: BTreeMap<String, String> = BTreeMap::new();
    for package in &metadata.packages {
        let Some(manifest) = documents.get_mut(Path::new(&package.manifest_path)) else {
            continue;
        };
        let Some(item) = package_version_item(&mut manifest.document) else {
            continue;
        };
        if item.is_str() {
            bumped.insert(package.name.clone(), bump_version_item(item, level)?);
        } else if inherits_workspace_version(item) {
            let Some(workspace_version) = &workspace_version else {
                bail!(
                    "Package '{}' inherits the workspace version, but the workspace sets no version",
                    package.name
                );
            };
            bumped.insert(package.name.clone(), workspace_version.clone());
        }
    }
    if workspace_version.is_none() && bumped.is_empty() {
        bail!("The workspace has no package or workspace version to bump");
    }

    let mut changed = Vec::new();
    for (path, manifest) in &mut documents {
        update_dependency_requirements(&mut manifest.document, &bumped);
        if let Some(text) = manifest.changed_text() {
            cli_tools_common::write_atomically(path, text)
                .with_context(|| format!("Failed to write {}", path.display()))?;
            changed.push(path.clone());
        }
    }
    Ok(changed)
}

/// The `workspace.package.version` value of the root manifest.
fn workspace_version_item(document: &mut DocumentMut) -> Option<&mut Item> {
    document
        .get_mut("workspace")?
        .as_table_like_mut()?
        .get_mut("package")?
        .as_table_like_mut()?
        .get_mut("version")
}

/// The `package.version` value of a member manifest.
fn package_version_item(document: &mut DocumentMut) -> Option<&mut Item> {
    document.get_mut("package")?.as_table_like_mut()?.get_mut("version")
}

/// Whether a `package.version` value is `{ workspace = true }`.
fn inherits_workspace_version(item: &Item) -> bool {
    item.as_table_like()
        .and_then(|table| table.get("workspace"))
        .and_then(Item::as_bool)
        .unwrap_or(false)
}

/// Bump the version string in `item` and return the new version.
fn bump_version_item(item: &mut Item, level: BumpLevel) -> Result<String> {
    let Some(current) = item.as_str() else {
        bail!("Expected a version string, found: {item}");
    };
    let next = Version::parse(current)?.bump(level).to_string();
    replace_string(item, &next);
    Ok(next)
}

/// Update the path dependency requirements on bumped packages in every dependency table of the manifest.
fn update_dependency_requirements(document: &mut DocumentMut, bumped: &BTreeMap<String, String>) {
    if bumped.is_empty() {
        return;
    }
    let table = document.as_table_mut();
    update_dependency_tables(table, bumped);
    if let Some(targets) = table.get_mut("target").and_then(Item::as_table_like_mut) {
        for (_, target) in targets.iter_mut() {
            if let Some(target) = target.as_table_like_mut() {
                update_dependency_tables(target, bumped);
            }
        }
    }
    if let Some(dependencies) = table
        .get_mut("workspace")
        .and_then(Item::as_table_like_mut)
        .and_then(|workspace| workspace.get_mut("dependencies"))
        .and_then(Item::as_table_like_mut)
    {
        update_dependency_table(dependencies, bumped);
    }
}

/// Update the dependency tables directly below `parent`.
fn update_dependency_tables(parent: &mut dyn TableLike, bumped: &BTreeMap<String, String>) {
    for name in DEPENDENCY_TABLES {
        if let Some(dependencies) = parent.get_mut(name).and_then(Item::as_table_like_mut) {
            update_dependency_table(dependencies, bumped);
        }
    }
}

/// Set the `version` requirement of each path dependency on a bumped package to its new version.
///
/// A dependency without `path` comes from a registry and keeps its requirement,
/// and one without `version` has no requirement to update.
fn update_dependency_table(dependencies: &mut dyn TableLike, bumped: &BTreeMap<String, String>) {
    for (key, item) in dependencies.iter_mut() {
        let Some(dependency) = item.as_table_like_mut() else {
            continue;
        };
        if !dependency.contains_key("path") {
            continue;
        }
        let package = dependency
            .get("package")
            .and_then(Item::as_str)
            .unwrap_or_else(|| key.get());
        let Some(new_version) = bumped.get(package) else {
            continue;
        };
        if let Some(requirement) = dependency.get_mut("version")
            && let Some(current) = requirement.as_str()
        {
            let updated = updated_requirement(current, new_version);
            replace_string(requirement, &updated);
        }
    }
}

/// The requirement `current` pointing at `new_version`, keeping a single comparison operator such as `=` or `~`.
///
/// Pure wildcards such as `*` stay unchanged, and wildcard segments such as `1.*` keep their wildcards.
/// The new version keeps the precision of the requirement, so `0.3` becomes `0.4` rather than `0.4.0`,
/// unless the new version is a pre-release, which needs every part.
/// A requirement with several comparisons becomes the plain new version.
fn updated_requirement(current: &str, new_version: &str) -> String {
    let current = current.trim();
    if current.contains(',') {
        return new_version.to_owned();
    }
    let Some(version_start) = current.find(|character: char| character.is_ascii_digit()) else {
        return current.to_owned();
    };
    let operator = current.get(..version_start).unwrap_or_default().trim();
    let req_parts: Vec<&str> = current.get(version_start..).unwrap_or_default().split('.').collect();
    let is_wildcard = |part: &str| part == "*" || part.eq_ignore_ascii_case("x");
    let version = if new_version.contains('-') {
        new_version.to_owned()
    } else if req_parts.iter().copied().any(is_wildcard) {
        let new_parts: Vec<&str> = new_version.split('.').collect();
        req_parts
            .iter()
            .take(3)
            .enumerate()
            .map(|(index, &part)| {
                if is_wildcard(part) {
                    part
                } else {
                    new_parts.get(index).copied().unwrap_or(part)
                }
            })
            .collect::<Vec<_>>()
            .join(".")
    } else {
        new_version
            .split('.')
            .take(req_parts.len().clamp(1, 3))
            .collect::<Vec<_>>()
            .join(".")
    };
    format!("{operator}{version}")
}

/// Replace the string value of `item`, keeping the whitespace and comments around it.
fn replace_string(item: &mut Item, text: &str) {
    if let Some(value) = item.as_value_mut() {
        let decor = value.decor().clone();
        *value = Value::from(text);
        *value.decor_mut() = decor;
    }
}

#[cfg(test)]
mod test_version {
    use super::*;

    fn bumped(version: &str, level: BumpLevel) -> String {
        Version::parse(version).unwrap().bump(level).to_string()
    }

    #[test]
    fn bumps_each_part_and_resets_the_lower_parts() {
        assert_eq!(bumped("1.2.3", BumpLevel::Patch), "1.2.4");
        assert_eq!(bumped("1.2.3", BumpLevel::Minor), "1.3.0");
        assert_eq!(bumped("1.2.3", BumpLevel::Major), "2.0.0");
        assert_eq!(bumped("0.9.9", BumpLevel::Minor), "0.10.0");
    }

    #[test]
    fn drops_build_metadata() {
        assert_eq!(bumped("1.2.3+build.5", BumpLevel::Patch), "1.2.4");
    }

    #[test]
    fn releases_a_pre_release_of_the_bumped_version() {
        assert_eq!(bumped("1.2.3-rc.1", BumpLevel::Patch), "1.2.3");
        assert_eq!(bumped("1.2.0-beta.1", BumpLevel::Minor), "1.2.0");
        assert_eq!(bumped("2.0.0-alpha", BumpLevel::Major), "2.0.0");
    }

    #[test]
    fn bumps_past_a_pre_release_of_a_lower_part() {
        assert_eq!(bumped("1.2.3-rc.1", BumpLevel::Minor), "1.3.0");
        assert_eq!(bumped("1.2.0-rc.1", BumpLevel::Major), "2.0.0");
    }

    #[test]
    fn keeps_the_pre_release_when_displayed() {
        assert_eq!(Version::parse("1.0.0-rc.1").unwrap().to_string(), "1.0.0-rc.1");
    }

    #[test]
    fn rejects_malformed_versions() {
        assert!(Version::parse("1.2").is_err());
        assert!(Version::parse("1.2.3.4").is_err());
        assert!(Version::parse("1.x.3").is_err());
        assert!(Version::parse("").is_err());
    }
}

#[cfg(test)]
mod test_updated_requirement {
    use super::*;

    #[test]
    fn keeps_a_single_operator() {
        assert_eq!(updated_requirement("1.2.3", "1.2.4"), "1.2.4");
        assert_eq!(updated_requirement("=1.2.3", "1.2.4"), "=1.2.4");
        assert_eq!(updated_requirement("^0.1.0", "0.2.0"), "^0.2.0");
        assert_eq!(updated_requirement("~ 1.2.0", "1.3.0"), "~1.3.0");
    }

    #[test]
    fn keeps_the_precision_of_the_requirement() {
        assert_eq!(updated_requirement("0.3", "0.4.0"), "0.4");
        assert_eq!(updated_requirement("^1", "2.0.0"), "^2");
        assert_eq!(updated_requirement("~1.2", "1.3.0"), "~1.3");
    }

    #[test]
    fn writes_every_part_of_a_pre_release() {
        assert_eq!(updated_requirement("0.3", "0.4.0-rc.1"), "0.4.0-rc.1");
    }

    #[test]
    fn replaces_several_comparisons() {
        assert_eq!(updated_requirement(">=1.0, <2.0", "2.0.0"), "2.0.0");
    }

    #[test]
    fn preserves_pure_and_segment_wildcards() {
        assert_eq!(updated_requirement("*", "1.2.4"), "*");
        assert_eq!(updated_requirement(" * ", "2.0.0"), "*");
        assert_eq!(updated_requirement("1.*", "2.3.4"), "2.*");
        assert_eq!(updated_requirement("1.2.*", "1.3.0"), "1.3.*");
        assert_eq!(updated_requirement("=1.*", "2.0.0"), "=2.*");
        assert_eq!(updated_requirement("1.x", "2.3.4"), "2.x");
    }
}

#[cfg(test)]
mod test_bump_workspace {
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::preset::cargo_metadata::{CargoPackage, CargoTarget};

    const ROOT_MANIFEST: &str = r#"[workspace]
members = ["crates/*"]

[workspace.package]
# Shared by every crate
version = "1.2.3"  # bumped by xtask
edition = "2024"

[workspace.dependencies]
core = { path = "crates/core", version = "1.2.3" }
serde = "1.0"
"#;

    const CORE_MANIFEST: &str = r#"[package]
name = "core"
version.workspace = true
edition.workspace = true
"#;

    const APP_MANIFEST: &str = r#"[package]
name = "app"
version = "0.4.0"

[dependencies]
core = { workspace = true }
helpers = { path = "../helper", package = "helper", version = "=0.1.0" }

[build-dependencies]
core = "1.0"

[target.'cfg(unix)'.dev-dependencies]
helper = { path = "../helper", version = "0.1" }
"#;

    const HELPER_MANIFEST: &str = r#"[package]
name = "helper"
version = "0.1.0"

[dependencies.app]
path = "../app"
"#;

    fn package(tree: &TempTree, name: &str, manifest: &str) -> CargoPackage {
        CargoPackage {
            name: name.to_owned(),
            version: String::new(),
            manifest_path: tree
                .file_with(&format!("crates/{name}/Cargo.toml"), manifest)
                .display()
                .to_string(),
            targets: vec![CargoTarget { doctest: false }],
        }
    }

    fn workspace(tree: &TempTree) -> CargoMetadata {
        tree.file_with("Cargo.toml", ROOT_MANIFEST);
        CargoMetadata {
            packages: vec![
                package(tree, "core", CORE_MANIFEST),
                package(tree, "app", APP_MANIFEST),
                package(tree, "helper", HELPER_MANIFEST),
            ],
            workspace_root: tree.path().display().to_string(),
        }
    }

    #[test]
    fn bumps_versions_and_path_requirements_keeping_the_formatting() {
        let tree = TempTree::new();
        let metadata = workspace(&tree);

        let changed = bump_workspace(&metadata, BumpLevel::Patch).unwrap();

        assert_eq!(
            tree.read("Cargo.toml"),
            ROOT_MANIFEST
                .replace(r#"version = "1.2.3"  #"#, r#"version = "1.2.4"  #"#)
                .replace(r#"version = "1.2.3" }"#, r#"version = "1.2.4" }"#)
        );
        assert_eq!(tree.read("crates/core/Cargo.toml"), CORE_MANIFEST);
        assert_eq!(
            tree.read("crates/app/Cargo.toml"),
            APP_MANIFEST
                .replace(r#"version = "0.4.0""#, r#"version = "0.4.1""#)
                .replace(r#"version = "=0.1.0""#, r#"version = "=0.1.1""#)
        );
        assert_eq!(
            tree.read("crates/helper/Cargo.toml"),
            HELPER_MANIFEST.replace(r#"version = "0.1.0""#, r#"version = "0.1.1""#)
        );
        let mut expected = vec![
            tree.join("Cargo.toml"),
            tree.join("crates/app/Cargo.toml"),
            tree.join("crates/helper/Cargo.toml"),
        ];
        expected.sort();
        assert_eq!(changed, expected);
    }

    #[test]
    fn bumps_a_single_package() {
        let tree = TempTree::new();
        let manifest = "[package]\nname = \"solo\"\nversion = \"0.9.1\"\n";
        let metadata = CargoMetadata {
            packages: vec![CargoPackage {
                name: "solo".to_owned(),
                version: "0.9.1".to_owned(),
                manifest_path: tree.file_with("Cargo.toml", manifest).display().to_string(),
                targets: Vec::new(),
            }],
            workspace_root: tree.path().display().to_string(),
        };

        bump_workspace(&metadata, BumpLevel::Minor).unwrap();

        assert_eq!(tree.read("Cargo.toml"), manifest.replace("0.9.1", "0.10.0"));
    }

    #[test]
    fn fails_when_a_member_inherits_a_missing_workspace_version() {
        let tree = TempTree::new();
        tree.file_with("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
        let metadata = CargoMetadata {
            packages: vec![package(&tree, "core", CORE_MANIFEST)],
            workspace_root: tree.path().display().to_string(),
        };

        let error = bump_workspace(&metadata, BumpLevel::Patch).unwrap_err();
        assert!(error.to_string().contains("inherits the workspace version"), "{error}");
        assert_eq!(tree.read("crates/core/Cargo.toml"), CORE_MANIFEST);
    }

    #[test]
    fn fails_without_any_version() {
        let tree = TempTree::new();
        let manifest = "[package]\nname = \"unversioned\"\n";
        let metadata = CargoMetadata {
            packages: vec![CargoPackage {
                name: "unversioned".to_owned(),
                version: "0.0.0".to_owned(),
                manifest_path: tree.file_with("Cargo.toml", manifest).display().to_string(),
                targets: Vec::new(),
            }],
            workspace_root: tree.path().display().to_string(),
        };

        assert!(bump_workspace(&metadata, BumpLevel::Patch).is_err());
        assert_eq!(tree.read("Cargo.toml"), manifest);
    }

    #[test]
    fn bump_workspace_leaves_pure_wildcard_intact_and_updates_wildcard_segments() {
        let tree = TempTree::new();
        let root_manifest = concat!(
            "[workspace]\nmembers = [\"crates/*\"]\n\n",
            "[workspace.package]\nversion = \"1.2.3\"\n\n",
            "[workspace.dependencies]\n",
            "any_core = { path = \"crates/core\", package = \"core\", version = \"*\" }\n",
            "major_core = { path = \"crates/core\", package = \"core\", version = \"1.*\" }\n",
        );
        tree.file_with("Cargo.toml", root_manifest);
        let metadata = CargoMetadata {
            packages: vec![package(&tree, "core", CORE_MANIFEST)],
            workspace_root: tree.path().display().to_string(),
        };

        bump_workspace(&metadata, BumpLevel::Major).unwrap();

        let updated = tree.read("Cargo.toml");
        assert!(updated.contains("version = \"2.0.0\""), "{updated}");
        assert!(
            updated.contains("any_core = { path = \"crates/core\", package = \"core\", version = \"*\" }"),
            "{updated}"
        );
        assert!(
            updated.contains("major_core = { path = \"crates/core\", package = \"core\", version = \"2.*\" }"),
            "{updated}"
        );
    }
}
