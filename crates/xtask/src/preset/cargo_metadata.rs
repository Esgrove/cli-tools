//! The parts of `cargo metadata --no-deps` output the Rust preset uses.
//!
//! The metadata lists the workspace members with their names, versions, manifests, and targets,
//! which tell whether the workspace has doc tests, which version it has, and which manifests a bump edits.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::process::{CommandSpec, run_capture};

/// The parts of `cargo metadata --no-deps` output the builtins use.
#[derive(Debug, Deserialize)]
pub(super) struct CargoMetadata {
    /// Workspace member packages.
    pub(super) packages: Vec<CargoPackage>,
    /// Directory of the workspace root manifest.
    pub(super) workspace_root: String,
}

/// One workspace member package.
#[derive(Debug, Deserialize)]
pub(super) struct CargoPackage {
    /// Package name.
    pub(super) name: String,
    /// Package version.
    pub(super) version: String,
    /// Path to the package manifest.
    pub(super) manifest_path: String,
    /// Build targets of the package.
    pub(super) targets: Vec<CargoTarget>,
}

/// One build target of a package.
#[derive(Debug, Deserialize)]
pub(super) struct CargoTarget {
    /// Whether `cargo test --doc` runs the documentation tests of this target.
    #[serde(default)]
    pub(super) doctest: bool,
}

impl CargoMetadata {
    /// Read the metadata of the workspace in `root`.
    pub(super) fn load(root: &Path) -> Result<Self> {
        let spec = CommandSpec::new("cargo", root).args(["metadata", "--no-deps", "--format-version", "1"]);
        let output = run_capture(&spec)?;
        if !output.success {
            bail!("cargo metadata failed: {}", output.stderr.trim());
        }
        serde_json::from_str(&output.stdout).context("Failed to parse the cargo metadata output")
    }

    /// Whether any workspace target has documentation tests.
    pub(super) fn has_doc_tests(&self) -> bool {
        self.packages
            .iter()
            .flat_map(|package| &package.targets)
            .any(|target| target.doctest)
    }

    /// Version of the root package, or the version every member shares in a virtual workspace.
    ///
    /// Returns `None` for a virtual workspace whose members have different versions.
    pub(super) fn version(&self) -> Option<String> {
        let root_manifest = Path::new(&self.workspace_root).join("Cargo.toml");
        if let Some(root_package) = self
            .packages
            .iter()
            .find(|package| Path::new(&package.manifest_path) == root_manifest)
        {
            return Some(root_package.version.clone());
        }
        let first = self.packages.first()?;
        self.packages
            .iter()
            .all(|package| package.version == first.version)
            .then(|| first.version.clone())
    }
}

#[cfg(test)]
mod test_cargo_metadata {
    use super::*;

    fn metadata(root_version: Option<&str>, member_versions: &[&str], doctest: bool) -> CargoMetadata {
        let mut packages: Vec<CargoPackage> = member_versions
            .iter()
            .enumerate()
            .map(|(index, version)| CargoPackage {
                name: format!("member{index}"),
                version: (*version).to_owned(),
                manifest_path: format!("/work/crates/member{index}/Cargo.toml"),
                targets: vec![CargoTarget { doctest }],
            })
            .collect();
        if let Some(version) = root_version {
            packages.push(CargoPackage {
                name: "root".to_owned(),
                version: version.to_owned(),
                manifest_path: "/work/Cargo.toml".to_owned(),
                targets: vec![CargoTarget { doctest: false }],
            });
        }
        CargoMetadata {
            packages,
            workspace_root: "/work".to_owned(),
        }
    }

    #[test]
    fn root_package_version_wins() {
        assert_eq!(
            metadata(Some("2.0.0"), &["1.0.0", "1.1.0"], false).version().as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn virtual_workspace_uses_the_shared_member_version() {
        assert_eq!(
            metadata(None, &["1.0.0", "1.0.0"], false).version().as_deref(),
            Some("1.0.0")
        );
        assert_eq!(metadata(None, &["1.0.0", "1.1.0"], false).version(), None);
        assert_eq!(metadata(None, &[], false).version(), None);
    }

    #[test]
    fn detects_doc_tests() {
        assert!(metadata(None, &["1.0.0"], true).has_doc_tests());
        assert!(!metadata(Some("1.0.0"), &["1.0.0"], false).has_doc_tests());
    }

    #[test]
    fn parses_cargo_metadata_json() {
        let json = r#"{
            "packages": [{
                "name": "sample",
                "version": "0.3.1",
                "manifest_path": "/work/Cargo.toml",
                "targets": [{"kind": ["bin"], "name": "sample", "doctest": false}]
            }],
            "workspace_root": "/work",
            "version": 1
        }"#;
        let parsed: CargoMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.version().as_deref(), Some("0.3.1"));
        assert!(!parsed.has_doc_tests());
    }
}
