mod args;
mod deps;
mod emojis;
mod skill;

#[cfg(test)]
mod test;

use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead as _, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::Instant,
};

use toml_edit::DocumentMut;
use tracel_xtask_build::{
    BuildRequest, Engine,
    config::Config,
    discover_bazel_feature,
    selection::{Backend, BackendMode, SelectionContext, SelectionScope, resolve_mode, select},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainOverride {
    Nightly,
}

impl ToolchainOverride {
    fn as_rustup_arg(self) -> &'static str {
        match self {
            Self::Nightly => "+nightly",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::Nightly => "nightly",
        }
    }
}

fn take_toolchain_override(args: &mut Vec<OsString>) -> Option<ToolchainOverride> {
    let first = args.first()?;
    match first.to_str() {
        Some("+nightly") | Some("+n") => {
            args.remove(0);
            Some(ToolchainOverride::Nightly)
        }
        _ => None,
    }
}

fn apply_toolchain_env(cmd: &mut Command, toolchain: Option<ToolchainOverride>) {
    if let Some(toolchain) = toolchain {
        match toolchain {
            ToolchainOverride::Nightly => {
                cmd.env("RUSTUP_TOOLCHAIN", "nightly");
            }
        }
    }
}

#[derive(Debug, Clone)]
enum XtaskInvocation {
    /// The xtask crate is a real workspace member, so we can invoke it via:
    /// `cargo run --package <package> --bin <bin> -- ...`
    WorkspaceMember { package: String },
    /// The xtask crate is not a workspace member (commonly because it's under `[workspace].exclude`),
    /// so we must invoke it via:
    /// `cargo run --manifest-path <path/to/Cargo.toml> --bin <bin> -- ...`
    ManifestPath {
        manifest_path: PathBuf,
        package: String,
    },
}

impl XtaskInvocation {
    fn package_name(&self) -> &str {
        match self {
            XtaskInvocation::WorkspaceMember { package } => package,
            XtaskInvocation::ManifestPath { package, .. } => package,
        }
    }
}

#[derive(Debug, Clone)]
struct Workspace {
    git_root: PathBuf,
    path: PathBuf,
    dir_name: String,
    xtask_bin: String,
    xtask: XtaskInvocation,
    toolchain: Option<ToolchainOverride>,
}

impl Workspace {
    fn with_toolchain(mut self, toolchain: Option<ToolchainOverride>) -> Self {
        self.toolchain = toolchain;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepositoryIdentity {
    parent: String,
    name: String,
}

fn repository_identity(git_root: &Path) -> RepositoryIdentity {
    let canonical_git_root = fs::canonicalize(git_root).unwrap_or_else(|_| git_root.to_path_buf());
    let name = canonical_git_root
        .file_name()
        .map(|name| cache_path_component(&name.to_string_lossy()))
        .unwrap_or_else(|| "repository".to_string());
    let parent = canonical_git_root
        .parent()
        .and_then(Path::file_name)
        .map(|name| cache_path_component(&name.to_string_lossy()))
        .unwrap_or_else(|| "local".to_string());

    RepositoryIdentity { parent, name }
}

fn cache_path_component(value: &str) -> String {
    let component = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();

    if component.is_empty() {
        "xtask".to_string()
    } else {
        component
    }
}

fn persistent_target_dir_under(
    cache_root: &Path,
    repository: &RepositoryIdentity,
    workspace: &Workspace,
) -> PathBuf {
    let package = cache_path_component(workspace.xtask.package_name());
    let toolchain = workspace
        .toolchain
        .map(ToolchainOverride::display_name)
        .unwrap_or("default");
    let canonical_git_root =
        fs::canonicalize(&workspace.git_root).unwrap_or_else(|_| workspace.git_root.clone());
    let canonical_workspace =
        fs::canonicalize(&workspace.path).unwrap_or_else(|_| workspace.path.clone());
    let relative_workspace = canonical_workspace.strip_prefix(canonical_git_root).ok();
    let mut target_dir = cache_root
        .join("v1")
        .join(&repository.parent)
        .join(&repository.name);

    if let Some(relative_workspace) = relative_workspace {
        for component in relative_workspace.components() {
            if let std::path::Component::Normal(component) = component {
                target_dir.push(cache_path_component(&component.to_string_lossy()));
            }
        }
    } else if workspace.dir_name != "root" {
        target_dir.push(cache_path_component(&workspace.dir_name));
    }

    target_dir.join(package).join(toolchain)
}

fn persistent_target_dir(workspace: &Workspace) -> Result<PathBuf, String> {
    let cache_root = match env::var_os("XTASK_CACHE_HOME") {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err("XTASK_CACHE_HOME must be an absolute directory".into());
            }
            path.join("targets")
        }
        None => home::home_dir()
            .ok_or_else(|| "failed to resolve the home directory for the xtask cache".to_string())?
            .join(".cache/xtask/targets"),
    };
    let repository = repository_identity(&workspace.git_root);
    Ok(persistent_target_dir_under(
        &cache_root,
        &repository,
        workspace,
    ))
}

fn xtask_target_dir(workspace: &Workspace) -> Result<PathBuf, String> {
    persistent_target_dir(workspace)
}

#[derive(Debug, Clone)]
struct DispatchSummary {
    entries: Vec<SubrepoExecutionResult>,
}

impl DispatchSummary {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn push(&mut self, entry: SubrepoExecutionResult) {
        self.entries.push(entry);
    }

    fn success_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.is_success())
            .count()
    }

    fn failure_count(&self) -> usize {
        self.entries.len().saturating_sub(self.success_count())
    }

    fn has_failures(&self) -> bool {
        self.failure_count() > 0
    }

    fn final_exit_code(&self) -> ExitCode {
        if self.has_failures() {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        }
    }

    fn print(&self) {
        eprintln!();
        eprintln!("==================== Execution summary ====================");

        if !self.has_failures() {
            eprintln!("✅ All {} subrepos succeeded!", self.entries.len());
            return;
        }

        for entry in &self.entries {
            match &entry.outcome {
                RepoExecutionOutcome::Success => {
                    eprintln!("✅ {:<16} success", entry.repo);
                }
                RepoExecutionOutcome::Failure { code } => {
                    eprintln!("❌ {:<16} failed with exit code {}", entry.repo, code);
                }
                RepoExecutionOutcome::Error { message } => {
                    eprintln!("💥 {:<16} dispatch error: {}", entry.repo, message);
                }
            }
        }

        eprintln!();
        eprintln!("Total subrepos : {}", self.entries.len());
        eprintln!("Succeeded      : {}", self.success_count());
        eprintln!("Failed         : {}", self.failure_count());

        let failed = self
            .entries
            .iter()
            .filter(|entry| !entry.is_success())
            .map(|entry| entry.repo.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        eprintln!("Failed subrepos: {failed}");
        eprintln!("===========================================================");
    }
}

#[derive(Debug, Clone)]
struct SubrepoExecutionResult {
    repo: String,
    outcome: RepoExecutionOutcome,
}

impl SubrepoExecutionResult {
    fn success(repo: impl Into<String>) -> Self {
        Self {
            repo: repo.into(),
            outcome: RepoExecutionOutcome::Success,
        }
    }

    fn failure(repo: impl Into<String>, code: u8) -> Self {
        Self {
            repo: repo.into(),
            outcome: RepoExecutionOutcome::Failure { code },
        }
    }

    fn error(repo: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            repo: repo.into(),
            outcome: RepoExecutionOutcome::Error {
                message: message.into(),
            },
        }
    }

    fn is_success(&self) -> bool {
        matches!(self.outcome, RepoExecutionOutcome::Success)
    }
}

#[derive(Debug, Clone)]
enum RepoExecutionOutcome {
    Success,
    Failure { code: u8 },
    Error { message: String },
}

