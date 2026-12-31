use anyhow::{Context as _, anyhow};
use log::info;
use regex::Regex;
use std::{env, fs, path::Path, process::Command, str};
use tracel_xtask_utils::{
    cargo::parse_cargo_search_output, endgroup, environment::Environment, group,
    process::run_process,
};

use crate::context::Context;

// Crates.io API token
const CRATES_IO_API_TOKEN: &str = "CRATES_IO_API_TOKEN";

#[tracel_xtask_macros::declare_command_args(None, None)]
pub struct PublishCmdArgs {
    /// The name of the crate to publish on crates.io
    name: String,
    /// When set, only perform a dry-run and does not publish the crate
    #[arg(long)]
    dry_run_only: bool,
    /// Comma-separated features to enable for both dry-run and publish verification
    #[arg(short = 'f', long, value_name = "FEATURES", value_delimiter = ',')]
    features: Vec<String>,
    /// Optional path to the Cargo.toml to validate the version against the tag
    #[arg(long)]
    cargo_toml: Option<std::path::PathBuf>,
    /// Enable validation by comparing Git tag version with Cargo.toml version
    #[arg(short = 'V', long)]
    validate_tag_version: bool,
    /// Optional git tag to validate
    #[arg(long)]
    tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionValidation {
    pub cargo_toml_version: String,
    pub git_tag_version: String,
    pub matches: bool,
}

pub fn handle_command(
    args: PublishCmdArgs,
    _env: Environment,
    _ctx: Context,
) -> anyhow::Result<()> {
    let crate_name = args.name;
    // version validation against git tag if asked for
    if args.validate_tag_version {
        ensure_version_matches(args.cargo_toml.as_deref(), &crate_name, args.tag.as_deref())?;
    }
    // publish
    group!("Publishing crate '{}'...", &crate_name);
    let local_version = local_version(&crate_name)?;
    info!("Local version: {local_version}");
    if let Some(remote_version) = remote_version(&crate_name)? {
        info!("Found remote version: {remote_version}");
        if local_version == remote_version {
            info!("Remote version is up to date, skipping publishing!");
            endgroup!();
            return Ok(());
        }
    }

    // `cargo search` only returns the latest version, double check specific version
    if remote_has_version(&crate_name, &local_version) {
        info!("Remote version {local_version} exists, skipping publishing!");
        endgroup!();
        return Ok(());
    } else {
        info!("This is the first version to be published on crates.io!");
    }

    publish(&crate_name, args.dry_run_only, &args.features)?;
    endgroup!();

    Ok(())
}

//  Version Validation =======================================================

pub fn validate_version(
    cargo_toml: Option<&Path>,
    crate_name: &str,
    tag: Option<&str>,
) -> anyhow::Result<VersionValidation> {
    let git_tag_version = resolve_git_tag_version(tag)?;
    let cargo_toml_version = match cargo_toml {
        Some(path) => version_from_cargo_toml(path)?,
        None => local_version(crate_name)?,
    };

    Ok(VersionValidation {
        matches: git_tag_version == cargo_toml_version,
        cargo_toml_version,
        git_tag_version,
    })
}

/// Return an error if the version in Cargo.toml is not the same of the git tag
pub fn ensure_version_matches(
    cargo_toml: Option<&Path>,
    crate_name: &str,
    tag: Option<&str>,
) -> anyhow::Result<VersionValidation> {
    group!("Validating Git tag vs Cargo.toml version...");
    let vv = validate_version(cargo_toml, crate_name, tag)?;
    info!("Git tag version: {}", vv.git_tag_version);
    info!("Cargo.toml version: {}", vv.cargo_toml_version);

    if !vv.matches {
        endgroup!();
        return Err(anyhow!(
            "Git tag version ({}) does not match Cargo.toml version ({}).",
            vv.git_tag_version,
            vv.cargo_toml_version
        ));
    }

    info!("Versions match!");
    endgroup!();
    Ok(vv)
}

fn resolve_git_tag_version(opt_tag: Option<&str>) -> anyhow::Result<String> {
    let raw = if let Some(t) = opt_tag {
        t.to_string()
    } else if let Ok(t) = env::var("INPUT_TAG") {
        t
    } else if let Ok(t) = env::var("REF_NAME") {
        t
    } else {
        return Err(anyhow!(
            "No Git tag provided. Pass --tag or set INPUT_TAG/REF_NAME."
        ));
    };
    Ok(strip_leading_v(&raw))
}

/// Turn "v1.2.3" or "V1.2.3-alpha.1" into "1.2.3" or "1.2.3-alpha.1"
fn strip_leading_v(s: &str) -> String {
    s.strip_prefix('v')
        .or_else(|| s.strip_prefix('V'))
        .unwrap_or(s)
        .to_string()
}

/// Read version from the passed Cargo.toml file
fn version_from_cargo_toml(path: &Path) -> anyhow::Result<String> {
    if !path.exists() {
        return Err(anyhow!("Cargo.toml should exist at {}", path.display()));
    }
    let content = fs::read_to_string(path)
        .with_context(|| format!("Reading Cargo.toml should succeed at {}", path.display()))?;

    // Disallow '+' build metadata. Allow only optional pre-release after '-'.
    let re = Regex::new(r#"(?m)^\s*version\s*=\s*"(?P<v>\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)"\s*$"#)
        .expect("regex should compile");
    let caps = re.captures(&content).ok_or_else(|| {
        anyhow!(
            "Cargo.toml should contain a valid version at {}",
            path.display()
        )
    })?;
    Ok(caps
        .name("v")
        .expect("version capture should exist")
        .as_str()
        .to_string())
}

//  Publish ==================================================================

fn local_version(crate_name: &str) -> anyhow::Result<String> {
    let output = Command::new("cargo")
        .args(["pkgid", "-p", crate_name])
        .output()
        .with_context(|| "Executing `cargo pkgid` should succeed")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);

        anyhow::bail!(
            "`cargo pkgid -p {crate_name}` should succeed.\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            stdout.trim_end(),
            stderr.trim_end(),
        );
    }

