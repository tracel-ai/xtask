//! CLI routing and bootstrap boundary tests without building a consumer or Bazel.
#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let fixture = Self { root };
        let path = fixture.root.path();
        fs::create_dir_all(path.join("xtask/src")).unwrap();
        fs::create_dir_all(path.join("tools")).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            "[workspace]\nmembers=['xtask']\nresolver='2'\n",
        )
        .unwrap();
        fs::write(
            path.join("xtask/Cargo.toml"),
            "[package]\nname='xtask'\nversion='0.0.0'\nedition='2024'\n",
        )
        .unwrap();
        fs::write(path.join("xtask/src/main.rs"), "fn main() {}\n").unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(path)
                .status()
                .unwrap()
                .success()
        );
        let binary = path.join("tools/consumer");
        executable(
            &binary,
            "#!/bin/sh\nprintf '%s\\n' \"$XTASK_BUILD_BACKEND\" > \"$XTASK_TEST_RECEIPT\"\nprintf '%s\\n' \"$@\" >> \"$XTASK_TEST_RECEIPT\"\n",
        );
        let artifact = serde_json::json!({
            "reason": "compiler-artifact",
            "target": {"name": "xtask", "kind": ["bin"]},
            "executable": binary,
        })
        .to_string();
        executable(
            &path.join("tools/cargo"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$XTASK_TEST_CARGO_RECEIPT\"\nif [ \"$1\" = build ]; then printf '%s\\n' \"$@\" > \"$XTASK_TEST_BUILD_RECEIPT\"; printf '%s\\n' '{}'; elif [ \"$1\" = run ]; then while [ \"$#\" -gt 0 ] && [ \"$1\" != -- ]; do shift; done; shift; exec \"$XTASK_TEST_BINARY\" \"$@\"; fi\n",
                artifact.replace('\'', "'\\''")
            ),
        );
        fixture
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = self.root.path();
        let mut paths = vec![path.join("tools")];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .current_dir(path)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("XTASK_CACHE_HOME", path.join("cache"))
            .env("XTASK_BUILD_BACKEND", "auto")
            .env("XTASK_TEST_RECEIPT", path.join("task.txt"))
            .env("XTASK_TEST_CARGO_RECEIPT", path.join("cargo.txt"))
            .env("XTASK_TEST_BUILD_RECEIPT", path.join("build.txt"))
            .env("XTASK_TEST_BINARY", path.join("tools/consumer"))
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("LLVM_PROFILE_FILE")
            .output()
            .unwrap()
    }
}

fn executable(path: &Path, source: &str) {
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn cargo_flag_controls_bootstrap_and_task_without_consuming_delimited_flags() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("xtask.toml"), "invalid TOML").unwrap();
    let output = fixture.run(&["build", "--cargo", "--", "--bazel"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("task.txt")).unwrap(),
        "cargo\nbuild\n--\n--bazel\n"
    );
    let args = fs::read_to_string(fixture.root.path().join("build.txt")).unwrap();
    assert!(args.starts_with("build\n--release\n--target-dir\n"));
    assert!(args.contains("--message-format=json-render-diagnostics\n"));
    assert!(!args.contains("--bazel"));
    let execution = fs::read_to_string(fixture.root.path().join("cargo.txt")).unwrap();
    assert!(execution.starts_with("run\n--release\n--target-dir\n"));
    assert!(execution.ends_with("--\nbuild\n--\n--bazel\n"));
}

#[test]
fn feature_off_bazel_and_auto_flags_fail_before_compilation() {
    for flag in ["--bazel", "--auto"] {
        let fixture = Fixture::new();
        let output = fixture.run(&[flag, "build"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("`bazel` Cargo feature"));
        assert!(!fixture.root.path().join("cargo.txt").exists());
    }
}

#[test]
fn conflicting_backend_flags_fail_before_compilation() {
    let fixture = Fixture::new();
    let output = fixture.run(&["--cargo", "build", "--auto"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("mutually exclusive"));
    assert!(!fixture.root.path().join("cargo.txt").exists());
}

#[test]
fn feature_off_no_flags_preserves_legacy_cargo_run_with_inherited_preference() {
    let fixture = Fixture::new();
    let output = fixture.run(&["test", "--", "--bazel"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(fixture.root.path().join("cargo.txt")).unwrap();
    assert!(args.starts_with("run\n--release\n--target-dir\n"));
    assert!(args.ends_with("--\ntest\n--\n--bazel\n"));
    assert!(!fixture.root.path().join("build.txt").exists());
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("task.txt")).unwrap(),
        "auto\ntest\n--\n--bazel\n"
    );
}