fn main() -> ExitCode {
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    let backend = match args::take_backend_mode(&mut args) {
        Ok(mode) => mode,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    };
    let toolchain = take_toolchain_override(&mut args);

    if args.first().is_some_and(|arg| arg == "+cache") {
        return match run_cache_command(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        };
    }

    if is_skill_invocation(&args) {
        if args.len() > 1 {
            eprintln!("xtask +skill does not accept additional arguments.");
            return ExitCode::from(1);
        }
        skill::print();
        return ExitCode::SUCCESS;
    }

    if is_update_invocation(&args) {
        if args.len() > 1 {
            eprintln!("xtask +update does not accept additional arguments.");
            return ExitCode::from(1);
        }
        return match update_cli() {
            Ok(code) => code,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        };
    }

    if is_sync_invocation(&args) && args.len() > 1 {
        eprintln!("xtask +sync does not accept additional arguments.");
        return ExitCode::from(1);
    }

    if is_clean_invocation(&args) && args.len() > 1 {
        eprintln!("xtask +clean does not accept additional arguments.");
        return ExitCode::from(1);
    }

    let git_root = match git_repo_root()
        .map_err(|e| format!("xtask should run inside a git repository: {e}"))
    {
        Ok(root) => root,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };

    if is_sync_invocation(&args) {
        return match sync_all_dependencies(&git_root) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        };
    }

    if is_clean_invocation(&args) {
        return match clean_xtask_caches(&git_root, toolchain, backend) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        };
    }

    if is_cli_help_invocation(&args) {
        match show_xtask_cli_help(&git_root, toolchain) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        }
    } else if is_transparent_help_invocation(&args) {
        match show_all_help(&git_root, &mut args, toolchain, backend) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        }
    } else {
        match run(&git_root, &mut args, toolchain, backend) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(1)
            }
        }
    }
}

fn run(
    git_root: &Path,
    args: &mut Vec<OsString>,
    toolchain: Option<ToolchainOverride>,
    backend: Option<BackendMode>,
) -> Result<ExitCode, String> {
    let selectors = args::take_subrepo_selectors(args);
    let cwd = env::current_dir().map_err(|e| format!("failed to read current directory: {e}"))?;

    if !selectors.is_empty() {
        let subrepos = select_subrepo_workspaces(git_root, &selectors, toolchain)?;
        if subrepos.len() == 1 {
            return exec_cargo_xtask(git_root, &subrepos[0], args, backend).map(ExitCode::from);
        }

        return exec_cargo_xtask_all(git_root, args, &subrepos, backend);
    }

    // No selector provided
    // Behavior depends on standard repo vs monorepo
    let root_xtask = is_workspace(git_root)?;
    if let Some(xtask) = root_xtask {
        // Standard repo -> execute at git root
        let xtask_bin = xtask.package_name().to_string();
        let ws = Workspace {
            git_root: git_root.to_path_buf(),
            path: git_root.to_path_buf(),
            dir_name: "root".to_string(),
            xtask_bin,
            xtask,
            toolchain,
        };
        exec_cargo_xtask(git_root, &ws, args, backend).map(ExitCode::from)
    } else {
        // Monorepo:
        if let Some(ws) = find_subrepo_workspace_root(&cwd, git_root, toolchain)? {
            // inside a subrepo workspace at any depth then we execute in that subrepo.
            exec_cargo_xtask(git_root, &ws, args, backend).map(ExitCode::from)
        } else {
            // At monorepo root we dispatch to all subrepos after confirmation
            let subrepos = list_subrepo_workspaces(git_root, toolchain)?;
            if subrepos.is_empty() {
                return Err(format!(
                    "No xtask workspaces found under git root: {}",
                    git_root.display()
                ));
            }
            if !confirm_dispatch_all()? {
                return Ok(ExitCode::SUCCESS);
            }
            exec_cargo_xtask_all(git_root, args, &subrepos, backend)
        }
    }
}

/// Sync dependency specs with the root fake Dependencies.toml.
///
/// Returns `None` when the repository does not provide a Dependencies.toml.
fn sync_dependencies(
    git_root: &Path,
    repository_roots: &[PathBuf],
    import_missing: bool,
) -> Result<Option<deps::SyncReport>, String> {
    let deps_toml = git_root.join("Dependencies.toml");
    if !deps_toml.exists() {
        return Ok(None);
    }
    let direction = if import_missing { "with" } else { "from" };
    eprintln!(
        "🔗 Syncing dependencies {direction} {}...",
        deps_toml.file_name().unwrap().to_string_lossy()
    );
    let report = if import_missing {
        deps::sync_subrepos_two_way(&deps_toml, repository_roots)
    } else {
        deps::sync_subrepos(&deps_toml, repository_roots)
    }
    .map_err(|e| format!("dependency sync should succeed: {e}"))?;
    for (manifest, table_path, dep) in &report.conflicting_import_dependencies {
        eprintln!(
            "warning: {} declares dependency '{}' in [{}] with a different source spec; using the first declaration imported into root [workspace.dependencies]",
            manifest.display(),
            dep,
            table_path,
        );
    }
    for (manifest, table_path, dep) in &report.missing_canonical_dependencies {
        eprintln!(
            "warning: {} declares dependency '{}' in [{}] but it is missing from root [workspace.dependencies]",
            manifest.display(),
            dep,
            table_path,
        );
    }

    Ok(Some(report))
}

fn sync_workspace_dependencies(git_root: &Path, workspaces: &[Workspace]) -> Result<(), String> {
    let repository_roots = workspaces
        .iter()
        .map(|workspace| workspace.path.clone())
        .collect::<Vec<_>>();
    sync_dependencies(git_root, &repository_roots, false).map(|_| ())
}

/// Update each repository lockfile without compiling the workspace.
fn update_lockfiles(repository_roots: &[PathBuf]) -> Result<(), String> {
    for repository_root in repository_roots {
        eprintln!(
            "🔒 Updating {}...",
            repository_root.join("Cargo.lock").display()
        );

        let status = Command::new("cargo")
            .args(["update", "--workspace"])
            .current_dir(repository_root)
            .status()
            .map_err(|e| {
                format!(
                    "failed to execute cargo update --workspace ({}): {e}",
                    repository_root.display()
                )
            })?;

        if !status.success() {
            return Err(format!(
                "cargo update --workspace failed for {} with status {status}",
                repository_root.display()
            ));
        }
    }

    Ok(())
}

/// Apply dependency synchronization and update lockfiles without compiling the workspaces.
fn sync_all_dependencies(git_root: &Path) -> Result<(), String> {
    let repository_roots = if is_workspace(git_root)?.is_some() {
        vec![git_root.to_path_buf()]
    } else {
        let subrepos = list_subrepo_workspaces(git_root, None)?;
        if subrepos.is_empty() {
            return Err(format!(
                "No xtask workspaces found under git root: {}",
                git_root.display()
            ));
        }

        subrepos
            .into_iter()
            .map(|workspace| workspace.path)
            .collect()
    };

    let Some(report) = sync_dependencies(git_root, &repository_roots, true)? else {
        eprintln!(
            "No Dependencies.toml found at git root: {}",
            git_root.display()
        );
        return Ok(());
    };

    update_lockfiles(&repository_roots)?;

    eprintln!(
        "✅ Dependency sync complete: {} dependencies imported, {} dependencies updated in {} manifests, {} Cargo.lock files refreshed, {} warnings.",
        report.added_canonical_dependencies.len(),
        report.updated_dependencies,
        report.changed_manifests.len(),
        repository_roots.len(),
        report.missing_canonical_dependencies.len() + report.conflicting_import_dependencies.len()
    );
    Ok(())
}

