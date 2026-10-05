//! Shared immutable artifact storage and isolated mutable build state.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use sha2::{Digest, Sha256};

use crate::config::{Config, RemoteAccess};

const MARKER: &str = ".xtask-cache-v1";
const CACHE_LOCK: &str = ".xtask-cache.lock";
const MARKER_CONTENTS: &str = "tracel-xtask managed Bazel artifact cache v1\n";

#[derive(Clone, Debug)]
pub struct CachePaths {
    pub root: PathBuf,
    pub artifact_cache: PathBuf,
    pub workspace_root: PathBuf,
    pub output_user_root: PathBuf,
    pub binaries: PathBuf,
    pub runtime_dir: PathBuf,
    checkout_id: String,
}

impl CachePaths {
    pub fn new(config: &Config, workspace: &Path) -> Result<Self> {
        let cache_home = match env::var_os("XTASK_CACHE_HOME") {
            Some(path) => {
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    bail!("XTASK_CACHE_HOME must be an absolute directory");
                }
                path
            }
            None => home_dir()?.join(".cache/xtask"),
        };
        Self::under(&cache_home, config, workspace)
    }

    /// Explicit cache root keeps fixtures isolated from the user's real cache.
    pub fn under(cache_home: &Path, config: &Config, workspace: &Path) -> Result<Self> {
        let workspace = fs::canonicalize(workspace)
            .with_context(|| format!("resolving workspace {}", workspace.display()))?;
        let checkout_id = format!(
            "{:x}",
            Sha256::digest(workspace.as_os_str().as_encoded_bytes())
        )[..24]
            .to_owned();
        let cache_home = absolute_path(cache_home)?;
        let root = cache_home.join("bazel");
        let workspace_root = root.join("workspaces").join(&checkout_id);
        let artifact_cache = match &config.bazel.cache.directory {
            Some(directory) => absolute_path(directory)?,
            None => root.join("cache/v1"),
        };
        Ok(Self {
            output_user_root: workspace_root.join("output"),
            workspace_root,
            artifact_cache,
            binaries: cache_home.join("targets/bazel-v1").join(&checkout_id),
            runtime_dir: root.join("runtime"),
            root,
            checkout_id,
        })
    }

    pub fn ensure(&self) -> Result<()> {
        self.ensure_base()?;
        {
            let _lock = self.lock_exclusive()?;
            self.ensure_artifacts()?;
        }
        for directory in [&self.workspace_root, &self.output_user_root, &self.binaries] {
            ensure_plain_directory(directory)?;
        }
        Ok(())
    }

    fn ensure_base(&self) -> Result<()> {
        for directory in [&self.root, &self.root.join("locks"), &self.runtime_dir] {
            ensure_plain_directory(directory)?;
        }
        Ok(())
    }

    fn ensure_artifacts(&self) -> Result<()> {
        ensure_plain_directory(&self.artifact_cache)?;
        let marker = self.artifact_cache.join(MARKER);
        if marker.exists() {
            if fs::symlink_metadata(&marker)?.file_type().is_symlink()
                || fs::read_to_string(&marker)? != MARKER_CONTENTS
            {
                bail!("artifact cache has an invalid xtask ownership marker");
            }
            return Ok(());
        }
        if has_unmanaged_entries(&self.artifact_cache)? {
            bail!(
                "refusing to manage a nonempty cache directory without an xtask ownership marker: {}",
                self.artifact_cache.display()
            );
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
        {
            Ok(mut file) => {
                file.write_all(MARKER_CONTENTS.as_bytes())?;
                file.sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if fs::read_to_string(marker)? != MARKER_CONTENTS {
                    bail!("artifact cache ownership marker was changed");
                }
            }
            Err(error) => return Err(error).context("marking the xtask artifact cache"),
        }
        Ok(())
    }

    pub fn lock_shared(&self) -> Result<CacheLock> {
        self.cache_lock(false)
    }

    pub fn lock_exclusive(&self) -> Result<CacheLock> {
        self.cache_lock(true)
    }

    fn cache_lock(&self, exclusive: bool) -> Result<CacheLock> {
        self.ensure_base()?;
        ensure_plain_directory(&self.artifact_cache)?;
        if !self.artifact_cache.join(MARKER).exists()
            && has_unmanaged_entries(&self.artifact_cache)?
        {
            bail!(
                "refusing to manage a nonempty cache directory without an xtask ownership marker"
            );
        }
        // Keep the lock with the artifact cache itself. Different cache homes
        // can intentionally point at the same custom cache directory.
        let file = open_lock(&self.artifact_cache.join(CACHE_LOCK))?;
        if exclusive {
            FileExt::lock_exclusive(&file)?;
        } else {
            FileExt::lock_shared(&file)?;
        }
        Ok(CacheLock(file))
    }

    pub fn lock_workspace(&self) -> Result<CacheLock> {
        self.ensure_base()?;
        let file = open_lock(
            &self
                .root
                .join("locks")
                .join(format!("workspace-{}.lock", self.checkout_id)),
        )?;
        FileExt::lock_exclusive(&file)?;
        Ok(CacheLock(file))
    }
}

