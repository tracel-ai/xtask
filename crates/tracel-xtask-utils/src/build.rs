//! Cargo-compatible compilation entry points with one contextual backend decision.
//!
//! Global --cargo/--bazel/--auto choices override XTASK_BUILD_BACKEND and
//! workspace configuration. Without the bazel feature, existing Cargo execution
//! remains unchanged. Generic process helpers always run the requested program.

#[cfg(feature = "bazel")]
use std::time::Instant;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[cfg(feature = "bazel")]
use crate::backend_mode;
use crate::process;

pub use crate::backend_mode::BackendMode;
#[cfg(feature = "bazel")]
pub use tracel_xtask_build::{BuildOperation, BuildRequest, Engine};

/// One complete request and its backend decision. Consume this token to execute
/// or materialize a custom executable; do not ask the selector a second time.
pub struct SelectedBuild {
    args: Vec<String>,
    envs: Option<HashMap<String, String>>,
    path: Option<PathBuf>,
    #[cfg(feature = "bazel")]
    started: Instant,
    #[cfg(feature = "bazel")]
    decision: tracel_xtask_build::selection::BackendDecision,
    #[cfg(feature = "bazel")]
    request: Option<BuildRequest>,
    #[cfg(feature = "bazel")]
    repository: PathBuf,
    #[cfg(feature = "bazel")]
    workspace: PathBuf,
    #[cfg(feature = "bazel")]
    clean_both: bool,
}

impl SelectedBuild {
    /// Inspect the already selected backend without making another decision.
    pub fn uses_bazel(&self) -> bool {
        #[cfg(feature = "bazel")]
        {
            self.decision.backend == tracel_xtask_build::selection::Backend::Bazel
        }
        #[cfg(not(feature = "bazel"))]
        {
            false
        }
    }

    fn args(&self) -> Vec<&str> {
        self.args.iter().map(String::as_str).collect()
    }
    fn envs(&self) -> Option<HashMap<&str, &str>> {
        self.envs.as_ref().map(|env| {
            env.iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect()
        })
    }

    fn complete(self, result: anyhow::Result<bool>) -> anyhow::Result<()> {
        #[cfg(feature = "bazel")]
        if matches!(result, Ok(true)) {
            self.decision.record_success(self.started.elapsed());
        }
        result.map(|_| ())
    }

    /// Execute the complete request once. Compiler and test errors are returned
    /// directly; they are never retried through the other backend.
    pub fn run(self, error_msg: &str) -> anyhow::Result<()> {
        #[cfg(feature = "bazel")]
        if self.clean_both {
            // Auto full-workspace clean has explicit dual scope. This is not
            // a retry, and never removes the shared compiled-artifact cache.
            process::run_process(
                "cargo",
                &self.args(),
                self.envs(),
                self.path.as_deref(),
                error_msg,
            )?;
            self.run_native(error_msg)?;
            return self.complete(Ok(true));
        }
        let result = if self.uses_bazel() {
            self.run_native(error_msg).map(|_| true)
        } else {
            process::run_process(
                "cargo",
                &self.args(),
                self.envs(),
                self.path.as_deref(),
                error_msg,
            )
            .map(|_| true)
        };
        self.complete(result)
    }

    /// Build a named example and return its executable. Cargo uses the supplied
    /// expected path; Bazel returns its managed materialized executable.
    /// Selection and success timing cover this entire compilation request.
    pub fn build_example(
        self,
        package: &str,
        example: &str,
        cargo_binary: PathBuf,
        error_msg: &str,
    ) -> anyhow::Result<PathBuf> {
        #[cfg(feature = "bazel")]
        if self.uses_bazel() {
            use anyhow::Context as _;
            let request = self.request.as_ref().expect("selected native request");
            let engine =
                Engine::new(&self.workspace, &self.repository).context(error_msg.to_owned())?;
            let binary = engine
                .build_example(request, package, example)
                .context(error_msg.to_owned())?;
            self.complete(Ok(true))?;
            return Ok(binary);
        }
        #[cfg(not(feature = "bazel"))]
        let _ = (package, example);
        self.run(error_msg)?;
        Ok(cargo_binary)
    }