fn clean_xtask_target(workspace: &Workspace, target_dir: &Path) -> Result<(), String> {
    eprintln!("🧹 Cleaning xtask cache: {}", target_dir.display());

    let status = Command::new("cargo")
        .arg("clean")
        .arg("--target-dir")
        .arg(target_dir)
        .current_dir(&workspace.path)
        .status()
        .map_err(|e| {
            format!(
                "failed to execute cargo clean for {}: {e}",
                workspace.path.display()
            )
        })?;

    if !status.success() {
        return Err(format!(
            "cargo clean failed for {} with status {status}",
            workspace.path.display()
        ));
    }

    Ok(())
}

fn clean_legacy_dev_target(workspace: &Workspace, target_dir: &Path) -> Result<(), String> {
    if !target_dir.join("debug").exists() {
        return Ok(());
    }

    eprintln!(
        "🧹 Removing legacy debug-profile xtask cache: {}",
        target_dir.display()
    );

    let mut cmd = Command::new("cargo");
    if let Some(toolchain) = workspace.toolchain {
        cmd.arg(toolchain.as_rustup_arg());
    }
    apply_toolchain_env(&mut cmd, workspace.toolchain);
    let status = cmd
        .args(["clean", "--profile", "dev", "--quiet"])
        .arg("--target-dir")
        .arg(target_dir)
        .current_dir(&workspace.path)
        .status()
        .map_err(|e| {
            format!(
                "failed to clean the legacy debug-profile xtask cache for {}: {e}",
                workspace.path.display()
            )
        })?;

    if !status.success() {
        return Err(format!(
            "cleaning the legacy debug-profile xtask cache failed for {} with status {status}",
            workspace.path.display()
        ));
    }

    Ok(())
}

fn clean_xtask_caches(
    git_root: &Path,
    toolchain: Option<ToolchainOverride>,
    backend: Option<BackendMode>,
) -> Result<(), String> {
    let workspaces = if let Some(xtask) = is_workspace(git_root)? {
        vec![Workspace {
            git_root: git_root.to_path_buf(),
            path: git_root.to_path_buf(),
            dir_name: "root".to_string(),
            xtask_bin: xtask.package_name().to_string(),
            xtask,
            toolchain,
        }]
    } else {
        let subrepos = list_subrepo_workspaces(git_root, toolchain)?;
        if subrepos.is_empty() {
            return Err(format!(
                "No xtask workspaces found under git root: {}",
                git_root.display()
            ));
        }
        subrepos
    };

    for workspace in &workspaces {
        let target_dir = xtask_target_dir(workspace)?;
        let (mode, config) = workspace_backend(workspace, backend)?;
        // Cleaning is explicit maintenance; never predict which outputs to remove.
        if matches!(mode, BackendMode::Bazel | BackendMode::Auto) {
            tracel_xtask_build::cache::clean_workspace(&config, bazel_workspace_path(workspace))
                .map_err(|error| format!("cannot clean Bazel build outputs: {error:#}"))?;
        }
        if matches!(mode, BackendMode::Cargo | BackendMode::Auto) {
            clean_xtask_target(workspace, &target_dir)?;
        }
    }

    eprintln!(
        "✅ Cleaned {} persistent xtask cache{}.",
        workspaces.len(),
        if workspaces.len() == 1 { "" } else { "s" }
    );
    Ok(())
}

fn confirm_dispatch_all() -> Result<bool, String> {
    eprintln!(
        "⚠️ This will run the command in all subrepos (to suppress this prompt use the ':all' selector)"
    );
    eprint!("Continue? [y/N] ");

    std::io::stderr().flush().ok();
    let mut buf = String::new();
    std::io::stdin()
        .read_line(&mut buf)
        .map_err(|e| format!("failed to read confirmation from stdin: {e}"))?;
    let answer = buf.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

fn is_cli_help_invocation(args: &[OsString]) -> bool {
    args.is_empty()
}

fn is_skill_invocation(args: &[OsString]) -> bool {
    args.first() == Some(&OsString::from("+skill"))
}

fn is_update_invocation(args: &[OsString]) -> bool {
    args.first() == Some(&OsString::from("+update"))
}

fn is_sync_invocation(args: &[OsString]) -> bool {
    args.first() == Some(&OsString::from("+sync"))
}

fn is_clean_invocation(args: &[OsString]) -> bool {
    args.first() == Some(&OsString::from("+clean"))
}

fn is_transparent_help_invocation(args: &[OsString]) -> bool {
    args.is_empty()
        || (args.len() == 1 && (args[0] == OsStr::new("-h") || args[0] == OsStr::new("--help")))
}

fn git_repo_root() -> Result<PathBuf, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("failed to execute git: {e}"))?;
    if !out.status.success() {
        return Err(
            "git rev-parse --show-toplevel failed (are you inside a git repository?)".into(),
        );
    }

    let s = String::from_utf8(out.stdout)
        .map_err(|_| "git output should be valid UTF-8".to_string())?;
    let p = s.trim();
    if p.is_empty() {
        return Err("git toplevel path is empty".into());
    }

    Ok(PathBuf::from(p))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceEntryOrigin {
    Members,
    Exclude,
}

/// Resolve workspace entries (strings), supporting the common "path/*" glob.
fn collect_workspace_dirs(
    workspace_root: &Path,
    items: &toml_edit::Item,
) -> Result<Vec<PathBuf>, String> {
    let arr = items
        .as_array()
        .ok_or_else(|| "workspace members/exclude should be an array".to_string())?;

    let mut out: Vec<PathBuf> = Vec::new();

    for it in arr.iter() {
        let s = it
            .as_str()
            .ok_or_else(|| "workspace entry should be a string".to_string())?;

        if let Some((prefix, suffix)) = s.split_once('*') {
            // Only handle the common "path/*" form
            if suffix.is_empty() {
                let base = workspace_root.join(prefix);
                if base.is_dir() {
                    let entries = fs::read_dir(&base).map_err(|e| {
                        format!("failed to read directory listing {}: {e}", base.display())
                    })?;
                    for entry in entries {
                        let entry =
                            entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
                        let p = entry.path();
                        if p.is_dir() {
                            out.push(p);
                        }
                    }
                }
            }
            continue;
        }

        out.push(workspace_root.join(s));
    }

    Ok(out)
}