    let pkgid = str::from_utf8(&output.stdout)
        .expect("cargo pkgid output should be valid UTF-8")
        .trim_end();

    parse_pkgid_version(pkgid)
}

fn parse_pkgid_version(pkgid: &str) -> anyhow::Result<String> {
    let (_, fragment) = pkgid
        .trim()
        .rsplit_once('#')
        .ok_or_else(|| anyhow!("pkgid output should contain a version after '#': {pkgid}"))?;
    let version = fragment
        .rsplit_once('@')
        .map_or(fragment, |(_, version)| version);
    if version.is_empty() {
        return Err(anyhow!(
            "pkgid output should contain a version after '#': {pkgid}"
        ));
    }

    Ok(version.to_string())
}

fn remote_version(crate_name: &str) -> anyhow::Result<Option<String>> {
    let cargo_search_output = Command::new("cargo")
        .args(["search", crate_name, "--limit", "1"])
        .output()
        .map_err(|e| anyhow!("Executing `cargo search` should succeed: {}", e))?;
    if !cargo_search_output.stdout.is_empty() {
        let output_str = str::from_utf8(&cargo_search_output.stdout).unwrap();
        if let Some((name, version)) = parse_cargo_search_output(output_str)
            && name == crate_name
        {
            return Ok(Some(version.to_string()));
        }
    }
    Ok(None)
}

// Check if specified version exists using crates.io API
fn remote_has_version(crate_name: &str, version: &str) -> bool {
    let url = format!("https://crates.io/api/v1/crates/{crate_name}/{version}");
    let resp = ureq::get(&url).call();

    resp.is_ok()
}

fn publish(crate_name: &str, dry_run_only: bool, features: &[String]) -> anyhow::Result<()> {
    let features = features.join(",");
    let mut cargo_args = vec!["publish", "-p", crate_name];
    if !features.is_empty() {
        cargo_args.extend(["--features", &features]);
    }
    let mut dry_run_args = cargo_args.clone();
    dry_run_args.push("--dry-run");

    run_process(
        "cargo",
        &dry_run_args,
        None,
        None,
        &format!("Publish dry run should succeed for crate '{}'.", crate_name),
    )?;

    if dry_run_only {
        return Ok(());
    }

    let crates_io_token = env::var(CRATES_IO_API_TOKEN).expect("CRATES_IO_API_TOKEN should be set");
    let status = Command::new("cargo")
        .env("CRATES_IO_API_TOKEN", crates_io_token.clone())
        .args(&cargo_args)
        .args(["--token", &crates_io_token])
        .status()
        .map_err(|e| anyhow!("Executing `cargo publish` should succeed: {}", e))?;
    if !status.success() {
        return Err(anyhow!(
            "Publish should succeed for crate '{}'.",
            crate_name
        ));
    }
    Ok(())
}

