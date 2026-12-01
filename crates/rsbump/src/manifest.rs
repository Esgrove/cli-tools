//! Rust version parsing and the `rust-version` edit in `Cargo.toml`.
//!
//! Reads the local toolchain version from `rustc --version`,
//! and rewrites the `rust-version` field of a manifest with `toml_edit`,
//! so the rest of the file keeps its formatting and comments.

use std::fmt;
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use toml_edit::{DocumentMut, Item, Value};

/// One explicit `rust-version` that was raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionChange {
    /// Location of the field in the manifest.
    pub location: FieldLocation,
    /// Version before the change.
    pub old: String,
    /// Version after the change.
    pub new: String,
}

/// The local `rustc` version and the stable release it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalToolchain {
    /// Stable release to bump projects to.
    pub target: RustVersion,
    /// The full `rustc --version` output when the toolchain is a nightly or beta,
    /// whose own version is not released yet.
    pub prerelease: Option<String>,
}

/// A Rust version with major, minor, and patch numbers.
///
/// Missing components count as zero when comparing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RustVersion {
    /// Major version.
    pub major: u64,
    /// Minor version.
    pub minor: u64,
    /// Patch version.
    pub patch: u64,
}

/// Result of updating the explicit `rust-version` fields of one manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestUpdate {
    /// At least one field was changed, with the new manifest content.
    Updated {
        /// The fields that changed.
        changes: Vec<VersionChange>,
        /// Full manifest content after the changes.
        content: String,
    },
    /// The field already matches the target, or is newer than it.
    Current(String),
    /// The manifest has no `rust-version` of its own.
    NoField,
}

/// Location of the `rust-version` field inside a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldLocation {
    /// `[workspace.package]`
    WorkspacePackage,
    /// `[package]`
    Package,
}

impl RustVersion {
    /// Create a version from its components.
    #[must_use]
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self { major, minor, patch }
    }

    /// Read the version of the local `rustc` and return the stable release it targets.
    ///
    /// # Errors
    /// Returns an error if a required compiler is unavailable or its output cannot be parsed.
    pub fn from_local_toolchain() -> Result<LocalToolchain> {
        let active = command_stdout("rustc", &["--version"])?;
        Self::resolve_toolchain(&active, || {
            command_stdout("rustup", &["run", "stable", "rustc", "--version"])
                .context("Could not query the installed stable toolchain")
        })
    }

    /// Parse the output of a stable `rustc --version`, returning `None` for prereleases.
    #[must_use]
    pub fn from_rustc_output(output: &str) -> Option<Self> {
        Self::parse(rustc_version_token(output)?)
    }

    /// Parse a version with one to three numeric components, such as "1", "1.94", or "1.94.0".
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().map_or(Some(0), |part| part.parse().ok())?;
        let patch = parts.next().map_or(Some(0), |part| part.parse().ok())?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self::new(major, minor, patch))
    }

    /// Format with the same number of components as `template`,
    /// so "1.94" becomes "1.100" and "1.94.0" becomes "1.100.0".
    #[must_use]
    pub fn format_like(&self, template: &str) -> String {
        if template.trim().split('.').count() >= 3 {
            self.to_string()
        } else {
            self.major_minor()
        }
    }

    /// The version as "major.minor".
    #[must_use]
    pub fn major_minor(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }

    /// Use the active compiler directly unless it is a prerelease.
    fn resolve_toolchain(active: &str, stable: impl FnOnce() -> Result<String>) -> Result<LocalToolchain> {
        if let Some(target) = Self::from_rustc_output(active) {
            return Ok(LocalToolchain {
                target,
                prerelease: None,
            });
        }
        let is_prerelease = rustc_version_token(active)
            .and_then(|version| version.split_once('-'))
            .is_some_and(|(numeric, suffix)| Self::parse(numeric).is_some() && !suffix.is_empty());
        if !is_prerelease {
            anyhow::bail!("Unexpected rustc --version output: {}", active.trim());
        }
        let stable = stable()?;
        let target = Self::from_rustc_output(&stable)
            .ok_or_else(|| anyhow!("Expected a stable rustc version, got: {}", stable.trim()))?;
        Ok(LocalToolchain {
            target,
            prerelease: Some(active.trim().to_string()),
        })
    }
}