/// Returns how to invoke an xtask-like crate if `dir` is a Cargo workspace root that contains one.
///
/// Detection:
/// - Reads `Cargo.toml` and requires `[workspace].members` to exist (same behavior as before).
/// - Scans candidate directories from:
///   - `[workspace].members`
///   - `[workspace].exclude` (important for repos that do `members = ["crates/*"]` and `exclude = ["xtask"]`)
/// - For each candidate directory, if it has a `Cargo.toml` with `package.name` starting with `"xtask"`
///   (case-insensitive), it is considered a match.
///
/// Selection (deterministic):
/// - Prefer an exact `package.name == "xtask"` (case-insensitive).
/// - Otherwise choose the lexicographically smallest xtask-like package name.
///
/// Invocation mode:
/// - If the selected xtask-like crate came from `workspace.members`, returns:
///   `Some(XtaskInvocation::WorkspaceMember { package })`
///   (we can safely run via `cargo run --package <package> ...`)
/// - If it came only from `workspace.exclude`, returns:
///   `Some(XtaskInvocation::ManifestPath { manifest_path: <crate_dir>/Cargo.toml, package })`
fn is_workspace(dir: &Path) -> Result<Option<XtaskInvocation>, String> {
    let workspace_toml = dir.join("Cargo.toml");
    if !workspace_toml.is_file() {
        return Ok(None);
    }

    let root_src = fs::read_to_string(&workspace_toml)
        .map_err(|e| format!("failed to read {}: {e}", workspace_toml.display()))?;
    let root_doc = root_src
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse {}: {e}", workspace_toml.display()))?;

    let Some(ws) = root_doc.get("workspace") else {
        return Ok(None);
    };

    // Keep current behavior: not a workspace if workspace.members is missing.
    let Some(members_item) = ws.get("members") else {
        return Ok(None);
    };

    // Track candidate dirs with origin; dedupe by path.
    // If a path appears in both, prefer Members.
    let mut candidates: BTreeMap<PathBuf, WorkspaceEntryOrigin> = BTreeMap::new();

    for p in collect_workspace_dirs(dir, members_item)? {
        candidates.insert(p, WorkspaceEntryOrigin::Members);
    }

    if let Some(exclude_item) = ws.get("exclude") {
        for p in collect_workspace_dirs(dir, exclude_item)? {
            candidates.entry(p).or_insert(WorkspaceEntryOrigin::Exclude);
        }
    }

    // Scan for xtask-like crates; store (package_name, origin, manifest_path)
    let mut matches: Vec<(String, WorkspaceEntryOrigin, PathBuf)> = Vec::new();

    for (candidate_dir, origin) in candidates {
        let candidate_manifest = candidate_dir.join("Cargo.toml");
        if !candidate_manifest.is_file() {
            continue;
        }

        let src = fs::read_to_string(&candidate_manifest)
            .map_err(|e| format!("failed to read {}: {e}", candidate_manifest.display()))?;
        let doc = src
            .parse::<DocumentMut>()
            .map_err(|e| format!("failed to parse {}: {e}", candidate_manifest.display()))?;

        let package_name = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str());

        if let Some(name) = package_name
            && name.to_ascii_lowercase().starts_with("xtask")
        {
            matches.push((name.to_string(), origin, candidate_manifest));
        }
    }

    if matches.is_empty() {
        return Ok(None);
    }

    matches.sort_by(|a, b| a.0.cmp(&b.0));

    // Prefer exact "xtask"
    let chosen = if let Some(idx) = matches
        .iter()
        .position(|(n, _, _)| n.eq_ignore_ascii_case("xtask"))
    {
        matches.remove(idx)
    } else {
        matches.remove(0)
    };

    let (package, origin, manifest_path) = chosen;

    Ok(Some(match origin {
        WorkspaceEntryOrigin::Members => XtaskInvocation::WorkspaceMember { package },
        WorkspaceEntryOrigin::Exclude => XtaskInvocation::ManifestPath {
            manifest_path,
            package,
        },
    }))
}

fn find_subrepo_workspace_root(
    start: &Path,
    git_root: &Path,
    toolchain: Option<ToolchainOverride>,
) -> Result<Option<Workspace>, String> {
    let mut cur = start.to_path_buf();

    loop {
        // The root of the repository cannot be a subrepo
        if cur == *git_root {
            return Ok(None);
        }

        if let Some(xtask) = is_workspace(&cur)? {
            // subrepo dir name is the first path segment under git_root
            let rel = cur.strip_prefix(git_root).map_err(|_| {
                format!(
                    "internal error: {} is not under git root {}",
                    cur.display(),
                    git_root.display()
                )
            })?;

            let subrepo = rel
                .components()
                .next()
                .ok_or_else(|| {
                    "internal error: workspace root has empty relative path".to_string()
                })?
                .as_os_str()
                .to_string_lossy()
                .to_string();

            // Keep your convention for subrepo bin names.
            // If you want package-driven bin names, swap this to `xtask.package_name().to_string()`.
            let xtask_bin = format!("xtask-{subrepo}");

            return Ok(Some(
                Workspace {
                    git_root: git_root.to_path_buf(),
                    path: cur,
                    dir_name: subrepo,
                    xtask_bin,
                    xtask,
                    toolchain: None,
                }
                .with_toolchain(toolchain),
            ));
        }

        if !cur.pop() {
            return Ok(None);
        }
    }
}

fn list_subrepo_workspaces(
    git_root: &Path,
    toolchain: Option<ToolchainOverride>,
) -> Result<Vec<Workspace>, String> {
    let entries = fs::read_dir(git_root).map_err(|e| {
        format!(
            "failed to read git root directory listing {}: {e}",
            git_root.display()
        )
    })?;

    let mut subrepos = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let dir_name = entry.file_name().to_string_lossy().to_string();

        if let Some(xtask) = is_workspace(&path)? {
            // Keep your convention: xtask-<subrepo>
            let xtask_bin = format!("xtask-{dir_name}");

            subrepos.push(
                Workspace {
                    git_root: git_root.to_path_buf(),
                    path,
                    dir_name: dir_name.clone(),
                    xtask_bin,
                    xtask,
                    toolchain: None,
                }
                .with_toolchain(toolchain),
            );
        }
    }

    subrepos.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(subrepos)
}

fn select_subrepo_workspaces(
    git_root: &Path,
    selectors: &[String],
    toolchain: Option<ToolchainOverride>,
) -> Result<Vec<Workspace>, String> {
    let subrepos = list_subrepo_workspaces(git_root, toolchain)?;

    if subrepos.is_empty() {
        if selectors == ["all"] {
            return Err(format!(
                "xtask :all requires at least one subrepo workspace under git root.\n\
                 Git root: {}",
                git_root.display()
            ));
        }

        return Err(format!(
            "No xtask workspaces found under git root: {}",
            git_root.display()
        ));
    }

    select_subrepo_workspaces_from_list(&subrepos, selectors)
        .map(|selected| selected.into_iter().cloned().collect())
}

fn select_subrepo_workspaces_from_list<'a>(
    subrepos: &'a [Workspace],
    selectors: &[String],
) -> Result<Vec<&'a Workspace>, String> {
    if selectors.iter().any(|selector| selector == "all") {
        if selectors.len() != 1 {
            return Err(
                "Subrepo selector ':all' cannot be combined with other selectors.".to_string(),
            );
        }

        return Ok(subrepos.iter().collect());
    }

    let mut selected = Vec::new();
    for selector in selectors {
        let workspace = select_subrepo_workspace_from_list(subrepos, selector)?;
        if !selected
            .iter()
            .any(|selected: &&Workspace| selected.dir_name == workspace.dir_name)
        {
            selected.push(workspace);
        }
    }

    Ok(selected)
}

fn select_subrepo_workspace_from_list<'a>(
    subrepos: &'a [Workspace],
    selector: &str,
) -> Result<&'a Workspace, String> {
    // Exact selector:
    //
    //   :product-backend
    if let Some(ws) = subrepos.iter().find(|ws| ws.dir_name == selector) {
        return Ok(ws);
    }

    // Prefix selector:
    //
    //   :product
    //   :prod
    //
    // Keep the existing behavior before trying shorthand resolution.
    let prefix_matches: Vec<&Workspace> = subrepos
        .iter()
        .filter(|ws| ws.dir_name.starts_with(selector))
        .collect();

    match prefix_matches.len() {
        1 => return Ok(prefix_matches[0]),
        n if n > 1 => {
            let candidates = prefix_matches
                .iter()
                .map(|ws| ws.dir_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");

            return Err(format!(
                "Ambiguous subrepo selector '{}'. Matching candidates: {}",
                selector, candidates
            ));
        }
        _ => {}
    }

    // Shorthand selector:
    //
    //   product-backend -> :pb
    //   burn-central-app -> :bca
    //
    // The shorthand is accepted only when it resolves to exactly one subrepo.
    let normalized_selector = selector.to_ascii_lowercase();

    let shorthand_matches: Vec<&Workspace> = subrepos
        .iter()
        .filter(|ws| {
            subrepo_shorthand(&ws.dir_name)
                .as_deref()
                .is_some_and(|shorthand| shorthand == normalized_selector)
        })
        .collect();

    match shorthand_matches.len() {
        0 => Err(format!("No subrepo matches selector '{}'.", selector)),
        1 => Ok(shorthand_matches[0]),
        _ => {
            let candidates = shorthand_matches
                .iter()
                .map(|ws| {
                    let shorthand = subrepo_shorthand(&ws.dir_name)
                        .expect("subrepo shorthand should exist for a shorthand match");

                    format!("{} (:{})", ws.dir_name, shorthand)
                })
                .collect::<Vec<_>>()
                .join(", ");

            Err(format!(
                "Ambiguous subrepo shorthand selector '{}'. Matching candidates: {}",
                selector, candidates
            ))
        }
    }
}