    #[cfg(feature = "bazel")]
    fn run_native(&self, error_msg: &str) -> anyhow::Result<()> {
        use anyhow::Context as _;
        let request = self.request.as_ref().expect("selected native request");
        let engine =
            Engine::new(&self.workspace, &self.repository).context(error_msg.to_owned())?;
        let status = engine.execute(request).context(error_msg.to_owned())?;
        if !status.success() {
            return Err(process::ProcessExitError {
                message: error_msg.to_owned(),
                status,
                signal: None,
            }
            .into());
        }
        Ok(())
    }

    #[cfg(not(feature = "bazel"))]
    fn run_native(&self, _error_msg: &str) -> anyhow::Result<()> {
        unreachable!("native backend requires the bazel feature")
    }
}

/// Select once using the complete arguments, command-local environment and cwd.
/// Source/cache hints never replace either backend's own input validation.
pub fn select_cargo(
    args: &[&str],
    envs: Option<HashMap<&str, &str>>,
    path: Option<&Path>,
) -> anyhow::Result<SelectedBuild> {
    #[cfg(feature = "bazel")]
    let started = Instant::now();
    #[cfg(feature = "bazel")]
    let (decision, request, repository, workspace, clean_both) =
        select_native(args, envs.as_ref(), path)?;
    #[cfg(feature = "bazel")]
    if command_env(envs.as_ref(), "XTASK_BACKEND_VERBOSE").as_deref() == Some("1") {
        crate::group_info!(
            "Backend selection: {:.3}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
    Ok(SelectedBuild {
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        envs: envs.map(|values| {
            values
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect()
        }),
        path: path.map(Path::to_owned),
        #[cfg(feature = "bazel")]
        started,
        #[cfg(feature = "bazel")]
        decision,
        #[cfg(feature = "bazel")]
        request,
        #[cfg(feature = "bazel")]
        repository,
        #[cfg(feature = "bazel")]
        workspace,
        #[cfg(feature = "bazel")]
        clean_both,
    })
}

/// Context-free queries cannot predict auto safely. Custom executable workflows
/// should retain a select_cargo token instead of checking then selecting again.
#[deprecated(note = "use select_cargo(...), then SelectedBuild::run or ::build_example")]
pub fn uses_bazel(args: &[&str], envs: Option<&HashMap<&str, &str>>) -> anyhow::Result<bool> {
    #[cfg(not(feature = "bazel"))]
    {
        let _ = (args, envs);
        Ok(false)
    }
    #[cfg(feature = "bazel")]
    {
        let explicit = backend_mode::explicit_override().map(core_mode);
        let environment = command_env(envs, "XTASK_BUILD_BACKEND");
        let cwd = std::env::current_dir()?;
        let (_, workspace) = project_paths(args, &cwd, envs);
        let repository = repository_root(&workspace, envs);
        let configured = if explicit.is_none() && environment.is_none() {
            tracel_xtask_build::config::Config::load(&repository, &workspace)?
                .build
                .backend
        } else {
            None
        };
        let mode = tracel_xtask_build::selection::resolve_mode(
            explicit,
            environment.as_deref(),
            configured,
            tracel_xtask_build::selection::BackendMode::Bazel,
        )?;
        anyhow::ensure!(
            mode != tracel_xtask_build::selection::BackendMode::Auto,
            "uses_bazel cannot resolve auto; use select_cargo with the complete request"
        );
        if mode == tracel_xtask_build::selection::BackendMode::Cargo {
            return Ok(false);
        }
        Ok(supported_operation(args) && !instrumented(envs))
    }
}

/// Run a Cargo operation using one selected compilation backend.
pub fn run_cargo(
    args: &[&str],
    envs: Option<HashMap<&str, &str>>,
    path: Option<&Path>,
    error_msg: &str,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "bazel"))]
    {
        return process::run_process("cargo", args, envs, path, error_msg);
    }
    #[cfg(feature = "bazel")]
    {
        select_cargo(args, envs, path)?.run(error_msg)
    }
}