impl fmt::Display for RustVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Set the `rust-version` field in the manifest content to the target version.
///
/// Updates both `[workspace.package]` and `[package]` when they set explicit versions.
/// A field inherited with `rust-version.workspace = true` counts as missing,
/// since the workspace root owns the value.
/// A field that is already newer than the target is left alone.
///
/// # Errors
/// Returns an error if the manifest is not valid TOML.
pub fn update_rust_version(content: &str, target: RustVersion) -> Result<ManifestUpdate> {
    let mut document: DocumentMut = content.parse().context("Failed to parse Cargo.toml")?;
    let mut changes = Vec::new();
    let mut current = None;
    for location in [FieldLocation::WorkspacePackage, FieldLocation::Package] {
        let Some(value) = field_mut(&mut document, location).and_then(Item::as_value_mut) else {
            continue;
        };
        let Some(old) = value.as_str().map(ToString::to_string) else {
            continue;
        };
        let new = target.format_like(&old);
        if new == old || RustVersion::parse(&old).is_some_and(|version| version >= target) {
            current.get_or_insert(old);
            continue;
        }
        let decor = value.decor().clone();
        *value = Value::from(new.as_str());
        *value.decor_mut() = decor;
        changes.push(VersionChange { location, old, new });
    }

    if changes.is_empty() {
        return Ok(current.map_or(ManifestUpdate::NoField, ManifestUpdate::Current));
    }
    Ok(ManifestUpdate::Updated {
        changes,
        content: document.to_string(),
    })
}

/// Check if the manifest content defines a workspace.
#[must_use]
pub fn has_workspace_table(content: &str) -> bool {
    content
        .parse::<DocumentMut>()
        .is_ok_and(|document| document.contains_key("workspace"))
}

/// Read the version token from a `rustc --version` response.
fn rustc_version_token(output: &str) -> Option<&str> {
    let mut fields = output.split_whitespace();
    (fields.next()? == "rustc").then_some(())?;
    fields.next()
}

