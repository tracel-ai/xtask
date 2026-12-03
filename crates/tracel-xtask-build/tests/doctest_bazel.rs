//! Default Cargo test coverage, uncached snippets, filters and runtime parity.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine};

const GOOD_SOURCE: &str = r#"
/// ```
/// assert_eq!(std::env::var("XTASK_DOC_RUNTIME").unwrap(), "present");
/// assert!(std::path::Path::new("runtime-marker.txt").is_file());
/// assert_eq!(doc_fixture::value(), 3);
/// assert_eq!(renamed_doc::answer(), 5);
/// let counter=std::env::var("XTASK_DOC_COUNTER").unwrap();
/// use std::io::Write;
/// writeln!(std::fs::OpenOptions::new().create(true).append(true).open(counter).unwrap(), "ran").unwrap();
/// ```
pub fn passing() {}
pub fn value()->u32{3}
#[test] fn unit(){assert_eq!(value(),3);}
"#;

#[test]
#[ignore = "downloads pinned Bazel rules/toolchains; run explicitly"]
fn native_doctests_preserve_cargo_coverage() {
    if let Some(root) = std::env::var_os("XTASK_DOCTEST_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("helper/src")).unwrap();
    fs::write(
        root.join("helper/Cargo.toml"),
        "[package]\nname='doc-helper'\nversion='0.1.0'\nedition='2021'\n[features]\nenabled=[]\n",
    )
    .unwrap();
    fs::write(root.join("helper/src/lib.rs"), "#[cfg(not(feature=\"enabled\"))]compile_error!(\"missing doctest dev feature\");pub fn answer()->u32{5}\n").unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['helper']\n[package]\nname='doc-fixture'\nversion='0.1.0'\nedition='2021'\n[dev-dependencies]\nrenamed-doc={package='doc-helper',path='helper',features=['enabled']}\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), GOOD_SOURCE).unwrap();
    fs::write(root.join("runtime-marker.txt"), "package working directory").unwrap();
    let counter = temporary.path().join("doc-executions.count");
    let cargo = Command::new("cargo")
        .args(["test", "--doc"])
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", temporary.path().join("cargo-target"))
        .env("XTASK_DOC_RUNTIME", "present")
        .env("XTASK_DOC_COUNTER", &counter)
        .output()
        .unwrap();
    assert!(
        cargo.status.success(),
        "Cargo doctest baseline: {}",
        String::from_utf8_lossy(&cargo.stderr)
    );
    fs::remove_file(&counter).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_doctests_preserve_cargo_coverage",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_DOCTEST_FIXTURE", &root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| temporary.path().join("cache")),
        )
        .env("XTASK_BUILD_TIMINGS", "1")
        .env("XTASK_DOC_RUNTIME", "present")
        .env("XTASK_DOC_COUNTER", &counter)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "native doctest:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let counter = std::env::var_os("XTASK_DOC_COUNTER").unwrap();
    let runs = || {
        fs::read_to_string(&counter)
            .unwrap_or_default()
            .lines()
            .count()
    };
    let run = |arguments: &[&str]| {
        engine
            .execute(&BuildRequest::from_cargo_args(arguments, root, None).unwrap())
            .unwrap()
    };
    assert!(run(&["test", "-p", "doc-fixture"]).success());
    assert_eq!(runs(), 1, "default test must include doctests");
    assert!(run(&["test", "-p", "doc-fixture"]).success());
    assert_eq!(runs(), 2, "warm builds must still compile/execute snippets");
    let summary: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        summary["action_count"], 0,
        "dependency/harness compilation must stay cached on warm doctests: {summary}"
    );
    let stages: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-stages.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(stages["stages"]["doctest_execution"]["calls"], 1);
    assert!(run(&["test", "--lib"]).success());
    assert!(run(&["test", "--no-run"]).success());
    assert_eq!(runs(), 2, "target selection/no-run must exclude doctests");
    assert!(run(&["test", "--doc", "passing", "--", "--test-threads", "1"]).success());
    assert_eq!(runs(), 3);
    let failing = format!(
        "{GOOD_SOURCE}\n/// ```\n/// panic!(\"intentional failing doctest\");\n/// ```\npub fn failing(){{}}\n"
    );
    fs::write(root.join("src/lib.rs"), failing).unwrap();
    assert!(
        run(&["test", "--doc", "passing"]).success(),
        "Cargo filter must exclude failing doctest"
    );
    assert_eq!(runs(), 4);
    assert!(
        !run(&["test", "--doc", "failing"]).success(),
        "selected failing doctest must fail the command"
    );
    assert_eq!(runs(), 4, "filter must exclude passing doctest");
    assert!(
        !run(&["test"]).success(),
        "default test must detect documentation failures"
    );
    assert_eq!(runs(), 5);
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!("{manifest}\n[lib]\ndoctest=false\n"),
    )
    .unwrap();
    assert!(
        run(&["test"]).success(),
        "default tests must honor doctest=false"
    );
    assert_eq!(runs(), 5);
    assert!(
        !run(&["test", "--doc", "failing"]).success(),
        "explicit --doc must override doctest=false like Cargo"
    );
    assert_eq!(runs(), 5);
    assert_eq!(
        fs::read_dir(engine.paths().workspace_root.join("doctest-runners"))
            .unwrap()
            .count(),
        0,
        "temporary adapted scripts must be removed"
    );
}

struct Shutdown<'a>(&'a Engine);
impl Drop for Shutdown<'_> {
    fn drop(&mut self) {
        if let Ok(config) =
            tracel_xtask_build::config::Config::load(self.0.workspace(), self.0.workspace())
        {
            let _ = tracel_xtask_build::cache::purge_workspace(&config, self.0.workspace());
        }
    }
}