fn has_unmanaged_entries(directory: &Path) -> Result<bool> {
    for entry in fs::read_dir(directory)? {
        if entry?.file_name() != CACHE_LOCK {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A process holds a shared cache lock while building and an exclusive lock
/// during maintenance; separate checkout locks serialize graph updates.
pub struct CacheLock(File);

impl Drop for CacheLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

fn open_lock(path: &Path) -> Result<File> {
    if fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("refusing a symlinked xtask lock file");
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .context("opening xtask build lock")
}

fn home_dir() -> Result<PathBuf> {
    // The CLI uses the same ~/.cache convention on Linux and macOS.
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("cannot resolve the home directory; set XTASK_CACHE_HOME")
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

/// Follow no symlink in directories under xtask's control. Parent paths such
/// as macOS /tmp can legitimately be symlinks and are canonicalized first.
fn ensure_plain_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                bail!(
                    "xtask cache path must be a directory, not a symlink: {}",
                    path.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().context("cache directory has no parent")?;
            if !parent.exists() {
                ensure_plain_directory(parent)?;
            }
            fs::create_dir(path).or_else(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                bail!("cache directory was replaced while creating it");
            }
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading cache directory {}", path.display()));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum CacheOperation {
    Status,
    Doctor,
    Prune,
    Clear,
}

/// CLI-facing wrapper. Cache management never deletes source directories or
/// contacts a remote cache server.
pub fn manage(operation: &str, repository: &Path, workspace: &Path) -> Result<()> {
    let operation = match operation {
        "status" => CacheOperation::Status,
        "doctor" => CacheOperation::Doctor,
        "prune" => CacheOperation::Prune,
        "clear" => CacheOperation::Clear,
        _ => bail!("unknown cache operation; expected status, doctor, prune or clear"),
    };
    println!("{}", manage_cache(repository, workspace, operation)?);
    Ok(())
}

pub fn manage_cache(
    repository: &Path,
    workspace: &Path,
    operation: CacheOperation,
) -> Result<String> {
    let config = Config::load(repository, workspace)?;
    let paths = CachePaths::new(&config, workspace)?;
    match operation {
        CacheOperation::Status => status(&config, &paths),
        CacheOperation::Doctor => {
            paths.ensure()?;
            let executable = crate::runtime::ensure_bazel(&config, &paths)?;
            Ok(format!(
                "{}\nBazel runtime verified: {}\nLocal cache is writable. Remote write permissions must be enforced by the server.",
                status(&config, &paths)?,
                executable.display()
            ))
        }
        CacheOperation::Prune => {
            let removed = prune(&paths, config.bazel.cache.max_bytes)?;
            Ok(format!(
                "Removed {removed} bytes from the local Bazel artifact cache."
            ))
        }
        CacheOperation::Clear => {
            let removed = clear(&paths)?;
            Ok(format!(
                "Cleared {removed} bytes from the local Bazel artifact cache."
            ))
        }
    }
}

pub fn status(config: &Config, paths: &CachePaths) -> Result<String> {
    let bytes = artifact_files(&paths.artifact_cache)?
        .iter()
        .map(|file| file.size)
        .sum::<u64>();
    let mode = config
        .remote()
        .map(|remote| {
            let access = match remote.access {
                RemoteAccess::ReadOnly => "read-only",
                RemoteAccess::ReadWrite => "read/write",
            };
            format!("remote {access} ({}) + local read/write", remote.url)
        })
        .unwrap_or_else(|| "local read/write".to_owned());
    let mut description = format!(
        "Build backend: Bazel {}\nCache mode: {mode}\nArtifact cache: {}\nCache bytes: {bytes} / {}\nWorkspace state: {}\nxtask binaries: {}\nRuntime directory: {}",
        crate::runtime::BAZEL_VERSION,
        paths.artifact_cache.display(),
        config.bazel.cache.max_bytes,
        paths.workspace_root.display(),
        paths.binaries.display(),
        paths.runtime_dir.display()
    );
    let summary = fs::read(paths.workspace_root.join("last-build.json"))
        .ok()
        .and_then(|contents| serde_json::from_slice::<serde_json::Value>(&contents).ok());
    if let Some(summary) = summary {
        let elapsed = summary
            .get("elapsed_seconds")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let actions = summary
            .get("action_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let remote = summary
            .get("remote_cache_hits")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let disk = summary
            .get("disk_cache_hits")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        description.push_str(&format!(
            "\nLast build: {elapsed:.2}s, {actions} actions, {disk} disk hits, {remote} remote hits"
        ));
    }
    Ok(description)
}

#[derive(Debug)]
struct ArtifactFile {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

fn artifact_files(root: &Path) -> Result<Vec<ArtifactFile>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("refusing a symlinked artifact cache");
    }
    let mut files = Vec::new();
    // Bazel's CAS and action cache are the only managed contents. Configuration
    // mistakes must not let clear/prune touch unrelated files.
    for name in ["ac", "cas"] {
        let directory = root.join(name);
        if directory.exists() {
            collect_files(&directory, &mut files)?;
        }
    }
    Ok(files)
}

fn collect_files(path: &Path, files: &mut Vec<ArtifactFile>) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        bail!("refusing symlinks within the Bazel artifact cache");
    }
    if metadata.is_file() {
        files.push(ArtifactFile {
            path: path.to_path_buf(),
            size: metadata.len(),
            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
        });
    } else if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            collect_files(&entry?.path(), files)?;
        }
    }
    Ok(())
}

