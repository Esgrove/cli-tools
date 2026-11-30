//! Exercises release binary installation with small Cargo workspaces.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Result, ensure};

/// Create two binary targets. The second can be disabled without removing its manifest entry.
fn write_workspace(workspace: &Path, disable_second: bool) -> Result<()> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for script in ["build.sh", "common.sh"] {
        fs::copy(repository.join(script), workspace.join(script))?;
    }
    let package = workspace.join("crates/sample");
    fs::create_dir_all(&package)?;
    fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/sample\"]\n",
    )?;
    let mut manifest = String::from(
        "[package]\nname = \"sample\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         [features]\nsecond = []\n\
         [[bin]]\nname = \"first\"\npath = \"first.rs\"\n\
         [[bin]]\nname = \"second\"\npath = \"second.rs\"\n",
    );
    if disable_second {
        manifest.push_str("required-features = [\"second\"]\n");
    }
    fs::write(package.join("Cargo.toml"), manifest)?;
    for name in ["first", "second"] {
        fs::write(
            package.join(format!("{name}.rs")),
            format!("fn main() {{ println!(\"built {name}\"); }}\n"),
        )?;
    }
    Ok(())
}

/// Run the real build script against an isolated fixture without network access.
fn build(workspace: &Path, target: &str) -> std::io::Result<Output> {
    Command::new("bash")
        .arg(workspace.join("build.sh"))
        .current_dir(workspace)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_BUILD_TARGET")
        .output()
}

/// Whether the build script's optional local test prerequisites are available.
fn has_build_tools() -> bool {
    let available = ["bash", "jq"].into_iter().all(cli_tools_common::command_exists);
    if !available {
        eprintln!("Skipping build script regression: bash and jq are required");
    }
    available
}

#[test]
fn redirected_build_installs_new_binaries_instead_of_stale_defaults() -> Result<()> {
    if !has_build_tools() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = directory.path();
    write_workspace(workspace, false)?;
    let stale = workspace.join("target/release");
    fs::create_dir_all(&stale)?;
    for name in ["first", "second"] {
        fs::write(stale.join(name), b"stale artifact")?;
    }

    let result = build(workspace, "redirected target")?;
    ensure!(result.status.success(), "redirected build failed: {result:?}");
    for (name, version) in [("first", b"built first\n".as_slice()), ("second", b"built second\n")] {
        let installed = Command::new(workspace.join(name)).arg("--version").output()?;
        ensure!(
            installed.status.success() && installed.stdout == version,
            "unexpected installed version for {name}: {installed:?}"
        );
        ensure!(fs::read(stale.join(name))? == b"stale artifact", "stale {name} changed");
    }
    Ok(())
}

#[test]
fn missing_replacement_leaves_every_existing_binary_untouched() -> Result<()> {
    if !has_build_tools() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = directory.path();
    write_workspace(workspace, true)?;
    let existing_binaries = [("first", b"existing first".as_slice()), ("second", b"existing second")];
    for (name, contents) in existing_binaries {
        fs::write(workspace.join(name), contents)?;
    }

    let result = build(workspace, "target")?;
    ensure!(
        !result.status.success(),
        "build succeeded without a replacement: {result:?}"
    );
    for (name, contents) in existing_binaries {
        let installed = fs::read(workspace.join(name));
        ensure!(
            installed.is_ok_and(|bytes| bytes == contents),
            "{name} changed: {result:?}"
        );
    }
    ensure!(
        String::from_utf8_lossy(&result.stdout).contains("Expected exactly one Cargo replacement for second"),
        "build failed for an unexpected reason: {result:?}"
    );
    Ok(())
}

/// Copy `common.sh` and `copy-binaries.sh` into a temporary two-binary workspace.
fn write_copy_workspace(workspace: &Path) -> Result<()> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for script in ["copy-binaries.sh", "common.sh"] {
        fs::copy(repository.join(script), workspace.join(script))?;
    }
    let package = workspace.join("crates/sample");
    fs::create_dir_all(&package)?;
    fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/sample\"]\n",
    )?;
    fs::write(
        package.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"first\"\npath = \"first.rs\"\n\
         [[bin]]\nname = \"second\"\npath = \"second.rs\"\n",
    )?;
    Ok(())
}