#[cfg(any(feature = "bazel", test))]
fn workspace_args<'a>(args: &[&'a str], excluded: &'a [String]) -> Vec<&'a str> {
    let delimiter = args
        .iter()
        .position(|arg| *arg == "--")
        .unwrap_or(args.len());
    let mut combined = args[..delimiter].to_vec();
    for package in excluded {
        combined.extend(["--exclude", package.as_str()]);
    }
    combined.extend_from_slice(&args[delimiter..]);
    combined
}

/// Run a workspace operation with exclusions included before selection.
#[allow(clippy::too_many_arguments)]
pub fn run_cargo_for_workspace<'a>(
    args: &[&'a str],
    envs: Option<HashMap<&str, &str>>,
    excluded: &'a [String],
    group_regexp: Option<&str>,
    group_name: Option<&str>,
    error_msg: &str,
    ignore_log: Option<&str>,
    ignore_msg: Option<&str>,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "bazel"))]
    {
        return process::run_process_for_workspace(
            "cargo",
            args,
            envs,
            excluded,
            group_regexp,
            group_name,
            error_msg,
            ignore_log,
            ignore_msg,
        );
    }
    #[cfg(feature = "bazel")]
    {
        let combined = workspace_args(args, excluded);
        let selected = select_cargo(&combined, envs, None)?;
        if selected.uses_bazel() || selected.clean_both {
            return selected.run(error_msg);
        }
        let result = process::run_process_for_workspace_outcome(
            "cargo",
            &selected.args(),
            selected.envs(),
            &[],
            group_regexp,
            group_name,
            error_msg,
            ignore_log,
            ignore_msg,
        );
        selected.complete(result)
    }
}

/// Apply package filters before doing any selection or backend setup.
#[allow(clippy::too_many_arguments)]
pub fn run_cargo_for_package(
    package: &String,
    args: &[&str],
    envs: Option<HashMap<&str, &str>>,
    excluded: &[String],
    only: &[String],
    error_msg: &str,
    ignore_log: Option<&str>,
    ignore_msg: Option<&str>,
) -> anyhow::Result<()> {
    if excluded.contains(package) || (!only.is_empty() && !only.contains(package)) {
        crate::group_info!("Skip '{}' because it has been excluded!", package);
        return Ok(());
    }
    #[cfg(not(feature = "bazel"))]
    {
        return process::run_process_for_package(
            "cargo", package, args, envs, excluded, only, error_msg, ignore_log, ignore_msg,
        );
    }
    #[cfg(feature = "bazel")]
    {
        let selected = select_cargo(args, envs, None)?;
        if selected.uses_bazel() || selected.clean_both {
            return selected.run(error_msg);
        }
        let result = process::run_process_for_package_outcome(
            "cargo",
            package,
            &selected.args(),
            selected.envs(),
            excluded,
            only,
            error_msg,
            ignore_log,
            ignore_msg,
        );
        selected.complete(result)
    }
}

#[cfg(feature = "bazel")]
fn core_mode(mode: BackendMode) -> tracel_xtask_build::selection::BackendMode {
    use tracel_xtask_build::selection::BackendMode as Core;
    match mode {
        BackendMode::Cargo => Core::Cargo,
        BackendMode::Bazel => Core::Bazel,
        BackendMode::Auto => Core::Auto,
    }
}

#[cfg(feature = "bazel")]
fn command_env(envs: Option<&HashMap<&str, &str>>, name: &str) -> Option<String> {
    envs.and_then(|values| values.get(name).map(|value| (*value).to_owned()))
        .or_else(|| std::env::var(name).ok())
}

#[cfg(feature = "bazel")]
fn supported_operation(args: &[&str]) -> bool {
    matches!(
        args.iter().find(|arg| !arg.starts_with('+')).copied(),
        Some("build" | "check" | "clippy" | "test" | "clean")
    )
}

