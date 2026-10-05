use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

/// An operation translated into native Rust Bazel actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildOperation {
    Build,
    Check,
    Clippy,
    Test,
    Clean,
}

/// Build inputs are structured so cache identity never depends on shell quoting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRequest {
    pub operation: BuildOperation,
    pub cwd: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub toolchain: Option<String>,
    pub packages: Vec<String>,
    pub excludes: Vec<String>,
    pub workspace: bool,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub profile: String,
    pub target: Option<String>,
    pub jobs: Option<usize>,
    pub library: bool,
    pub binaries: bool,
    pub examples: bool,
    pub tests: bool,
    pub all_targets: bool,
    pub binary_names: Vec<String>,
    pub example_names: Vec<String>,
    pub test_names: Vec<String>,
    pub no_run: bool,
    pub test_args: Vec<String>,
    pub rustc_flags: Vec<String>,
    pub clippy_flags: Vec<String>,
    pub locked: bool,
    pub offline: bool,
    pub env: BTreeMap<String, String>,
}

impl BuildRequest {
    pub fn from_cargo_args(
        args: &[&str],
        cwd: &Path,
        env: Option<HashMap<&str, &str>>,
    ) -> Result<Self> {
        let mut args = args.iter().copied().peekable();
        let toolchain = if args.peek().is_some_and(|arg| arg.starts_with('+')) {
            Some(args.next().unwrap()[1..].to_owned())
        } else {
            None
        };
        let operation = match args.next().context("missing Cargo operation")? {
            "build" => BuildOperation::Build,
            "check" => BuildOperation::Check,
            "clippy" => BuildOperation::Clippy,
            "test" => BuildOperation::Test,
            "clean" => BuildOperation::Clean,
            op => bail!(
                "Bazel does not support Cargo operation '{op}'; select XTASK_BUILD_BACKEND=cargo for this invocation"
            ),
        };
        let mut request = Self {
            operation,
            cwd: cwd.to_owned(),
            manifest_path: None,
            toolchain,
            packages: vec![],
            excludes: vec![],
            workspace: false,
            features: vec![],
            all_features: false,
            no_default_features: false,
            profile: "dev".into(),
            target: None,
            jobs: None,
            library: false,
            binaries: false,
            examples: false,
            tests: false,
            all_targets: false,
            binary_names: vec![],
            example_names: vec![],
            test_names: vec![],
            no_run: false,
            test_args: vec![],
            rustc_flags: vec![],
            clippy_flags: vec![],
            locked: false,
            offline: false,
            env: env
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        };
        while let Some(arg) = args.next() {
            if arg == "--" {
                let trailing: Vec<_> = args.map(str::to_owned).collect();
                match operation {
                    BuildOperation::Test => request.test_args.extend(trailing),
                    BuildOperation::Clippy => request.clippy_flags.extend(trailing),
                    _ => bail!(
                        "extra rustc arguments are only supported for Clippy; use XTASK_BUILD_BACKEND=cargo"
                    ),
                }
                break;
            }
            let (key, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            let mut value = || -> Result<String> {
                inline
                    .or_else(|| args.next())
                    .map(str::to_owned)
                    .with_context(|| format!("missing value for {key}"))
            };
            match key {
                "-p" | "--package" => request.packages.push(value()?),
                "--exclude" => request.excludes.push(value()?),
                "--workspace" | "--all" => request.workspace = true,
                "-F" | "--features" => request.features.extend(
                    value()?
                        .split([',', ' '])
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                ),
                "--all-features" => request.all_features = true,
                "--no-default-features" => request.no_default_features = true,
                "--release" | "-r" => request.profile = "release".into(),
                "--profile" => request.profile = value()?,
                "--target" => request.target = Some(value()?),
                "--jobs" | "-j" => {
                    request.jobs = Some(
                        value()?
                            .parse()
                            .context("Bazel jobs must be a positive integer")?,
                    )
                }
                "--manifest-path" => {
                    let path = PathBuf::from(value()?);
                    request.manifest_path = Some(if path.is_absolute() {
                        path
                    } else {
                        cwd.join(path)
                    });
                }
                "--lib" => request.library = true,
                "--bins" => request.binaries = true,
                "--examples" => request.examples = true,
                "--tests" => request.tests = true,
                "--all-targets" => request.all_targets = true,
                "--bin" => request.binary_names.push(value()?),
                "--example" => request.example_names.push(value()?),
                "--test" => request.test_names.push(value()?),
                "--no-run" => request.no_run = true,
                "--no-deps" if operation == BuildOperation::Clippy => {}
                "--locked" => request.locked = true,
                "--offline" => request.offline = true,
                "--frozen" => {
                    request.locked = true;
                    request.offline = true;
                }
                "--color" => {
                    value()?;
                }
                "--verbose" | "-v" | "-vv" | "--quiet" | "-q" => {}
                "--doc" | "--bench" | "--benches" | "--config" | "--target-dir"
                | "--message-format" | "--keep-going" | "-Z" => bail!(
                    "Cargo flag '{key}' has no supported Bazel translation; select XTASK_BUILD_BACKEND=cargo"
                ),
                positional if !positional.starts_with('-') && operation == BuildOperation::Test => {
                    request.test_args.push(arg.to_owned())
                }
                unsupported => bail!(
                    "Cargo flag '{unsupported}' has no supported Bazel translation; select XTASK_BUILD_BACKEND=cargo"
                ),
            }
        }
        if request.jobs.is_none() {
            if let Some(jobs) = request
                .env
                .get("CARGO_BUILD_JOBS")
                .cloned()
                .or_else(|| std::env::var("CARGO_BUILD_JOBS").ok())
            {
                request.jobs = Some(jobs.parse().map_err(|_|anyhow::anyhow!("CARGO_BUILD_JOBS must be a positive integer for Bazel; select XTASK_BUILD_BACKEND=cargo for relative job limits"))?);
            }
        }
        if request.jobs == Some(0) {
            bail!("Bazel jobs must be positive");
        }
        if operation == BuildOperation::Clean
            && (!request.packages.is_empty()
                || !request.excludes.is_empty()
                || request.target.is_some()
                || request.profile != "dev")
        {
            bail!(
                "Bazel clean operates on this workspace's outputs; package/profile/target restricted clean requires XTASK_BUILD_BACKEND=cargo"
            );
        }
        if request.toolchain.is_none() {
            request.toolchain = request
                .env
                .get("RUSTUP_TOOLCHAIN")
                .cloned()
                .or_else(|| std::env::var("RUSTUP_TOOLCHAIN").ok());
        }
        let encoded = request
            .env
            .get("CARGO_ENCODED_RUSTFLAGS")
            .cloned()
            .or_else(|| std::env::var("CARGO_ENCODED_RUSTFLAGS").ok());
        if let Some(flags) = encoded {
            request.rustc_flags.extend(
                flags
                    .split('\u{1f}')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        } else if let Some(flags) = request
            .env
            .get("RUSTFLAGS")
            .cloned()
            .or_else(|| std::env::var("RUSTFLAGS").ok())
        {
            request.rustc_flags.extend(split_flags(&flags)?);
        }
        for flag in &request.rustc_flags {
            if flag.contains("incremental")
                || flag.contains("instrument-coverage")
                || flag.starts_with("-Z")
            {
                bail!("compiler setting '{flag}' requires XTASK_BUILD_BACKEND=cargo");
            }
        }
        Ok(request)
    }

    pub(crate) fn selects_targets(&self) -> bool {
        self.library
            || self.binaries
            || self.examples
            || self.tests
            || self.all_targets
            || !self.binary_names.is_empty()
            || !self.example_names.is_empty()
            || !self.test_names.is_empty()
    }
}

// RUSTFLAGS uses shell-style word quoting, but must never execute a shell.
fn split_flags(input: &str) -> Result<Vec<String>> {
    let mut words = vec![];
    let mut current = String::new();
    let mut quote = None;
    let mut escape = false;
    for c in input.chars() {
        if escape {
            current.push(c);
            escape = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if quote.is_some() || escape {
        bail!("unclosed quote or escape in RUSTFLAGS");
    }
    if !current.is_empty() {
        words.push(current);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_environment_selects_toolchain_and_jobs() {
        let request = BuildRequest::from_cargo_args(
            &["build"],
            Path::new("."),
            Some(HashMap::from([
                ("RUSTUP_TOOLCHAIN", "1.85.0"),
                ("CARGO_BUILD_JOBS", "3"),
            ])),
        )
        .unwrap();
        assert_eq!(request.toolchain.as_deref(), Some("1.85.0"));
        assert_eq!(request.jobs, Some(3));
        assert!(
            BuildRequest::from_cargo_args(
                &["build"],
                Path::new("."),
                Some(HashMap::from([("CARGO_BUILD_JOBS", "-1")]))
            )
            .unwrap_err()
            .to_string()
            .contains("XTASK_BUILD_BACKEND=cargo")
        );
    }
    #[test]
    fn parses_feature_target_and_harness_selection() {
        let request = BuildRequest::from_cargo_args(
            &[
                "+1.85.0",
                "test",
                "--workspace",
                "--exclude=tools",
                "-F",
                "serde,json",
                "--release",
                "--test",
                "*",
                "filter",
                "--",
                "--nocapture",
                "--test-threads",
                "2",
            ],
            Path::new("/tmp"),
            None,
        )
        .unwrap();
        assert_eq!(request.toolchain.as_deref(), Some("1.85.0"));
        assert_eq!(request.features, ["serde", "json"]);
        assert_eq!(request.test_names, ["*"]);
        assert_eq!(
            request.test_args,
            ["filter", "--nocapture", "--test-threads", "2"]
        );
        assert_eq!(request.profile, "release");
    }
    #[test]
    fn rejects_unsupported_flags_and_restricted_clean() {
        assert!(
            BuildRequest::from_cargo_args(&["build", "--config", "x=y"], Path::new("."), None)
                .is_err()
        );
        assert!(
            BuildRequest::from_cargo_args(&["clean", "-p", "member"], Path::new("."), None)
                .is_err()
        );
    }
    #[test]
    fn rustflags_are_parsed_without_shell_execution() {
        assert_eq!(
            split_flags("--cfg 'feature=\"hello world\"' -C link-arg=\\$HOME").unwrap(),
            ["--cfg", "feature=\"hello world\"", "-C", "link-arg=$HOME"]
        );
    }
}