fn subrepo_shorthand(name: &str) -> Option<String> {
    let shorthand = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter_map(|part| part.chars().next())
        .map(|c| c.to_ascii_lowercase())
        .collect::<String>();

    if shorthand.is_empty() {
        None
    } else {
        Some(shorthand)
    }
}

fn resolved_subrepo_shorthand(subrepos: &[Workspace], subrepo: &Workspace) -> Option<String> {
    let resolves_to_subrepo = |selector: &str| {
        select_subrepo_workspace_from_list(subrepos, selector)
            .is_ok_and(|resolved| resolved.dir_name == subrepo.dir_name)
    };

    match subrepo_shorthand(&subrepo.dir_name) {
        Some(shorthand) if resolves_to_subrepo(&shorthand) => return Some(shorthand),
        _ => {}
    }

    (1..=subrepo.dir_name.len())
        .filter(|&end| subrepo.dir_name.is_char_boundary(end))
        .map(|end| &subrepo.dir_name[..end])
        .find(|prefix| resolves_to_subrepo(prefix))
        .map(str::to_string)
}

fn show_all_help(
    git_root: &Path,
    args: &mut Vec<OsString>,
    toolchain: Option<ToolchainOverride>,
    backend: Option<BackendMode>,
) -> Result<ExitCode, String> {
    let selectors = args::take_subrepo_selectors(args);
    let cwd = env::current_dir().map_err(|e| format!("failed to read current directory: {e}"))?;

    if !selectors.is_empty() {
        let subrepos = select_subrepo_workspaces(git_root, &selectors, toolchain)?;
        if subrepos.len() == 1 {
            run_help_one(&subrepos[0], backend).map(ExitCode::from)
        } else {
            run_help_all(&subrepos, backend)
        }
    } else {
        // No selector, behavior depends on standard repo vs monorepo.
        let root_xtask = is_workspace(git_root)?;
        if let Some(xtask) = root_xtask {
            // Standard repo: help at git root
            let ws = Workspace {
                git_root: git_root.to_path_buf(),
                path: git_root.to_path_buf(),
                dir_name: "root".to_string(),
                xtask_bin: xtask.package_name().to_string(),
                xtask,
                toolchain,
            };
            run_help_one(&ws, backend).map(ExitCode::from)
        } else {
            // Monorepo:
            if let Some(ws) = find_subrepo_workspace_root(&cwd, git_root, toolchain)? {
                // if inside a subrepo workspace (any depth), show help for that subrepo.
                run_help_one(&ws, backend).map(ExitCode::from)
            } else {
                // At monorepo root we show help for all after confirmation
                let subrepos = list_subrepo_workspaces(git_root, toolchain)?;
                if subrepos.is_empty() {
                    return Err(format!(
                        "No xtask workspaces found under git root: {}",
                        git_root.display()
                    ));
                }

                if !confirm_dispatch_all()? {
                    return Ok(ExitCode::SUCCESS);
                }

                run_help_all(&subrepos, backend)
            }
        }
    }
}

fn run_help_all(subrepos: &[Workspace], backend: Option<BackendMode>) -> Result<ExitCode, String> {
    let mut first_failure: Option<u8> = None;

    for ws in subrepos {
        let code = run_help_one(ws, backend)?;
        if code != 0 && first_failure.is_none() {
            first_failure = Some(code);
        }
        eprintln!();
    }

    Ok(ExitCode::from(first_failure.unwrap_or(0)))
}

fn xtask_run_command(ws: &Workspace, target_dir: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    if let Some(toolchain) = ws.toolchain {
        cmd.arg(toolchain.as_rustup_arg());
    }
    apply_toolchain_env(&mut cmd, ws.toolchain);
    cmd.arg("run")
        .arg("--release")
        .arg("--target-dir")
        .arg(target_dir);

    match &ws.xtask {
        XtaskInvocation::WorkspaceMember { package } => {
            cmd.arg("--package").arg(package);
        }
        XtaskInvocation::ManifestPath { manifest_path, .. } => {
            cmd.arg("--manifest-path").arg(manifest_path);
        }
    }

    cmd.arg("--bin")
        .arg(&ws.xtask_bin)
        .env("XTASK_CLI", "1")
        .current_dir(&ws.path);

    if ws.dir_name != "root" {
        cmd.env("XTASK_MONOREPO", "1");
    }

    cmd
}

/// Resolve the requested mode before compiling the repository's xtask binary.
/// Feature-off repositories keep their existing behavior and do not read config.
fn workspace_backend(
    ws: &Workspace,
    explicit: Option<BackendMode>,
) -> Result<(BackendMode, Config), String> {
    let environment = env::var("XTASK_BUILD_BACKEND").ok();
    if explicit == Some(BackendMode::Cargo)
        || (explicit.is_none() && environment.as_deref() == Some("cargo"))
    {
        // A broken Bazel configuration must never prevent the Cargo escape hatch.
        return Ok((
            BackendMode::Cargo,
            Config::load(&ws.git_root, &ws.path).unwrap_or_default(),
        ));
    }
    let manifest = match &ws.xtask {
        XtaskInvocation::ManifestPath { manifest_path, .. } => manifest_path.clone(),
        XtaskInvocation::WorkspaceMember { package } => find_package_manifest(&ws.path, package)?,
    };
    let enabled = discover_bazel_feature(
        &manifest,
        ws.xtask.package_name(),
        ws.toolchain.map(|toolchain| match toolchain {
            ToolchainOverride::Nightly => "nightly",
        }),
    )
    .map_err(|error| format!("failed to detect xtask's Bazel feature: {error:#}"))?;
    if !enabled {
        let mode = bootstrap_mode(false, explicit, None, |name| env::var(name).ok())?;
        return Ok((mode, Config::default()));
    }
    let config = Config::load(&ws.git_root, &ws.path)
        .map_err(|error| format!("cannot load xtask configuration: {error:#}"))?;
    let mode = bootstrap_mode(enabled, explicit, config.build.backend, |name| {
        env::var(name).ok()
    })?;
    Ok((mode, config))
}

fn bootstrap_mode(
    enabled: bool,
    explicit: Option<BackendMode>,
    configured: Option<BackendMode>,
    environment: impl Fn(&str) -> Option<String>,
) -> Result<BackendMode, String> {
    if !enabled {
        return match explicit {
            Some(BackendMode::Bazel | BackendMode::Auto) => Err(
                "--bazel and --auto require the repository xtask's `bazel` Cargo feature".into(),
            ),
            _ => Ok(BackendMode::Cargo),
        };
    }
    let override_value = environment("XTASK_BUILD_BACKEND");
    let mode = resolve_mode(
        explicit,
        override_value.as_deref(),
        configured,
        BackendMode::Bazel,
    )
    .map_err(|error| error.to_string())?;
    let instrumented = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"]
        .into_iter()
        .filter_map(&environment)
        .any(|flags| flags.contains("instrument-coverage") || flags.contains("sanitizer"))
        || environment("LLVM_PROFILE_FILE").is_some();
    if instrumented {
        if mode == BackendMode::Bazel
            && (explicit.is_some() || override_value.is_some() || configured.is_some())
        {
            return Err("Bazel bootstrap does not support coverage or sanitizer instrumentation; select --cargo or --auto".into());
        }
        return Ok(BackendMode::Cargo);
    }
    Ok(mode)
}

fn apply_backend_env(command: &mut Command, explicit: Option<BackendMode>) {
    if let Some(mode) = explicit {
        command.env("XTASK_BUILD_BACKEND", mode_name(mode));
        command.env("XTASK_BUILD_BACKEND_CLI", mode_name(mode));
    }
}

fn mode_name(mode: BackendMode) -> &'static str {
    match mode {
        BackendMode::Cargo => "cargo",
        BackendMode::Bazel => "bazel",
        BackendMode::Auto => "auto",
    }
}

