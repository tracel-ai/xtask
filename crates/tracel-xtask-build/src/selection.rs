//! Conservative backend selection from bounded, local performance hints.
//!
//! These fingerprints are not action cache keys. The chosen backend always
//! validates every input and executes the requested build or tests normally.
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{BuildOperation, BuildRequest, cache::CachePaths, config::Config};

const MAX_HISTORY: usize = 128;
const MAX_HISTORY_BYTES: u64 = 512 * 1024;
const MAX_AGE_SECONDS: u64 = 7 * 24 * 60 * 60;
const MAX_CHANGED_FILES: usize = 512;
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const SNAPSHOT_BUDGET: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendMode {
    Cargo,
    Bazel,
    Auto,
}

impl FromStr for BackendMode {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "cargo" => Ok(Self::Cargo),
            "bazel" => Ok(Self::Bazel),
            "auto" => Ok(Self::Auto),
            _ => bail!("build backend must be cargo, bazel, or auto"),
        }
    }
}

impl fmt::Display for BackendMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cargo => "cargo",
            Self::Bazel => "bazel",
            Self::Auto => "auto",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Cargo,
    Bazel,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cargo => "cargo",
            Self::Bazel => "bazel",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelectionScope {
    Bootstrap,
    Build,
}

/// The caller must pass request-local environment overrides ahead of inherited
/// environment. An explicit flag bypasses invalid lower-priority values.
pub fn resolve_mode(
    explicit: Option<BackendMode>,
    env_override: Option<&str>,
    configured: Option<BackendMode>,
    default: BackendMode,
) -> Result<BackendMode> {
    if let Some(mode) = explicit {
        return Ok(mode);
    }
    if let Some(value) = env_override {
        return value.parse();
    }
    Ok(configured.unwrap_or(default))
}

pub struct SelectionContext<'a> {
    pub mode: BackendMode,
    pub scope: SelectionScope,
    pub request: &'a BuildRequest,
    pub repository_root: &'a Path,
    pub workspace: &'a Path,
    pub config: &'a Config,
}

#[derive(Debug)]
pub struct BackendDecision {
    pub backend: Backend,
    pub reason: &'static str,
    /// Includes fingerprinting and history access, never compilation.
    pub elapsed: Duration,
    observation: Option<Observation>,
    verbose: bool,
}

impl BackendDecision {
    pub fn cargo(reason: &'static str) -> Self {
        Self::fixed(Backend::Cargo, reason)
    }
    pub fn bazel(reason: &'static str) -> Self {
        Self::fixed(Backend::Bazel, reason)
    }
    fn fixed(backend: Backend, reason: &'static str) -> Self {
        Self {
            backend,
            reason,
            elapsed: Duration::ZERO,
            observation: None,
            verbose: std::env::var("XTASK_BACKEND_VERBOSE").as_deref() == Ok("1"),
        }
    }

    /// Record only successful complete invocations. Recording is best-effort:
    /// unavailable history never changes the build result. A concurrent source
    /// edit during compilation prevents this sample from becoming restore evidence.
    pub fn record_success(&self, elapsed: Duration) {
        let record_started = Instant::now();
        let Some(observation) = &self.observation else {
            return;
        };
        if elapsed.is_zero() || !elapsed.as_secs_f64().is_finite() {
            history_diagnostic(
                self.verbose,
                "skipped: elapsed build time is unavailable",
                record_started.elapsed(),
            );
            return;
        }
        match source_snapshots_diagnostic(&observation.source_roots, self.verbose) {
            None => {
                history_diagnostic(
                    self.verbose,
                    "skipped: post-build source snapshot unavailable (unsupported source or scan budget exceeded)",
                    record_started.elapsed(),
                );
                return;
            }
            Some(source) if source != observation.source => {
                history_diagnostic(
                    self.verbose,
                    "skipped: source changed during execution",
                    record_started.elapsed(),
                );
                return;
            }
            Some(_) => {}
        }
        match update_history(observation, self.backend, elapsed) {
            Ok(true) => history_diagnostic(
                self.verbose,
                match self.backend {
                    Backend::Cargo => "recorded Cargo timing; post-build source snapshot confirmed",
                    Backend::Bazel => "recorded Bazel timing; post-build source snapshot confirmed",
                },
                record_started.elapsed(),
            ),
            Ok(false) => history_diagnostic(
                self.verbose,
                "skipped: another writer holds the history lock",
                record_started.elapsed(),
            ),
            Err(_) => history_diagnostic(
                self.verbose,
                "skipped: history storage is unavailable",
                record_started.elapsed(),
            ),
        }
    }
}

#[derive(Debug)]
struct Observation {
    path: PathBuf,
    source_roots: Vec<PathBuf>,
    request: String,
    source: String,
    cargo_target: PathBuf,
}