#[cfg(feature = "bazel")]
fn instrumented(envs: Option<&HashMap<&str, &str>>) -> bool {
    ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"]
        .iter()
        .filter_map(|key| command_env(envs, key))
        .any(|flags| flags.contains("instrument-coverage") || flags.contains("sanitizer"))
        || command_env(envs, "LLVM_PROFILE_FILE").is_some()
}

#[cfg(feature = "bazel")]
fn repository_root(cwd: &Path, envs: Option<&HashMap<&str, &str>>) -> PathBuf {
    let mut command = std::process::Command::new("git");
    command
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd);
    if let Some(envs) = envs {
        command.envs(envs);
    }
    command
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|root| PathBuf::from(root.trim()))
        .unwrap_or_else(|| cwd.to_owned())
}

/// Cargo locate-project is used only for contextual feature-enabled routing,
/// never on the feature-disabled legacy path.
#[cfg(feature = "bazel")]
fn project_paths(
    args: &[&str],
    cwd: &Path,
    envs: Option<&HashMap<&str, &str>>,
) -> (PathBuf, PathBuf) {
    let mut command = std::process::Command::new("cargo");
    if args.first().is_some_and(|arg| arg.starts_with('+')) {
        command.arg(args[0]);
    }
    command
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .current_dir(cwd);
    let delimiter = args
        .iter()
        .position(|arg| *arg == "--")
        .unwrap_or(args.len());
    for (index, arg) in args[..delimiter].iter().enumerate() {
        if *arg == "--manifest-path" {
            if let Some(value) = args.get(index + 1) {
                command.args(["--manifest-path", value]);
            }
        } else if let Some(value) = arg.strip_prefix("--manifest-path=") {
            command.args(["--manifest-path", value]);
        }
    }
    if let Some(envs) = envs {
        command.envs(envs);
    }
    let workspace = command
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|manifest| PathBuf::from(manifest.trim()).parent().map(Path::to_owned))
        .filter(|workspace| workspace.is_dir())
        .unwrap_or_else(|| {
            cwd.ancestors()
                .find(|parent| parent.join("Cargo.toml").is_file())
                .unwrap_or(cwd)
                .to_owned()
        });
    (cwd.to_owned(), workspace)
}