/// Write an executable shell script fixture with `0755` permissions.
fn write_executable(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn copy_binaries_installs_redirected_artifacts_with_spaces_ignoring_stale_defaults() -> Result<()> {
    if !has_build_tools() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = directory.path();
    write_copy_workspace(workspace)?;

    let stale = workspace.join("target/release");
    for name in ["first", "second"] {
        write_executable(&stale.join(name), "#!/bin/sh\necho stale\n")?;
    }

    let redirected = workspace.join("redirected target/release");
    let first_artifact = redirected.join("first");
    let second_artifact = redirected.join("second");
    write_executable(&first_artifact, "#!/bin/sh\necho fresh first\n")?;
    write_executable(&second_artifact, "#!/bin/sh\necho fresh second\n")?;

    let fake_bin = workspace.join("fake-bin");
    write_executable(
        &fake_bin.join("cargo"),
        &format!(
            "#!/bin/sh\nprintf '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"first\",\"kind\":[\"bin\"]}},\"executable\":\"{}\"}}\\n'\n\
             printf '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"second\",\"kind\":[\"bin\"]}},\"executable\":\"{}\"}}\\n'\n",
            first_artifact.display(),
            second_artifact.display(),
        ),
    )?;

    let install_root = workspace.join("install-root");
    let xtask_log_dir = workspace.join("xtask-run");
    fs::create_dir_all(&xtask_log_dir)?;
    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());

    let build_step = Command::new("bash")
        .args([workspace.join("copy-binaries.sh").to_str().unwrap(), "--build-only"])
        .current_dir(workspace)
        .env("PATH", &path_env)
        .env("CARGO_INSTALL_ROOT", &install_root)
        .env("XTASK_LOG_DIR", &xtask_log_dir)
        .env_remove("CARGO_TARGET_DIR")
        .output()?;
    ensure!(build_step.status.success(), "build step failed: {build_step:?}");

    let copy_step = Command::new("bash")
        .arg(workspace.join("copy-binaries.sh"))
        .current_dir(workspace)
        .env("PATH", &path_env)
        .env("CARGO_INSTALL_ROOT", &install_root)
        .env("XTASK_LOG_DIR", &xtask_log_dir)
        .env_remove("CARGO_TARGET_DIR")
        .output()?;
    ensure!(copy_step.status.success(), "copy step failed: {copy_step:?}");

    for (name, expected) in [("first", "fresh first\n"), ("second", "fresh second\n")] {
        let installed = Command::new(install_root.join("bin").join(name)).output()?;
        ensure!(
            installed.status.success() && String::from_utf8_lossy(&installed.stdout) == expected,
            "expected fresh redirected artifact for {name}, got: {installed:?}"
        );
    }
    Ok(())
}

#[test]
fn copy_binaries_leaves_existing_install_untouched_when_one_artifact_is_missing() -> Result<()> {
    if !has_build_tools() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = directory.path();
    write_copy_workspace(workspace)?;

    let redirected = workspace.join("redirected target/release");
    let first_artifact = redirected.join("first");
    write_executable(&first_artifact, "#!/bin/sh\necho fresh first\n")?;

    let install_root = workspace.join("install-root");
    let bin_dir = install_root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    fs::write(bin_dir.join("first"), b"existing first")?;
    fs::write(bin_dir.join("second"), b"existing second")?;

    let fake_bin = workspace.join("fake-bin");
    write_executable(
        &fake_bin.join("cargo"),
        &format!(
            "#!/bin/sh\nprintf '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"first\",\"kind\":[\"bin\"]}},\"executable\":\"{}\"}}\\n'\n",
            first_artifact.display(),
        ),
    )?;
    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());

    let output = Command::new("bash")
        .arg(workspace.join("copy-binaries.sh"))
        .current_dir(workspace)
        .env("PATH", &path_env)
        .env("CARGO_INSTALL_ROOT", &install_root)
        .env_remove("CARGO_TARGET_DIR")
        .output()?;
    ensure!(!output.status.success(), "missing artifact should fail: {output:?}");
    ensure!(
        String::from_utf8_lossy(&output.stdout).contains("Expected exactly one Cargo replacement for second"),
        "expected missing Cargo replacement error, got: {output:?}"
    );
    ensure!(fs::read(bin_dir.join("first"))? == b"existing first");
    ensure!(fs::read(bin_dir.join("second"))? == b"existing second");
    Ok(())
}

#[test]
fn copy_binaries_converts_windows_artifact_paths_via_cygpath() -> Result<()> {
    if !has_build_tools() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = directory.path();
    write_copy_workspace(workspace)?;

    let redirected = workspace.join("redirected target/release");
    let first_artifact = redirected.join("first.exe");
    write_executable(&first_artifact, "#!/bin/sh\necho win first\n")?;

    let manifest = workspace.join("artifacts.jsonl");
    fs::write(
        &manifest,
        "{\"name\":\"first\",\"executable\":\"C:\\\\redirected target\\\\first.exe\"}\n",
    )?;

    let fake_bin = workspace.join("fake-bin");
    write_executable(
        &fake_bin.join("cygpath"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"-u\" ] && [ \"$2\" = \"--\" ] && [ \"$3\" = 'C:\\redirected target\\first.exe' ] && printf '%s\\n' '{}'\n",
            first_artifact.display(),
        ),
    )?;
    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());

    let output = Command::new("bash")
        .args([
            "-c",
            "source \"$1/common.sh\"; BASH_PLATFORM=windows; resolve_binary_artifact \"$2\" first.exe; printf '%s' \"$RESOLVED_BINARY_ARTIFACT\"",
            "bash",
            workspace.to_str().unwrap(),
            manifest.to_str().unwrap(),
        ])
        .current_dir(workspace)
        .env("PATH", &path_env)
        .output()?;
    ensure!(output.status.success(), "windows path conversion failed: {output:?}");
    ensure!(
        String::from_utf8_lossy(&output.stdout) == first_artifact.to_string_lossy(),
        "unexpected resolved path: {output:?}"
    );
    Ok(())
}