pub fn prune(paths: &CachePaths, max_bytes: u64) -> Result<u64> {
    let _lock = paths.lock_exclusive()?;
    paths.ensure_artifacts()?;
    let mut files = artifact_files(&paths.artifact_cache)?;
    let mut bytes = files.iter().map(|file| file.size).sum::<u64>();
    files.sort_by_key(|file| file.modified);
    let mut removed = 0;
    for file in files {
        if bytes <= max_bytes {
            break;
        }
        match fs::remove_file(&file.path) {
            Ok(()) => {
                bytes = bytes.saturating_sub(file.size);
                removed += file.size;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                bytes = bytes.saturating_sub(file.size);
            }
            Err(error) => return Err(error).context("evicting a local cache entry"),
        }
    }
    Ok(removed)
}

pub fn clear(paths: &CachePaths) -> Result<u64> {
    let _lock = paths.lock_exclusive()?;
    paths.ensure_artifacts()?;
    let bytes = artifact_files(&paths.artifact_cache)?
        .iter()
        .map(|file| file.size)
        .sum::<u64>();
    for name in ["ac", "cas"] {
        let directory = paths.artifact_cache.join(name);
        if directory.exists() {
            fs::remove_dir_all(directory).context("clearing local Bazel cache entries")?;
        }
    }
    Ok(bytes)
}

pub fn clean_workspace(config: &Config, workspace: &Path) -> Result<()> {
    let paths = CachePaths::new(config, workspace)?;
    clean_paths(config, &paths)
}

fn clean_paths(config: &Config, paths: &CachePaths) -> Result<()> {
    let _lock = paths.lock_workspace()?;
    let managed_root = paths.root.parent().context("cache root has no parent")?;
    for directory in [&paths.workspace_root, &paths.binaries] {
        for parent in directory
            .ancestors()
            .take_while(|parent| parent.starts_with(managed_root))
        {
            if fs::symlink_metadata(parent)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                bail!("refusing to clean symlinked Bazel state");
            }
        }
    }
    shutdown_servers(config, paths)?;
    // Validated generated paths only, never Cargo's pre-existing target tree.
    for directory in [&paths.workspace_root, &paths.binaries] {
        if directory.exists() {
            if fs::symlink_metadata(directory)?.file_type().is_symlink() {
                bail!("refusing to clean symlinked Bazel state");
            }
            make_managed_directories_writable(directory)?;
            fs::remove_dir_all(directory).context("cleaning generated Bazel build state")?;
        }
    }
    Ok(())
}