/// Run a compiler version query and preserve any error diagnostic.
fn command_stdout(program: &str, args: &[&str]) -> Result<String> {
    let label = format!("{program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("Failed to run {label}"))?;
    if !output.status.success() {
        anyhow::bail!("{label} failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    String::from_utf8(output.stdout).with_context(|| format!("Invalid UTF-8 from {label}"))
}

/// Mutable access to the `rust-version` field at the given location.
fn field_mut(document: &mut DocumentMut, location: FieldLocation) -> Option<&mut Item> {
    match location {
        FieldLocation::WorkspacePackage => document
            .get_mut("workspace")?
            .get_mut("package")?
            .get_mut("rust-version"),
        FieldLocation::Package => document.get_mut("package")?.get_mut("rust-version"),
    }
}

#[cfg(test)]
mod test_rust_version {
    use super::*;

    #[test]
    fn parses_rustc_output() {
        let version = RustVersion::from_rustc_output("rustc 1.100.0 (0ef1bc386 2026-11-09)\n");
        assert_eq!(version, Some(RustVersion::new(1, 100, 0)));
    }

    #[test]
    fn a_nightly_or_beta_toolchain_targets_the_installed_stable_release() {
        for active in ["rustc 1.102.0-nightly", "rustc 1.101.0-beta.3"] {
            let toolchain = RustVersion::resolve_toolchain(active, || Ok("rustc 1.100.2".to_string())).unwrap();
            assert_eq!(toolchain.target, RustVersion::new(1, 100, 2));
            assert_eq!(toolchain.prerelease.as_deref(), Some(active));
        }
    }

    #[test]
    fn prerelease_requires_an_available_stable_compiler() {
        let active = "rustc 1.102.0-nightly";
        assert!(RustVersion::resolve_toolchain(active, || Err(anyhow!("stable not installed"))).is_err());
        assert!(RustVersion::resolve_toolchain(active, || Ok("rustc 1.101.0-beta.1".to_string())).is_err());
    }

    #[test]
    fn an_active_stable_compiler_needs_no_rustup() {
        let toolchain = RustVersion::resolve_toolchain("rustc 1.100.2", || panic!("unneeded stable query")).unwrap();
        assert_eq!(toolchain.target, RustVersion::new(1, 100, 2));
        assert_eq!(toolchain.prerelease, None);
    }

    #[test]
    fn prerelease_output_never_guesses_a_stable_version() {
        assert_eq!(
            RustVersion::from_rustc_output("rustc 1.102.0-nightly (abcdef123 2026-11-20)"),
            None
        );
        assert_eq!(
            RustVersion::from_rustc_output("rustc 1.101.0-beta.2 (abcdef123 2026-11-20)"),
            None
        );
    }

    #[test]
    fn parses_partial_versions() {
        assert_eq!(RustVersion::parse("1"), Some(RustVersion::new(1, 0, 0)));
        assert_eq!(RustVersion::parse("1.94"), Some(RustVersion::new(1, 94, 0)));
        assert_eq!(RustVersion::parse("1.94.2"), Some(RustVersion::new(1, 94, 2)));
    }

    #[test]
    fn rejects_invalid_versions() {
        assert_eq!(RustVersion::parse("latest"), None);
        assert_eq!(RustVersion::parse("1.2.3.4"), None);
        assert_eq!(RustVersion::parse("1.x"), None);
    }

    #[test]
    fn compares_numerically() {
        assert!(RustVersion::new(1, 100, 0) > RustVersion::new(1, 99, 5));
    }

    #[test]
    fn formats_like_template() {
        let version = RustVersion::new(1, 100, 0);
        assert_eq!(version.format_like("1.94"), "1.100");
        assert_eq!(version.format_like("1.94.0"), "1.100.0");
        assert_eq!(version.format_like("1"), "1.100");
    }
}

#[cfg(test)]
mod test_update_rust_version {
    use super::*;

    const TARGET: RustVersion = RustVersion::new(1, 100, 0);

    #[test]
    fn updates_package_field() {
        let content = "[package]\nname = \"demo\"\nedition = \"2024\"\nrust-version = \"1.94\"\n";
        let update = update_rust_version(content, TARGET).expect("valid manifest");
        assert_eq!(
            update,
            ManifestUpdate::Updated {
                changes: vec![VersionChange {
                    location: FieldLocation::Package,
                    old: "1.94".to_string(),
                    new: "1.100".to_string(),
                }],
                content: "[package]\nname = \"demo\"\nedition = \"2024\"\nrust-version = \"1.100\"\n".to_string(),
            }
        );
    }

    #[test]
    fn updates_workspace_package_field() {
        let content = "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nrust-version = \"1.98\"\n";
        let ManifestUpdate::Updated { content, .. } = update_rust_version(content, TARGET).expect("valid manifest")
        else {
            unreachable!("expected an update");
        };
        assert!(content.contains("[workspace.package]\nrust-version = \"1.100\"\n"));
    }

    #[test]
    fn bumps_both_explicit_root_versions_without_changing_formatting() {
        let original = "[workspace.package]\nrust-version = \"1.93.0\" # default\n\n[package]\nrust-version  =  \"1.94\" # root override\n";
        let ManifestUpdate::Updated { content, .. } = update_rust_version(original, TARGET).unwrap() else {
            panic!("expected an update");
        };
        assert_eq!(
            content,
            "[workspace.package]\nrust-version = \"1.100.0\" # default\n\n[package]\nrust-version  =  \"1.100\" # root override\n"
        );
    }

    #[test]
    fn a_current_workspace_default_does_not_hide_an_older_root_version() {
        let original = "[workspace.package]\nrust-version = \"1.101\"\n\n[package]\nrust-version = \"1.94\"\n";
        let ManifestUpdate::Updated { content, .. } = update_rust_version(original, TARGET).unwrap() else {
            panic!("expected an update");
        };
        assert!(content.contains("[workspace.package]\nrust-version = \"1.101\""));
        assert!(content.contains("[package]\nrust-version = \"1.100\""));
    }

    #[test]
    fn keeps_three_components() {
        let content = "[package]\nname = \"demo\"\nrust-version = \"1.93.0\"\n";
        let ManifestUpdate::Updated { changes, .. } = update_rust_version(content, TARGET).expect("valid manifest")
        else {
            unreachable!("expected an update");
        };
        assert_eq!(changes[0].new, "1.100.0");
    }

    #[test]
    fn does_not_downgrade() {
        let content = "[package]\nname = \"demo\"\nrust-version = \"1.101\"\n";
        let update = update_rust_version(content, TARGET).expect("valid manifest");
        assert_eq!(update, ManifestUpdate::Current("1.101".to_string()));
    }

    #[test]
    fn reports_current_version() {
        let content = "[package]\nname = \"demo\"\nrust-version = \"1.100\"\n";
        let update = update_rust_version(content, TARGET).expect("valid manifest");
        assert_eq!(update, ManifestUpdate::Current("1.100".to_string()));
    }

    #[test]
    fn reports_missing_field() {
        let content = "[package]\nname = \"demo\"\nedition = \"2024\"\n";
        let update = update_rust_version(content, TARGET).expect("valid manifest");
        assert_eq!(update, ManifestUpdate::NoField);
    }

    #[test]
    fn inherited_field_counts_as_missing() {
        let content = "[package]\nname = \"demo\"\nrust-version.workspace = true\n";
        let update = update_rust_version(content, TARGET).expect("valid manifest");
        assert_eq!(update, ManifestUpdate::NoField);
    }

    #[test]
    fn preserves_comments_and_formatting() {
        let content = "# Top comment\n[package]\nname    = \"demo\"\nrust-version = \"1.90\" # minimum\n\n[dependencies]\nanyhow = \"1\"\n";
        let ManifestUpdate::Updated { content, .. } = update_rust_version(content, TARGET).expect("valid manifest")
        else {
            unreachable!("expected an update");
        };
        assert_eq!(
            content,
            "# Top comment\n[package]\nname    = \"demo\"\nrust-version = \"1.100\" # minimum\n\n[dependencies]\nanyhow = \"1\"\n"
        );
    }

    #[test]
    fn invalid_toml_is_an_error() {
        assert!(update_rust_version("[package\n", TARGET).is_err());
    }
}

#[cfg(test)]
mod test_has_workspace_table {
    use super::*;

    #[test]
    fn detects_workspace() {
        assert!(has_workspace_table("[workspace]\n"));
        assert!(has_workspace_table(
            "[package]\nname = \"fuzz\"\n\n[workspace]\nmembers = []\n"
        ));
        assert!(has_workspace_table("[workspace.package]\nedition = \"2024\"\n"));
    }

    #[test]
    fn package_is_not_workspace() {
        assert!(!has_workspace_table("[package]\nname = \"demo\"\n"));
        assert!(!has_workspace_table("not toml ["));
    }
}

#[cfg(test)]
mod test_manifest_mutation_gaps {
    use super::*;

    #[test]
    fn resolve_toolchain_rejects_empty_prerelease_suffix_and_command_stdout_runs_rustc() {
        let err = RustVersion::resolve_toolchain("rustc 1.94.0- (abcdef 2026-01-01)", || {
            Ok("rustc 1.94.0 (abcdef 2026-01-01)".to_string())
        })
        .unwrap_err();
        assert!(err.to_string().contains("Unexpected rustc"), "{err}");

        let output = command_stdout("rustc", &["--version"]).unwrap();
        assert!(output.starts_with("rustc "), "{output:?}");
        assert!(command_stdout("rustc", &["--definitely-not-a-valid-flag"]).is_err());
    }
}