/// No probe performs a build, generates the native graph, contacts a cache, or
/// provisions Bazel. Explicit modes always win even if hints are unavailable.
pub fn select(context: SelectionContext<'_>) -> BackendDecision {
    let started = Instant::now();
    let mut decision = match context.mode {
        BackendMode::Cargo => BackendDecision::cargo("explicit Cargo preference"),
        BackendMode::Bazel => BackendDecision::bazel("explicit Bazel preference"),
        BackendMode::Auto => {
            BackendDecision::cargo("no matching successful native build; prefer Cargo")
        }
    };
    decision.verbose = context
        .request
        .env
        .get("XTASK_BACKEND_VERBOSE")
        .map(|value| value == "1")
        .unwrap_or(decision.verbose);
    // Clean scope is handled explicitly by the caller. Never select cleanup
    // targets from performance hints, and never record cleanup as compilation.
    if context.request.operation == BuildOperation::Clean {
        if context.mode == BackendMode::Auto {
            decision.reason = "clean has explicit scope; no performance selection";
        }
        decision.elapsed = started.elapsed();
        return decision;
    }
    let observation = match observation(&context, decision.verbose) {
        Ok(observation) => observation,
        Err(reason) => {
            history_diagnostic(decision.verbose, reason, started.elapsed());
            if context.mode == BackendMode::Auto {
                decision.reason = "source or build identity unavailable; prefer Cargo";
            }
            decision.elapsed = started.elapsed();
            return decision;
        }
    };
    if context.mode == BackendMode::Auto {
        let history = read_history(&observation.path).unwrap_or_default();
        let (backend, reason) = choose(&history, &observation, now());
        decision.backend = backend;
        decision.reason = reason;
    }
    decision.observation = Some(observation);
    decision.elapsed = started.elapsed();
    decision
}

fn history_diagnostic(enabled: bool, message: &'static str, elapsed: Duration) {
    if enabled {
        // The standalone CLI does not install a log facade subscriber. Direct
        // stderr keeps requested diagnostics visible in every entry point.
        eprintln!(
            "xtask backend history: {message}; {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

fn observation(
    context: &SelectionContext<'_>,
    verbose: bool,
) -> std::result::Result<Observation, &'static str> {
    let source_roots = source_roots_diagnostic(context.repository_root, verbose)
        .ok_or("disabled: dependency source discovery unavailable (unsupported source or scan budget exceeded)")?;
    let source = source_snapshots_diagnostic(&source_roots, verbose)
        .ok_or("disabled: initial source snapshot unavailable (unsupported source or scan budget exceeded)")?;
    observation_identity(context, source_roots, source)
        .ok_or("disabled: workspace, compiler, or cache identity unavailable")
}

fn observation_identity(
    context: &SelectionContext<'_>,
    source_roots: Vec<PathBuf>,
    source: String,
) -> Option<Observation> {
    let workspace = context.workspace.canonicalize().ok()?;
    let mut request = context.request.clone();
    // Mode controls do not affect compiler outputs or prediction identity.
    request.env.retain(|key, _| !routing_key(key));
    let mut environment: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.to_str()?;
            relevant_env(key).then(|| Some((key.to_owned(), value.to_str()?.to_owned())))?
        })
        .collect();
    environment.extend(request.env.clone());
    let cargo_target = environment
        .get("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                request.cwd.join(path)
            }
        })
        .unwrap_or_else(|| workspace.join("target"));
    let inherited_rustc = std::env::var("RUSTC").ok();
    let compiler =
        installed_compiler_identity(&request, Command::new("rustup"), inherited_rustc.as_deref())?;
    normalize_toolchain_identity(&mut request, &mut environment, &compiler);
    let paths = CachePaths::new(context.config, &workspace).ok()?;
    let mut digest = Sha256::new();
    hash_part(&mut digest, b"xtask-selection-v1");
    hash_part(&mut digest, env!("CARGO_PKG_VERSION").as_bytes());
    hash_part(&mut digest, &serde_json::to_vec(&context.scope).ok()?);
    hash_part(&mut digest, workspace.as_os_str().as_encoded_bytes());
    hash_part(&mut digest, &serde_json::to_vec(&request).ok()?);
    hash_part(&mut digest, &serde_json::to_vec(&environment).ok()?);
    hash_part(&mut digest, &compiler.version);
    hash_part(
        &mut digest,
        format!("{:?}", context.config.bazel).as_bytes(),
    );
    hash_part(
        &mut digest,
        paths.workspace_root.as_os_str().as_encoded_bytes(),
    );
    hash_part(
        &mut digest,
        paths.artifact_cache.as_os_str().as_encoded_bytes(),
    );
    hash_part(&mut digest, cargo_target.as_os_str().as_encoded_bytes());
    let checkout = hex_digest(workspace.as_os_str().as_encoded_bytes());
    Some(Observation {
        path: paths
            .root
            .parent()?
            .join("selection/v1")
            .join(format!("{checkout}.json")),
        source_roots,
        request: format!("{:x}", digest.finalize()),
        source,
        cargo_target,
    })
}

struct CompilerIdentity {
    compiler: PathBuf,
    toolchain_root: PathBuf,
    version: Vec<u8>,
}

