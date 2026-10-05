//! Real installed-CLI bootstrap against a consumer of the actual public library.
//! Ignored by default: initial Bazel rules/toolchains and registry crates need
//! downloading. CI explicitly runs this alongside the native engine fixture.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tracel_xtask_build::{
    cache::{CachePaths, purge_workspace},
    config::Config,
};

fn library_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("tracel-xtask")
}

fn cli(workspace: &Path, cache_home: &Path, args: &[&str], cargo: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .args(args)
        .current_dir(workspace)
        .env("XTASK_CACHE_HOME", cache_home)
        .env("RUSTUP_TOOLCHAIN", "stable")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("LLVM_PROFILE_FILE");
    if cargo {
        command.env("XTASK_BUILD_BACKEND", "cargo");
    } else {
        command.env_remove("XTASK_BUILD_BACKEND");
    }
    command.output().expect("installed xtask CLI must start")
}

fn require_success(output: &Output, stage: &str) {
    assert!(
        output.status.success(),
        "{stage}:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn summary(paths: &CachePaths) -> serde_json::Value {
    serde_json::from_slice(&fs::read(paths.workspace_root.join("last-build.json")).unwrap())
        .unwrap()
}

fn print_build_summary(paths: &CachePaths, stage: &str) {
    let summary = summary(paths);
    eprintln!(
        "{stage}: {} actions, {:.2}s in Bazel",
        summary["action_count"].as_u64().unwrap(),
        summary["elapsed_seconds"].as_f64().unwrap()
    );
}

fn assert_analysis_retained(output: &Output) {
    for text in [&output.stdout, &output.stderr] {
        assert!(
            !String::from_utf8_lossy(text).contains("discarding analysis cache"),
            "unchanged bootstrap and build graphs must keep Bazel analysis cached"
        );
    }
}

fn contains_binary(directory: &Path, name: &str) -> bool {
    fs::read_dir(directory).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_type().ok().is_some_and(|kind| {
                if kind.is_dir() {
                    contains_binary(&entry.path(), name)
                } else {
                    kind.is_file() && entry.file_name() == name
                }
            })
        })
    })
}

fn server_pid_files(paths: &CachePaths) -> Vec<(PathBuf, Vec<u8>)> {
    let mut result = Vec::new();
    for base in [
        &paths.output_user_root,
        &paths.output_user_root.join("bootstrap"),
    ] {
        for name in ["server.pid", "server.pid.txt"] {
            let path = base.join("server").join(name);
            if let Ok(contents) = fs::read(&path) {
                result.push((path, contents));
            }
        }
    }
    result
}

