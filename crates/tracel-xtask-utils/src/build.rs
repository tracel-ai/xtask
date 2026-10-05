//! Cargo-compatible compilation entry points.
//!
//! With the `bazel` feature, supported compilation operations use native Bazel
//! actions. Generic helpers in [`crate::process`] always run the requested
//! executable. Documentation, Miri, formatting, and instrumented compilation
//! continue to use Cargo. Set `XTASK_BUILD_BACKEND=cargo` to explicitly select
//! Cargo for the complete invocation.

use std::{collections::HashMap, path::Path};

use crate::process;

/// The structured native build API, available only with explicit Bazel opt-in.
#[cfg(feature = "bazel")]
pub use tracel_xtask_build::{BuildOperation, BuildRequest, Engine};

/// Run a Cargo operation using the selected compilation backend.
pub fn run_cargo(
    args: &[&str],
    envs: Option<HashMap<&str, &str>>,
    path: Option<&Path>,
    error_msg: &str,
) -> anyhow::Result<()> {
    if use_bazel(args, envs.as_ref())? {
        return run_bazel(args, envs, path, error_msg);
    }
    process::run_process("cargo", args, envs, path, error_msg)
}

/// Run a workspace operation, preserving Cargo output handling when selected.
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
    if use_bazel(args, envs.as_ref())? {
        // Cargo options must stay before test-harness/compiler arguments.
        let delimiter = args
            .iter()
            .position(|arg| *arg == "--")
            .unwrap_or(args.len());
        let mut combined = args[..delimiter].to_vec();
        for package in excluded {
            combined.extend(["--exclude", package.as_str()]);
        }
        combined.extend_from_slice(&args[delimiter..]);
        return run_bazel(&combined, envs, None, error_msg);
    }
    process::run_process_for_workspace(
        "cargo",
        args,
        envs,
        excluded,
        group_regexp,
        group_name,
        error_msg,
        ignore_log,
        ignore_msg,
    )
}

/// Run a package operation, respecting package filters before backend setup.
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
    if use_bazel(args, envs.as_ref())? {
        return run_bazel(args, envs, None, error_msg);
    }
    process::run_process_for_package(
        "cargo", package, args, envs, excluded, only, error_msg, ignore_log, ignore_msg,
    )
}

#[cfg(not(feature = "bazel"))]
fn use_bazel(_args: &[&str], _envs: Option<&HashMap<&str, &str>>) -> anyhow::Result<bool> {
    // Neither configuration nor environment activates an uncompiled backend.
    Ok(false)
}

#[cfg(feature = "bazel")]
fn use_bazel(args: &[&str], envs: Option<&HashMap<&str, &str>>) -> anyhow::Result<bool> {
    use_bazel_with_env(args, |name| {
        envs.and_then(|values| values.get(name).map(|value| (*value).to_owned()))
            .or_else(|| std::env::var(name).ok())
    })
}

#[cfg(feature = "bazel")]
fn use_bazel_with_env(args: &[&str], env: impl Fn(&str) -> Option<String>) -> anyhow::Result<bool> {
    match env("XTASK_BUILD_BACKEND").as_deref() {
        Some("cargo") => return Ok(false),
        None | Some("bazel") => {}
        Some(backend) => {
            anyhow::bail!("Unknown XTASK_BUILD_BACKEND '{backend}'; expected 'cargo' or 'bazel'")
        }
    }
    let operation = args.iter().find(|arg| !arg.starts_with('+')).copied();
    if !matches!(
        operation,
        Some("build" | "check" | "clippy" | "test" | "clean")
    ) {
        return Ok(false);
    }
    // Coverage and instrumentation are specialized Cargo workflows. Preserve
    // their environment and tool behavior instead of translating partial flags.
    let instrumented = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"]
        .into_iter()
        .filter_map(&env)
        .any(|flags| flags.contains("instrument-coverage") || flags.contains("sanitizer"));
    Ok(!instrumented && env("LLVM_PROFILE_FILE").is_none())
}

#[cfg(feature = "bazel")]
fn run_bazel(
    args: &[&str],
    envs: Option<HashMap<&str, &str>>,
    path: Option<&Path>,
    error_msg: &str,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::process::Command;

    let cwd = path.map(Path::to_owned).unwrap_or(std::env::current_dir()?);
    let git = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&cwd)
        .output();
    let repository = git
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|root| std::path::PathBuf::from(root.trim()))
        .unwrap_or_else(|| cwd.clone());
    crate::group_info!("Build backend: Bazel");
    let request = BuildRequest::from_cargo_args(args, &cwd, envs).context(error_msg.to_owned())?;
    let engine = Engine::new(&cwd, &repository).context(error_msg.to_owned())?;
    let status = engine.execute(&request).context(error_msg.to_owned())?;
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
fn run_bazel(
    _args: &[&str],
    _envs: Option<HashMap<&str, &str>>,
    _path: Option<&Path>,
    _error_msg: &str,
) -> anyhow::Result<()> {
    unreachable!("Bazel cannot be selected when its feature is absent")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "bazel"))]
    #[test]
    fn bazel_is_never_selected_without_feature() {
        let env = HashMap::from([("XTASK_BUILD_BACKEND", "bazel")]);
        assert!(!use_bazel(&["build"], Some(&env)).unwrap());
    }

    #[cfg(feature = "bazel")]
    #[test]
    fn only_supported_operations_use_bazel() {
        for operation in ["build", "check", "clippy", "test", "clean"] {
            assert!(use_bazel_with_env(&[operation], |_| None).unwrap());
        }
        for args in [
            &["doc"][..],
            &["fmt", "--check"],
            &["miri", "test"],
            &["llvm-cov", "test"],
        ] {
            assert!(!use_bazel_with_env(args, |_| None).unwrap());
        }
    }

    #[cfg(feature = "bazel")]
    #[test]
    fn explicit_cargo_override_and_instrumentation_keep_cargo() {
        let cargo = |name: &str| (name == "XTASK_BUILD_BACKEND").then(|| "cargo".into());
        assert!(!use_bazel_with_env(&["build"], cargo).unwrap());
        for (name, value) in [
            ("RUSTFLAGS", "-Cinstrument-coverage"),
            ("CARGO_ENCODED_RUSTFLAGS", "-C\u{1f}instrument-coverage"),
            ("RUSTFLAGS", "-Zsanitizer=address"),
            ("LLVM_PROFILE_FILE", "output-%p.profraw"),
        ] {
            assert!(
                !use_bazel_with_env(&["test"], |key| (key == name).then(|| value.into())).unwrap()
            );
        }
        assert!(
            use_bazel_with_env(&["build"], |name| (name == "XTASK_BUILD_BACKEND")
                .then(|| "unknown".into()))
            .is_err()
        );
    }

    #[test]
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
}