/// Bazel makes external repositories and tree artifacts read-only. Restoring
/// owner permissions on generated directories permits removing them on macOS;
/// source-file symlinks must never be followed or have their permissions changed.
fn make_managed_directories_writable(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o700 != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))
                .context("making generated Bazel directories writable for cleanup")?;
        }
    }
    for entry in fs::read_dir(path)? {
        make_managed_directories_writable(&entry?.path())?;
    }
    Ok(())
}

/// A live JVM retains in-memory state and open handles beneath output_base.
/// Shut down each managed server before deleting those directories, including
/// servers belonging to previous generated build-request workspaces.
fn shutdown_servers(config: &Config, paths: &CachePaths) -> Result<()> {
    if !paths.output_user_root.exists() {
        return Ok(());
    }
    if fs::symlink_metadata(&paths.output_user_root)?
        .file_type()
        .is_symlink()
    {
        bail!("refusing symlinked Bazel output state");
    }
    let mut output_bases = Vec::new();
    if paths.output_user_root.join("server").is_dir() {
        output_bases.push(paths.output_user_root.clone());
    }
    for entry in fs::read_dir(&paths.output_user_root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("server").is_dir() {
            output_bases.push(entry.path());
        }
    }
    if output_bases.is_empty() {
        return Ok(());
    }
    let executable = crate::runtime::ensure_bazel(config, paths)?;
    for output_base in output_bases {
        let shutdown_workspace = shutdown_workspace(paths, &output_base)?;
        let mut command = Command::new(&executable);
        let mut output_base_arg = std::ffi::OsString::from("--output_base=");
        output_base_arg.push(&output_base);
        let mut output_user_root_arg = std::ffi::OsString::from("--output_user_root=");
        output_user_root_arg.push(paths.root.join("server"));
        let mut child = command
            .args([
                output_user_root_arg,
                output_base_arg,
                "--ignore_all_rc_files".into(),
            ])
            .arg("shutdown")
            .current_dir(&shutdown_workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("stopping the managed Bazel server before cleaning")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    bail!("Bazel server shutdown failed; preserving build state");
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Bazel server shutdown timed out; preserving build state");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

fn shutdown_workspace(paths: &CachePaths, output_base: &Path) -> Result<PathBuf> {
    // Bootstrap and commands retain independent servers and generated graphs.
    // Matching each workspace avoids restarting a JVM simply to stop it.
    let graph_root = if output_base == paths.output_user_root.join("bootstrap") {
        paths.workspace_root.join("bootstrap")
    } else {
        paths.workspace_root.clone()
    };
    let generated_workspace = graph_root.join("workspace");
    for parent in generated_workspace
        .ancestors()
        .take_while(|parent| parent.starts_with(&paths.workspace_root))
    {
        if fs::symlink_metadata(parent)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            bail!("refusing a symlinked shutdown workspace");
        }
    }
    if generated_workspace.join("MODULE.bazel").is_file() {
        ensure_plain_directory(&generated_workspace)?;
        return Ok(generated_workspace);
    }

    // Missing old graphs still need a module so Bazel uses the requested
    // output_base instead of entering batch mode and leaving its JVM alive.
    let minimal = paths.workspace_root.join(".shutdown-workspace");
    ensure_plain_directory(&minimal)?;
    let module = minimal.join("MODULE.bazel");
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&module)
    {
        Ok(mut file) => file.write_all(b"module(name = \"xtask_shutdown\")\n")?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(&module)?.file_type().is_symlink() {
                bail!("refusing a symlinked shutdown workspace module");
            }
        }
        Err(error) => return Err(error).context("creating the shutdown workspace module"),
    }
    Ok(minimal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutable_checkout_state_is_isolated_but_artifacts_are_shared() {
        let root = tempfile::tempdir().unwrap();
        let one = root.path().join("checkout-one");
        let two = root.path().join("checkout-two");
        fs::create_dir(&one).unwrap();
        fs::create_dir(&two).unwrap();
        let first =
            CachePaths::under(&root.path().join("cache"), &Config::default(), &one).unwrap();
        let second =
            CachePaths::under(&root.path().join("cache"), &Config::default(), &two).unwrap();
        assert_eq!(first.artifact_cache, second.artifact_cache);
        assert_ne!(first.workspace_root, second.workspace_root);
        assert_ne!(first.binaries, second.binaries);
        assert!(
            first
                .binaries
                .starts_with(root.path().join("cache/targets/bazel-v1"))
        );
    }

    #[test]
    fn clearing_only_removes_owned_bazel_entries() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            CachePaths::under(&root.path().join("cache"), &Config::default(), root.path()).unwrap();
        paths.ensure().unwrap();
        fs::create_dir(paths.artifact_cache.join("cas")).unwrap();
        fs::write(paths.artifact_cache.join("cas/blob"), b"artifact").unwrap();
        fs::write(paths.artifact_cache.join("keep.txt"), b"unrelated").unwrap();
        assert_eq!(clear(&paths).unwrap(), 8);
        assert!(paths.artifact_cache.join("keep.txt").is_file());
        assert!(paths.artifact_cache.join(MARKER).is_file());
    }

    #[test]
    fn unknown_directories_are_not_adopted_or_deleted() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            CachePaths::under(&root.path().join("cache"), &Config::default(), root.path()).unwrap();
        fs::create_dir_all(&paths.artifact_cache).unwrap();
        fs::write(paths.artifact_cache.join("source.rs"), b"valuable source").unwrap();
        assert!(clear(&paths).is_err());
        assert!(paths.artifact_cache.join("source.rs").is_file());
    }

    #[test]
    fn prune_enforces_budget_and_preserves_small_cache() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            CachePaths::under(&root.path().join("cache"), &Config::default(), root.path()).unwrap();
        paths.ensure().unwrap();
        fs::create_dir(paths.artifact_cache.join("cas")).unwrap();
        fs::write(paths.artifact_cache.join("cas/a"), b"012345").unwrap();
        fs::write(paths.artifact_cache.join("cas/b"), b"012345").unwrap();
        assert_eq!(prune(&paths, 6).unwrap(), 6);
        assert_eq!(prune(&paths, 6).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_entries_cannot_delete_outside_data() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            CachePaths::under(&root.path().join("cache"), &Config::default(), root.path()).unwrap();
        paths.ensure().unwrap();
        let outside = root.path().join("source");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"source").unwrap();
        std::os::unix::fs::symlink(&outside, paths.artifact_cache.join("cas")).unwrap();
        assert!(clear(&paths).is_err());
        assert!(outside.join("keep").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleaning_stops_command_and_bootstrap_servers_in_their_workspaces() {
        use crate::config::BazelConfig;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("bazel");
        let receipt = root.path().join("shutdown.receipt");
        let receipt_arg = receipt.to_string_lossy().replace('\'', "'\"'\"'");
        fs::write(&executable, format!("#!/bin/sh\nif [ \"$1\" = '--version' ]; then printf 'bazel 8.4.2\\n'; else printf '%s|%s\\n' \"$PWD\" \"$2\" >> '{receipt_arg}'; fi\n")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let config = Config {
            bazel: BazelConfig {
                executable: Some(executable),
                ..Default::default()
            },
        };
        let paths = CachePaths::under(&root.path().join("cache"), &config, root.path()).unwrap();
        paths.ensure().unwrap();
        fs::create_dir_all(paths.output_user_root.join("server")).unwrap();
        fs::create_dir_all(paths.output_user_root.join("bootstrap/server")).unwrap();
        let normal_workspace = paths.workspace_root.join("workspace");
        let bootstrap_workspace = paths.workspace_root.join("bootstrap/workspace");
        for workspace in [&normal_workspace, &bootstrap_workspace] {
            fs::create_dir_all(workspace).unwrap();
            fs::write(workspace.join("MODULE.bazel"), b"module(name='fixture')\n").unwrap();
        }
        let expected = format!(
            "{}|--output_base={}\n{}|--output_base={}\n",
            fs::canonicalize(&normal_workspace).unwrap().display(),
            paths.output_user_root.display(),
            fs::canonicalize(&bootstrap_workspace).unwrap().display(),
            paths.output_user_root.join("bootstrap").display()
        );
        fs::create_dir(paths.artifact_cache.join("cas")).unwrap();
        fs::write(paths.artifact_cache.join("cas/keep"), b"cached").unwrap();
        clean_paths(&config, &paths).unwrap();
        assert_eq!(fs::read_to_string(receipt).unwrap(), expected);
        assert!(!paths.workspace_root.exists());
        assert!(paths.artifact_cache.join("cas/keep").exists());
    }

    #[cfg(unix)]
    #[test]
    fn failed_bootstrap_shutdown_preserves_both_servers_build_state() {
        use crate::config::BazelConfig;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("bazel");
        let receipt = root.path().join("shutdown.receipt");
        let receipt_arg = receipt.to_string_lossy().replace('\'', "'\"'\"'");
        fs::write(&executable, format!("#!/bin/sh\nif [ \"$1\" = '--version' ]; then printf 'bazel 8.4.2\\n'; else printf '%s|%s\\n' \"$PWD\" \"$2\" >> '{receipt_arg}'; case \"$2\" in */bootstrap) exit 1 ;; esac; fi\n")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let config = Config {
            bazel: BazelConfig {
                executable: Some(executable),
                ..Default::default()
            },
        };
        let paths = CachePaths::under(&root.path().join("cache"), &config, root.path()).unwrap();
        paths.ensure().unwrap();
        fs::create_dir_all(paths.output_user_root.join("server")).unwrap();
        fs::create_dir_all(paths.output_user_root.join("bootstrap/server")).unwrap();
        let normal_workspace = paths.workspace_root.join("workspace");
        let bootstrap_workspace = paths.workspace_root.join("bootstrap/workspace");
        for workspace in [&normal_workspace, &bootstrap_workspace] {
            fs::create_dir_all(workspace).unwrap();
            fs::write(workspace.join("MODULE.bazel"), b"module(name='fixture')\n").unwrap();
        }
        let expected = format!(
            "{}|--output_base={}\n{}|--output_base={}\n",
            fs::canonicalize(&normal_workspace).unwrap().display(),
            paths.output_user_root.display(),
            fs::canonicalize(&bootstrap_workspace).unwrap().display(),
            paths.output_user_root.join("bootstrap").display()
        );
        fs::write(paths.binaries.join("xtask"), b"binary").unwrap();
        assert!(clean_paths(&config, &paths).is_err());
        assert_eq!(fs::read_to_string(receipt).unwrap(), expected);
        assert!(paths.output_user_root.join("server").is_dir());
        assert!(paths.output_user_root.join("bootstrap/server").is_dir());
        assert!(normal_workspace.join("MODULE.bazel").is_file());
        assert!(bootstrap_workspace.join("MODULE.bazel").is_file());
        assert!(paths.binaries.join("xtask").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn cleaning_removes_readonly_generated_directories_without_chmodding_sources() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let config = Config::default();
        let paths = CachePaths::under(&root.path().join("cache"), &config, root.path()).unwrap();
        paths.ensure().unwrap();
        let generated = paths.workspace_root.join("external/readonly");
        fs::create_dir_all(&generated).unwrap();
        fs::write(generated.join("file"), b"cached").unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("keep.rs"), b"source").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink(&source, generated.join("source-link")).unwrap();
        fs::set_permissions(&generated, fs::Permissions::from_mode(0o555)).unwrap();
        clean_paths(&config, &paths).unwrap();
        assert!(!paths.workspace_root.exists());
        assert_eq!(
            fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert!(source.join("keep.rs").exists());
        // Permit TempDir's own cleanup after proving xtask did not modify it.
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn custom_cache_maintenance_lock_is_shared_across_cache_homes() {
        use crate::config::{BazelConfig, CacheConfig};
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            bazel: BazelConfig {
                cache: CacheConfig {
                    directory: Some(root.path().join("artifacts")),
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        let first =
            CachePaths::under(&root.path().join("cache-one"), &config, root.path()).unwrap();
        let second =
            CachePaths::under(&root.path().join("cache-two"), &config, root.path()).unwrap();
        first.ensure().unwrap();
        second.ensure().unwrap();
        let shared = first.lock_shared().unwrap();
        let other = open_lock(&second.artifact_cache.join(CACHE_LOCK)).unwrap();
        assert!(FileExt::try_lock_exclusive(&other).is_err());
        drop(shared);
        FileExt::try_lock_exclusive(&other).unwrap();
    }
}