#[cfg(feature = "bazel")]
fn select_native(
    args: &[&str],
    envs: Option<&HashMap<&str, &str>>,
    path: Option<&Path>,
) -> anyhow::Result<(
    tracel_xtask_build::selection::BackendDecision,
    Option<BuildRequest>,
    PathBuf,
    PathBuf,
    bool,
)> {
    use tracel_xtask_build::{
        NativeCapability,
        config::Config,
        selection::{self, BackendDecision, BackendMode as Core, SelectionContext, SelectionScope},
    };
    let cwd = path.map(Path::to_owned).unwrap_or(std::env::current_dir()?);
    let explicit = backend_mode::explicit_override().map(core_mode);
    let environment = command_env(envs, "XTASK_BUILD_BACKEND");
    let preliminary = selection::resolve_mode(explicit, environment.as_deref(), None, Core::Bazel)?;
    let overridden = explicit.is_some() || environment.is_some();
    let forced_bazel = overridden && preliminary == Core::Bazel;
    let capability = || BuildRequest::native_capability(args, &cwd, envs.cloned());

    let specialized = !supported_operation(args) || instrumented(envs);
    if specialized && overridden {
        anyhow::ensure!(
            !forced_bazel,
            "this Cargo workflow requires Cargo; select --cargo or --auto"
        );
        let decision = BackendDecision::cargo("specialized Cargo workflow");
        if preliminary == Core::Auto
            || command_env(envs, "XTASK_BACKEND_VERBOSE").as_deref() == Some("1")
        {
            crate::group_info!("Build backend: cargo ({})", decision.reason);
        }
        return Ok((decision, None, cwd.clone(), cwd, false));
    }
    if preliminary == Core::Auto {
        if let NativeCapability::UnsupportedNative { reason } = capability() {
            let decision = BackendDecision::cargo(reason);
            crate::group_info!("Build backend: cargo ({})", decision.reason);
            return Ok((decision, None, cwd.clone(), cwd, false));
        }
    }
    let (_, workspace) = project_paths(args, &cwd, envs);
    let repository = repository_root(&workspace, envs);
    // Explicit Cargo never depends on native configuration being valid.
    let config = if (overridden && preliminary == Core::Cargo) || specialized {
        Config::load(&repository, &workspace).unwrap_or_default()
    } else {
        Config::load(&repository, &workspace)?
    };
    let mode = selection::resolve_mode(
        explicit,
        environment.as_deref(),
        config.build.backend,
        Core::Bazel,
    )?;
    if specialized {
        let configured_bazel = config.build.backend == Some(Core::Bazel);
        anyhow::ensure!(
            !configured_bazel,
            "configured Bazel mode does not support this Cargo workflow; select --cargo or --auto"
        );
        let decision = BackendDecision::cargo("specialized Cargo workflow");
        if mode == Core::Auto || command_env(envs, "XTASK_BACKEND_VERBOSE").as_deref() == Some("1")
        {
            crate::group_info!("Build backend: cargo ({})", decision.reason);
        }
        return Ok((decision, None, repository, workspace, false));
    }
    let request = match capability() {
        NativeCapability::Supported(request) => *request,
        NativeCapability::UnsupportedNative { reason } => {
            if mode == Core::Bazel {
                // Explicit native errors retain the detailed parser diagnostic.
                BuildRequest::from_cargo_args(args, &cwd, envs.cloned())?;
                unreachable!("capability and parser must agree");
            }
            let decision = BackendDecision::cargo(reason);
            if mode == Core::Auto {
                crate::group_info!("Build backend: cargo ({})", decision.reason);
            }
            return Ok((decision, None, repository, workspace, false));
        }
    };
    let decision = selection::select(SelectionContext {
        mode,
        scope: SelectionScope::Build,
        request: &request,
        repository_root: &repository,
        workspace: &workspace,
        config: &config,
    });
    if mode == Core::Auto || command_env(envs, "XTASK_BACKEND_VERBOSE").as_deref() == Some("1") {
        crate::group_info!("Build backend: {} ({})", decision.backend, decision.reason);
    } else if decision.backend == selection::Backend::Bazel {
        crate::group_info!("Build backend: Bazel");
    }
    let clean_both = mode == Core::Auto && request.operation == BuildOperation::Clean;
    if clean_both {
        crate::group_info!(
            "Auto clean: Cargo and native workspace outputs; shared caches retained"
        );
    }
    Ok((decision, Some(request), repository, workspace, clean_both))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn workspace_exclusions_are_part_of_the_complete_request() {
        let excluded = vec!["excluded".to_owned()];
        assert_eq!(
            workspace_args(&["test", "--workspace", "--", "--nocapture"], &excluded),
            [
                "test",
                "--workspace",
                "--exclude",
                "excluded",
                "--",
                "--nocapture"
            ]
        );
    }

    #[cfg(feature = "bazel")]
    #[test]
    #[serial_test::serial]
    fn auto_keeps_specialized_workflows_in_cargo_and_explicit_native_errors() {
        backend_mode::set_override(None).unwrap();
        for args in [&["doc"][..], &["miri", "test"], &["build", "--unsupported"]] {
            let env = HashMap::from([("XTASK_BUILD_BACKEND", "auto")]);
            assert!(!select_cargo(args, Some(env), None).unwrap().uses_bazel());
        }
        let env = HashMap::from([
            ("XTASK_BUILD_BACKEND", "bazel"),
            ("RUSTFLAGS", "-Cinstrument-coverage"),
        ]);
        assert!(select_cargo(&["test"], Some(env), None).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn excluded_packages_skip_before_any_backend_setup() {
        run_cargo_for_package(
            &"excluded".into(),
            &["build", "--unsupported"],
            Some(HashMap::from([("XTASK_BUILD_BACKEND", "invalid")])),
            &["excluded".into()],
            &[],
            "should not execute",
            None,
            None,
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn fake_cargo(directory: &Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let executable = directory.join("cargo");
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$XTASK_TEST_ARGS_FILE\"\npwd > \"$XTASK_TEST_CWD_FILE\"\nexit \"${XTASK_TEST_EXIT_CODE:-0}\"\n",
        ).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        executable
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cargo_override_preserves_arguments_environment_directory_and_exit_status() {
        let directory = tempfile::tempdir().unwrap();
        fake_cargo(directory.path());
        let args_file = directory.path().join("args");
        let cwd_file = directory.path().join("cwd");
        let mut env = HashMap::from([
            ("PATH", directory.path().to_str().unwrap()),
            ("XTASK_BUILD_BACKEND", "cargo"),
            ("XTASK_TEST_ARGS_FILE", args_file.to_str().unwrap()),
            ("XTASK_TEST_CWD_FILE", cwd_file.to_str().unwrap()),
        ]);
        run_cargo(
            &["build", "-p", "example"],
            Some(env.clone()),
            Some(directory.path()),
            "build failed",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&args_file).unwrap(),
            "build\n-p\nexample\n"
        );
        let observed_directory = std::fs::read_to_string(&cwd_file).unwrap();
        assert_eq!(
            Path::new(observed_directory.trim()).canonicalize().unwrap(),
            directory.path().canonicalize().unwrap()
        );
        env.insert("XTASK_TEST_EXIT_CODE", "17");
        let error = run_cargo(
            &["build"],
            Some(env),
            Some(directory.path()),
            "build failed",
        )
        .unwrap_err();
        let error = error.downcast_ref::<process::ProcessExitError>().unwrap();
        assert_eq!(error.status.code(), Some(17));
        assert_eq!(error.message, "build failed");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cargo_workspace_filters_precede_test_harness_arguments() {
        let directory = tempfile::tempdir().unwrap();
        fake_cargo(directory.path());
        let args_file = directory.path().join("args");
        let cwd_file = directory.path().join("cwd");
        let env = HashMap::from([
            ("PATH", directory.path().to_str().unwrap()),
            ("XTASK_BUILD_BACKEND", "cargo"),
            ("XTASK_TEST_ARGS_FILE", args_file.to_str().unwrap()),
            ("XTASK_TEST_CWD_FILE", cwd_file.to_str().unwrap()),
        ]);
        run_cargo_for_workspace(
            &["test", "--workspace", "--", "--nocapture"],
            Some(env),
            &["excluded".into()],
            None,
            None,
            "tests failed",
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&args_file).unwrap(),
            "test\n--workspace\n--exclude\nexcluded\n--\n--nocapture\n"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn generic_process_always_runs_requested_program() {
        let directory = tempfile::tempdir().unwrap();
        fake_cargo(directory.path());
        let args_file = directory.path().join("args");
        let cwd_file = directory.path().join("cwd");
        let env = HashMap::from([
            ("PATH", directory.path().to_str().unwrap()),
            ("XTASK_BUILD_BACKEND", "bazel"),
            ("XTASK_TEST_ARGS_FILE", args_file.to_str().unwrap()),
            ("XTASK_TEST_CWD_FILE", cwd_file.to_str().unwrap()),
        ]);
        process::run_process("cargo", &["build"], Some(env), None, "failed").unwrap();
        assert_eq!(std::fs::read_to_string(&args_file).unwrap(), "build\n");
    }

    #[cfg(feature = "bazel")]
    #[test]
    #[serial_test::serial]
    fn manifest_in_another_repository_uses_its_config_root_without_changing_cwd() {
        backend_mode::set_override(None).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let caller = directory.path().join("caller");
        let repository = directory.path().join("destination");
        let workspace = repository.join("workspace");
        std::fs::create_dir_all(&caller).unwrap();
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        for root in [&caller, &repository] {
            assert!(
                std::process::Command::new("git")
                    .args(["init", "--quiet"])
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(caller.join("xtask.toml"), "[build]\nbackend = \"bazel\"\n").unwrap();
        std::fs::write(
            repository.join("xtask.toml"),
            "[build]\nbackend = \"cargo\"\n",
        )
        .unwrap();
        let manifest = workspace.join("Cargo.toml");
        std::fs::write(&manifest, "[package]\nname = \"isolated-probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n").unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "").unwrap();
        let env = HashMap::from([("XTASK_BUILD_BACKEND", "cargo")]);
        let selected = select_cargo(
            &["build", "--manifest-path", manifest.to_str().unwrap()],
            Some(env),
            Some(&caller),
        )
        .unwrap();
        assert_eq!(
            selected.repository.canonicalize().unwrap(),
            repository.canonicalize().unwrap()
        );
        assert_eq!(
            selected.workspace.canonicalize().unwrap(),
            workspace.canonicalize().unwrap()
        );
        assert_eq!(selected.request.as_ref().unwrap().cwd, caller);
        assert_eq!(
            tracel_xtask_build::config::Config::load(&selected.repository, &selected.workspace)
                .unwrap()
                .build
                .backend,
            Some(tracel_xtask_build::selection::BackendMode::Cargo)
        );
    }

    #[cfg(feature = "bazel")]
    #[test]
    #[serial_test::serial]
    fn configured_bazel_rejects_specialized_workflows_but_default_keeps_cargo() {
        backend_mode::set_override(None).unwrap();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let env = HashMap::from([("RUSTFLAGS", "-Cinstrument-coverage")]);
        assert!(
            !select_cargo(&["test"], Some(env.clone()), Some(directory.path()))
                .unwrap()
                .uses_bazel()
        );
        std::fs::write(
            directory.path().join("xtask.toml"),
            "[build]\nbackend = \"bazel\"\n",
        )
        .unwrap();
        assert!(select_cargo(&["test"], Some(env), Some(directory.path())).is_err());
        assert!(select_cargo(&["doc"], None, Some(directory.path())).is_err());
    }

    #[cfg(feature = "bazel")]
    #[test]
    #[serial_test::serial]
    fn auto_clean_has_explicit_full_workspace_scope_only() {
        backend_mode::set_override(None).unwrap();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let env = HashMap::from([("XTASK_BUILD_BACKEND", "auto")]);
        let full = select_cargo(&["clean"], Some(env.clone()), Some(directory.path())).unwrap();
        assert!(full.clean_both);
        let restricted = select_cargo(
            &["clean", "-p", "example"],
            Some(env),
            Some(directory.path()),
        )
        .unwrap();
        assert!(!restricted.clean_both);
        assert!(!restricted.uses_bazel());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn explicit_cargo_wins_invalid_lower_priority_env_and_config() {
        use crate::backend_mode::{self, BackendMode};
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                backend_mode::set_override(None).unwrap();
            }
        }
        let directory = tempfile::tempdir().unwrap();
        fake_cargo(directory.path());
        std::fs::write(directory.path().join("xtask.toml"), "invalid TOML = [").unwrap();
        let args_file = directory.path().join("args");
        let cwd_file = directory.path().join("cwd");
        let env = HashMap::from([
            ("PATH", directory.path().to_str().unwrap()),
            ("XTASK_BUILD_BACKEND", "invalid"),
            ("XTASK_TEST_ARGS_FILE", args_file.to_str().unwrap()),
            ("XTASK_TEST_CWD_FILE", cwd_file.to_str().unwrap()),
        ]);
        backend_mode::set_override(Some(BackendMode::Cargo)).unwrap();
        let _reset = Reset;
        run_cargo(
            &["build", "--unsupported-by-native"],
            Some(env),
            Some(directory.path()),
            "failed",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(args_file).unwrap(),
            "build\n--unsupported-by-native\n"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn ignored_cargo_failure_is_not_a_successful_execution_sample() {
        let directory = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let cargo = directory.path().join("cargo");
        std::fs::write(&cargo, "#!/bin/sh\necho ignored-warning >&2\nexit 17\n").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = HashMap::from([("PATH", directory.path().to_str().unwrap())]);
        let success = process::run_process_for_workspace_outcome(
            "cargo",
            &["build"],
            Some(env),
            &[],
            None,
            None,
            "failed",
            Some("ignored-warning"),
            None,
        )
        .unwrap();
        assert!(!success);
    }
}