/// Resolve installed toolchains only. A Cargo-run child may expand a shorthand
/// toolchain name or inject the default; those spellings are equivalent only
/// after rustup resolves them to the same installed compiler and toolchain root.
fn installed_compiler_identity(
    request: &BuildRequest,
    mut resolver: Command,
    inherited_rustc: Option<&str>,
) -> Option<CompilerIdentity> {
    let rustc = request
        .env
        .get("RUSTC")
        .map(String::as_str)
        .or(inherited_rustc);
    if rustc.is_some_and(|value| !value.is_empty() && value != "rustc") {
        // Custom compilers need their own identity protocol. Keep the exact
        // Cargo execution intact and decline performance hints conservatively.
        return None;
    }
    resolver.arg("which");
    if let Some(toolchain) = &request.toolchain {
        resolver.args(["--toolchain", toolchain]);
    }
    let output = resolver
        .arg("rustc")
        .current_dir(&request.cwd)
        .envs(&request.env)
        // Apply this last: a request-local env must not permit provisioning.
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let installed = PathBuf::from(std::str::from_utf8(&output.stdout).ok()?.trim());
    if !installed.is_absolute() || !installed.is_file() {
        return None;
    }
    // Two toolchains can share a rustc executable while carrying distinct std
    // libraries. Keep the resolved installation root in their identity too.
    let toolchain_root = installed.parent()?.parent()?.canonicalize().ok()?;
    let compiler = installed.canonicalize().ok()?;
    let version = Command::new(&compiler)
        .args(["--version", "--verbose"])
        .current_dir(&request.cwd)
        .envs(&request.env)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !version.status.success() || version.stdout.is_empty() {
        return None;
    }
    Some(CompilerIdentity {
        compiler,
        toolchain_root,
        version: version.stdout,
    })
}

/// Only a private fingerprint clone is normalized; actual build arguments and
/// environment remain exactly as requested by the caller.
fn normalize_toolchain_identity(
    request: &mut BuildRequest,
    environment: &mut BTreeMap<String, String>,
    compiler: &CompilerIdentity,
) {
    let mut hash = Sha256::new();
    hash_part(&mut hash, compiler.compiler.as_os_str().as_encoded_bytes());
    hash_part(
        &mut hash,
        compiler.toolchain_root.as_os_str().as_encoded_bytes(),
    );
    hash_part(&mut hash, &compiler.version);
    request.toolchain = Some(format!("installed:{:x}", hash.finalize()));
    request.env.remove("RUSTUP_TOOLCHAIN");
    environment.remove("RUSTUP_TOOLCHAIN");
}

fn routing_key(key: &str) -> bool {
    matches!(
        key,
        "XTASK_BUILD_BACKEND"
            | "XTASK_BUILD_BACKEND_CLI"
            | "XTASK_BACKEND_EXPLAIN"
            | "XTASK_BACKEND_MODE"
            | "XTASK_BACKEND_VERBOSE"
    )
}

fn relevant_env(key: &str) -> bool {
    matches!(
        key,
        "RUSTFLAGS"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "RUSTDOCFLAGS"
            | "CARGO_ENCODED_RUSTDOCFLAGS"
            | "RUSTC"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "RUSTUP_TOOLCHAIN"
            | "CARGO_TARGET_DIR"
            | "CARGO_BUILD_TARGET"
            | "CARGO_BUILD_JOBS"
            | "CARGO_INCREMENTAL"
            | "CARGO_HOME"
            | "RUSTUP_HOME"
            | "CC"
            | "CXX"
            | "AR"
            | "LD"
            | "CFLAGS"
            | "CXXFLAGS"
            | "LDFLAGS"
            | "SDKROOT"
            | "MACOSX_DEPLOYMENT_TARGET"
    ) || key.starts_with("CARGO_PROFILE_")
        || key.starts_with("CARGO_TARGET_")
}

fn hash_part(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}
fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn git_output(repository: &Path, args: &[&str]) -> Option<Vec<u8>> {
    Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
}

/// Include local path dependency repositories, especially the external xtask
/// source used to bootstrap a consumer. Unknown/non-Git sources disable hints.
#[cfg(test)]
fn source_roots(repository: &Path) -> Option<Vec<PathBuf>> {
    source_roots_diagnostic(repository, false)
}

fn source_roots_diagnostic(repository: &Path, verbose: bool) -> Option<Vec<PathBuf>> {
    let started = Instant::now();
    let repository = repository.canonicalize().ok()?;
    let mut pending = vec![repository.clone()];
    let mut queued = BTreeSet::from([repository]);
    let mut dependencies = BTreeSet::new();
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut total = 0usize;
    while let Some(repository) = pending.pop() {
        // Pending paths have already been canonicalized. An external symlink
        // therefore cannot hide behind the spelling of a known repository.
        if roots.iter().any(|root| repository.starts_with(root)) {
            continue;
        }
        if !scan_within_budget(
            started,
            verbose,
            "dependency discovery time budget exceeded",
        ) || roots.len() > 16
        {
            return None;
        }
        let root = git_output(&repository, &["rev-parse", "--show-toplevel"])?;
        let root = PathBuf::from(std::str::from_utf8(&root).ok()?.trim())
            .canonicalize()
            .ok()?;
        if !roots.insert(root.clone()) {
            continue;
        }
        let files = git_output(
            &root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                "Cargo.toml",
                "**/Cargo.toml",
            ],
        )?;
        if files.len() > MAX_HISTORY_BYTES as usize {
            return None;
        }
        let manifests: BTreeSet<_> = files
            .split(|byte| *byte == 0)
            .filter(|file| !file.is_empty())
            .collect();
        for file in manifests {
            if !scan_within_budget(
                started,
                verbose,
                "dependency discovery time budget exceeded",
            ) {
                return None;
            }
            let manifest = root.join(std::str::from_utf8(file).ok()?);
            if !manifest.exists() {
                continue;
            }
            let bytes = fs::read(&manifest).ok()?;
            total = total.checked_add(bytes.len())?;
            if total > MAX_SOURCE_BYTES {
                return None;
            }
            let parsed = toml::from_str::<toml::Value>(std::str::from_utf8(&bytes).ok()?).ok()?;
            let mut paths = Vec::new();
            collect_dependency_paths(&parsed, &mut paths);
            for path in paths {
                let dependency = manifest.parent()?.join(path);
                // Workspace declarations repeat the same paths in many member
                // manifests; resolve each spelling only once in this scan.
                if !dependencies.insert(dependency.clone()) {
                    continue;
                }
                if dependencies.len() > 8192 {
                    return None;
                }
                // Canonicalize before lexical normalization so a symlink/..
                // sequence retains its actual filesystem meaning.
                let dependency = match dependency.canonicalize() {
                    Ok(path) => path,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        let normalized = normalize_path(&dependency)?;
                        if normalized.starts_with(&root) && !has_symlink_component(&dependency) {
                            // Inactive missing internal dependencies are covered
                            // by this repository's snapshot.
                            continue;
                        }
                        return None;
                    }
                    Err(_) => return None,
                };
                if !roots.iter().any(|root| dependency.starts_with(root))
                    && queued.insert(dependency.clone())
                {
                    pending.push(dependency);
                }
            }
        }
    }
    Some(roots.into_iter().collect())
}

