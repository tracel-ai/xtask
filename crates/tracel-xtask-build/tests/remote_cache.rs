//! Opt-in integration against a real TLS-protected bazel-remote service.
//!
//! Set XTASK_TEST_REMOTE_CACHE_URL (HTTPS), XTASK_TEST_REMOTE_CACHE_CA, and
//! XTASK_TEST_REMOTE_CACHE_WRITER_HELPER, or provide the two WRITER_CERT/KEY
//! variables for mTLS instead. The service must permit anonymous reads, require
//! authentication for writes, expose /status, and have no concurrent writers.
//! The GitHub Bazel workflow provisions this exact service without live secrets.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tracel_xtask_build::{BuildRequest, Engine, config::RemoteConfig};

const TEST_NAME: &str = "remote_cache_round_trip_and_write_authorization";

fn required_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} must be supplied to run this ignored test"))
}

fn curl(url: &str, args: &[&str]) -> Output {
    let ca = required_env("XTASK_TEST_REMOTE_CACHE_CA");
    Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "20",
            "--cacert",
            &ca,
        ])
        .args(args)
        .arg(url)
        .output()
        .expect("curl must be installed for the remote-cache integration test")
}

fn remote_file_count(url: &str) -> u64 {
    let response = curl(
        &format!("{}/status", url.trim_end_matches('/')),
        &["--fail"],
    );
    assert!(
        response.status.success(),
        "remote cache status request failed"
    );
    serde_json::from_slice::<Value>(&response.stdout)
        .expect("bazel-remote status must be JSON")["NumFiles"]
        .as_u64()
        .expect("bazel-remote status must expose NumFiles")
}

fn disk_artifact_count(cache: &Path) -> usize {
    fn files(directory: &Path) -> usize {
        let Ok(entries) = fs::read_dir(directory) else {
            return 0;
        };
        entries
            .map(|entry| {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    files(&entry.path())
                } else {
                    usize::from(kind.is_file())
                }
            })
            .sum()
    }
    files(&cache.join("ac")) + files(&cache.join("cas"))
}

fn quote(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}

fn write_config(workspace: &Path, disk_cache: &Path, url: &str, writer: bool) {
    let mut text = format!(
        "[bazel.cache]\nmode = 'remote'\ndirectory = {}\n[bazel.cache.remote]\nurl = {}\naccess = '{}'\ntls_certificate = {}\ntimeout_seconds = 20\n",
        quote(disk_cache.to_str().unwrap()),
        quote(url),
        if writer { "read-write" } else { "read-only" },
        quote(&required_env("XTASK_TEST_REMOTE_CACHE_CA")),
    );
    if writer {
        if let Ok(helper) = env::var("XTASK_TEST_REMOTE_CACHE_WRITER_HELPER") {
            text.push_str(&format!("credential_helper = {}\n", quote(&helper)));
        } else {
            text.push_str(&format!(
                "tls_client_certificate = {}\ntls_client_key = {}\n",
                quote(&required_env("XTASK_TEST_REMOTE_CACHE_WRITER_CERT")),
                quote(&required_env("XTASK_TEST_REMOTE_CACHE_WRITER_KEY")),
            ));
        }
    }
    fs::write(workspace.join("xtask.toml"), text).unwrap();
}

