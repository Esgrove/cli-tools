//! The update pipeline for one Rust project, and running it for many projects in parallel.
//!
//! Bumps `rust-version` and the `rust` Docker images,
//! then runs the optional cargo and git steps in order.
//! Each step is recorded as a [`ReportEntry`] in the project's [`Report`],
//! so projects processed in parallel do not interleave and callers decide how to show them.
//! A [`BumpObserver`] also hears when each step starts and every line its command prints,
//! so callers can show live progress for long running commands.

use std::fs;
use std::io::{BufRead, BufReader, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rayon::prelude::*;

use cli_tools_common::{command_exists, count_label, get_relative_path_or_filename, path_to_slash_string};

use crate::discovery::{canonical_or_self, find_dockerfiles, find_member_manifests, find_nested_projects};
use crate::dockerfile::update_dockerfile;
use crate::manifest::{
    FieldLocation, ManifestUpdate, RustVersion, VersionChange, has_workspace_table, update_rust_version,
};
use crate::registry::{DigestResolver, ImageResolver};

/// Options that control which steps run.
#[derive(Debug, Clone, Copy, Default)]
#[expect(clippy::struct_excessive_bools, reason = "each step is switched on independently")]
pub struct Options {
    /// Run `cargo upgrade` and `cargo update`.
    pub update: bool,
    /// Run `cargo clean`.
    pub clean: bool,
    /// Run clippy fixes and tests.
    pub check: bool,
    /// Commit the changes.
    pub commit: bool,
    /// Process projects with uncommitted changes.
    pub force: bool,
    /// Only record what would change, without changing anything.
    pub dry_run: bool,
}

/// Shared state for processing all projects.
pub struct RunContext<'a> {
    /// Rust version to bump to.
    pub target: RustVersion,
    /// Step options.
    pub options: Options,
    /// Docker Hub image tag and digest lookup.
    pub resolver: &'a dyn ImageResolver,
    /// Every discovered project root, used to keep nested projects apart.
    pub roots: &'a [PathBuf],
    /// Serializes git commits, since projects can share a repository.
    pub commit_lock: &'a Mutex<()>,
    /// Hears the progress of each project.
    pub observer: &'a dyn BumpObserver,
}

/// Git state of a project, read before any project is changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitState {
    /// The project is inside a git work tree.
    pub is_repository: bool,
    /// The project has uncommitted changes.
    pub is_dirty: bool,
}

/// Everything that happened to one project.
#[derive(Debug, Clone)]
pub struct Report {
    /// Project root directory.
    pub root: PathBuf,
    /// Final state.
    pub outcome: Outcome,
    /// The manifest has no `rust-version` field of its own.
    pub missing_rust_version: bool,
    /// The changes were committed.
    pub committed: bool,
    /// The steps in the order they happened.
    pub entries: Vec<ReportEntry>,
}

/// Receives the progress of each project and its report as soon as the project is done.
///
/// Projects are processed in parallel, so the methods can be called from several threads at once.
/// Every method does nothing by default, and `()` reports nothing.
pub trait BumpObserver: Sync {
    /// Processing a project started.
    fn on_project_started(&self, _root: &Path) {}

    /// A step of a project started, such as a command or a Docker Hub lookup.
    fn on_step_started(&self, _root: &Path, _label: &str) {}

    /// The command of the current step printed a line on stdout or stderr.
    fn on_step_output(&self, _root: &Path, _line: &str) {}

    /// One project finished.
    fn on_project_finished(&self, _report: &Report) {}
}

/// Files and directory boundaries for a project update.
struct ProjectScope {
    /// Root manifest before any edits.
    original: String,
    /// Member manifests owned by this project.
    members: Vec<PathBuf>,
    /// External member directories or manifests outside the project root.
    external_targets: Vec<PathBuf>,
    /// Other projects nested under this root or its external members.
    nested: Vec<PathBuf>,
}

/// Git repository layout for a project root and its external workspace members.
struct GitScopeLayout {
    /// Canonical Git work tree top-level for the project root, if inside a repository.
    toplevel: Option<PathBuf>,
    /// Whether an external member belongs to a different Git repository or sits outside the root repository.
    cross_repository: bool,
    /// Pathspecs rooted at the project directory covering the root and same-repository external members.
    pathspecs: Vec<String>,
}

/// Output of one external command.
struct CommandResult {
    /// The command exited successfully.
    success: bool,
    /// Standard output, used alone for machine readable responses.
    stdout: String,
    /// Standard error, used for diagnostics.
    stderr: String,
}

/// Final state of one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The Rust version was bumped in at least one file.
    Updated,
    /// Every file already matched the target version.
    Unchanged,
    /// The git repository has uncommitted changes.
    SkippedDirty,
    /// A step failed, with a short description of which one.
    Failed(String),
}

/// One thing that happened while processing a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportEntry {
    /// The project was skipped because its git repository has uncommitted changes.
    SkippedDirty,
    /// `rust-version` was raised in a manifest.
    RustVersionBumped {
        /// Manifest path relative to the project root.
        manifest: String,
        /// Manifest table containing the field.
        location: FieldLocation,
        /// Version before the bump.
        old: String,
        /// Version after the bump.
        new: String,
    },
    /// The project manifest already has the target `rust-version` or a newer one.
    RustVersionCurrent(String),
    /// Neither the project manifest nor any workspace member sets `rust-version`.
    NoRustVersion,
    /// A file would change like this in a dry run.
    Diff {
        /// File path relative to the project root.
        path: String,
        /// Current contents.
        original: String,
        /// Contents after the change.
        updated: String,
    },
    /// A Dockerfile has something that needs attention.
    DockerfileWarning {
        /// Dockerfile path relative to the project root.
        path: String,
        /// What needs attention.
        warning: String,
    },
    /// A `rust` image in a Dockerfile was pinned to the target version.
    ImagePinned {
        /// Dockerfile path relative to the project root.
        path: String,
        /// Image reference before the change.
        old: String,
        /// Image reference after the change.
        new: String,
    },
    /// A command succeeded.
    StepSucceeded {
        /// The command line.
        label: String,
        /// Combined stdout and stderr.
        output: String,
        /// The output is the point of the step, as for a dry run dependency upgrade or a commit.
        output_is_result: bool,
        /// How long the command ran.
        duration: Duration,
    },
    /// A command ran and failed.
    StepFailed {
        /// The command line.
        label: String,
        /// Combined stdout and stderr.
        output: String,
        /// How long the command ran.
        duration: Duration,
    },
    /// A step could not be done.
    Failed(String),
    /// A step that a dry run does not run.
    WouldRun(String),
    /// Nothing is committed because the project is not in a git repository.
    NotARepository,
    /// Nothing is committed because the repository had uncommitted changes before the update.
    NotCommittingDirty,
    /// The update changed nothing, so there is nothing to commit.
    NothingToCommit,
}

/// Whether the Rust version changed in a project and with what precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RustUpdate {
    Unchanged,
    MajorMinor,
    Full,
}

/// What bumping one workspace member manifest did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberUpdate {
    /// The member's own rust-version was raised.
    Updated(RustUpdate),
    /// The member's own rust-version is already at least the target.
    Current,
    /// The member has no rust-version of its own, for example because it inherits the workspace value.
    NoField,
}