fn find_package_manifest(workspace: &Path, package: &str) -> Result<PathBuf, String> {
    let manifest = workspace.join("Cargo.toml");
    let source = fs::read_to_string(&manifest)
        .map_err(|error| format!("failed to read {}: {error}", manifest.display()))?;
    let doc = source
        .parse::<DocumentMut>()
        .map_err(|error| format!("failed to parse {}: {error}", manifest.display()))?;
    if doc
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        == Some(package)
    {
        return Ok(manifest);
    }
    let members = doc
        .get("workspace")
        .and_then(|w| w.get("members"))
        .ok_or_else(|| format!("no workspace members in {}", manifest.display()))?;
    for candidate in collect_workspace_dirs(workspace, members)? {
        let path = candidate.join("Cargo.toml");
        if !path.is_file() {
            continue;
        }
        let source = fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let doc = source
            .parse::<DocumentMut>()
            .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
        if doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            == Some(package)
        {
            return Ok(path);
        }
    }
    Err(format!(
        "cannot find the manifest for xtask package {package}"
    ))
}

/// The boolean is true for direct binary execution, false for `cargo run`.
fn prepared_xtask_command(
    ws: &Workspace,
    target_dir: &Path,
    explicit: Option<BackendMode>,
) -> Result<(Command, bool), String> {
    let (mode, config) = workspace_backend(ws, explicit)?;
    // Keep the ordinary Cargo-only wrapper invocation unchanged. Explicit modes
    // compile separately so bootstrap timing never includes the requested task.
    if mode == BackendMode::Cargo && explicit.is_none() && config.build.backend.is_none() {
        clean_legacy_dev_target(ws, target_dir)?;
        return Ok((xtask_run_command(ws, target_dir), false));
    }
    let package = ws.xtask.package_name();
    let mut cargo_args = vec![
        "build",
        "--release",
        "--package",
        package,
        "--bin",
        &ws.xtask_bin,
    ];
    if let Some(toolchain) = ws.toolchain {
        cargo_args.insert(0, toolchain.as_rustup_arg());
    }
    let manifest_arg;
    if let XtaskInvocation::ManifestPath { manifest_path, .. } = &ws.xtask {
        manifest_arg = manifest_path.to_string_lossy().into_owned();
        cargo_args.extend(["--manifest-path", &manifest_arg]);
    }
    let target_arg = target_dir.to_string_lossy();
    let mut request_env =
        std::collections::HashMap::from([("CARGO_TARGET_DIR", target_arg.as_ref())]);
    if ws.toolchain.is_some() {
        request_env.insert("RUSTUP_TOOLCHAIN", "nightly");
    }
    let request = BuildRequest::from_cargo_args(&cargo_args, &ws.path, Some(request_env))
        .map_err(|error| format!("cannot prepare xtask build: {error:#}"))?;
    let started = Instant::now();
    let decision = select(SelectionContext {
        mode,
        scope: SelectionScope::Bootstrap,
        request: &request,
        repository_root: &ws.git_root,
        workspace: bazel_workspace_path(ws),
        config: &config,
    });
    if env::var_os("XTASK_BACKEND_VERBOSE").is_some() {
        eprintln!(
            "🔧 xtask bootstrap: {} ({}; selection {:.3} ms)",
            match decision.backend {
                Backend::Cargo => "cargo",
                Backend::Bazel => "bazel",
            },
            decision.reason,
            decision.elapsed.as_secs_f64() * 1000.0,
        );
    }
    let binary = match decision.backend {
        Backend::Cargo => {
            clean_legacy_dev_target(ws, target_dir)?;
            cargo_xtask_binary(ws, target_dir)?;
            decision.record_success(started.elapsed());
            // Cargo sets target runners and dynamic-library search paths when
            // executing a binary. Preserve that behavior after the measured
            // build; full command latency includes this additional warm run.
            let mut command = xtask_run_command(ws, target_dir);
            apply_backend_env(&mut command, explicit);
            return Ok((command, false));
        }
        Backend::Bazel => {
            let engine =
                Engine::new_with_config_workspace(bazel_workspace_path(ws), &ws.git_root, &ws.path)
                    .map_err(|error| format!("cannot initialize Bazel: {error:#}"))?
                    .for_bootstrap();
            // The target directory above identifies Cargo's bootstrap state for
            // selection. It was synthesized by this wrapper and is not a native
            // compiler input; keep it out of Bazel's graph and action identities.
            let mut native_request = request.clone();
            native_request.env.remove("CARGO_TARGET_DIR");
            let binary = engine
                .build_binary(&native_request, package, &ws.xtask_bin)
                .map_err(|error| format!("Bazel xtask build failed: {error:#}"))?;
            eprintln!(
                "📦 Bazel artifact cache: {}",
                engine.paths().artifact_cache.display()
            );
            eprintln!("📦 Persistent xtask binary: {}", binary.display());
            binary
        }
    };
    decision.record_success(started.elapsed());
    let mut command = Command::new(binary);
    command.current_dir(&ws.path).env("XTASK_CLI", "1");
    apply_toolchain_env(&mut command, ws.toolchain);
    // Forward the requested mode, not the bootstrap decision. In auto mode the
    // task can make an independent decision using its own request and history.
    apply_backend_env(&mut command, explicit);
    if ws.dir_name != "root" {
        command.env("XTASK_MONOREPO", "1");
    }
    Ok((command, true))
}

fn cargo_xtask_binary(ws: &Workspace, target_dir: &Path) -> Result<PathBuf, String> {
    let run_command = xtask_run_command(ws, target_dir);
    let mut command = Command::new(run_command.get_program());
    let mut arguments = run_command
        .get_args()
        .map(OsStr::to_owned)
        .collect::<Vec<_>>();
    let operation = usize::from(ws.toolchain.is_some());
    arguments[operation] = OsString::from("build");
    command
        .args(arguments)
        .arg("--message-format=json-render-diagnostics")
        .current_dir(&ws.path)
        .stdout(Stdio::piped());
    for (key, value) in run_command.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot compile xtask with Cargo: {error}"))?;
    let stdout = child.stdout.take().expect("Cargo stdout was piped");
    let mut binary = None;
    let mut read_error = None;
    for line in BufReader::new(stdout).lines() {
        match line {
            Ok(line) => match serde_json::from_str::<serde_json::Value>(&line) {
                Ok(message) => {
                    if let Some(executable) = cargo_binary_artifact(&message, &ws.xtask_bin) {
                        binary = Some(executable);
                    }
                    if let Some(rendered) = message
                        .get("message")
                        .and_then(|value| value.get("rendered"))
                        .and_then(serde_json::Value::as_str)
                    {
                        eprint!("{rendered}");
                    }
                }
                Err(_) => eprintln!("{line}"),
            },
            Err(error) => {
                read_error = Some(error);
                break;
            }
        }
    }
    if read_error.is_some() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|error| format!("cannot wait for Cargo: {error}"))?;
    if let Some(error) = read_error {
        return Err(format!("cannot read Cargo output: {error}"));
    }
    if !status.success() {
        return Err(format!("Cargo xtask build failed: {status}"));
    }
    binary.ok_or_else(|| format!("Cargo did not report the executable for {}", ws.xtask_bin))
}

fn cargo_binary_artifact(message: &serde_json::Value, name: &str) -> Option<PathBuf> {
    if message.get("reason")?.as_str()? != "compiler-artifact"
        || message.get("target")?.get("name")?.as_str()? != name
        || !message
            .get("target")?
            .get("kind")?
            .as_array()?
            .iter()
            .any(|kind| kind.as_str() == Some("bin"))
    {
        return None;
    }
    message.get("executable")?.as_str().map(PathBuf::from)
}