fn run_child(workspace: &Path, cache_home: &Path, stage: &str, expected: &str) -> Value {
    // Keep diagnostics outside the mirrored source tree so they cannot become
    // compilation inputs and invalidate the cache-restoration assertion.
    let observation = workspace
        .parent()
        .unwrap()
        .join(format!("observation-{stage}.json"));
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--ignored", "--nocapture"])
        .env("XTASK_REMOTE_CACHE_CHILD", stage)
        .env("XTASK_REMOTE_CACHE_WORKSPACE", workspace)
        .env("XTASK_REMOTE_CACHE_OBSERVATION", &observation)
        .env("XTASK_REMOTE_CACHE_EXPECTED", expected)
        .env("XTASK_CACHE_HOME", cache_home)
        .output()
        .expect("remote-cache fixture subprocess must start");
    if !output.status.success() {
        // Never echo helper output or authorization headers. Retain Rust panic
        // and build-error diagnostics so failures identify the broken stage.
        for line in String::from_utf8_lossy(&output.stderr).lines() {
            let lowered = line.to_ascii_lowercase();
            if [
                "authorization",
                "credential",
                "password",
                "bearer",
                "basic ",
                "secret",
                "token",
                "headers",
            ]
            .iter()
            .any(|needle| lowered.contains(needle))
            {
                eprintln!("[{stage}: authentication-related diagnostic omitted]");
            } else if lowered.contains("panicked")
                || lowered.contains("error")
                || lowered.contains("failed")
                || lowered.contains("must succeed")
            {
                eprintln!("[{stage}] {line}");
            }
        }
    }
    assert!(
        output.status.success(),
        "remote-cache {stage} subprocess failed"
    );
    serde_json::from_slice(&fs::read(observation).unwrap()).unwrap()
}

fn child_stage() {
    let workspace = PathBuf::from(required_env("XTASK_REMOTE_CACHE_WORKSPACE"));
    let engine = Engine::new(&workspace, &workspace).expect("native engine must initialize");
    // Ensure a panic cannot leave a Bazel server referring to a deleted temp
    // workspace. The parent owns and deletes the fixture after this exits.
    let mut shutdown = Shutdown(&engine, true);
    let request = BuildRequest::from_cargo_args(
        &[
            "build",
            "--locked",
            "-p",
            "remote-fixture",
            "--bin",
            "remote-fixture",
        ],
        &workspace,
        None,
    )
    .unwrap();
    let binary = engine
        .build_binary(&request, "remote-fixture", "remote-fixture")
        .expect("native fixture build must succeed");
    let result = Command::new(binary).output().unwrap();
    assert!(result.status.success());
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        required_env("XTASK_REMOTE_CACHE_EXPECTED")
    );
    let summary = fs::read(engine.paths().workspace_root.join("last-build.json"))
        .expect("build metrics must be recorded");
    fs::write(required_env("XTASK_REMOTE_CACHE_OBSERVATION"), summary).unwrap();
    let config = tracel_xtask_build::config::Config::load(&workspace, &workspace).unwrap();
    tracel_xtask_build::cache::purge_workspace(&config, &workspace).unwrap();
    shutdown.1 = false;
}

struct Shutdown<'a>(&'a Engine, bool);

impl Drop for Shutdown<'_> {
    fn drop(&mut self) {
        if self.1 {
            if let Ok(config) =
                tracel_xtask_build::config::Config::load(self.0.workspace(), self.0.workspace())
            {
                let _ = tracel_xtask_build::cache::purge_workspace(&config, self.0.workspace());
            }
        }
    }
}