fn has_symlink_component(path: &Path) -> bool {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        if fs::symlink_metadata(&prefix).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn normalize_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    Some(normalized)
}

fn collect_dependency_paths(value: &toml::Value, paths: &mut Vec<PathBuf>) {
    if let Some(table) = value.as_table() {
        for (key, value) in table {
            if matches!(
                key.as_str(),
                "dependencies" | "dev-dependencies" | "build-dependencies" | "patch" | "replace"
            ) {
                collect_paths(value, paths);
            } else if value.is_table() {
                collect_dependency_paths(value, paths);
            }
        }
    }
}
fn collect_paths(value: &toml::Value, paths: &mut Vec<PathBuf>) {
    if let Some(table) = value.as_table() {
        if let Some(path) = table.get("path").and_then(toml::Value::as_str) {
            paths.push(path.into());
        }
        for value in table.values() {
            collect_paths(value, paths);
        }
    }
}
#[cfg(test)]
fn source_snapshots(roots: &[PathBuf]) -> Option<String> {
    source_snapshots_diagnostic(roots, false)
}

fn source_snapshots_diagnostic(roots: &[PathBuf], verbose: bool) -> Option<String> {
    let mut hash = Sha256::new();
    for root in roots {
        hash_part(&mut hash, root.as_os_str().as_encoded_bytes());
        hash_part(
            &mut hash,
            source_snapshot_diagnostic(root, verbose)?.as_bytes(),
        );
    }
    Some(format!("{:x}", hash.finalize()))
}

/// Bounded Git worktree hint: HEAD plus current bytes of tracked modifications
/// and unignored untracked files. Unsupported repositories and symlink changes
/// fall back to Cargo. Ignored, external and dynamic build-script inputs remain
/// the backend's responsibility; this must never be treated as an action key.
#[cfg(test)]
fn source_snapshot(repository: &Path) -> Option<String> {
    source_snapshot_diagnostic(repository, false)
}

fn scan_within_budget(started: Instant, verbose: bool, reason: &'static str) -> bool {
    let elapsed = started.elapsed();
    if elapsed > SNAPSHOT_BUDGET {
        history_diagnostic(verbose, reason, elapsed);
        false
    } else {
        true
    }
}