//  Tests ====================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use rstest::rstest;
    use std::fs::File;
    use std::io::Write as _;

    #[derive(Parser)]
    struct PublishCli {
        #[command(flatten)]
        args: PublishCmdArgs,
    }

    #[rstest]
    #[case(&[], &[])]
    #[case(&["--features", "cubecl/wgpu,std"], &["cubecl/wgpu", "std"])]
    #[case(&["-f", "cubecl/wgpu", "--features", "std"], &["cubecl/wgpu", "std"])]
    fn parse_publish_features(#[case] flags: &[&str], #[case] expected: &[&str]) {
        let cli = PublishCli::try_parse_from(["xtask-publish", "publish-test"].iter().chain(flags))
            .expect("publish arguments should parse");
        assert_eq!(cli.args.features, expected);
    }

    #[rstest]
    #[case("v1.2.3", "1.2.3")]
    #[case("V2.0.0-alpha.2", "2.0.0-alpha.2")]
    fn strip_leading_v_cases(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(strip_leading_v(input), expected);
    }

    #[rstest]
    #[case("path+file:///Users/username/repo/crates/foo#0.1.0", "0.1.0")]
    #[case(
        "path+file:///Users/username/repo/crates/parser#promql-parser@0.11.2",
        "0.11.2"
    )]
    #[case(
        "path+file:///Users/username/repo/crates/parser#promql-parser@0.11.2-rc.1\n",
        "0.11.2-rc.1"
    )]
    #[case("path+file:///C:/repo/crates/parser#promql-parser@1.2.3", "1.2.3")]
    fn parse_pkgid_version_cases(#[case] pkgid: &str, #[case] expected: &str) {
        let version = parse_pkgid_version(pkgid).expect("pkgid version extraction should succeed");
        assert_eq!(version, expected);
    }

    #[rstest]
    #[case("")]
    #[case("path+file:///Users/username/repo/crates/foo")]
    #[case("path+file:///Users/username/repo/crates/foo#")]
    #[case("path+file:///Users/username/repo/crates/foo#bar@")]
    fn parse_pkgid_version_invalid(#[case] pkgid: &str) {
        assert!(parse_pkgid_version(pkgid).is_err());
    }

    #[test]
    fn version_from_cargo_toml_pre_release_only() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("Cargo.toml");
        let mut f = File::create(&path).expect("file should be created");
        writeln!(
            f,
            r#"[package]
name = "dummy"
version = "1.2.3-rc.1-exp.sha.5114f85"
edition = "2021"
"#
        )
        .unwrap();
        let v = version_from_cargo_toml(&path).expect("version extraction should succeed");
        assert_eq!(v, "1.2.3-rc.1-exp.sha.5114f85");
    }

    #[test]
    fn validate_version_with_cargo_toml_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.toml");
        fs::write(
            &path,
            r#"[package]
name = "dummy"
version = "0.1.0-alpha.1"
"#,
        )
        .unwrap();

        let vv = validate_version(Some(&path), "dummy", Some("v0.1.0-alpha.1"))
            .expect("validation should succeed");
        assert_eq!(vv.cargo_toml_version, "0.1.0-alpha.1");
        assert_eq!(vv.git_tag_version, "0.1.0-alpha.1");
        assert!(vv.matches);
    }

    #[test]
    fn validate_version_with_cargo_toml_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.toml");
        fs::write(
            &path,
            r#"[package]
name = "dummy"
version = "1.2.3"
"#,
        )
        .unwrap();

        let vv = validate_version(Some(&path), "dummy", Some("v1.2.4"))
            .expect("validation should succeed");
        assert_eq!(vv.cargo_toml_version, "1.2.3");
        assert_eq!(vv.git_tag_version, "1.2.4");
        assert!(!vv.matches);
    }
}