impl GitState {
    /// Read the git state of a project.
    ///
    /// Nested project roots are excluded, so their changes do not count for this one.
    /// Workspace members outside the project root are included when `Cargo.toml` defines a workspace.
    ///
    /// # Errors
    /// Returns an error if Git cannot determine whether the project is in a clean work tree.
    pub fn read(root: &Path, roots: &[PathBuf]) -> Result<Self> {
        let manifest_path = root.join("Cargo.toml");
        if let Ok(content) = fs::read_to_string(&manifest_path)
            && has_workspace_table(&content)
        {
            let scope = ProjectScope::new(root, roots)?;
            return read_git_state_for_scope(root, &scope).map(|(git, _)| git);
        }
        let layout = resolve_git_layout(root, &[], roots)?;
        let Some(_) = layout.toplevel else {
            return Ok(Self::default());
        };
        Ok(Self {
            is_repository: true,
            is_dirty: has_changes_for_pathspecs(root, &layout.pathspecs, "--untracked-files=normal")?,
        })
    }
}

impl Report {
    /// Create an empty report for a project.
    const fn new(root: PathBuf) -> Self {
        Self {
            root,
            outcome: Outcome::Unchanged,
            missing_rust_version: false,
            committed: false,
            entries: Vec::new(),
        }
    }

    /// Return whether the project failed.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self.outcome, Outcome::Failed(_))
    }

    /// Record an entry.
    fn push(&mut self, entry: ReportEntry) {
        self.entries.push(entry);
    }

    /// Mark the project failed with a message.
    fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.push(ReportEntry::Failed(message.clone()));
        self.outcome = Outcome::Failed(message);
    }

    /// Run a command as a step labelled with its command line, recording its result.
    ///
    /// Returns whether the step succeeded.
    fn run_step(&mut self, observer: &dyn BumpObserver, program: &str, args: &[&str], output_is_result: bool) -> bool {
        let label = format!("{program} {}", args.join(" "));
        self.run_labelled_step(observer, label, program, args, output_is_result)
    }

    /// Run a command as a step with the given label, recording its result.
    ///
    /// The observer hears when the step starts and every line the command prints.
    /// Returns whether the step succeeded.
    fn run_labelled_step(
        &mut self,
        observer: &dyn BumpObserver,
        label: String,
        program: &str,
        args: &[&str],
        output_is_result: bool,
    ) -> bool {
        let root = self.root.clone();
        observer.on_step_started(&root, &label);
        let start = Instant::now();
        let result = run_command_streaming(&root, program, args, &|line| observer.on_step_output(&root, line));
        let duration = start.elapsed();
        match result {
            Ok(result) if result.success => {
                self.push(ReportEntry::StepSucceeded {
                    label,
                    output: result.combined_output(),
                    output_is_result,
                    duration,
                });
                true
            }
            Ok(result) => {
                self.outcome = Outcome::Failed(format!("{label} failed"));
                self.push(ReportEntry::StepFailed {
                    label,
                    output: result.combined_output(),
                    duration,
                });
                false
            }
            Err(error) => {
                self.fail(format!("{error:#}"));
                false
            }
        }
    }
}

impl ProjectScope {
    /// Read the manifest and resolve the membership and nested project boundaries before making edits.
    fn new(root: &Path, roots: &[PathBuf]) -> Result<Self> {
        let canonical_root = canonical_or_self(root);
        let path = root.join("Cargo.toml");
        let original = fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
        let members = if has_workspace_table(&original) {
            find_member_manifests(&canonical_root)?
        } else {
            Vec::new()
        };
        let external_targets = collect_external_targets(&canonical_root, &members);
        let mut nested = find_nested_projects(&canonical_root, &members);
        for target in &external_targets {
            if target.is_dir() {
                nested.extend(find_nested_projects(target, &members));
            }
        }
        nested.extend(roots.iter().map(|other| canonical_or_self(other)).filter(|other| {
            (other.as_path() != canonical_root && other.starts_with(&canonical_root))
                || external_targets
                    .iter()
                    .any(|target| target.is_dir() && other != target && other.starts_with(target))
        }));
        nested.sort_unstable();
        nested.dedup();
        Ok(Self {
            original,
            members,
            external_targets,
            nested,
        })
    }
}

