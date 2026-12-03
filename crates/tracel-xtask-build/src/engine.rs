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
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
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
        let timings = StageTimings::new();
        let result = self.execute_timed(request, &timings);
        timings.finish(
            &self.paths.workspace_root,
            request,
            result.as_ref().is_ok_and(|s| s.success()),
        );
        result
    }

    fn execute_timed(&self, request: &BuildRequest, timings: &StageTimings) -> Result<ExitStatus> {
        if request.operation == BuildOperation::Clean {
            clean_workspace(&self.config, &self.workspace)?;
            return Ok(success_status());
        }
        self.paths.ensure()?;
        let _cache_lock = self.paths.lock_shared()?;
        let _workspace_lock = self.paths.lock_workspace()?;
        let graph = self.generate(request, timings)?;
        if graph.labels.is_empty() {
            println!("No test targets selected");
            return Ok(success_status());
        }
        let bazel = {
            let _stage = timings.stage("runtime", false);
            runtime::ensure_bazel(&self.config, &self.paths)?
        };
        let built = self.build(&bazel, &graph, request, timings)?;
        let status = built.status;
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
            let binary = self.output_file(
                &bazel,
                &graph,
                request,
                &test.label,
                &built.outputs,
                timings,
            )?;
            println!("Running {} ({})", test.package_name, test.label);
            let mut command = Command::new(&binary);
            command
                .args(&request.test_args)
                .current_dir(&test.package_directory)
                .envs(&request.env)
                .env("CARGO_MANIFEST_DIR", &test.package_directory);
            let _stage = timings.stage("test_execution", false);
            let status = command.status().context("executing Rust test harness")?;
            if !status.success() {
                return Ok(status);
            }
        }
        for test in &graph.doc_outputs {
            let binary = self.output_file(
                &bazel,
                &graph,
                request,
                &test.label,
                &built.outputs,
                timings,
            )?;
            let runfiles = binary
                .with_file_name(format!(
                    "{}.runfiles",
                    binary
                        .file_name()
                        .context("doctest runner filename")?
                        .to_string_lossy()
                ))
                .join("_main");
            if !runfiles.is_dir() {
                bail!(
                    "Bazel doctest runner has no local runfiles directory {}; select XTASK_BUILD_BACKEND=cargo",
                    runfiles.display()
                );
            }
            let adapted = adapt_doctest_runner(&fs::read_to_string(&binary)?)?;
            let directory = self.graph_root.join("doctest-runners");
            fs::create_dir_all(&directory)?;
            let digest = format!("{:x}", Sha256::digest(test.label.as_bytes()));
            let path = directory.join(format!("{}-{digest}.sh", std::process::id()));
            fs::write(&path, adapted)?;
            let _temporary = TemporaryRunner(path.clone());
            println!("Doc-tests {} ({})", test.package_name, test.label);
            let _stage = timings.stage("doctest_execution", false);
            let status = Command::new("bash")
                .arg(&path)
                .args(
                    request
                        .test_args
                        .iter()
                        .map(|argument| format!("--test-args={argument}")),
                )
                .current_dir(&runfiles)
                .envs(&request.env)
                .env("CARGO_MANIFEST_DIR", &test.package_directory)
                .status()
                .context("executing uncached Rust documentation tests")?;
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
        self.build_executable(request, package, bin, false)
    }

    /// Build and atomically materialize one Cargo example, including its dev dependencies.
    pub fn build_example(
        &self,
        request: &BuildRequest,
        package: &str,
        example: &str,
    ) -> Result<PathBuf> {
        self.build_executable(request, package, example, true)
    }

    fn build_executable(
        &self,
        request: &BuildRequest,
        package: &str,
        name: &str,
        example: bool,
    ) -> Result<PathBuf> {
        let timings = StageTimings::new();
        let result = self.build_executable_timed(request, package, name, example, &timings);
        timings.finish(&self.paths.workspace_root, request, result.is_ok());
        result
    }

    fn build_executable_timed(
        &self,
        request: &BuildRequest,
        package: &str,
        name: &str,
        example: bool,
        timings: &StageTimings,
    ) -> Result<PathBuf> {
        self.paths.ensure()?;
        let _cache_lock = self.paths.lock_shared()?;
        let _workspace_lock = self.paths.lock_workspace()?;
        let mut request = request.clone();
        request.operation = BuildOperation::Build;
        request.workspace = false;
        request.packages = vec![package.into()];
        request.binary_names = if example { vec![] } else { vec![name.into()] };
        request.binaries = false;
        request.library = false;
        request.examples = false;
        request.tests = false;
        request.all_targets = false;
        request.documentation = false;
        request.test_names.clear();
        request.example_names = if example { vec![name.into()] } else { vec![] };
        let graph = self.generate(&request, timings)?;
        let executable_labels = if example {
            &graph.example_labels
        } else {
            &graph.binary_labels
        };
        let label = executable_labels
            .get(&format!("{package}/{name}"))
            .with_context(|| {
                format!(
                    "{} '{name}' not found in package '{package}'",
                    if example { "example" } else { "binary" }
                )
            })?;
        let bazel = {
            let _stage = timings.stage("runtime", false);
            runtime::ensure_bazel(&self.config, &self.paths)?
        };
        let built = self.build(&bazel, &graph, &request, timings)?;
        if !built.status.success() {
            bail!("Bazel compilation failed with {}", built.status);
        }
        let source = self.output_file(&bazel, &graph, &request, label, &built.outputs, timings)?;
        let _stage = timings.stage("materialization", false);
        let digest = format!("{:x}", Sha256::digest(fs::read(&source)?));
        let destination = self
            .paths
            .binaries
            .join(graph.rust_version.replace('/', "_"))
            .join(&graph.target)
            .join(&request.profile)
            .join(package);
        let destination = if example {
            destination.join("examples")
        } else {
            destination
        };
        let destination = destination.join(digest).join(name);
        if !destination.exists() {
            fs::create_dir_all(destination.parent().unwrap())?;
            let temporary = destination.with_extension(format!("{}.tmp", std::process::id()));
            fs::copy(&source, &temporary)
                .with_context(|| format!("materializing {}", source.display()))?;
            fs::rename(temporary, &destination)?;
        }
        Ok(destination)
    }

    fn generate(&self, request: &BuildRequest, timings: &StageTimings) -> Result<GeneratedGraph> {
        let _stage = timings.stage("generation", true);
        let binary_cache_root = self
            .paths
            .binaries
            .parent()
            .context("managed binary cache parent")?;
        let legacy_target_cache = binary_cache_root
            .parent()
            .context("managed target cache parent")?
            .join("v1");
        let discovery = {
            let _stage = timings.stage("discovery", false);
            metadata::cargo_metadata(
                request.manifest_path.as_deref(),
                &request.cwd,
                request.toolchain.as_deref(),
                true,
                request.offline,
            )?
        };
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
            timings,
        )
    }
    fn command(&self, bazel: &Path, graph: &GeneratedGraph) -> Result<Command> {
        let mut command = Command::new(bazel);
        command
            .args(runtime::startup_args(&self.paths, &self.output_base)?)
            .current_dir(&graph.directory);
        Ok(command)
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
            .arg("--symlink_prefix=/");
        command.arg(format!(
            "--@rules_rust//rust/settings:pipelined_compilation={}",
            self.config.bazel.pipelined_compilation
        ));
        compiler_settings(command, &graph.target_flags, &graph.exec_flags);
        if let Some(jobs) = request.jobs {
            command.arg(format!("--jobs={jobs}"));
        }
        if matches!(
            request.operation,
            BuildOperation::Check | BuildOperation::Clippy
        ) {
            command.arg("--@rules_rust//rust/settings:always_enable_metadata_output_groups=true");
        }
        if request.operation == BuildOperation::Check {
            command.arg("--output_groups=build_metadata");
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
        timings: &StageTimings,
    ) -> Result<BazelBuild> {
        let _stage = timings.stage("build", false);
        let start = Instant::now();
        let events = graph.directory.join("build-events.json");
        let run = |local: bool| -> Result<(ExitStatus, String)> {
            let mut command = self.command(bazel, graph)?;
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
        let outputs = bep_outputs(&events, &self.output_base.join("execroot/_main"))?;
        Ok(BazelBuild { status, outputs })
    }
    fn output_file(
        &self,
        bazel: &Path,
        graph: &GeneratedGraph,
        request: &BuildRequest,
        label: &str,
        outputs: &BTreeMap<String, Vec<PathBuf>>,
        timings: &StageTimings,
    ) -> Result<PathBuf> {
        let _stage = timings.stage("output_query", true);
        // Build events already identify the selected executable. Avoid another
        // Bazel client/analysis round-trip for every test harness or bootstrap.
        if let Some(path) = single_executable_output(outputs.get(label).map(Vec::as_slice)) {
            return Ok(path);
        }
        // Retain cquery for older/incomplete event streams or ambiguous outputs.
        let _stage = timings.stage("output_cquery", false);
        let mut command = self.command(bazel, graph)?;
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
            .filter(|line| !line.is_empty() && !is_debug_artifact(Path::new(line)))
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

// The upstream stable runner reconstructs rustdoc's build environment but drops
// inherited runtime variables and ignores argv. Adapt only a managed local copy;
// Bazel's output and cache artifacts remain unchanged.
fn adapt_doctest_runner(source: &str) -> Result<String> {
    let mut lines: Vec<_> = source.lines().map(str::to_owned).collect();
    let environment = lines
        .iter()
        .position(|line| line == r"exec env - \")
        .context("unsupported Bazel doctest runner format; select XTASK_BUILD_BACKEND=cargo")?;
    lines[environment] = r"exec env \".into();
    let arguments = lines
        .iter()
        .rposition(|line| !line.is_empty())
        .context("empty Bazel doctest runner")?;
    lines[arguments].push_str(" \"$@\"");
    Ok(format!("{}\n", lines.join("\n")))
}

struct TemporaryRunner(PathBuf);
impl Drop for TemporaryRunner {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// Named file sets can be nested and arrive before or after target completion.
// Resolve only successful default output groups, never aspect or metadata outputs.
struct BazelBuild {
    status: ExitStatus,
    outputs: BTreeMap<String, Vec<PathBuf>>,
}

fn bep_outputs(path: &Path, execroot: &Path) -> Result<BTreeMap<String, Vec<PathBuf>>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let mut sets = BTreeMap::new();
    let mut targets: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for line in BufReader::new(fs::File::open(path)?).lines() {
        let event: serde_json::Value = serde_json::from_str(&line?)?;
        if let (Some(id), Some(set)) = (
            event
                .pointer("/id/namedSet/id")
                .and_then(serde_json::Value::as_str),
            event.get("namedSetOfFiles"),
        ) {
            sets.insert(id.to_owned(), set.clone());
        }
        let Some(completed) = event.get("completed") else {
            continue;
        };
        let Some(target) = event.pointer("/id/targetCompleted") else {
            continue;
        };
        if completed
            .get("success")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
            || target
                .get("aspect")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        let Some(label) = target.get("label").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(groups) = completed
            .get("outputGroup")
            .and_then(serde_json::Value::as_array)
        {
            for group in groups {
                if group.get("name").and_then(serde_json::Value::as_str) == Some("default")
                    && group.get("incomplete").and_then(serde_json::Value::as_bool) != Some(true)
                {
                    targets
                        .entry(label.to_owned())
                        .or_default()
                        .push(group.clone());
                }
            }
        }
    }
    let mut outputs = BTreeMap::new();
    for (label, groups) in targets {
        let mut files = BTreeSet::new();
        let complete = groups.iter().all(|group| {
            collect_bep_files(group, &sets, execroot, &mut BTreeSet::new(), &mut files)
        });
        if complete {
            outputs.insert(label, files.into_iter().collect());
        }
    }
    Ok(outputs)
}

fn collect_bep_files(
    group: &serde_json::Value,
    sets: &BTreeMap<String, serde_json::Value>,
    execroot: &Path,
    visited: &mut BTreeSet<String>,
    outputs: &mut BTreeSet<PathBuf>,
) -> bool {
    for key in ["files", "inlineFiles"] {
        if let Some(files) = group.get(key).and_then(serde_json::Value::as_array) {
            for file in files {
                let Some(path) = bep_file_path(file, execroot) else {
                    return false;
                };
                outputs.insert(path);
            }
        }
    }
    if let Some(children) = group.get("fileSets").and_then(serde_json::Value::as_array) {
        for child in children {
            let Some(id) = child.get("id").and_then(serde_json::Value::as_str) else {
                return false;
            };
            if !visited.insert(id.to_owned()) {
                return false;
            }
            let Some(set) = sets.get(id) else {
                return false;
            };
            if !collect_bep_files(set, sets, execroot, visited, outputs) {
                return false;
            }
            visited.remove(id);
        }
    }
    true
}

fn bep_file_path(file: &serde_json::Value, execroot: &Path) -> Option<PathBuf> {
    let prefixes = file.get("pathPrefix")?.as_array()?;
    let mut relative = PathBuf::new();
    for prefix in prefixes {
        relative.push(prefix.as_str()?);
    }
    relative.push(file.get("name")?.as_str()?);
    if !relative.starts_with("bazel-out")
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(execroot.join(relative))
}

fn is_debug_artifact(path: &Path) -> bool {
    path.components().any(|part| {
        let part = part.as_os_str().to_string_lossy();
        part.ends_with(".dSYM") || part.ends_with(".pdb")
    })
}

fn single_executable_output(outputs: Option<&[PathBuf]>) -> Option<PathBuf> {
    let mut files = outputs?.iter().filter(|path| !is_debug_artifact(path));
    let path = files.next()?;
    if files.next().is_none() && path.is_file() {
        Some(path.clone())
    } else {
        None
    }
}

/// Optional elapsed-stage diagnostics; guards retain failed-operation timings.
/// Parent stages explicitly include their children and must not be summed.
pub(crate) struct StageTimings {
    enabled: bool,
    started: Instant,
    stages: RefCell<BTreeMap<&'static str, StageMeasurement>>,
}

#[derive(Default, Serialize)]
struct StageMeasurement {
    seconds: f64,
    calls: u64,
    includes_children: bool,
}

impl StageTimings {
    fn new() -> Self {
        Self {
            enabled: std::env::var_os("XTASK_BUILD_TIMINGS").is_some_and(|value| value == "1"),
            started: Instant::now(),
            stages: RefCell::new(BTreeMap::new()),
        }
    }

    pub(crate) fn stage(&self, name: &'static str, includes_children: bool) -> StageTimer<'_> {
        StageTimer {
            timings: self.enabled.then_some(self),
            started: self.enabled.then(Instant::now),
            name,
            includes_children,
        }
    }

    fn finish(&self, root: &Path, request: &BuildRequest, success: bool) {
        if !self.enabled {
            return;
        }
        let document = serde_json::json!({
            "schema_version": 1,
            "total_seconds": self.started.elapsed().as_secs_f64(),
            "success": success,
            "request": {"operation": format!("{:?}", request.operation), "profile": request.profile},
            "stages": self.stages.borrow().iter().collect::<BTreeMap<_, _>>(),
        });
        let result = (|| -> Result<()> {
            fs::create_dir_all(root)?;
            fs::write(
                root.join("last-stages.json"),
                serde_json::to_vec_pretty(&document)?,
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            log::warn!("could not write optional build stage timings: {error}");
        }
    }
}

pub(crate) struct StageTimer<'a> {
    timings: Option<&'a StageTimings>,
    started: Option<Instant>,
    name: &'static str,
    includes_children: bool,
}

impl Drop for StageTimer<'_> {
    fn drop(&mut self) {
        if let (Some(timings), Some(started)) = (self.timings, self.started) {
            let mut stages = timings.stages.borrow_mut();
            let entry = stages.entry(self.name).or_default();
            entry.seconds += started.elapsed().as_secs_f64();
            entry.calls += 1;
            entry.includes_children |= self.includes_children;
        }
    }
}

fn compiler_settings(command: &mut Command, target: &[String], exec: &[String]) {
    // The singular settings are repeatable: one argv element preserves every
    // flag byte, including commas, quotes, backslashes, duplicates and order.
    for flag in target {
        command.arg(format!(
            "--@rules_rust//rust/settings:extra_rustc_flag={flag}"
        ));
    }
    for flag in exec {
        command.arg(format!(
            "--@rules_rust//rust/settings:extra_exec_rustc_flag={flag}"
        ));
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
    fn repeatable_compiler_settings_preserve_raw_flags_and_order() {
        let target = vec![
            "-Copt-level=3".into(),
            "--cfg".into(),
            r#"flavor="comma, quote\" slash\\ value""#.into(),
            "-Copt-level=1".into(),
            "--cfg".into(),
            "duplicate".into(),
            "--cfg".into(),
            "duplicate".into(),
        ];
        let exec = vec!["-Copt-level=0".into(), "-Cpanic=unwind".into()];
        let mut command = Command::new("not-executed");
        compiler_settings(&mut command, &target, &exec);
        let expected: Vec<_> =
            target
                .iter()
                .map(|flag| format!("--@rules_rust//rust/settings:extra_rustc_flag={flag}"))
                .chain(exec.iter().map(|flag| {
                    format!("--@rules_rust//rust/settings:extra_exec_rustc_flag={flag}")
                }))
                .collect();
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(
            command
                .get_args()
                .all(|arg| !arg.to_str().unwrap().contains("extra_rustc_flags="))
        );
    }

    #[test]
    fn doctest_adaptation_preserves_build_env_and_forwards_runtime_arguments() {
        let source = "#!/usr/bin/env bash\n\nexec env - \\\nCARGO_PKG_NAME='fixture' \\\n'process_wrapper' '--' 'rustdoc' '--test' 'src/lib.rs'\n";
        let adapted = adapt_doctest_runner(source).unwrap();
        assert!(!adapted.contains("exec env - "));
        assert!(adapted.contains("CARGO_PKG_NAME='fixture'"));
        assert!(adapted.ends_with("'src/lib.rs' \"$@\"\n"));
        assert!(adapt_doctest_runner("unexpected future runner format").is_err());
    }

    #[test]
    fn event_outputs_resolve_nested_sets_and_ignore_aspects() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("bazel-out/dbg/bin/pkg/example");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, "executable").unwrap();
        let events = temp.path().join("events.json");
        let records = [
            serde_json::json!({"id":{"targetCompleted":{"label":"//pkg:example","configuration":{"id":"cfg"}}},"completed":{"success":true,"outputGroup":[{"name":"default","fileSets":[{"id":"nested"}]}]}}),
            serde_json::json!({"id":{"namedSet":{"id":"nested"}},"namedSetOfFiles":{"fileSets":[{"id":"files"}]}}),
            serde_json::json!({"id":{"namedSet":{"id":"files"}},"namedSetOfFiles":{"files":[{"name":"pkg/example","pathPrefix":["bazel-out","dbg","bin"]},{"name":"pkg/example.dSYM/Contents/Resources/DWARF/example","pathPrefix":["bazel-out","dbg","bin"]}]}}),
            serde_json::json!({"id":{"targetCompleted":{"label":"//pkg:example","aspect":"lint"}},"completed":{"success":true,"outputGroup":[{"name":"default","inlineFiles":[{"name":"pkg/lint.log","pathPrefix":["bazel-out","dbg","bin"]}]}]}}),
        ];
        fs::write(
            &events,
            records.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        let outputs = bep_outputs(&events, temp.path()).unwrap();
        assert_eq!(outputs["//pkg:example"].len(), 2);
        assert_eq!(
            single_executable_output(outputs.get("//pkg:example").map(Vec::as_slice)),
            Some(executable)
        );
    }

    #[test]
    fn event_outputs_do_not_trust_missing_cyclic_or_unsafe_sets() {
        let temp = tempfile::tempdir().unwrap();
        let events = temp.path().join("events.json");
        for set in [
            serde_json::json!({"fileSets":[{"id":"missing"}]}),
            serde_json::json!({"fileSets":[{"id":"files"}]}),
            serde_json::json!({"files":[{"name":"../../outside","pathPrefix":["bazel-out"]}]}),
            serde_json::json!({"files":[{"name":"/outside","pathPrefix":["bazel-out"]}]}),
        ] {
            let target = serde_json::json!({"id":{"targetCompleted":{"label":"//pkg:bin"}},"completed":{"success":true,"outputGroup":[{"name":"default","fileSets":[{"id":"files"}]}]}});
            let named = serde_json::json!({"id":{"namedSet":{"id":"files"}},"namedSetOfFiles":set});
            fs::write(&events, format!("{target}\n{named}\n")).unwrap();
            assert!(
                !bep_outputs(&events, temp.path())
                    .unwrap()
                    .contains_key("//pkg:bin")
            );
        }
    }

    #[test]
    fn executable_selection_falls_back_for_missing_or_ambiguous_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        assert!(single_executable_output(Some(std::slice::from_ref(&first))).is_none());
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();
        assert!(single_executable_output(Some(&[first.clone(), second])).is_none());
        assert_eq!(
            single_executable_output(Some(std::slice::from_ref(&first))),
            Some(first)
        );
    }

    #[test]
    fn timing_guards_record_nested_and_repeated_failed_phases() {
        let timings = StageTimings {
            enabled: true,
            started: Instant::now(),
            stages: RefCell::new(BTreeMap::new()),
        };
        {
            let _outer = timings.stage("generation", true);
            for _ in 0..2 {
                let _inner = timings.stage("discovery", false);
            }
        }
        let stages = timings.stages.borrow();
        assert_eq!(stages["generation"].calls, 1);
        assert!(stages["generation"].includes_children);
        assert_eq!(stages["discovery"].calls, 2);
        assert!(!stages["discovery"].includes_children);
        assert!(stages["generation"].seconds >= stages["discovery"].seconds);
    }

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