fn bazel_workspace_path(ws: &Workspace) -> &Path {
    match &ws.xtask {
        XtaskInvocation::ManifestPath { manifest_path, .. } => {
            manifest_path.parent().unwrap_or(&ws.path)
        }
        XtaskInvocation::WorkspaceMember { .. } => &ws.path,
    }
}

fn run_cache_command(args: &[OsString]) -> Result<(), String> {
    use tracel_xtask_build::cache::{CacheOperation, manage_cache};
    let [operation] = args else {
        return Err("usage: xtask +cache <status|doctor|prune|clear|purge>".into());
    };
    let operation = match operation.to_str() {
        Some("status") => CacheOperation::Status,
        Some("doctor") => CacheOperation::Doctor,
        Some("prune") => CacheOperation::Prune,
        Some("clear") => CacheOperation::Clear,
        Some("purge") => CacheOperation::Purge,
        _ => return Err("usage: xtask +cache <status|doctor|prune|clear|purge>".into()),
    };
    let cwd = env::current_dir().map_err(|error| error.to_string())?;
    let root = git_repo_root().unwrap_or_else(|_| cwd.clone());
    let workspace = find_subrepo_workspace_root(&cwd, &root, None)?
        .map(|workspace| workspace.path)
        .unwrap_or_else(|| root.clone());
    let report = manage_cache(&root, &workspace, operation)
        .map_err(|error| format!("cache operation failed: {error:#}"))?;
    println!("{report}");
    Ok(())
}

fn run_help_one(ws: &Workspace, backend: Option<BackendMode>) -> Result<u8, String> {
    let is_subrepo = ws.dir_name != "root";
    let target_dir = xtask_target_dir(ws)?;

    if is_subrepo {
        emojis::print_run_header(&emojis::format_repo_label(&ws.dir_name));
    }

    eprintln!("🔧 Preparing xtask:{}...", ws.dir_name);
    let (mut cmd, direct) = prepared_xtask_command(ws, &target_dir, backend)?;
    if !direct {
        eprintln!("📦 Persistent cache: {}", target_dir.display());
        cmd.arg("--");
    }
    cmd.arg("--help").current_dir(&ws.path);

    let status = cmd.status().map_err(|e| {
        format!(
            "failed to execute cargo run ({} --help): {e}",
            ws.path.display()
        )
    })?;

    Ok(exit_code_u8_from_status(status))
}

fn exec_cargo_xtask_all(
    git_root: &Path,
    args: &[OsString],
    subrepos: &[Workspace],
    backend: Option<BackendMode>,
) -> Result<ExitCode, String> {
    let mut summary = DispatchSummary::new();

    for ws in subrepos {
        match exec_cargo_xtask(git_root, ws, args, backend) {
            Ok(0) => {
                summary.push(SubrepoExecutionResult::success(ws.dir_name.clone()));
            }
            Ok(code) => {
                summary.push(SubrepoExecutionResult::failure(ws.dir_name.clone(), code));
            }
            Err(err) => {
                eprintln!("error: {err}");
                summary.push(SubrepoExecutionResult::error(ws.dir_name.clone(), err));
            }
        }
    }

    summary.print();
    Ok(summary.final_exit_code())
}

fn exec_cargo_xtask(
    git_root: &Path,
    ws: &Workspace,
    args: &[OsString],
    backend: Option<BackendMode>,
) -> Result<u8, String> {
    let is_subrepo = ws.dir_name != "root";

    let target_dir = xtask_target_dir(ws)?;

    if is_subrepo {
        emojis::print_run_header(&emojis::format_repo_label(&ws.dir_name));
    };

    sync_workspace_dependencies(git_root, std::slice::from_ref(ws))?;

    eprintln!("🔧 Preparing xtask:{}...", ws.dir_name);
    let (mut cmd, direct) = prepared_xtask_command(ws, &target_dir, backend)?;
    if !direct {
        eprintln!("📦 Persistent cache: {}", target_dir.display());
        cmd.arg("--");
    }
    cmd.args(args).current_dir(&ws.path);

    let status = cmd
        .status()
        .map_err(|e| format!("failed to execute cargo run ({}): {e}", ws.path.display()))?;

    Ok(exit_code_u8_from_status(status))
}

fn update_cli() -> Result<ExitCode, String> {
    eprintln!("🔄 Updating xtask CLI...");

    let status = Command::new("cargo")
        .args(["install", "tracel-xtask-cli"])
        .status()
        .map_err(|e| format!("failed to execute cargo install tracel-xtask-cli: {e}"))?;

    Ok(ExitCode::from(exit_code_u8_from_status(status)))
}

fn exit_code_u8_from_status(status: std::process::ExitStatus) -> u8 {
    match status.code() {
        Some(code) if (0..=255).contains(&code) => code as u8,
        _ => 1,
    }
}

/// Try to retrieve xtask CLI binary name, otherwise fallback to xtask
fn cli_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|p| {
            std::path::Path::new(&p)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "xtask".to_string())
}

fn cli_help_header() {
    let name = cli_name();
    let version = env!("CARGO_PKG_VERSION");
    let authors = env!("CARGO_PKG_AUTHORS");
    let author = authors.split(',').next().unwrap_or(authors);
    eprintln!("{name} v{version} by {author}");
}

fn cli_help_fooder() {
    println!("LICENSE");
    println!("-------");
    println!("  This project is dual-licensed under the Apache 2.0 and MIT licenses.");
    println!("  You may choose either license when using, modifying, or distributing it.");
    println!();
    println!("  Repository: https://github.com/tracel-ai/xtask");
    println!("  See LICENSE-APACHE and LICENSE-MIT for full license texts.");
    println!();
}

