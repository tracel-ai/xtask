//! Real example materialization, including dev-only dependencies and warm BEP outputs.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine};

#[test]
#[ignore = "downloads pinned Bazel rules/toolchains; run explicitly"]
fn native_example_materialization() {
    if let Some(root) = std::env::var_os("XTASK_EXAMPLE_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::create_dir_all(root.join("app/examples")).unwrap();
    fs::create_dir_all(root.join("helper/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','helper']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[features]\ndefault=[]\ndemo=[]\n[[example]]\nname='demo'\nrequired-features=['demo']\n[dev-dependencies]\nrenamed={package='example-helper',path='../helper',features=['enabled']}\n").unwrap();
    fs::write(root.join("app/src/lib.rs"), "pub fn marker()->u32{1}\n").unwrap();
    fs::write(
        root.join("app/examples/demo.rs"),
        "fn main(){println!(\"{}\",renamed::answer()+app::marker());}\n",
    )
    .unwrap();
    fs::write(root.join("helper/Cargo.toml"), "[package]\nname='example-helper'\nversion='0.1.0'\nedition='2021'\n[features]\nenabled=[]\n").unwrap();
    fs::write(root.join("helper/src/lib.rs"), "#[cfg(not(feature=\"enabled\"))]compile_error!(\"missing dev dependency feature\");pub fn answer()->u32{41}\n").unwrap();
    let cargo = Command::new("cargo")
        .args([
            "build",
            "-p",
            "app",
            "--example",
            "demo",
            "--no-default-features",
            "--features",
            "demo",
        ])
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", temporary.path().join("cargo-target"))
        .output()
        .unwrap();
    assert!(
        cargo.status.success(),
        "Cargo example baseline: {}",
        String::from_utf8_lossy(&cargo.stderr)
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_example_materialization",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_EXAMPLE_FIXTURE", &root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| temporary.path().join("cache")),
        )
        .env("XTASK_BUILD_TIMINGS", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "native example:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let request = BuildRequest::from_cargo_args(
        &[
            "build",
            "-p",
            "app",
            "--example",
            "demo",
            "--no-default-features",
            "--features",
            "demo",
        ],
        root,
        None,
    )
    .unwrap();
    let first = engine.build_example(&request, "app", "demo").unwrap();
    assert!(first.starts_with(&engine.paths().binaries));
    assert!(
        first
            .components()
            .any(|component| component.as_os_str() == "examples")
    );
    assert_eq!(execute(&first), "42");
    let warm = engine.build_example(&request, "app", "demo").unwrap();
    assert_eq!(
        first, warm,
        "unchanged example must materialize the same immutable file"
    );
    let summary: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        summary["action_count"], 0,
        "warm example must execute no compilation actions: {summary}"
    );
    let stages: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-stages.json")).unwrap(),
    )
    .unwrap();
    assert!(
        stages["stages"]["output_cquery"].is_null(),
        "normal executable output must be available from BEP without cquery: {stages}"
    );
    fs::write(
        root.join("app/examples/demo.rs"),
        "fn main(){println!(\"{}\",renamed::answer()+app::marker()+1);}\n",
    )
    .unwrap();
    let changed = engine.build_example(&request, "app", "demo").unwrap();
    assert_ne!(
        first, changed,
        "changed executable must get a new immutable destination"
    );
    assert_eq!(execute(&changed), "43");
    assert_eq!(
        execute(&first),
        "42",
        "materializing new source must preserve the previously returned executable"
    );
}

fn execute(path: &Path) -> String {
    let output = Command::new(path).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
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
