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
    #[serde(default)]
    pub documentation: bool,
    pub binary_names: Vec<String>,
    pub example_names: Vec<String>,
    pub test_names: Vec<String>,
    pub no_run: bool,
    pub test_args: Vec<String>,
    pub rustc_flags: Vec<String>,
    #[serde(default)]
    pub rustdoc_flags: Vec<String>,
    pub clippy_flags: Vec<String>,
    pub locked: bool,
    pub offline: bool,
    pub env: BTreeMap<String, String>,
}

/// Pre-execution capability result. It never turns a failed build into a retry.
#[derive(Debug)]
pub enum NativeCapability {
    Supported(Box<BuildRequest>),
    UnsupportedNative { reason: &'static str },
}

impl BuildRequest {
    pub fn native_capability(
        args: &[&str],
        cwd: &Path,
        env: Option<HashMap<&str, &str>>,
    ) -> NativeCapability {
        match Self::from_cargo_args(args, cwd, env) {
            Ok(request) => NativeCapability::Supported(Box::new(request)),
            Err(_) => NativeCapability::UnsupportedNative {
                reason: "native Bazel does not support these Cargo arguments or compiler settings",
            },
        }
    }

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
            documentation: false,
            binary_names: vec![],
            example_names: vec![],
            test_names: vec![],
            no_run: false,
            test_args: vec![],
            rustc_flags: vec![],
            rustdoc_flags: vec![],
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
                "--doc" if operation == BuildOperation::Test => request.documentation = true,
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
        if request.documentation {
            let mut other_targets = request.clone();
            other_targets.documentation = false;
            if other_targets.selects_targets() {
                bail!("Cargo --doc cannot be combined with other target selection flags");
            }
            if request.no_run {
                bail!(
                    "stable Rust documentation tests compile while executing; --doc --no-run requires XTASK_BUILD_BACKEND=cargo with a supported rustdoc workflow"
                );
            }
        }
        if request.selects_doctests() {
            let encoded_docs = request
                .env
                .get("CARGO_ENCODED_RUSTDOCFLAGS")
                .cloned()
                .or_else(|| std::env::var("CARGO_ENCODED_RUSTDOCFLAGS").ok());
            if let Some(flags) = encoded_docs {
                request.rustdoc_flags.extend(split_encoded_flags(&flags));
            } else if let Some(flags) = request
                .env
                .get("RUSTDOCFLAGS")
                .cloned()
                .or_else(|| std::env::var("RUSTDOCFLAGS").ok())
            {
                request.rustdoc_flags.extend(split_flags(&flags));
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
            request.rustc_flags.extend(split_encoded_flags(&flags));
        } else if let Some(flags) = request
            .env
            .get("RUSTFLAGS")
            .cloned()
            .or_else(|| std::env::var("RUSTFLAGS").ok())
        {
            request.rustc_flags.extend(split_flags(&flags));
        }
        reject_native_cpu(&request.rustc_flags)?;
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

    pub(crate) fn selects_doctests(&self) -> bool {
        self.operation == BuildOperation::Test
            && !self.no_run
            && (self.documentation || !self.selects_targets())
    }

    pub(crate) fn selects_targets(&self) -> bool {
        self.documentation
            || self.library
            || self.binaries
            || self.examples
            || self.tests
            || self.all_targets
            || !self.binary_names.is_empty()
            || !self.example_names.is_empty()
            || !self.test_names.is_empty()
    }
}

// An inferred CPU model is not represented by the portable Bazel platform key.
// Named CPU values remain explicit compiler inputs and are safe to cache.
fn reject_native_cpu(flags: &[String]) -> Result<()> {
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        let option = match flag.as_str() {
            "-C" | "--codegen" => flags.next().map(String::as_str),
            _ => flag
                .strip_prefix("-C")
                .map(|value| value.strip_prefix('=').unwrap_or(value))
                .or_else(|| flag.strip_prefix("--codegen=")),
        };
        if option.is_some_and(|option| {
            option.split_once('=').is_some_and(|(name, value)| {
                matches!(name, "target-cpu" | "target_cpu") && value == "native"
            })
        }) {
            bail!(
                "target-cpu=native depends on a machine CPU model absent from shared Bazel cache keys; choose an explicit target CPU or select XTASK_BUILD_BACKEND=cargo"
            );
        }
    }
    Ok(())
}

// Match Cargo's environment parser: literal spaces delimit ordinary flags;
// quotes/backslashes are bytes in the argument, never shell syntax.
fn split_flags(input: &str) -> Vec<String> {
    input
        .split(' ')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn split_encoded_flags(input: &str) -> Vec<String> {
    if input.is_empty() {
        vec![]
    } else {
        input.split('\x1f').map(str::to_owned).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn doctest_selection_matches_cargo_targets_and_no_run() {
        for arguments in [
            vec!["test"],
            vec!["test", "-p", "example", "filter"],
            vec!["test", "--doc"],
        ] {
            assert!(
                BuildRequest::from_cargo_args(&arguments, Path::new("."), None)
                    .unwrap()
                    .selects_doctests()
            );
        }
        for arguments in [
            vec!["test", "--lib"],
            vec!["test", "--tests"],
            vec!["test", "--all-targets"],
            vec!["test", "--test", "*"],
            vec!["test", "--no-run"],
            vec!["build"],
        ] {
            assert!(
                !BuildRequest::from_cargo_args(&arguments, Path::new("."), None)
                    .unwrap()
                    .selects_doctests()
            );
        }
        assert!(
            BuildRequest::from_cargo_args(&["test", "--doc", "--lib"], Path::new("."), None)
                .is_err()
        );
        assert!(
            BuildRequest::from_cargo_args(&["test", "--doc", "--no-run"], Path::new("."), None)
                .is_err()
        );
        let request = BuildRequest::from_cargo_args(
            &["test", "--doc"],
            Path::new("."),
            Some(HashMap::from([
                ("CARGO_ENCODED_RUSTDOCFLAGS", "--cfg\x1fdoc_check"),
                ("RUSTDOCFLAGS", "--cfg ignored"),
            ])),
        )
        .unwrap();
        assert_eq!(request.rustdoc_flags, ["--cfg", "doc_check"]);
    }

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
    fn native_cpu_codegen_forms_require_cargo() {
        for input in [
            "-Ctarget-cpu=native",
            "-C target-cpu=native",
            "-C=target-cpu=native",
            "--codegen=target-cpu=native",
            "--codegen target-cpu=native",
            "-Ctarget_cpu=native",
        ] {
            let tokens = split_flags(input);
            assert!(reject_native_cpu(&tokens).is_err(), "{input}");
            let encoded = tokens.join("\x1f");
            let error = BuildRequest::from_cargo_args(
                &["build"],
                Path::new("."),
                Some(HashMap::from([(
                    "CARGO_ENCODED_RUSTFLAGS",
                    encoded.as_str(),
                )])),
            )
            .unwrap_err();
            assert!(error.to_string().contains("XTASK_BUILD_BACKEND=cargo"));
        }
    }

    #[test]
    fn named_cpus_and_unrelated_native_text_remain_explicit_inputs() {
        for input in [
            "-Ctarget-cpu=generic",
            "-C target-cpu=apple-m1",
            "--codegen=target-cpu=haswell",
            "--codegen target-cpu=generic",
            "--cfg note=\"target-cpu=native\"",
        ] {
            let tokens = split_flags(input);
            let encoded = tokens.join("\x1f");
            let request = BuildRequest::from_cargo_args(
                &["build"],
                Path::new("."),
                Some(HashMap::from([(
                    "CARGO_ENCODED_RUSTFLAGS",
                    encoded.as_str(),
                )])),
            )
            .unwrap();
            assert_eq!(request.rustc_flags, tokens);
        }
    }

    #[test]
    fn ordinary_flags_match_cargo_literal_space_parser() {
        assert_eq!(
            split_flags(r#" --cfg=flavor="cpu"  -C link-arg=\$HOME "#),
            [r#"--cfg=flavor="cpu""#, "-C", r#"link-arg=\$HOME"#]
        );
        assert_eq!(split_flags("  --cfg\tcustom  "), ["--cfg\tcustom"]);
        assert_eq!(split_flags("'unclosed \\"), ["'unclosed", "\\"]);
    }

    #[test]
    fn encoded_flags_preserve_empty_tokens_and_override_ordinary_flags() {
        assert!(split_encoded_flags("").is_empty());
        assert_eq!(
            split_encoded_flags("--cfg\x1fcustom\x1f"),
            ["--cfg", "custom", ""]
        );
        let request = BuildRequest::from_cargo_args(
            &["test", "--doc"],
            Path::new("."),
            Some(HashMap::from([
                ("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1fcustom\x1f"),
                ("RUSTFLAGS", "ignored"),
                ("CARGO_ENCODED_RUSTDOCFLAGS", ""),
                ("RUSTDOCFLAGS", "ignored"),
            ])),
        )
        .unwrap();
        assert_eq!(request.rustc_flags, ["--cfg", "custom", ""]);
        assert!(request.rustdoc_flags.is_empty());
    }

    #[test]
    fn ordinary_compiler_and_doc_flags_preserve_cfg_quotes() {
        let request = BuildRequest::from_cargo_args(
            &["test", "--doc"],
            Path::new("."),
            Some(HashMap::from([
                ("RUSTFLAGS", r#"--cfg=flavor="cpu""#),
                ("RUSTDOCFLAGS", r#"--cfg=docs="yes""#),
            ])),
        )
        .unwrap();
        assert_eq!(request.rustc_flags, [r#"--cfg=flavor="cpu""#]);
        assert_eq!(request.rustdoc_flags, [r#"--cfg=docs="yes""#]);
    }
}