impl CommandResult {
    /// Combine both streams for display, never for parsing.
    fn combined_output(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

impl RustUpdate {
    /// Return whether any Rust version field or image changed.
    const fn is_changed(self) -> bool {
        !matches!(self, Self::Unchanged)
    }

    /// Format the target version at the precision used by the changes.
    fn format_version(self, target: RustVersion) -> String {
        match self {
            Self::Full => target.to_string(),
            Self::Unchanged | Self::MajorMinor => target.major_minor(),
        }
    }
}

impl BumpObserver for () {}

/// Check that the external tools the options need are installed.
///
/// # Errors
/// Returns an error naming the missing tool and how to install it.
pub fn check_tools(options: Options) -> Result<()> {
    if options.update && !command_exists("cargo-upgrade") {
        anyhow::bail!("cargo upgrade not found, install it with: cargo install --locked cargo-edit");
    }
    Ok(())
}

/// Process every project root in parallel and return the reports in the order of `roots`.
///
/// Git states are read for every project before any project changes,
/// so one project's update cannot make a project in the same repository look dirty.
/// The observer gets each report as soon as its project is done.
///
/// # Errors
/// Returns an error if a needed tool is missing,
/// or the thread pool or the Docker Hub client cannot be created.
pub fn bump_projects(
    roots: &[PathBuf],
    target: RustVersion,
    options: Options,
    jobs: usize,
    observer: &impl BumpObserver,
) -> Result<Vec<Report>> {
    check_tools(options)?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs)
        .build()
        .context("Failed to build thread pool")?;

    let projects: Vec<Result<(ProjectScope, GitState, GitScopeLayout)>> = pool.install(|| {
        roots
            .par_iter()
            .map(|root| {
                let scope = ProjectScope::new(root, roots)?;
                let (git, layout) = read_git_state_for_scope(root, &scope)?;
                Ok((scope, git, layout))
            })
            .collect()
    });

    let resolver = DigestResolver::new()?;
    let commit_lock = Mutex::new(());
    let context = RunContext {
        target,
        options,
        resolver: &resolver,
        roots,
        commit_lock: &commit_lock,
        observer,
    };

    Ok(pool.install(|| {
        roots
            .par_iter()
            .zip(projects.par_iter())
            .map(|(root, project)| {
                observer.on_project_started(root);
                let report = match project {
                    Ok((scope, git, layout)) => process_scope(root, *git, &context, scope, layout),
                    Err(error) => {
                        let mut report = Report::new(root.clone());
                        report.fail(format!("{error:#}"));
                        report
                    }
                };
                observer.on_project_finished(&report);
                report
            })
            .collect()
    }))
}

/// Return an error naming how many projects failed, if any did.
///
/// # Errors
/// Returns an error when at least one report failed.
pub fn ensure_none_failed(reports: &[Report]) -> Result<()> {
    let failed = reports.iter().filter(|report| report.is_failed()).count();
    if failed > 0 {
        anyhow::bail!("{} failed", count_label(failed, "project", "projects"));
    }
    Ok(())
}

/// Run every step for one project.
#[must_use]
pub fn process_project(root: &Path, git: GitState, context: &RunContext) -> Report {
    let scope = match ProjectScope::new(root, context.roots) {
        Ok(scope) => scope,
        Err(error) => {
            let mut report = Report::new(root.to_path_buf());
            report.fail(format!("{error:#}"));
            return report;
        }
    };
    let layout = match resolve_git_layout(root, &scope.external_targets, &scope.nested) {
        Ok(layout) => layout,
        Err(error) => {
            let mut report = Report::new(root.to_path_buf());
            report.fail(format!("{error:#}"));
            return report;
        }
    };
    process_scope(root, git, context, &scope, &layout)
}

/// Run the update within the known Cargo project boundaries.
fn process_scope(
    root: &Path,
    git: GitState,
    context: &RunContext,
    scope: &ProjectScope,
    layout: &GitScopeLayout,
) -> Report {
    let options = context.options;
    let mut report = Report::new(root.to_path_buf());

    if git.is_dirty && !options.force {
        report.push(ReportEntry::SkippedDirty);
        report.outcome = Outcome::SkippedDirty;
        return report;
    }

    if options.commit && !options.dry_run && !git.is_dirty && layout.cross_repository {
        report.fail("Refusing to update or commit workspace spanning multiple Git repositories");
        return report;
    }

    let mut rust_update = match bump_manifest(&mut report, context, scope) {
        Ok(update) => update,
        Err(error) => {
            report.fail(format!("{error:#}"));
            return report;
        }
    };
    let had_dockerfile_warning = match bump_dockerfiles(&mut report, context, &scope.nested) {
        Ok((update, had_warning)) => {
            rust_update = rust_update.max(update);
            had_warning
        }
        Err(error) => {
            report.fail(format!("{error:#}"));
            return report;
        }
    };
    if rust_update.is_changed() {
        report.outcome = Outcome::Updated;
    }

    if !run_cargo_steps(&mut report, options, context.observer) {
        return report;
    }

    if !rust_update.is_changed()
        && !options.dry_run
        && (options.update || options.check)
        && git.is_repository
        && !git.is_dirty
        && has_changes_for_pathspecs(root, &layout.pathspecs, "--untracked-files=no").unwrap_or(false)
    {
        report.outcome = Outcome::Updated;
    }

    if options.commit && !options.dry_run {
        if had_dockerfile_warning {
            report.fail("Refusing to commit because Dockerfile image pinning failed");
            return report;
        }
        commit_changes(&mut report, git, rust_update, context, &layout.pathspecs);
    }
    report
}

/// Bump `rust-version` in the project manifest.
///
/// Returns whether the manifest changed and with what version precision.
fn bump_manifest(report: &mut Report, context: &RunContext, scope: &ProjectScope) -> Result<RustUpdate> {
    let path = report.root.join("Cargo.toml");
    let mut members_update = RustUpdate::Unchanged;
    let mut member_has_field = false;
    for member in &scope.members {
        match bump_member_manifest(report, context, member)? {
            MemberUpdate::Updated(update) => {
                members_update = members_update.max(update);
                member_has_field = true;
            }
            MemberUpdate::Current => member_has_field = true,
            MemberUpdate::NoField => {}
        }
    }
    let root_update = bump_root_manifest(report, context, &path, &scope.original, member_has_field)?;
    Ok(root_update.max(members_update))
}

/// Bump `rust-version` in the project root manifest.
///
/// A missing field is only reported when no member sets one either.
fn bump_root_manifest(
    report: &mut Report,
    context: &RunContext,
    path: &Path,
    original: &str,
    member_has_field: bool,
) -> Result<RustUpdate> {
    match update_rust_version(original, context.target)? {
        ManifestUpdate::Updated {
            changes,
            content: updated,
        } => {
            let rust_update = manifest_rust_update(&changes);
            for change in changes {
                report.push(ReportEntry::RustVersionBumped {
                    manifest: "Cargo.toml".to_string(),
                    location: change.location,
                    old: change.old,
                    new: change.new,
                });
            }
            write_or_record_diff(report, context.options, path, "Cargo.toml", original, updated)?;
            Ok(rust_update)
        }
        ManifestUpdate::Current(version) => {
            report.push(ReportEntry::RustVersionCurrent(version));
            Ok(RustUpdate::Unchanged)
        }
        ManifestUpdate::NoField => {
            if !member_has_field {
                report.missing_rust_version = true;
                report.push(ReportEntry::NoRustVersion);
            }
            Ok(RustUpdate::Unchanged)
        }
    }
}

/// Bump `rust-version` in one workspace member manifest that sets its own value.
fn bump_member_manifest(report: &mut Report, context: &RunContext, path: &Path) -> Result<MemberUpdate> {
    let original = fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let canonical_root = canonical_or_self(&report.root);
    let relative = path
        .strip_prefix(&report.root)
        .or_else(|_| path.strip_prefix(&canonical_root))
        .unwrap_or(path)
        .display()
        .to_string();
    match update_rust_version(&original, context.target)? {
        ManifestUpdate::Updated {
            changes,
            content: updated,
        } => {
            let rust_update = manifest_rust_update(&changes);
            for change in changes {
                report.push(ReportEntry::RustVersionBumped {
                    manifest: relative.clone(),
                    location: change.location,
                    old: change.old,
                    new: change.new,
                });
            }
            write_or_record_diff(report, context.options, path, &relative, &original, updated)?;
            Ok(MemberUpdate::Updated(rust_update))
        }
        ManifestUpdate::Current(_) => Ok(MemberUpdate::Current),
        ManifestUpdate::NoField => Ok(MemberUpdate::NoField),
    }
}

/// Determine the version precision used by manifest changes.
fn manifest_rust_update(changes: &[VersionChange]) -> RustUpdate {
    if changes.is_empty() {
        RustUpdate::Unchanged
    } else if changes.iter().any(|change| change.new.matches('.').count() >= 2) {
        RustUpdate::Full
    } else {
        RustUpdate::MajorMinor
    }
}

/// Pin the `rust` images in the project Dockerfiles.
///
/// Returns whether any Dockerfile changed, with what version precision, and whether any image lookup warned.
fn bump_dockerfiles(report: &mut Report, context: &RunContext, nested_roots: &[PathBuf]) -> Result<(RustUpdate, bool)> {
    let root = report.root.clone();
    let resolve = |tag: &str| context.resolver.resolve(tag);
    let mut rust_update = RustUpdate::Unchanged;
    let mut had_warning = false;
    let dockerfiles = find_dockerfiles(&root, nested_roots);
    if !dockerfiles.is_empty() {
        context.observer.on_step_started(&root, "Pinning rust Docker images");
    }
    for path in dockerfiles {
        let original = fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
        let update = update_dockerfile(&original, context.target, &resolve);
        let display = get_relative_path_or_filename(&path, &root);
        for warning in &update.warnings {
            had_warning = true;
            report.push(ReportEntry::DockerfileWarning {
                path: display.clone(),
                warning: warning.clone(),
            });
        }
        if !update.is_changed() {
            continue;
        }
        let file_update = if update.used_full_version() {
            RustUpdate::Full
        } else {
            RustUpdate::MajorMinor
        };
        rust_update = rust_update.max(file_update);
        for change in &update.changes {
            report.push(ReportEntry::ImagePinned {
                path: display.clone(),
                old: change.old.clone(),
                new: change.new.clone(),
            });
        }
        write_or_record_diff(report, context.options, &path, &display, &original, update.content)?;
    }
    Ok((rust_update, had_warning))
}

/// Write the updated contents, or record them as a diff in a dry run.
fn write_or_record_diff(
    report: &mut Report,
    options: Options,
    path: &Path,
    display: &str,
    original: &str,
    updated: String,
) -> Result<()> {
    if options.dry_run {
        report.push(ReportEntry::Diff {
            path: display.to_string(),
            original: original.to_string(),
            updated,
        });
    } else {
        cli_tools_common::write_atomically(path, updated)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

/// Run the optional cargo steps in order, stopping at the first failure.
///
/// In a dry run, the update step only reports what would change, and the other steps are listed.
/// Returns whether all steps succeeded.
fn run_cargo_steps(report: &mut Report, options: Options, observer: &dyn BumpObserver) -> bool {
    if options.update {
        let (upgrade_args, update_args): (&[&str], &[&str]) = if options.dry_run {
            (
                &["upgrade", "--incompatible", "allow", "--dry-run"],
                &["update", "--dry-run"],
            )
        } else {
            (&["upgrade", "--incompatible", "allow"], &["update"])
        };
        if !report.run_step(observer, "cargo", upgrade_args, options.dry_run)
            || !report.run_step(observer, "cargo", update_args, options.dry_run)
        {
            return false;
        }
    }

    if options.dry_run {
        if options.clean {
            report.push(ReportEntry::WouldRun("cargo clean".to_string()));
        }
        if options.check {
            report.push(ReportEntry::WouldRun("cargo clippy --fix and cargo test".to_string()));
        }
        return true;
    }

    if options.clean && !report.run_step(observer, "cargo", &["clean"], false) {
        return false;
    }
    if options.check {
        let clippy_args = [
            "clippy",
            "--fix",
            "--allow-dirty",
            "--allow-staged",
            "--workspace",
            "--all-targets",
        ];
        if !report.run_step(observer, "cargo", &clippy_args, false)
            || !report.run_step(observer, "cargo", &["test", "--workspace"], false)
        {
            return false;
        }
    }
    true
}

/// Commit the project changes when there are any.
fn commit_changes(
    report: &mut Report,
    git: GitState,
    rust_update: RustUpdate,
    context: &RunContext,
    commit_pathspecs: &[String],
) {
    if !git.is_repository {
        report.push(ReportEntry::NotARepository);
        return;
    }
    if git.is_dirty {
        report.push(ReportEntry::NotCommittingDirty);
        return;
    }

    context.observer.on_step_started(&report.root, "Waiting to commit");
    let Ok(_guard) = context.commit_lock.lock() else {
        report.fail("Commit lock poisoned");
        return;
    };
    let root = report.root.clone();
    match has_changes_for_pathspecs(&root, commit_pathspecs, "--untracked-files=no") {
        Ok(false) => {
            report.push(ReportEntry::NothingToCommit);
            return;
        }
        Ok(true) => {}
        Err(error) => {
            report.fail(format!("{error:#}"));
            return;
        }
    }

    let message = commit_message(context.target, rust_update, context.options.update);
    let mut commit_args = vec!["commit", "--only", "--message", message.as_str(), "--"];
    commit_args.extend(commit_pathspecs.iter().map(String::as_str));

    let label = format!("git commit \"{message}\"");
    if report.run_labelled_step(context.observer, label, "git", &commit_args, true) {
        report.committed = true;
    }
}

/// Commit message describing what changed.
fn commit_message(target: RustVersion, rust_update: RustUpdate, updated_dependencies: bool) -> String {
    let version = rust_update.format_version(target);
    match (rust_update.is_changed(), updated_dependencies) {
        (true, true) => format!("rust: update to {version} and dependencies"),
        (true, false) => format!("rust: update to {version}"),
        (false, true) => "rust: update dependencies".to_string(),
        (false, false) => "rust: apply clippy fixes".to_string(),
    }
}

/// Collect canonical external member directories or manifests outside `canonical_root`.
fn collect_external_targets(canonical_root: &Path, members: &[PathBuf]) -> Vec<PathBuf> {
    let mut targets: Vec<PathBuf> = members
        .iter()
        .map(|member| canonical_or_self(member))
        .filter(|member| !member.starts_with(canonical_root))
        .map(|member| match member.parent() {
            Some(directory) if !canonical_root.starts_with(directory) => directory.to_path_buf(),
            _ => member,
        })
        .collect();
    targets.sort_unstable();
    targets.dedup();
    let mut minimal = Vec::with_capacity(targets.len());
    for target in targets {
        if !minimal
            .iter()
            .any(|existing: &PathBuf| existing.is_dir() && target.starts_with(existing))
        {
            minimal.push(target);
        }
    }
    minimal
}

/// Resolve the Git work tree root for `directory`, or `None` when not inside a Git repository.
fn git_toplevel(directory: &Path) -> Result<Option<PathBuf>> {
    let probe = run_command(directory, "git", &["rev-parse", "--show-toplevel"])?;
    if !probe.success
        && probe.stderr.lines().any(|line| {
            line.starts_with("fatal: not a git repository (or any of the parent directories)")
                || line.starts_with("fatal: not a git repository (or any parent up to mount point")
        })
    {
        return Ok(None);
    }
    if !probe.success || probe.stdout.trim().is_empty() {
        anyhow::bail!(
            "Could not determine Git work tree status: {}",
            probe.combined_output().trim()
        );
    }
    Ok(Some(canonical_or_self(Path::new(probe.stdout.trim()))))
}

/// Resolve the Git repository layout and pathspecs covering `root` and its external workspace members.
fn resolve_git_layout(root: &Path, external_targets: &[PathBuf], nested: &[PathBuf]) -> Result<GitScopeLayout> {
    let toplevel = git_toplevel(root)?;
    let mut specs = pathspecs(root, nested);
    let mut cross_repository = false;

    for target in external_targets {
        let probe_dir = if target.is_dir() {
            target.as_path()
        } else {
            target.parent().unwrap_or(target.as_path())
        };
        let target_toplevel = git_toplevel(probe_dir)?;
        if target_toplevel != toplevel {
            cross_repository = true;
            continue;
        }
        if let Some(ref repo_root) = toplevel
            && let Ok(relative) = target.strip_prefix(repo_root)
        {
            specs.push(format!(":(top){}", path_to_slash_string(relative)));
            if target.is_dir() {
                for nested_root in nested {
                    let canonical_nested = canonical_or_self(nested_root);
                    if canonical_nested != *target
                        && canonical_nested.starts_with(target)
                        && let Ok(nested_relative) = canonical_nested.strip_prefix(repo_root)
                    {
                        specs.push(format!(":(top,exclude){}", path_to_slash_string(nested_relative)));
                    }
                }
            }
        }
    }

    Ok(GitScopeLayout {
        toplevel,
        cross_repository,
        pathspecs: specs,
    })
}

/// Read the combined Git state for a project root and its external workspace members.
fn read_git_state_for_scope(root: &Path, scope: &ProjectScope) -> Result<(GitState, GitScopeLayout)> {
    let layout = resolve_git_layout(root, &scope.external_targets, &scope.nested)?;
    if layout.toplevel.is_none() && !layout.cross_repository {
        return Ok((GitState::default(), layout));
    }

    let mut is_dirty =
        layout.toplevel.is_some() && has_changes_for_pathspecs(root, &layout.pathspecs, "--untracked-files=normal")?;

    if !is_dirty && layout.cross_repository {
        for target in &scope.external_targets {
            let probe_dir = if target.is_dir() {
                target.as_path()
            } else {
                target.parent().unwrap_or(target.as_path())
            };
            let Some(member_top) = git_toplevel(probe_dir)? else {
                continue;
            };
            if Some(&member_top) == layout.toplevel.as_ref() {
                continue;
            }
            let member_specs = if target.is_dir() {
                pathspecs(target, &scope.nested)
            } else if let Ok(relative) = target.strip_prefix(&member_top) {
                vec![format!(":(top){}", path_to_slash_string(relative))]
            } else {
                vec![".".to_string()]
            };
            if has_changes_for_pathspecs(probe_dir, &member_specs, "--untracked-files=normal")? {
                is_dirty = true;
                break;
            }
        }
    }

    Ok((
        GitState {
            is_repository: layout.toplevel.is_some(),
            is_dirty,
        },
        layout,
    ))
}

/// Check for changes reported by Git for the given pathspecs.
fn has_changes_for_pathspecs(directory: &Path, specs: &[String], untracked_mode: &str) -> Result<bool> {
    let mut args = vec!["status", "--porcelain", untracked_mode, "--"];
    args.extend(specs.iter().map(String::as_str));
    let result = run_command(directory, "git", &args)?;
    if !result.success {
        anyhow::bail!("git status failed: {}", result.combined_output().trim());
    }
    Ok(!result.stdout.is_empty())
}

/// Git pathspecs covering the project directory without the nested project roots.
fn pathspecs(root: &Path, roots: &[PathBuf]) -> Vec<String> {
    let canonical_root = canonical_or_self(root);
    let mut specs = vec![".".to_string()];
    specs.extend(
        roots
            .iter()
            .map(|other| canonical_or_self(other))
            .filter(|other| other.as_path() != canonical_root)
            .filter_map(|other| {
                other
                    .strip_prefix(&canonical_root)
                    .ok()
                    .map(|relative| format!(":(exclude){}", path_to_slash_string(relative)))
            }),
    );
    specs
}

/// Run a command in the given directory, capturing stdout and stderr separately.
fn run_command(directory: &Path, program: &str, args: &[&str]) -> Result<CommandResult> {
    let output = build_command(directory, program, args)
        .output()
        .with_context(|| format!("Failed to run {program} {}", args.join(" ")))?;
    Ok(CommandResult {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Run a command in the given directory, capturing stdout and stderr separately
/// and passing each line to `on_line` as soon as the command prints it.
fn run_command_streaming(
    directory: &Path,
    program: &str,
    args: &[&str],
    on_line: &(dyn Fn(&str) + Sync),
) -> Result<CommandResult> {
    let mut child = build_command(directory, program, args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to run {program} {}", args.join(" ")))?;
    let stdout = child.stdout.take().context("Command stdout was not captured")?;
    let stderr = child.stderr.take().context("Command stderr was not captured")?;
    let (stdout, stderr) = std::thread::scope(|scope| {
        let stderr_reader = scope.spawn(|| read_lines(stderr, on_line));
        let stdout = read_lines(stdout, on_line);
        (stdout, stderr_reader.join().unwrap_or_default())
    });
    let status = child
        .wait()
        .with_context(|| format!("Failed to wait for {program} {}", args.join(" ")))?;
    Ok(CommandResult {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// Create a command for the given directory with the environment that rsbump commands need.
fn build_command(directory: &Path, program: &str, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command.args(args).current_dir(directory);
    if program == "git" {
        // Recognize Git's ordinary nonrepository diagnostic independently of the user's locale.
        command.env("LC_ALL", "C");
        // A status call refreshes the index under its lock by default,
        // which can fail the commit of another project in the same repository.
        // The setting only drops such optional locks, so a commit still takes the ones it needs.
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    if program == "cargo" && std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        command.env("CARGO_TERM_COLOR", "always");
    }
    command
}

/// Read a stream to the end, passing each non-empty line to `on_line`, and return the whole text.
///
/// A line redrawn with carriage returns, as progress output is, passes only its last state.
fn read_lines(stream: impl Read, on_line: &(dyn Fn(&str) + Sync)) -> String {
    let mut reader = BufReader::new(stream);
    let mut text = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                text.extend_from_slice(&line);
                let decoded = String::from_utf8_lossy(&line);
                if let Some(latest) = decoded
                    .trim_end()
                    .rsplit('\r')
                    .next()
                    .filter(|latest| !latest.trim().is_empty())
                {
                    on_line(latest);
                }
            }
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

#[cfg(test)]
mod test_commit_message {
    use super::*;

    const TARGET: RustVersion = RustVersion::new(1, 100, 1);

    #[test]
    fn describes_changes() {
        assert_eq!(
            commit_message(TARGET, RustUpdate::MajorMinor, true),
            "rust: update to 1.100 and dependencies"
        );
        assert_eq!(
            commit_message(TARGET, RustUpdate::MajorMinor, false),
            "rust: update to 1.100"
        );
        assert_eq!(
            commit_message(TARGET, RustUpdate::Full, true),
            "rust: update to 1.100.1 and dependencies"
        );
        assert_eq!(
            commit_message(TARGET, RustUpdate::Full, false),
            "rust: update to 1.100.1"
        );
        assert_eq!(
            commit_message(TARGET, RustUpdate::Unchanged, true),
            "rust: update dependencies"
        );
        assert_eq!(
            commit_message(TARGET, RustUpdate::Unchanged, false),
            "rust: apply clippy fixes"
        );
    }
}

#[cfg(test)]
mod test_pathspecs {
    use super::*;

    #[test]
    fn excludes_nested_roots() {
        let root = PathBuf::from("/dev/app");
        let roots = vec![
            PathBuf::from("/dev/app"),
            PathBuf::from("/dev/app/office/docker"),
            PathBuf::from("/dev/other"),
        ];
        assert_eq!(pathspecs(&root, &roots), vec![".", ":(exclude)office/docker"]);
    }
}

#[cfg(test)]
mod test_streaming_output {
    use super::*;

    /// Collect the lines `read_lines` passes on, with the returned text.
    fn collect(input: &str) -> (Vec<String>, String) {
        let lines = Mutex::new(Vec::new());
        let text = read_lines(input.as_bytes(), &|line| lines.lock().unwrap().push(line.to_string()));
        (lines.into_inner().unwrap(), text)
    }

    #[test]
    fn passes_each_non_empty_line_and_keeps_the_whole_text() {
        let input = "Updating index\n\n  Locking 2 packages\n";
        let (lines, text) = collect(input);
        assert_eq!(lines, ["Updating index", "  Locking 2 packages"]);
        assert_eq!(text, input);
    }

    #[test]
    fn passes_the_last_state_of_a_redrawn_line() {
        let (lines, _) = collect("Building 1/3\rBuilding 2/3\rBuilding 3/3\r\nDone");
        assert_eq!(lines, ["Building 3/3", "Done"]);
    }

    #[test]
    fn git_commands_skip_the_locks_they_do_not_need() {
        let has_setting = |program: &str, arguments: &[&str]| {
            build_command(Path::new("."), program, arguments)
                .get_envs()
                .any(|(name, value)| name == "GIT_OPTIONAL_LOCKS" && value == Some("0".as_ref()))
        };
        assert!(has_setting("git", &["status", "--porcelain"]));
        assert!(!has_setting("cargo", &["update"]));
    }

    #[test]
    fn streams_command_output_to_the_observer() {
        let directory = tempfile::tempdir().unwrap();
        let lines = Mutex::new(Vec::new());
        let result = run_command_streaming(directory.path(), "git", &["--version"], &|line| {
            lines.lock().unwrap().push(line.to_string());
        })
        .unwrap();
        assert!(result.success);
        let lines = lines.into_inner().unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("git version"), "{lines:?}");
        assert_eq!(result.stdout.trim_end(), lines[0]);
    }
}

#[cfg(test)]
mod test_git_state {
    use super::*;

    use tempfile::TempDir;

    #[test]
    fn plain_directory_is_not_a_repository() {
        let temp = TempDir::new().expect("temp dir");
        let state = GitState::read(temp.path(), &[]).unwrap();
        assert_eq!(state, GitState::default());
    }

    #[test]
    fn commit_changes_does_not_stage_untracked_files() {
        let temp = TempDir::new().expect("temp dir");
        let root = dunce::canonicalize(temp.path()).expect("canonical");
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "--quiet"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"a\"\nrust-version = \"1.90\"\n",
        )
        .expect("write");
        run_git(&["add", "Cargo.toml"]);
        run_git(&["commit", "--quiet", "-m", "initial"]);

        // Modify tracked Cargo.toml and drop an untracked scratch file (as a test run might).
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"a\"\nrust-version = \"1.100\"\n",
        )
        .expect("update");
        fs::write(root.join("untracked.env"), "SECRET=1\n").expect("write untracked");

        let resolver = DigestResolver::new().expect("resolver");
        let roots = vec![root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 0),
            options: Options {
                commit: true,
                ..Options::default()
            },
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };
        let mut report = Report::new(root.clone());
        let commit_specs = pathspecs(&root, &[]);
        commit_changes(
            &mut report,
            GitState {
                is_repository: true,
                is_dirty: false,
            },
            RustUpdate::MajorMinor,
            &context,
            &commit_specs,
        );
        assert!(
            report.committed,
            "tracked changes should be committed: {:?}",
            report.entries
        );

        let committed_files = run_command(&root, "git", &["show", "--name-only", "--pretty=format:", "HEAD"])
            .expect("git show")
            .stdout;
        assert!(committed_files.contains("Cargo.toml"), "{committed_files}");
        assert!(
            !committed_files.contains("untracked.env"),
            "untracked files must never be staged or committed: {committed_files}"
        );
    }

    /// Initialize a git repository with a single commit and return its canonical root.
    fn init_repo(files: &[(&str, &str)]) -> (TempDir, PathBuf) {
        let temp = TempDir::new().expect("temp dir");
        let root = dunce::canonicalize(temp.path()).expect("canonical");
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "--quiet"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        for (relative, content) in files {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create directories");
            }
            fs::write(path, content).expect("write file");
        }
        run_git(&["add", "."]);
        run_git(&["commit", "--quiet", "-m", "initial"]);
        (temp, root)
    }

    #[test]
    fn commit_uses_full_version_when_manifest_uses_three_components() {
        let (_temp, root) = init_repo(&[("Cargo.toml", "[package]\nname = \"a\"\nrust-version = \"1.100.0\"\n")]);
        let resolver = DigestResolver::new().expect("resolver");
        let roots = vec![root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 1),
            options: Options {
                commit: true,
                ..Options::default()
            },
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };

        let report = process_project(
            &root,
            GitState {
                is_repository: true,
                is_dirty: false,
            },
            &context,
        );
        assert!(report.committed, "{:?}", report.entries);
        let subject = run_command(&root, "git", &["log", "-1", "--pretty=format:%s"])
            .expect("git log")
            .stdout;
        assert_eq!(subject, "rust: update to 1.100.1");
    }

    #[test]
    fn commit_uses_major_minor_when_manifest_uses_two_components() {
        let (_temp, root) = init_repo(&[("Cargo.toml", "[package]\nname = \"a\"\nrust-version = \"1.99\"\n")]);
        let resolver = DigestResolver::new().expect("resolver");
        let roots = vec![root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 1),
            options: Options {
                commit: true,
                ..Options::default()
            },
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };

        let report = process_project(
            &root,
            GitState {
                is_repository: true,
                is_dirty: false,
            },
            &context,
        );
        assert!(report.committed, "{:?}", report.entries);
        let subject = run_command(&root, "git", &["log", "-1", "--pretty=format:%s"])
            .expect("git log")
            .stdout;
        assert_eq!(subject, "rust: update to 1.100");
    }

    #[test]
    fn commit_uses_full_version_when_dockerfile_uses_three_components() {
        let (_temp, root) = init_repo(&[
            ("Cargo.toml", "[package]\nname = \"a\"\nrust-version = \"1.100\"\n"),
            ("Dockerfile", "FROM rust:1.100.0-slim AS builder\n"),
        ]);
        let resolver = |tag: &str| {
            Ok((tag == "1.100.1-slim")
                .then(|| "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string()))
        };
        let roots = vec![root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 1),
            options: Options {
                commit: true,
                ..Options::default()
            },
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };

        let report = process_project(
            &root,
            GitState {
                is_repository: true,
                is_dirty: false,
            },
            &context,
        );
        assert!(report.committed, "{:?}", report.entries);
        let subject = run_command(&root, "git", &["log", "-1", "--pretty=format:%s"])
            .expect("git log")
            .stdout;
        assert_eq!(subject, "rust: update to 1.100.1");
    }

    #[test]
    fn missing_docker_image_tag_leaves_dockerfile_unchanged_and_warns() {
        let (_temp, root) = init_repo(&[
            ("Cargo.toml", "[package]\nname = \"a\"\nrust-version = \"1.100\"\n"),
            ("Dockerfile", "FROM rust:1.100.0-trixie AS builder\n"),
        ]);
        let resolver = |_: &str| Ok(None);
        let roots = vec![root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 1),
            options: Options::default(),
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };

        let report = process_project(&root, GitState::default(), &context);

        assert_eq!(report.outcome, Outcome::Unchanged, "{:?}", report.entries);
        assert_eq!(
            fs::read_to_string(root.join("Dockerfile")).expect("read Dockerfile"),
            "FROM rust:1.100.0-trixie AS builder\n"
        );
        assert!(report.entries.iter().any(|entry| matches!(
            entry,
            ReportEntry::DockerfileWarning { path, warning }
                if path == "Dockerfile" && warning.contains("rust:1.100.1-trixie not found")
        )));
    }

    #[test]
    fn commit_is_blocked_and_project_fails_when_dockerfile_digest_resolution_fails() {
        for resolver_error in [false, true] {
            let (_temp, root) = init_repo(&[
                ("Cargo.toml", "[package]\nname = \"a\"\nrust-version = \"1.99\"\n"),
                (
                    "Dockerfile",
                    "FROM rust:1.99-slim@sha256:6f14b2b4b278ec0d50aa1d69541c304ce0f95e0f6268487aa9924af1c2e9aebe\n",
                ),
            ]);
            let initial_head = run_command(&root, "git", &["rev-parse", "HEAD"])
                .expect("git rev-parse")
                .stdout;
            let resolver = |_: &str| {
                if resolver_error {
                    anyhow::bail!("registry unavailable");
                }
                Ok(None)
            };
            let roots = vec![root.clone()];
            let commit_lock = Mutex::new(());
            let context = RunContext {
                target: RustVersion::new(1, 100, 0),
                options: Options {
                    commit: true,
                    ..Options::default()
                },
                resolver: &resolver,
                roots: &roots,
                commit_lock: &commit_lock,
                observer: &(),
            };

            let report = process_project(
                &root,
                GitState {
                    is_repository: true,
                    is_dirty: false,
                },
                &context,
            );

            assert!(
                report.is_failed(),
                "expected failure (error={resolver_error}): {:?}",
                report.entries
            );
            assert!(!report.committed, "must not commit mismatched Cargo.toml");
            let current_head = run_command(&root, "git", &["rev-parse", "HEAD"])
                .expect("git rev-parse")
                .stdout;
            assert_eq!(current_head, initial_head);
        }
    }

    /// A backslash is an ordinary file name character outside Windows.
    #[cfg(unix)]
    #[test]
    fn nested_project_with_a_backslash_in_its_name_is_excluded() {
        let (_temp, root) = init_repo(&[("Cargo.toml", "[package]\n"), ("nes\\ted/Cargo.toml", "[package]\n")]);
        let nested = root.join("nes\\ted");
        fs::write(nested.join("Cargo.toml"), "[package]\nname = \"changed\"\n").expect("modify nested Cargo.toml");

        let specs = pathspecs(&root, std::slice::from_ref(&nested));
        assert_eq!(specs, [".", ":(exclude)nes\\ted"]);
        assert!(!has_changes_for_pathspecs(&root, &specs, "--untracked-files=normal").expect("git status"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_excludes_nested_project_from_dockerfile_edits_and_commit() {
        let (_temp, real_root) = init_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"root-app\"\nrust-version = \"1.99\"\n",
            ),
            ("Dockerfile", "FROM rust:1.99-slim\n"),
            (
                "nested/Cargo.toml",
                "[package]\nname = \"nested-app\"\nrust-version = \"1.80\"\n",
            ),
            ("nested/src/lib.rs", ""),
            ("nested/Dockerfile", "FROM rust:1.80-slim\n"),
        ]);
        // Dirty tracked file inside the independent nested project must neither block nor join the root commit.
        fs::write(
            real_root.join("nested/Cargo.toml"),
            "[package]\nname = \"nested-app\"\nrust-version = \"1.85\"\n",
        )
        .expect("modify nested Cargo.toml");

        let link_dir = tempfile::tempdir().expect("link parent");
        let link_root = link_dir.path().join("project-link");
        std::os::unix::fs::symlink(&real_root, &link_root).expect("symlink root");

        let nested = crate::discovery::find_nested_projects(&link_root, &[]);
        assert_eq!(pathspecs(&link_root, &nested), vec![".", ":(exclude)nested"]);

        let git = GitState::read(&link_root, &nested).expect("read git state");
        assert!(git.is_repository && !git.is_dirty, "{git:?}");

        let resolver = |tag: &str| {
            Ok((tag == "1.100-slim")
                .then(|| "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string()))
        };
        let roots = vec![link_root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 0),
            options: Options {
                commit: true,
                ..Options::default()
            },
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };

        let report = process_project(&link_root, git, &context);
        assert!(report.committed, "{:?}", report.entries);
        assert_eq!(
            fs::read_to_string(real_root.join("nested/Dockerfile")).expect("read nested Dockerfile"),
            "FROM rust:1.80-slim\n"
        );
        let committed_files = run_command(&real_root, "git", &["show", "--name-only", "--pretty=format:", "HEAD"])
            .expect("git show")
            .stdout;
        assert!(!committed_files.contains("nested/"), "{committed_files}");
    }

    #[test]
    fn external_workspace_member_is_checked_for_dirtiness_and_included_in_commit() {
        let (_temp, repo) = init_repo(&[
            (
                "root/Cargo.toml",
                "[workspace]\nmembers = [\"../member\"]\n\n[workspace.package]\nrust-version = \"1.90\"\n",
            ),
            (
                "member/Cargo.toml",
                "[package]\nname = \"member\"\nversion = \"0.1.0\"\nworkspace = \"../root\"\nrust-version = \"1.90\"\n",
            ),
            ("member/src/lib.rs", ""),
            ("unrelated.txt", "original\n"),
        ]);
        let ws_root = repo.join("root");
        let member_manifest = repo.join("member/Cargo.toml");

        // 1. Dirty only the external member manifest -> without --force, project must be skipped untouched.
        let dirty_member =
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nworkspace = \"../root\"\nrust-version = \"1.91\"\n";
        fs::write(&member_manifest, dirty_member).expect("dirty external member");

        let reports = bump_projects(
            std::slice::from_ref(&ws_root),
            RustVersion::new(1, 100, 0),
            Options::default(),
            1,
            &(),
        )
        .expect("bump projects");
        assert_eq!(reports[0].outcome, Outcome::SkippedDirty, "{:?}", reports[0].entries);
        assert_eq!(fs::read_to_string(&member_manifest).unwrap(), dirty_member);
        assert!(fs::read_to_string(ws_root.join("Cargo.toml")).unwrap().contains("1.90"));

        // 2. With --force and --commit on dirty external member -> updates manifests but does not commit.
        let force_reports = bump_projects(
            std::slice::from_ref(&ws_root),
            RustVersion::new(1, 100, 0),
            Options {
                force: true,
                commit: true,
                ..Options::default()
            },
            1,
            &(),
        )
        .expect("bump projects with force");
        assert_eq!(
            force_reports[0].outcome,
            Outcome::Updated,
            "{:?}",
            force_reports[0].entries
        );
        assert!(!force_reports[0].committed);
        assert!(force_reports[0].entries.contains(&ReportEntry::NotCommittingDirty));

        // 3. Reset clean, stage an unrelated file, and commit -> commits both manifests and excludes unrelated.txt.
        let restore_root = "[workspace]\nmembers = [\"../member\"]\n\n[workspace.package]\nrust-version = \"1.90\"\n";
        let restore_member =
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nworkspace = \"../root\"\nrust-version = \"1.90\"\n";
        fs::write(ws_root.join("Cargo.toml"), restore_root).unwrap();
        fs::write(&member_manifest, restore_member).unwrap();
        fs::write(repo.join("unrelated.txt"), "staged unrelated change\n").unwrap();
        assert!(run_command(&repo, "git", &["add", "unrelated.txt"]).unwrap().success);

        let clean_reports = bump_projects(
            std::slice::from_ref(&ws_root),
            RustVersion::new(1, 100, 0),
            Options {
                commit: true,
                ..Options::default()
            },
            1,
            &(),
        )
        .expect("bump clean workspace");
        assert!(clean_reports[0].committed, "{:?}", clean_reports[0].entries);
        let committed_files = run_command(&repo, "git", &["show", "--name-only", "--pretty=format:", "HEAD"])
            .expect("git show")
            .stdout;
        assert!(committed_files.contains("root/Cargo.toml"), "{committed_files}");
        assert!(committed_files.contains("member/Cargo.toml"), "{committed_files}");
        assert!(
            !committed_files.contains("unrelated.txt"),
            "unrelated staged file must stay excluded: {committed_files}"
        );
        let remaining_status = run_command(&repo, "git", &["status", "--porcelain"]).unwrap().stdout;
        assert!(remaining_status.contains("M  unrelated.txt"), "{remaining_status}");
    }

    #[test]
    fn cross_repository_external_member_rejects_commit_before_writing() {
        let temp = TempDir::new().expect("temp dir");
        let base = dunce::canonicalize(temp.path()).expect("canonical");
        let repo_root = base.join("repo-a");
        let repo_member = base.join("repo-b");
        fs::create_dir_all(&repo_root).unwrap();
        fs::create_dir_all(repo_member.join("src")).unwrap();

        let root_manifest_text =
            "[workspace]\nmembers = [\"../repo-b\"]\n\n[workspace.package]\nrust-version = \"1.90\"\n";
        let member_manifest_text =
            "[package]\nname = \"ext\"\nversion = \"0.1.0\"\nworkspace = \"../repo-a\"\nrust-version = \"1.90\"\n";
        fs::write(repo_root.join("Cargo.toml"), root_manifest_text).unwrap();
        fs::write(repo_member.join("Cargo.toml"), member_manifest_text).unwrap();
        fs::write(repo_member.join("src/lib.rs"), "").unwrap();

        for dir in [&repo_root, &repo_member] {
            assert!(run_command(dir, "git", &["init", "--quiet"]).unwrap().success);
            assert!(
                run_command(dir, "git", &["config", "user.name", "Test"])
                    .unwrap()
                    .success
            );
            assert!(
                run_command(dir, "git", &["config", "user.email", "test@example.com"])
                    .unwrap()
                    .success
            );
            assert!(
                run_command(dir, "git", &["config", "commit.gpgsign", "false"])
                    .unwrap()
                    .success
            );
            assert!(run_command(dir, "git", &["add", "."]).unwrap().success);
            assert!(
                run_command(dir, "git", &["commit", "--quiet", "-m", "initial"])
                    .unwrap()
                    .success
            );
        }

        let reports = bump_projects(
            std::slice::from_ref(&repo_root),
            RustVersion::new(1, 100, 0),
            Options {
                commit: true,
                ..Options::default()
            },
            1,
            &(),
        )
        .expect("bump cross-repo");
        assert!(reports[0].is_failed(), "{:?}", reports[0].entries);
        assert!(!reports[0].committed);
        assert_eq!(
            fs::read_to_string(repo_root.join("Cargo.toml")).unwrap(),
            root_manifest_text,
            "root manifest must remain untouched when cross-repo commit is rejected"
        );
        assert_eq!(
            fs::read_to_string(repo_member.join("Cargo.toml")).unwrap(),
            member_manifest_text,
            "external member manifest must remain untouched when cross-repo commit is rejected"
        );
    }
}

#[cfg(test)]
mod test_bump_manifest {
    use super::*;

    #[test]
    fn a_workspace_only_updates_files_belonging_to_its_members() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let root = cli_tools_common::resolve_input_path(Some(tree.path())).unwrap();
        tree.file_with("Cargo.toml", "[workspace]\nmembers = ['app']\nexclude = ['legacy']\n");
        let original = "[package]\nname = 'legacy'\nrust-version = '1.90'\n";
        tree.file_with("legacy/Cargo.toml", original);
        tree.file("legacy/src/lib.rs");
        tree.file_with("legacy/Dockerfile", "FROM rust:1\n");
        tree.file_with("app/Cargo.toml", "[package]\nname = 'app'\nrust-version = '1.90'\n");
        tree.file("app/src/lib.rs");
        tree.file_with("app/Dockerfile", "FROM rust:1\n");
        let resolver = |tag: &str| {
            Ok((tag == "1.100")
                .then(|| "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string()))
        };
        let context = RunContext {
            target: RustVersion::new(1, 100, 0),
            options: Options::default(),
            resolver: &resolver,
            roots: std::slice::from_ref(&root),
            commit_lock: &Mutex::new(()),
            observer: &(),
        };

        let report = process_project(&root, GitState::default(), &context);

        assert_eq!(report.outcome, Outcome::Updated, "{:?}", report.entries);
        assert_eq!(tree.read("legacy/Cargo.toml"), original);
        assert_eq!(tree.read("legacy/Dockerfile"), "FROM rust:1\n");
        assert_eq!(tree.read("app/Dockerfile"), "FROM rust:1.100\n");
    }

    #[test]
    fn members_with_their_own_rust_version_are_bumped() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let root = dunce::canonicalize(directory.path()).expect("canonical directory");
        let write = |relative: &str, content: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("create directories");
            fs::write(&path, content).expect("write manifest");
            if content.starts_with("[package]") {
                let source = path.parent().unwrap().join("src");
                fs::create_dir_all(&source).unwrap();
                fs::write(source.join("lib.rs"), "").unwrap();
            }
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nrust-version = \"1.90\"\n",
        );
        write(
            "crates/own/Cargo.toml",
            "[package]\nname = \"own\"\nrust-version = \"1.90\"\n",
        );
        let inherited = "[package]\nname = \"inherited\"\nrust-version.workspace = true\n";
        write("crates/inherited/Cargo.toml", inherited);
        let resolver = DigestResolver::new().expect("resolver");
        let roots = vec![root.clone()];
        let commit_lock = Mutex::new(());
        let context = RunContext {
            target: RustVersion::new(1, 100, 0),
            options: Options::default(),
            resolver: &resolver,
            roots: &roots,
            commit_lock: &commit_lock,
            observer: &(),
        };

        let report = process_project(&root, GitState::default(), &context);

        assert_eq!(report.outcome, Outcome::Updated);
        assert!(
            report.entries.contains(&ReportEntry::RustVersionBumped {
                manifest: ["crates", "own", "Cargo.toml"]
                    .iter()
                    .collect::<PathBuf>()
                    .display()
                    .to_string(),
                location: FieldLocation::Package,
                old: "1.90".to_string(),
                new: "1.100".to_string(),
            })
        );
        let own = fs::read_to_string(root.join("crates/own/Cargo.toml")).expect("read");
        assert!(own.contains("rust-version = \"1.100\""), "{own}");
        let root_manifest = fs::read_to_string(root.join("Cargo.toml")).expect("read");
        assert!(root_manifest.contains("rust-version = \"1.100\""), "{root_manifest}");
        assert_eq!(
            fs::read_to_string(root.join("crates/inherited/Cargo.toml")).expect("read"),
            inherited
        );
    }
}