fn source_snapshot_diagnostic(repository: &Path, verbose: bool) -> Option<String> {
    let started = Instant::now();
    let root = git_output(repository, &["rev-parse", "--show-toplevel"])?;
    let root = PathBuf::from(std::str::from_utf8(&root).ok()?.trim());
    let head = git_output(repository, &["rev-parse", "HEAD"])?;
    let status = git_output(
        repository,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if !scan_within_budget(started, verbose, "source snapshot time budget exceeded")
        || status.len() > MAX_HISTORY_BYTES as usize
    {
        return None;
    }
    let mut hash = Sha256::new();
    hash_part(&mut hash, &head);
    let mut entries = status
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty());
    let mut paths = Vec::new();
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            return None;
        }
        let path = std::str::from_utf8(&entry[3..]).ok()?;
        // The source bytes matter, not whether a change is staged.
        paths.push(path.to_owned());
        if matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C') {
            paths.push(std::str::from_utf8(entries.next()?).ok()?.to_owned());
        }
    }
    paths.sort();
    paths.dedup();
    if paths.len() > MAX_CHANGED_FILES {
        return None;
    }
    let mut total = 0usize;
    for path in paths {
        if !scan_within_budget(started, verbose, "source snapshot time budget exceeded") {
            return None;
        }
        let relative = Path::new(&path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return None;
        }
        let absolute = root.join(relative);
        hash_part(&mut hash, path.as_bytes());
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hash_part(&mut hash, b"missing");
                continue;
            }
            Err(_) => return None,
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return None;
        }
        total = total.checked_add(usize::try_from(metadata.len()).ok()?)?;
        if total > MAX_SOURCE_BYTES {
            return None;
        }
        let mut bytes = fs::read(&absolute).ok()?;
        if relative
            .file_name()
            .is_some_and(|name| name == "xtask.toml")
        {
            // A default-mode change must not invalidate otherwise identical hints.
            if let Ok(mut value) = toml::from_str::<toml::Value>(std::str::from_utf8(&bytes).ok()?)
            {
                if let Some(build) = value.get_mut("build").and_then(toml::Value::as_table_mut) {
                    build.remove("backend");
                    if build.is_empty() {
                        value.as_table_mut()?.remove("build");
                    }
                }
                bytes = value.to_string().into_bytes();
            }
        }
        hash_part(&mut hash, &bytes);
    }
    if !scan_within_budget(started, verbose, "source snapshot time budget exceeded") {
        return None;
    }
    Some(format!("{:x}", hash.finalize()))
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    #[serde(default)]
    records: Vec<Record>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    request: String,
    source: String,
    backend: Backend,
    seconds: f64,
    updated: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn read_history(path: &Path) -> Result<History> {
    if fs::symlink_metadata(path)?.file_type().is_symlink()
        || fs::metadata(path)?.len() > MAX_HISTORY_BYTES
    {
        bail!("invalid backend history");
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn choose(history: &History, observation: &Observation, time: u64) -> (Backend, &'static str) {
    let valid: Vec<_> = history
        .records
        .iter()
        .filter(|record| {
            record.request == observation.request
                && time.saturating_sub(record.updated) < MAX_AGE_SECONDS
                && record.seconds.is_finite()
                && record.seconds > 0.0
        })
        .collect();
    let matching: Vec<_> = valid
        .iter()
        .copied()
        .filter(|record| record.source == observation.source)
        .collect();
    let cargo = recent_median(&matching, Backend::Cargo);
    let bazel = recent_median(&matching, Backend::Bazel);
    let Some(bazel) = bazel else {
        return (
            Backend::Cargo,
            "fresh or unproven inputs; prefer incremental Cargo",
        );
    };
    let latest = valid.last();
    let reverted = latest.is_some_and(|record| record.source != observation.source);
    let cargo_is_stale = valid
        .iter()
        .rev()
        .find(|record| record.backend == Backend::Cargo)
        .is_some_and(|record| record.source != observation.source);
    if reverted || cargo_is_stale || !observation.cargo_target.exists() {
        return (
            Backend::Bazel,
            "previously successful native inputs; try Bazel cache restoration",
        );
    }
    if let Some(cargo) = cargo {
        // Require a meaningful advantage before switching a warm backend.
        if bazel < cargo * 0.8 && cargo - bazel > 0.05 {
            return (Backend::Bazel, "recent native median is clearly faster");
        }
        if cargo < bazel * 0.8 && bazel - cargo > 0.05 {
            return (Backend::Cargo, "recent Cargo median is clearly faster");
        }
        if let Some(latest) = latest {
            return (
                latest.backend,
                "similar observed timings; keep the last warm backend",
            );
        }
    }
    (
        Backend::Bazel,
        "matching successful native build is the available warm history",
    )
}

// Compare at most three recent successes for this exact request/source. A
// single busy-laptop observation cannot dominate an established timing history.
fn recent_median(records: &[&Record], backend: Backend) -> Option<f64> {
    let mut seconds: Vec<_> = records
        .iter()
        .rev()
        .filter(|record| record.backend == backend)
        .take(3)
        .map(|record| record.seconds)
        .collect();
    seconds.sort_by(f64::total_cmp);
    match seconds.as_slice() {
        [] => None,
        [one] => Some(*one),
        [first, second] => Some(first / 2.0 + second / 2.0),
        [_, middle, _] => Some(*middle),
        _ => unreachable!("at most three samples"),
    }
}

fn trim_history(history: &mut History, time: u64) {
    history
        .records
        .retain(|record| time.saturating_sub(record.updated) < MAX_AGE_SECONDS);
    if history.records.len() > MAX_HISTORY {
        history.records.drain(..history.records.len() - MAX_HISTORY);
    }
}

fn update_history(observation: &Observation, backend: Backend, elapsed: Duration) -> Result<bool> {
    let parent = observation
        .path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("backend history parent"))?;
    fs::create_dir_all(parent)?;
    let lock_path = observation.path.with_extension("lock");
    if fs::symlink_metadata(&lock_path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!("invalid backend history lock");
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    // A concurrent build must not wait on performance bookkeeping.
    if FileExt::try_lock_exclusive(&lock).is_err() {
        return Ok(false);
    }
    let mut history = read_history(&observation.path).unwrap_or_default();
    let time = now();
    history.records.push(Record {
        request: observation.request.clone(),
        source: observation.source.clone(),
        backend,
        seconds: elapsed.as_secs_f64(),
        updated: time,
    });
    trim_history(&mut history, time);
    // A same-directory atomic replacement leaves interrupted writes harmless.
    let temporary = observation
        .path
        .with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut file, &history)?;
        file.flush()?;
        fs::rename(&temporary, &observation.path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn observation_at(path: &Path, source: &str) -> Observation {
        Observation {
            path: path.join("history.json"),
            source_roots: vec![path.into()],
            request: "request".into(),
            source: source.into(),
            cargo_target: path.to_owned(),
        }
    }
    fn record(source: &str, backend: Backend, seconds: f64) -> Record {
        Record {
            request: "request".into(),
            source: source.into(),
            backend,
            seconds,
            updated: 100,
        }
    }
    #[test]
    fn precedence_and_invalid_overrides() {
        assert_eq!(
            resolve_mode(
                Some(BackendMode::Cargo),
                Some("invalid"),
                Some(BackendMode::Bazel),
                BackendMode::Bazel
            )
            .unwrap(),
            BackendMode::Cargo
        );
        assert_eq!(
            resolve_mode(
                None,
                Some("auto"),
                Some(BackendMode::Cargo),
                BackendMode::Bazel
            )
            .unwrap(),
            BackendMode::Auto
        );
        assert_eq!(
            resolve_mode(None, None, Some(BackendMode::Cargo), BackendMode::Bazel).unwrap(),
            BackendMode::Cargo
        );
        assert_eq!(
            resolve_mode(None, None, None, BackendMode::Bazel).unwrap(),
            BackendMode::Bazel
        );
        assert!(resolve_mode(None, Some("invalid"), None, BackendMode::Cargo).is_err());
    }
    #[test]
    fn fresh_edit_uses_cargo_and_known_revert_uses_bazel() {
        let temp = tempfile::tempdir().unwrap();
        let mut history = History {
            records: vec![record("base", Backend::Bazel, 20.0)],
        };
        assert_eq!(
            choose(&history, &observation_at(temp.path(), "edit"), 101).0,
            Backend::Cargo
        );
        history.records.push(record("edit", Backend::Cargo, 2.0));
        assert_eq!(
            choose(&history, &observation_at(temp.path(), "base"), 101).0,
            Backend::Bazel
        );
    }
    #[test]
    fn unchanged_inputs_use_timing_margin_and_stickiness() {
        let temp = tempfile::tempdir().unwrap();
        let observation = observation_at(temp.path(), "base");
        let mut history = History {
            records: vec![
                record("base", Backend::Bazel, 1.0),
                record("base", Backend::Cargo, 0.95),
            ],
        };
        assert_eq!(choose(&history, &observation, 101).0, Backend::Cargo);
        history.records.push(record("base", Backend::Bazel, 0.9));
        assert_eq!(choose(&history, &observation, 101).0, Backend::Bazel);
        history.records.push(record("base", Backend::Cargo, 0.4));
        assert_eq!(choose(&history, &observation, 101).0, Backend::Cargo);
    }
    #[test]
    fn a_busy_laptop_outlier_does_not_flip_an_established_choice() {
        let temp = tempfile::tempdir().unwrap();
        let observation = observation_at(temp.path(), "base");
        let history = History {
            records: vec![
                record("base", Backend::Bazel, 2.0),
                record("base", Backend::Cargo, 0.4),
                record("base", Backend::Bazel, 2.1),
                record("base", Backend::Cargo, 0.42),
                record("base", Backend::Bazel, 2.0),
                record("base", Backend::Cargo, 8.0),
            ],
        };
        assert_eq!(choose(&history, &observation, 101).0, Backend::Cargo);
        let matching: Vec<_> = history.records.iter().collect();
        assert_eq!(recent_median(&matching, Backend::Cargo), Some(0.42));
        assert_eq!(recent_median(&matching, Backend::Bazel), Some(2.0));
    }
    #[test]
    fn median_uses_only_the_three_most_recent_backend_observations() {
        let records: Vec<_> = [100.0, 90.0, 0.4, 0.6, 0.5]
            .into_iter()
            .map(|seconds| record("base", Backend::Cargo, seconds))
            .collect();
        assert_eq!(
            recent_median(&records.iter().collect::<Vec<_>>(), Backend::Cargo),
            Some(0.5)
        );
    }
    #[test]
    fn stale_or_different_request_history_cannot_enable_bazel() {
        let temp = tempfile::tempdir().unwrap();
        let observation = observation_at(temp.path(), "base");
        let mut history = History {
            records: vec![record("base", Backend::Bazel, 1.0)],
        };
        assert_eq!(
            choose(&history, &observation, MAX_AGE_SECONDS + 200).0,
            Backend::Cargo
        );
        history.records[0].request = "another-request".into();
        assert_eq!(choose(&history, &observation, 101).0, Backend::Cargo);
    }
    #[test]
    fn malformed_history_is_replaced_and_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let observation = observation_at(temp.path(), "base");
        fs::write(&observation.path, b"invalid").unwrap();
        for _ in 0..MAX_HISTORY + 2 {
            update_history(&observation, Backend::Cargo, Duration::from_secs(1)).unwrap();
        }
        let persisted = read_history(&observation.path).unwrap().records.len();
        // Samples may be skipped when a concurrent process holds the lock.
        assert!(persisted > 0 && persisted <= MAX_HISTORY);
        let mut history = History {
            records: (0..MAX_HISTORY + 2)
                .map(|_| record("base", Backend::Cargo, 1.0))
                .collect(),
        };
        trim_history(&mut history, 101);
        assert_eq!(history.records.len(), MAX_HISTORY);
    }
    #[test]
    fn mode_config_is_optional_and_validated() {
        let config: Config = toml::from_str("[build]\nbackend = 'auto'\n").unwrap();
        assert_eq!(config.build.backend, Some(BackendMode::Auto));
        assert!(toml::from_str::<Config>("[build]\nbackend = 'guess'\n").is_err());
        assert!(Config::default().build.backend.is_none());
    }
    #[test]
    fn native_capability_is_typed_before_execution() {
        assert!(matches!(
            BuildRequest::native_capability(
                &["check", "--target-dir", "tmp"],
                Path::new("."),
                None
            ),
            crate::NativeCapability::UnsupportedNative { .. }
        ));
        assert!(matches!(
            BuildRequest::native_capability(&["check", "--lib"], Path::new("."), None),
            crate::NativeCapability::Supported(_)
        ));
    }
    fn git(root: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    fn repository(root: &Path) {
        git(root, &["init", "--quiet"]);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\n",
        )
        .unwrap();
        fs::write(root.join("lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
        git(root, &["add", "."]);
        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        );
    }
    #[test]
    fn worktree_edits_untracked_files_and_reverts_change_hints() {
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        let original = source_snapshot(temp.path()).unwrap();
        fs::write(temp.path().join("lib.rs"), "pub fn value() -> u8 { 2 }\n").unwrap();
        assert_ne!(original, source_snapshot(temp.path()).unwrap());
        fs::write(temp.path().join("lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
        assert_eq!(original, source_snapshot(temp.path()).unwrap());
        fs::write(temp.path().join("new.rs"), "new input\n").unwrap();
        assert_ne!(original, source_snapshot(temp.path()).unwrap());
    }
    #[test]
    fn external_local_dependency_sources_are_included() {
        let temp = tempfile::tempdir().unwrap();
        let consumer = temp.path().join("consumer");
        let dependency = temp.path().join("dependency");
        fs::create_dir(&consumer).unwrap();
        fs::create_dir(&dependency).unwrap();
        repository(&consumer);
        repository(&dependency);
        fs::write(consumer.join("Cargo.toml"), "[package]\nname='consumer'\nversion='0.1.0'\n[dependencies]\nfixture={path='../dependency'}\n").unwrap();
        let roots = source_roots(&consumer).unwrap();
        assert_eq!(roots.len(), 2);
        let before = source_snapshots(&roots).unwrap();
        fs::write(dependency.join("lib.rs"), "pub fn value() -> u8 { 2 }\n").unwrap();
        assert_ne!(before, source_snapshots(&roots).unwrap());
    }
    #[test]
    fn inactive_missing_internal_dependency_is_covered_by_repository() {
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        fs::write(temp.path().join("Cargo.toml"),
            "[package]\nname='consumer'\nversion='0.1.0'\n[workspace.dependencies]\ninactive={path='crates/absent/../also-absent'}\n").unwrap();
        assert_eq!(source_roots(temp.path()).unwrap().len(), 1);
        fs::write(temp.path().join("Cargo.toml"),
            "[package]\nname='consumer'\nversion='0.1.0'\n[workspace.dependencies]\ninactive={path='../absent-external-source'}\n").unwrap();
        assert!(source_roots(temp.path()).is_none());
    }
    #[test]
    fn repeated_dependencies_still_discover_external_sources_once() {
        let temp = tempfile::tempdir().unwrap();
        let consumer = temp.path().join("consumer");
        let dependency = temp.path().join("dependency");
        fs::create_dir(&consumer).unwrap();
        fs::create_dir(&dependency).unwrap();
        repository(&consumer);
        repository(&dependency);
        let mut manifest =
            "[package]\nname='consumer'\nversion='0.1.0'\n[dependencies]\n".to_owned();
        for index in 0..256 {
            manifest.push_str(&format!(
                "alias{index}={{package='fixture',path='../dependency'}}\n"
            ));
        }
        fs::write(consumer.join("Cargo.toml"), manifest).unwrap();
        assert_eq!(source_roots(&consumer).unwrap().len(), 2);
    }
    #[cfg(unix)]
    #[test]
    fn dependency_symlink_inside_known_root_still_discovers_external_source() {
        let temp = tempfile::tempdir().unwrap();
        let consumer = temp.path().join("consumer");
        let dependency = temp.path().join("dependency");
        fs::create_dir(&consumer).unwrap();
        fs::create_dir(&dependency).unwrap();
        repository(&consumer);
        repository(&dependency);
        std::os::unix::fs::symlink(&dependency, consumer.join("linked")).unwrap();
        fs::write(consumer.join("Cargo.toml"), "[package]\nname='consumer'\nversion='0.1.0'\n[dependencies]\nfixture={path='linked'}\n").unwrap();
        assert_eq!(source_roots(&consumer).unwrap().len(), 2);
    }
    #[test]
    fn changed_source_after_success_does_not_become_native_restore_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        repository(&source);
        let roots = source_roots(&source).unwrap();
        let history = temp.path().join("history.json");
        let mut decision = BackendDecision::bazel("fixture");
        decision.observation = Some(Observation {
            path: history.clone(),
            source: source_snapshots(&roots).unwrap(),
            source_roots: roots,
            request: "request".into(),
            cargo_target: source.join("target"),
        });
        fs::write(source.join("lib.rs"), "pub fn value() -> u8 { 2 }\n").unwrap();
        decision.record_success(Duration::from_secs(1));
        assert!(!history.exists());
    }
    #[test]
    fn bazel_restore_stays_warm_while_cargo_still_contains_the_edit() {
        let temp = tempfile::tempdir().unwrap();
        let observation = observation_at(temp.path(), "base");
        let mut history = History {
            records: vec![
                record("base", Backend::Cargo, 0.1),
                record("base", Backend::Bazel, 1.0),
                record("edit", Backend::Cargo, 2.0),
            ],
        };
        assert_eq!(choose(&history, &observation, 101).0, Backend::Bazel);
        history.records.push(record("base", Backend::Bazel, 1.0));
        assert_eq!(choose(&history, &observation, 101).0, Backend::Bazel);
        // A real Cargo invocation on this source makes its timing eligible again.
        history.records.push(record("base", Backend::Cargo, 0.1));
        assert_eq!(choose(&history, &observation, 101).0, Backend::Cargo);
    }
    #[test]
    fn verified_toolchain_aliases_normalize_overrides_and_absence_only_in_clone() {
        let original = BuildRequest::from_cargo_args(&["check"], Path::new("."), None).unwrap();
        let compiler = CompilerIdentity {
            compiler: PathBuf::from("/installed/toolchain/bin/rustc"),
            toolchain_root: PathBuf::from("/installed/toolchain"),
            version: b"rustc fixture\nhost: fixture-host\n".to_vec(),
        };
        let mut digests = Vec::new();
        for alias in [None, Some("stable"), Some("stable-fixture-host")] {
            let mut request = original.clone();
            request.toolchain = alias.map(str::to_owned);
            let mut environment = BTreeMap::new();
            if let Some(alias) = alias {
                request.env.insert("RUSTUP_TOOLCHAIN".into(), alias.into());
                environment.insert("RUSTUP_TOOLCHAIN".into(), alias.into());
            }
            let execution_request = request.clone();
            normalize_toolchain_identity(&mut request, &mut environment, &compiler);
            digests.push(serde_json::to_vec(&(request, environment)).unwrap());
            assert_eq!(execution_request.toolchain.as_deref(), alias);
        }
        assert!(digests.windows(2).all(|pair| pair[0] == pair[1]));
        let mut first = original.clone();
        let mut second = original;
        normalize_toolchain_identity(&mut first, &mut BTreeMap::new(), &compiler);
        let other = CompilerIdentity {
            toolchain_root: PathBuf::from("/installed/other-std"),
            ..compiler
        };
        normalize_toolchain_identity(&mut second, &mut BTreeMap::new(), &other);
        assert_ne!(first.toolchain, second.toolchain);
    }
    #[cfg(unix)]
    #[test]
    fn installed_toolchain_probe_is_offline_and_distinguishes_installations() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first/bin/rustc");
        let second = temp.path().join("second/bin/rustc");
        for compiler in [&first, &second] {
            fs::create_dir_all(compiler.parent().unwrap()).unwrap();
            fs::write(
                compiler,
                "#!/bin/sh\nprintf 'rustc fixture\\nhost: fixture-host\\n'\n",
            )
            .unwrap();
            fs::set_permissions(compiler, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let quoted =
            |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
        let resolver = temp.path().join("rustup-fixture");
        fs::write(&resolver, format!(
            "#!/bin/sh\n[ \"$RUSTUP_AUTO_INSTALL\" = 0 ] || exit 90\ncase \"$*\" in\n  'which rustc'|'which --toolchain short rustc'|'which --toolchain short-fixture-host rustc') printf '%s\\n' {};;\n  'which --toolchain other rustc') printf '%s\\n' {};;\n  *) exit 91;;\nesac\n", quoted(&first), quoted(&second),
        )).unwrap();
        fs::set_permissions(&resolver, fs::Permissions::from_mode(0o755)).unwrap();
        let mut tokens = Vec::new();
        for alias in [
            None,
            Some("short"),
            Some("short-fixture-host"),
            Some("other"),
        ] {
            let mut request = BuildRequest::from_cargo_args(&["check"], temp.path(), None).unwrap();
            request.toolchain = alias.map(str::to_owned);
            request.env.insert("RUSTUP_AUTO_INSTALL".into(), "1".into());
            let compiler =
                installed_compiler_identity(&request, Command::new(&resolver), None).unwrap();
            normalize_toolchain_identity(&mut request, &mut BTreeMap::new(), &compiler);
            tokens.push(request.toolchain.unwrap());
        }
        assert_eq!(tokens[0], tokens[1]);
        assert_eq!(tokens[1], tokens[2]);
        assert_ne!(tokens[2], tokens[3]);
        let mut request = BuildRequest::from_cargo_args(&["check"], temp.path(), None).unwrap();
        request.toolchain = Some("uninstalled".into());
        assert!(installed_compiler_identity(&request, Command::new(&resolver), None).is_none());
        request.toolchain = Some("short".into());
        assert!(
            installed_compiler_identity(&request, Command::new(&resolver), Some("custom-rustc"))
                .is_none()
        );
        request
            .env
            .insert("RUSTC".into(), "local-custom-rustc".into());
        assert!(
            installed_compiler_identity(&request, Command::new(&resolver), Some("rustc")).is_none()
        );
    }
    #[test]
    fn backend_mode_is_not_a_source_hint_input() {
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        fs::write(temp.path().join("xtask.toml"), "[build]\nbackend='cargo'\n").unwrap();
        let before = source_snapshot(temp.path()).unwrap();
        fs::write(temp.path().join("xtask.toml"), "[build]\nbackend='bazel'\n").unwrap();
        assert_eq!(before, source_snapshot(temp.path()).unwrap());
        fs::write(
            temp.path().join("xtask.toml"),
            "[build]\nbackend='auto'\n[bazel]\npipelined_compilation=false\n",
        )
        .unwrap();
        assert_ne!(before, source_snapshot(temp.path()).unwrap());
    }
    #[test]
    fn scope_is_part_of_request_identity() {
        assert_ne!(
            serde_json::to_vec(&SelectionScope::Bootstrap).unwrap(),
            serde_json::to_vec(&SelectionScope::Build).unwrap()
        );
    }
    #[cfg(unix)]
    #[test]
    fn modified_symlink_disables_source_hints() {
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        std::os::unix::fs::symlink("lib.rs", temp.path().join("link.rs")).unwrap();
        assert!(source_snapshot(temp.path()).is_none());
    }
}