#[test]
#[ignore = "requires a real authenticated HTTPS bazel-remote fixture and native toolchain downloads"]
fn remote_cache_round_trip_and_write_authorization() {
    if env::var_os("XTASK_REMOTE_CACHE_CHILD").is_some() {
        child_stage();
        return;
    }
    let url = required_env("XTASK_TEST_REMOTE_CACHE_URL");
    assert!(
        url.starts_with("https://"),
        "this fixture probes the native HTTPS cache protocol"
    );
    RemoteConfig {
        url: url.clone(),
        ..Default::default()
    }
    .host()
    .unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let writer_workspace = root.join("writer-checkout");
    let reader_workspace = root.join("reader-checkout");
    fs::create_dir_all(writer_workspace.join("src")).unwrap();
    fs::write(writer_workspace.join("Cargo.toml"), "[workspace]\n[package]\nname='remote-fixture'\nversion='0.0.0'\nedition='2024'\n[profile.dev]\ndebug=0\n").unwrap();
    let unique = format!(
        "remote-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fs::write(
        writer_workspace.join("src/main.rs"),
        format!("fn main() {{ println!({}); }}\n", quote(&unique)),
    )
    .unwrap();
    assert!(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&writer_workspace)
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir_all(reader_workspace.join("src")).unwrap();
    for source in ["Cargo.toml", "Cargo.lock", "src/main.rs"] {
        fs::copy(writer_workspace.join(source), reader_workspace.join(source)).unwrap();
    }

    let writer_home = root.join("writer-home");
    write_config(&writer_workspace, &root.join("writer-disk"), &url, true);
    let initial_files = remote_file_count(&url);
    let writer = run_child(&writer_workspace, &writer_home, "writer", &unique);
    assert_eq!(writer["success"], true);
    let populated_files = remote_file_count(&url);
    assert!(
        populated_files > initial_files,
        "authorized native build must populate the remote CAS and action cache"
    );

    // The separate checkout and cache home start without generated workspaces,
    // mutable Bazel outputs, or entries in the disk cache.
    let reader_home = root.join("reader-home");
    let disk_cache = root.join("reader-disk");
    assert!(!reader_home.exists() && !disk_cache.exists());
    write_config(&reader_workspace, &disk_cache, &url, false);
    let reader = run_child(&reader_workspace, &reader_home, "reader", &unique);
    assert_eq!(reader["success"], true);
    assert!(
        reader["remote_cache_hits"].as_u64().unwrap_or(0) > 0,
        "a fresh checkout must reuse remote actions"
    );
    eprintln!(
        "Remote fixture: {} new server entries, {} restored actions, writer {:.2}s, reader {:.2}s",
        populated_files - initial_files,
        reader["remote_cache_hits"].as_u64().unwrap(),
        writer["elapsed_seconds"].as_f64().unwrap_or(0.0),
        reader["elapsed_seconds"].as_f64().unwrap_or(0.0),
    );

    let restored_artifacts = disk_artifact_count(&disk_cache);
    let changed = format!("{unique}-changed");
    fs::write(
        reader_workspace.join("src/main.rs"),
        format!("fn main() {{ println!({}); }}\n", quote(&changed)),
    )
    .unwrap();
    let readonly = run_child(&reader_workspace, &reader_home, "read-only-miss", &changed);
    assert_eq!(readonly["success"], true);
    assert_eq!(
        remote_file_count(&url),
        populated_files,
        "read-only compilation must never upload its new outputs"
    );
    let local_artifacts = disk_artifact_count(&disk_cache);
    assert!(
        local_artifacts > restored_artifacts,
        "remote read-only compilation must add its new outputs to the local CAS/action cache"
    );
    eprintln!(
        "Read-only remote build: {} new local CAS/action files, no remote uploads",
        local_artifacts - restored_artifacts
    );

    let probe = root.join("unauthorized-upload");
    fs::write(&probe, changed.as_bytes()).unwrap();
    let digest = format!("{:x}", Sha256::digest(changed.as_bytes()));
    let response = curl(
        &format!("{}/cas/{digest}", url.trim_end_matches('/')),
        &[
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--request",
            "PUT",
            "--data-binary",
            &format!("@{}", probe.display()),
        ],
    );
    assert!(
        response.status.success(),
        "unauthorized upload probe must reach the TLS server"
    );
    let status = String::from_utf8(response.stdout).unwrap();
    assert!(
        matches!(status.as_str(), "401" | "403"),
        "server must reject unauthorized writes"
    );

    // Both protocol stores need server authorization. A valid ActionResult
    // payload ensures rejection is for authorization rather than validation.
    let action_probe = root.join("unauthorized-action-upload.json");
    fs::write(&action_probe, br#"{"exitCode":0}"#).unwrap();
    let response = curl(
        &format!("{}/ac/{digest}", url.trim_end_matches('/')),
        &[
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--request",
            "PUT",
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            &format!("@{}", action_probe.display()),
        ],
    );
    assert!(
        response.status.success(),
        "unauthorized action-cache probe must reach the TLS server"
    );
    let status = String::from_utf8(response.stdout).unwrap();
    assert!(
        matches!(status.as_str(), "401" | "403"),
        "server must reject unauthorized action-cache writes"
    );
    assert_eq!(remote_file_count(&url), populated_files);
}