fn show_xtask_cli_help(
    git_root: &Path,
    toolchain: Option<ToolchainOverride>,
) -> Result<ExitCode, String> {
    let cwd = env::current_dir().map_err(|e| format!("failed to read current directory: {e}"))?;
    let cli_name = cli_name();
    let root_xtask = is_workspace(git_root)?;
    let is_monorepo = root_xtask.is_none();

    cli_help_header();
    println!();
    println!("A transparent wrapper around `cargo xtask` alias for standard repos and monorepos.");
    println!("It discovers xtask workspaces and dispatches your command to the right place.");
    println!();

    println!("USAGE");
    println!("-----");
    println!(
        "  {cli_name} [+nightly|+n] [--cargo|--bazel|--auto] [:<subrepo> ...|:all] [<xtask args...>]"
    );
    println!("  {cli_name} [+nightly|+n] [--cargo|--bazel|--auto] +clean");
    println!("  {cli_name} +cache <status|doctor|prune|clear|purge>");
    println!("  {cli_name} +skill");
    println!("  {cli_name} +sync");
    println!("  {cli_name} +update");
    println!();

    println!("BEHAVIOR");
    println!("--------");
    println!("  - With a selector:");
    println!("      :<subrepo>  Runs xtask in that subrepo workspace. Repeat to select multiple.");
    println!("      :all        Runs xtask in all subrepos.");
    println!("  - Without a selector:");
    println!("      Standard repo: runs xtask at the git root.");
    println!("      Monorepo: if you're inside a subrepo, runs in that subrepo context,");
    println!("                otherwise prompts then run the command in all the subrepos.");
    println!();

    println!("BUILD MODES");
    println!("-----------");
    println!("  --cargo  Compile the xtask and supported tasks with Cargo.");
    println!("  --bazel  Force Bazel; requires the repository xtask's bazel Cargo feature.");
    println!("  --auto   Choose separately for xtask compilation and each build request.");
    println!("           Requires the bazel Cargo feature; unfamiliar requests favor Cargo.");
    println!("  Modes are mutually exclusive and may appear anywhere before `--`.");
    println!("  Precedence: flag, XTASK_BUILD_BACKEND, [build].backend in xtask.toml, default.");
    println!("  Without an override, existing Cargo/Bazel feature behavior is preserved.");
    println!("  XTASK_BACKEND_VERBOSE=1 explains backend selection.");
    println!();

    println!("SPECIAL COMMANDS");
    println!("----------------");
    println!("  - `+nightly`  Selects nightly for compiling xtask and running its task.");
    println!("  - `+n`        Short alias for `+nightly`.");
    println!("  - `+clean`    Cleans outputs for the selected backend.");
    println!("                In a monorepo, applies to every discovered subrepo.");
    println!("                Use `+n +clean` to clean the nightly cache instead.");
    println!(
        "                Cargo mode cleans the persistent xtask target; Bazel mode cleans native"
    );
    println!("                workspace outputs. Both preserve the shared Bazel artifact cache.");
    println!(
        "                `--auto +clean` removes both backends' outputs, keeping shared artifacts."
    );
    println!("  - `+cache`    Inspects or manages the shared Bazel artifact cache.");
    println!(
        "                `clear` explicitly removes cached artifacts; ordinary cleaning keeps them."
    );
    println!("  - `+sync`     Syncs dependencies in the root repo or every subrepo");
    println!("                in both directions, then updates Cargo.lock without compiling.");
    println!("  - `+update`   Updates the installed CLI with `cargo install tracel-xtask-cli`.");
    match toolchain {
        Some(toolchain) => {
            println!(
                "  - Current toolchain override: {}",
                toolchain.display_name()
            );
        }
        None => {
            println!("  - Current toolchain override: none");
        }
    }
    println!();

    println!("PERSISTENT XTASK CACHE");
    println!("----------------------");
    println!("  Cargo xtasks compile into an external Cargo target; Bazel keeps separate outputs.");
    println!("  Cargo's release profile keeps each persistent build compact.");
    println!("  Layout:");
    println!("    ~/.cache/xtask/targets/v1/<clone-parent>/<repository>/");
    println!("      [<workspace>/]<xtask-package>/<toolchain>");
    println!("  `<workspace>` is present only for monorepo subrepos.");
    println!("  `<toolchain>` is `default` normally and `nightly` with `+n`.");
    println!("  An ordinary project `cargo clean` does not remove this external target.");
    println!("  Use `+clean` or `+n +clean` to remove the corresponding cached build.");
    println!();

    println!("HELP");
    println!("----");
    println!("  - `{cli_name}`                   Shows this screen.");
    println!("  - `{cli_name} --help`            Shows underlying xtask help (transparent mode).");
    println!("  - `{cli_name} <command> --help`  Shows help of <command>.");
    println!("  - `{cli_name} +skill`            Prints agent-oriented instructions for xtask.");
    println!("  - `{cli_name} +clean`            Cleans the persistent xtask cache.");
    println!(
        "  - `{cli_name} +sync`             Syncs dependencies without running an xtask command."
    );
    println!("  - `{cli_name} +update`           Updates the installed xtask CLI.");
    println!();

    if !is_monorepo {
        let xtask_pkg = root_xtask
            .as_ref()
            .map(|x| x.package_name().to_string())
            .unwrap_or_else(|| "xtask".to_string());

        println!("CONTEXT");
        println!("-------");
        println!("  Current Repository mode: standard repository");
        println!("  Git root: {}", git_root.display());
        println!("  Xtask package: {xtask_pkg}");
        println!();

        println!("EXAMPLES");
        println!("--------");
        println!("  {cli_name} build");
        println!("      Run the `build` xtask command at the repository root.");
        println!("      Equivalent to `cargo xtask build`.");
        println!();
        println!("  {cli_name} test all");
        println!("      Run the `test` xtask command with argument `all`.");
        println!("      Arguments are forwarded transparently to xtask.");
        println!();
        println!("  {cli_name} fix -y all");
        println!("      Run the `fix` xtask command, auto-confirming prompts (`-y`),");
        println!("      and applying fixes to all supported targets.");
        println!();
        println!("  {cli_name} +nightly test --miri");
        println!("      Run the `test` xtask command through the nightly toolchain.");
        println!();
        println!("  {cli_name} +clean");
        println!("      Clean the default persistent xtask target with `cargo clean`.");
        println!();
        println!("  {cli_name} +n +clean");
        println!("      Clean the nightly persistent xtask target.");
        println!();
        cli_help_fooder();
        return Ok(ExitCode::SUCCESS);
    }

    // Monorepo context
    let subrepos = list_subrepo_workspaces(git_root, toolchain)?;
    let located = find_subrepo_workspace_root(&cwd, git_root, toolchain)?;

    // Pick real example subrepos found in this context.
    let ex1 = subrepos
        .first()
        .map(|ws| ws.dir_name.as_str())
        .unwrap_or("backend");
    let ex2 = subrepos
        .get(1)
        .map(|ws| ws.dir_name.as_str())
        .unwrap_or("frontend");

    println!("CONTEXT");
    println!("-------");
    println!("  Git root: {}", git_root.display());
    println!("  Current Repository mode: monorepo");
    match located {
        Some(ws) => {
            println!("  Current location: inside subrepo `{}`", ws.dir_name);
            println!("  Current xtask package: {}", ws.xtask.package_name());
        }
        None => {
            if cwd == git_root {
                println!("  Current location: monorepo root");
            } else {
                println!("  Current location: outside a recognized subrepo workspace");
            }
        }
    }
    println!();

    println!("SUBREPOS");
    println!("--------");
    if subrepos.is_empty() {
        println!("  (none found)");
    } else {
        for ws in &subrepos {
            let shorthand = resolved_subrepo_shorthand(&subrepos, ws)
                .map(|shorthand| format!(":{shorthand}"))
                .unwrap_or_else(|| "-".to_string());

            println!(
                "  - {:<16}  shorthand: {:<8}  xtask: {:<12}",
                ws.dir_name,
                shorthand,
                ws.xtask.package_name(),
            );
        }
    }
    println!();

    println!("EXAMPLES");
    println!("--------");
    println!("  {cli_name} :{ex1} build");
    println!("      Run `build` in the `{ex1}` subrepo, regardless of current directory within");
    println!("      the monorepo.");
    println!();
    println!("  {cli_name} :{ex2} test all");
    println!("      Run both unit and integration tests scoped to the `{ex2}` subrepo only.");
    println!();
    println!("  {cli_name} :{ex1} :{ex2} check all");
    println!("      Run all checks in the `{ex1}` and `{ex2}` subrepos only.");
    println!();
    println!("  {cli_name} +n :{ex1} test --miri");
    println!("      Run xtask in `{ex1}` through the nightly toolchain.");
    println!();
    println!("  {cli_name} :all fix -y all");
    println!("      Run all available fixes (lint, format, audit, ...) across all subrepos,");
    println!("      auto-confirming prompts and applying fixes everywhere.");
    println!();
    println!("  {cli_name} :all build");
    println!("      Run `build` xtask command in every subrepo, regardless of current");
    println!("      directory within the monorepo.");
    println!();
    println!("  {cli_name} +sync");
    println!("      Sync `Dependencies.toml` with every subrepo in both directions without");
    println!("      compiling or running any repository-local xtask command.");
    println!();
    println!("  {cli_name} +clean");
    println!("      Clean the default persistent xtask target for every discovered subrepo.");
    println!();
    println!("  {cli_name} +n +clean");
    println!("      Clean the nightly persistent xtask target for every discovered subrepo.");
    println!();

    println!("NOTES");
    println!("-----");
    println!(
        "  - If `Dependencies.toml` exists at the monorepo root, xtask will sync dependency specs"
    );
    println!("    before running subrepo commands.");
    println!(
        "  - This wrapper is designed to remain transparent: it forwards your arguments to the"
    );
    println!("    underlying xtask binary in the selected workspace(s).");
    println!("  - Subrepo selectors also support unambiguous shorthands, for example");
    println!("    `product-backend` can be selected with `:pb`.");
    println!("  - Repeat selectors to run the same command in multiple chosen subrepos.");
    println!();

    cli_help_fooder();
    Ok(ExitCode::SUCCESS)
}