#[test]
#[ignore = "requires native Bazel runtime/toolchains and public-library registry dependencies"]
fn installed_cli_bazel_bootstrap_preserves_cargo_override_and_cleaning() {
    // A cleanup subprocess holds the cache-home environment without mutating
    // global test-process state. It runs before tempfile removes the checkout.
    if let Some(workspace) = std::env::var_os("XTASK_BOOTSTRAP_CLEANUP") {
        let root = PathBuf::from(workspace);
        let config = Config::load(&root, &root).unwrap();
        purge_workspace(&config, &root).unwrap();
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("consumer");
    let cache_home = fixture.path().join("cache");
    fs::create_dir_all(workspace.join("app/src")).unwrap();
    fs::create_dir_all(workspace.join("xtask/src")).unwrap();
    fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers=['app','xtask']\nresolver='2'\n[profile.dev]\ndebug=0\n[profile.release]\nopt-level=0\ndebug=0\n").unwrap();
    fs::write(
        workspace.join("app/Cargo.toml"),
        "[package]\nname='app'\nversion='0.0.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(
        workspace.join("app/src/main.rs"),
        "fn main(){println!(\"42\");}\n",
    )
    .unwrap();
    fs::write(workspace.join("xtask/Cargo.toml"), format!("[package]\nname='xtask'\nversion='0.0.0'\nedition='2024'\n[dependencies]\nstrum={{version='0.27.1',features=['derive']}}\ntracel-xtask={{path={},default-features=false,features=['bazel','build','clean']}}\n", serde_json::to_string(library_path().to_str().unwrap()).unwrap())).unwrap();
    fs::write(workspace.join("xtask/src/main.rs"), "use tracel_xtask::prelude::*;\n#[macros::base_commands]\nenum Command {}\nfn main()->anyhow::Result<()>{let(args,env)=init_xtask::<Command>(parse_args::<Command>()?)?;dispatch_base_commands(args,env)}\n").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&workspace)
            .status()
            .unwrap()
            .success()
    );
    let lock = Command::new("cargo")
        .args(["generate-lockfile"])
        .env("RUSTUP_TOOLCHAIN", "stable")
        .current_dir(&workspace)
        .output()
        .unwrap();
    require_success(&lock, "consumer dependency resolution");
    let _cleanup = Cleanup {
        workspace: workspace.clone(),
        cache_home: cache_home.clone(),
    };
    let paths = CachePaths::under(&cache_home, &Config::default(), &workspace).unwrap();

    let help = cli(&workspace, &cache_home, &["--help"], false);
    require_success(&help, "native xtask bootstrap");
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        text.contains("\n  build") && text.contains("\n  clean"),
        "generated consumer commands must be visible: {text}"
    );
    assert!(
        contains_binary(&paths.binaries, "xtask"),
        "native CLI binary must be materialized under targets/bazel-v1"
    );
    print_build_summary(&paths, "initial public-library bootstrap");
    let warm = cli(&workspace, &cache_home, &["--help"], false);
    require_success(&warm, "warm native xtask bootstrap");
    assert_eq!(
        summary(&paths)["action_count"],
        0,
        "unchanged xtask bootstrap must execute no compilation actions"
    );
    print_build_summary(&paths, "warm public-library bootstrap");

    let build = cli(
        &workspace,
        &cache_home,
        &["build", "--exclude", "xtask"],
        false,
    );
    require_success(&build, "generated native build command");
    assert!(
        String::from_utf8_lossy(&build.stderr).contains("Build backend: Bazel")
            || String::from_utf8_lossy(&build.stdout).contains("Build backend: Bazel"),
        "consumer build must select the native backend"
    );
    assert_eq!(summary(&paths)["success"], true);
    assert!(paths.workspace_root.join("bootstrap/workspace").is_dir());
    assert!(paths.workspace_root.join("workspace").is_dir());

    let warm_build = cli(
        &workspace,
        &cache_home,
        &["build", "--exclude", "xtask"],
        false,
    );
    require_success(&warm_build, "warm generated native build command");
    assert_analysis_retained(&warm_build);
    assert_eq!(
        summary(&paths)["action_count"],
        0,
        "unchanged application build must execute no compilation actions"
    );
    print_build_summary(&paths, "warm application build");
    let warm_help = cli(&workspace, &cache_home, &["--help"], false);
    require_success(&warm_help, "native bootstrap after generated build");
    assert_analysis_retained(&warm_help);
    assert_eq!(
        summary(&paths)["action_count"],
        0,
        "application builds must keep the xtask bootstrap compilation cached"
    );
    print_build_summary(&paths, "bootstrap after application build");

    let native_summary = fs::read(paths.workspace_root.join("last-build.json")).unwrap();
    let cargo = cli(&workspace, &cache_home, &["--help"], true);
    require_success(&cargo, "explicit Cargo override");
    assert!(String::from_utf8_lossy(&cargo.stdout).contains("\n  build"));
    for text in [&cargo.stdout, &cargo.stderr] {
        let text = String::from_utf8_lossy(text);
        assert!(
            !text.contains("Build backend: Bazel")
                && !text.contains("Persistent xtask binary:")
                && !text.contains("Bazel artifact cache:"),
            "override must avoid native bootstrap execution"
        );
    }
    assert_eq!(
        fs::read(paths.workspace_root.join("last-build.json")).unwrap(),
        native_summary,
        "Cargo override must leave native build state untouched"
    );
    let sentinel = cache_home.join("targets/legacy-target-proof");
    fs::write(&sentinel, "preserve Cargo target state").unwrap();
    assert!(paths.artifact_cache.join(".xtask-cache-v1").is_file());
    let servers_before = server_pid_files(&paths);
    assert!(
        servers_before.len() >= 2,
        "both native build servers must be running before normal clean"
    );
    let clean = cli(&workspace, &cache_home, &["+clean"], false);
    require_success(&clean, "native output cleaning");
    assert!(paths.workspace_root.is_dir() && !paths.binaries.exists());
    for graph in [
        paths.workspace_root.join("workspace"),
        paths.workspace_root.join("bootstrap/workspace"),
    ] {
        assert!(
            graph.join("MODULE.bazel").is_file(),
            "normal clean must preserve generated graphs"
        );
    }
    for resolution in [
        paths.workspace_root.join("requests"),
        paths.workspace_root.join("bootstrap/requests"),
    ] {
        assert!(
            resolution.is_dir(),
            "normal clean must preserve dependency resolution state"
        );
    }
    assert_eq!(
        server_pid_files(&paths),
        servers_before,
        "normal clean must keep both Bazel servers alive"
    );
    assert!(!contains_binary(
        &paths.output_user_root.join("execroot/_main/bazel-out"),
        "bin_app"
    ));
    assert!(!contains_binary(
        &paths
            .output_user_root
            .join("bootstrap/execroot/_main/bazel-out"),
        "bin_xtask"
    ));
    assert_eq!(
        fs::read_to_string(sentinel).unwrap(),
        "preserve Cargo target state"
    );
    assert!(
        paths.artifact_cache.join(".xtask-cache-v1").is_file(),
        "ordinary cleaning must keep the shared artifact cache"
    );
    let purge = cli(&workspace, &cache_home, &["+cache", "purge"], false);
    require_success(&purge, "explicit workspace purge");
    assert!(!paths.workspace_root.exists() && !paths.binaries.exists());
    assert!(
        paths.artifact_cache.join(".xtask-cache-v1").is_file(),
        "workspace purge must preserve shared artifacts"
    );
}

struct Cleanup {
    workspace: PathBuf,
    cache_home: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(executable) = std::env::current_exe() {
            let _ = Command::new(executable)
                .args([
                    "--exact",
                    "installed_cli_bazel_bootstrap_preserves_cargo_override_and_cleaning",
                    "--ignored",
                ])
                .env("XTASK_BOOTSTRAP_CLEANUP", &self.workspace)
                .env("XTASK_CACHE_HOME", &self.cache_home)
                .output();
        }
    }
}
