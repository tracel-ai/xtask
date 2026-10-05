use crate::{
    BuildOperation, BuildRequest,
    cache::{CachePaths, clean_workspace},
    config::{Config, remote_failure_is_unavailable},
    graph::{self, GeneratedGraph},
    metadata, runtime,
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::Instant,
};

/// A checkout-specific build engine with a cache shared across repositories.
pub struct Engine {
    workspace: PathBuf,
    config: Config,
    paths: CachePaths,
    graph_root: PathBuf,
    output_base: PathBuf,
}

impl Engine {
    pub fn new(workspace: &Path, repository_root: &Path) -> Result<Self> {
        Self::initialize(workspace, repository_root, None)
    }

    /// Inherit consumer configuration when xtask is a standalone workspace.
    pub fn new_with_config_workspace(
        workspace: &Path,
        repository_root: &Path,
        config_workspace: &Path,
    ) -> Result<Self> {
        Self::initialize(workspace, repository_root, Some(config_workspace))
    }

    fn initialize(
        workspace: &Path,
        repository_root: &Path,
        config_workspace: Option<&Path>,
    ) -> Result<Self> {
        let mut command = Command::new("cargo");
        let output = command
            .args(["locate-project", "--workspace", "--message-format", "plain"])
            .current_dir(workspace)
            .output()
            .context("locating Cargo workspace")?;
        if !output.status.success() {
            bail!(
                "cannot locate Cargo workspace: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let manifest = PathBuf::from(String::from_utf8(output.stdout)?.trim());
        let workspace = manifest
            .parent()
            .context("workspace manifest parent")?
            .canonicalize()?;
        let config = Config::load(repository_root, config_workspace.unwrap_or(&workspace))?;
        let paths = CachePaths::new(&config, &workspace)?;
        let graph_root = paths.workspace_root.clone();
        let output_base = paths.output_user_root.clone();
        Ok(Self {
            workspace,
            config,
            paths,
            graph_root,
            output_base,
        })
    }
    pub fn paths(&self) -> &CachePaths {
        &self.paths
    }
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Keep the release frontend graph stable while dispatched commands use
    /// their own dependency selection and profiles. Both share action caches.
    pub fn for_bootstrap(mut self) -> Self {
        self.graph_root = self.paths.workspace_root.join("bootstrap");
        self.output_base = self.paths.output_user_root.join("bootstrap");
        self
    }

    pub fn execute(&self, request: &BuildRequest) -> Result<ExitStatus> {
        if request.operation == BuildOperation::Clean {
            clean_workspace(&self.config, &self.workspace)?;
            return Ok(success_status());
        }
        self.paths.ensure()?;
        let _cache_lock = self.paths.lock_shared()?;
        let _workspace_lock = self.paths.lock_workspace()?;
        let graph = self.generate(request)?;
        if graph.labels.is_empty() {
            println!("No test targets selected");
            return Ok(success_status());
        }
        let bazel = runtime::ensure_bazel(&self.config, &self.paths)?;
        let status = self.build(&bazel, &graph, request)?;
        if !status.success() || request.operation != BuildOperation::Test || request.no_run {
            return Ok(status);
        }
        if graph.target != graph.host {
            bail!(
                "cross-compiled tests cannot run on this host; use --no-run or XTASK_BUILD_BACKEND=cargo with a target runner"
            );
        }
        // Bazel caches compilation, while libtest executes every invocation in
        // the original Cargo package directory. No test result is reused.
        for test in &graph.test_outputs {
            let binary = self.output_file(&bazel, &graph, request, &test.label)?;
            println!("Running {} ({})", test.package_name, test.label);
            let mut command = Command::new(&binary);
            command
                .args(&request.test_args)
                .current_dir(&test.package_directory)
                .envs(&request.env)
                .env("CARGO_MANIFEST_DIR", &test.package_directory);
            let status = command.status().context("executing Rust test harness")?;
            if !status.success() {
                return Ok(status);
            }
        }
        Ok(status)
    }

    /// Build and atomically materialize one executable for CLI bootstrap.
    pub fn build_binary(
        &self,
        request: &BuildRequest,
        package: &str,
        bin: &str,
    ) -> Result<PathBuf> {
        self.paths.ensure()?;
        let _cache_lock = self.paths.lock_shared()?;
        let _workspace_lock = self.paths.lock_workspace()?;
        let mut request = request.clone();
        request.operation = BuildOperation::Build;
        request.workspace = false;
        request.packages = vec![package.into()];
        request.binary_names = vec![bin.into()];
        request.binaries = false;
        request.library = false;
        request.examples = false;
        request.tests = false;
        request.all_targets = false;
        request.test_names.clear();
        request.example_names.clear();
        let graph = self.generate(&request)?;
        let label = graph
            .binary_labels
            .get(&format!("{package}/{bin}"))
            .with_context(|| format!("binary '{bin}' not found in package '{package}'"))?;
        let bazel = runtime::ensure_bazel(&self.config, &self.paths)?;
        let status = self.build(&bazel, &graph, &request)?;
        if !status.success() {
            bail!("Bazel compilation failed with {status}");
        }
        let source = self.output_file(&bazel, &graph, &request, label)?;
        let digest = format!("{:x}", Sha256::digest(fs::read(&source)?));
        let destination = self
            .paths
            .binaries
            .join(graph.rust_version.replace('/', "_"))
            .join(&graph.target)
            .join(&request.profile)
            .join(package)
            .join(digest)
            .join(bin);
        if !destination.exists() {
            fs::create_dir_all(destination.parent().unwrap())?;
            let temporary = destination.with_extension(format!("{}.tmp", std::process::id()));
            fs::copy(&source, &temporary)
                .with_context(|| format!("materializing {}", source.display()))?;
            fs::rename(temporary, &destination)?;
        }
        Ok(destination)
    }

    fn generate(&self, request: &BuildRequest) -> Result<GeneratedGraph> {
        let binary_cache_root = self
            .paths
            .binaries
            .parent()
            .context("managed binary cache parent")?;
        let legacy_target_cache = binary_cache_root
            .parent()
            .context("managed target cache parent")?
            .join("v1");
        let discovery = metadata::cargo_metadata(
            request.manifest_path.as_deref(),
            &request.cwd,
            request.toolchain.as_deref(),
            true,
            request.offline,
        )?;
        graph::generate(
            &discovery,
            request,
            &self.config,
            &self.graph_root,
            &self.output_base,
            &[
                self.paths.root.clone(),
                self.paths.artifact_cache.clone(),
                binary_cache_root.to_owned(),
                legacy_target_cache,
            ],
        )
    }
    fn command(&self, bazel: &Path, graph: &GeneratedGraph) -> Command {
        let mut command = Command::new(bazel);
        command
            .arg("--ignore_all_rc_files")
            .arg(format!(
                "--output_user_root={}",
                self.paths.root.join("server").display()
            ))
            .arg(format!("--output_base={}", self.output_base.display()))
            .current_dir(&graph.directory);
        // Cargo resolution can fetch dependencies but never compiles them.
        // Constant repin enables first setup; Bazel reruns the repository rule
        // only when the projected manifests/module actually change.
        command.env("CARGO_BAZEL_REPIN", "1");
        command
    }
    fn build_flags(&self, command: &mut Command, graph: &GeneratedGraph, request: &BuildRequest) {
        command
            .arg(format!("--compilation_mode={}", graph.compilation_mode))
            .arg(format!(
                "--platforms={}",
                graph::platform_label(&graph.target).unwrap()
            ))
            .arg("--nostamp")
            .arg("--incompatible_strict_action_env=true")
            .arg("--symlink_prefix=/")
            .arg("--repo_env=CARGO_BAZEL_REPIN=1");
        if let Some(jobs) = request.jobs {
            command.arg(format!("--jobs={jobs}"));
        }
        if request.operation == BuildOperation::Check {
            command
                .arg("--@rules_rust//rust/settings:always_enable_metadata_output_groups=true")
                .arg("--output_groups=metadata");
        }
        if request.operation == BuildOperation::Clippy {
            for flag in &request.clippy_flags {
                command.arg(format!("--@rules_rust//rust/settings:clippy_flag={flag}"));
            }
        }
        if request.offline {
            command.arg("--repository_disable_download");
        }
    }
    fn build(
        &self,
        bazel: &Path,
        graph: &GeneratedGraph,
        request: &BuildRequest,
    ) -> Result<ExitStatus> {
        let start = Instant::now();
        let events = graph.directory.join("build-events.json");
        let run = |local: bool| -> Result<(ExitStatus, String)> {
            let mut command = self.command(bazel, graph);
            command.arg("build");
            self.build_flags(&mut command, graph, request);
            command.args(if local {
                self.config.local_bazel_args(&self.paths)
            } else {
                self.config.bazel_args(&self.paths)?
            });
            command
                .arg(format!("--build_event_json_file={}", events.display()))
                .args(&graph.labels);
            run_streamed(
                &mut command,
                self.config
                    .remote()
                    .is_some_and(|r| r.credential_helper.is_some()),
            )
        };
        let (mut status, stderr) = run(false)?;
        if self.config.remote().is_some() {
            let normalized = stderr.to_ascii_lowercase();
            if [
                "unauthenticated",
                "permission_denied",
                "permission denied",
                "401 unauthorized",
                "403 forbidden",
                "certificate verify failed",
                "sslhandshakeexception",
                "pkix path",
            ]
            .iter()
            .any(|word| normalized.contains(word))
            {
                bail!(
                    "remote cache authentication, authorization or TLS validation failed; inspect the configured credential helper and trusted certificates"
                );
            }
            if remote_failure_is_unavailable(&stderr) {
                log::warn!("remote cache unavailable; continuing with the local Bazel cache");
                if !status.success() {
                    status = run(true)?.0;
                }
            }
        }
        let summary = build_summary(&events, status.success(), start.elapsed().as_secs_f64())?;
        fs::write(
            self.paths.workspace_root.join("last-build.json"),
            serde_json::to_vec_pretty(&summary)?,
        )?;
        log::info!(
            "Bazel build: {:.2}s, {} actions, {} remote cache hits, {} disk cache hits",
            summary.elapsed_seconds,
            summary.action_count,
            summary.remote_cache_hits,
            summary.disk_cache_hits
        );
        Ok(status)
    }
    fn output_file(
        &self,
        bazel: &Path,
        graph: &GeneratedGraph,
        request: &BuildRequest,
        label: &str,
    ) -> Result<PathBuf> {
        let mut command = self.command(bazel, graph);
        command.arg("cquery").arg(label).arg("--output=files");
        self.build_flags(&mut command, graph, request);
        command.args(self.config.local_bazel_args(&self.paths));
        let output = command.output().context("querying Bazel output")?;
        if !output.status.success() {
            bail!(
                "Bazel output query failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let lines = String::from_utf8(output.stdout)?;
        let outputs: Vec<_> = lines
            .lines()
            .filter(|line| !line.is_empty() && !line.ends_with(".dSYM") && !line.ends_with(".pdb"))
            .collect();
        if outputs.len() != 1 {
            bail!("expected one executable output for {label}, found {outputs:?}");
        }
        let path = self.output_base.join("execroot/_main").join(outputs[0]);
        if !path.is_file() {
            bail!("Bazel reported missing executable {}", path.display());
        }
        Ok(path)
    }
}

fn run_streamed(command: &mut Command, credential_helper: bool) -> Result<(ExitStatus, String)> {
    let mut child = command
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting native Bazel build")?;
    let mut stderr = String::new();
    let reader = BufReader::new(child.stderr.take().unwrap());
    for line in reader.lines() {
        let line = line.context("reading Bazel diagnostics")?;
        if !credential_helper {
            writeln!(std::io::stderr(), "{line}")?;
        }
        stderr.push_str(&line);
        stderr.push('\n');
    }
    let status = child.wait().context("waiting for Bazel build")?;
    if credential_helper {
        if stderr.contains("Failed to get credentials")
            || stderr.contains("CredentialHelperException")
        {
            bail!(
                "remote cache credential helper failed; helper output was suppressed to protect credentials"
            );
        }
        std::io::stderr().write_all(stderr.as_bytes())?;
    }
    Ok((status, stderr))
}
#[derive(Debug, Serialize)]
struct BuildSummary {
    success: bool,
    elapsed_seconds: f64,
    action_count: u64,
    remote_cache_hits: u64,
    disk_cache_hits: u64,
    process_counts: BTreeMap<String, u64>,
}
fn build_summary(path: &Path, success: bool, elapsed_seconds: f64) -> Result<BuildSummary> {
    let mut result = BuildSummary {
        success,
        elapsed_seconds,
        action_count: 0,
        remote_cache_hits: 0,
        disk_cache_hits: 0,
        process_counts: BTreeMap::new(),
    };
    if !path.exists() {
        return Ok(result);
    }
    for line in BufReader::new(fs::File::open(path)?).lines() {
        let value: serde_json::Value = serde_json::from_str(&line?)?;
        if let Some(summary) = value.pointer("/buildMetrics/actionSummary") {
            result.action_count = summary
                .get("actionsExecuted")
                .and_then(json_u64)
                .unwrap_or(0);
            if let Some(runners) = summary
                .get("runnerCount")
                .and_then(serde_json::Value::as_array)
            {
                for runner in runners {
                    let name = runner
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    let count = runner.get("count").and_then(json_u64).unwrap_or(0);
                    result.process_counts.insert(name.into(), count);
                    let normalized = name.to_ascii_lowercase();
                    if normalized.contains("remote") && normalized.contains("cache") {
                        result.remote_cache_hits += count;
                    }
                    if normalized.contains("disk") && normalized.contains("cache") {
                        result.disk_cache_hits += count;
                    }
                }
            }
            result.action_count = result
                .action_count
                .saturating_sub(result.process_counts.get("internal").copied().unwrap_or(0));
        }
    }
    Ok(result)
}
fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}
fn success_status() -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metrics_capture_native_cache_runners() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.json");
        fs::write(&path,r#"{"buildMetrics":{"actionSummary":{"actionsExecuted":4,"runnerCount":[{"name":"remote cache hit","count":3},{"name":"disk cache hit","count":1}]}}}"#).unwrap();
        let summary = build_summary(&path, true, 1.0).unwrap();
        assert_eq!(summary.remote_cache_hits, 3);
        assert_eq!(summary.disk_cache_hits, 1);
        assert_eq!(summary.action_count, 4);
    }
    #[test]
    fn protobuf_uint64_metrics_exclude_internal_bookkeeping() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("events.json");
        fs::write(&path,r#"{"buildMetrics":{"actionSummary":{"actionsExecuted":"5","runnerCount":[{"name":"internal","count":1},{"name":"darwin-sandbox","count":4}]}}}"#).unwrap();
        assert_eq!(build_summary(&path, true, 1.0).unwrap().action_count, 4);
    }
}
