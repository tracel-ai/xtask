//! A mixed foreign/Rust library supplies its rlib to Rust consumers.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config};

#[test]
#[ignore = "requires pinned native Bazel toolchains; run explicitly"]
fn native_mixed_crate_type_dependencies_preserve_rust_linking() {
    if let Some(root) = std::env::var_os("XTASK_MIXED_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    for member in ["app", "sdk", "rlib-only"] {
        fs::create_dir_all(root.join(member).join("src")).unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','sdk','rlib-only']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='mixed-app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nsdk={package='mixed-sdk',path='../sdk'}\n").unwrap();
    fs::write(
        root.join("app/src/main.rs"),
        "fn main(){println!(\"{}\",sdk::answer());}\n",
    )
    .unwrap();
    fs::write(root.join("sdk/Cargo.toml"), "[package]\nname='mixed-sdk'\nversion='0.1.0'\nedition='2021'\n[lib]\ncrate-type=['lib','cdylib','staticlib']\n[dependencies]\nrlib-only={path='../rlib-only'}\n").unwrap();
    fs::write(
        root.join("sdk/src/lib.rs"),
        "#[no_mangle]pub extern \"C\" fn answer()->u32{rlib_only::delta()+40}\n",
    )
    .unwrap();
    fs::write(root.join("rlib-only/Cargo.toml"), "[package]\nname='rlib-only'\nversion='0.1.0'\nedition='2021'\n[lib]\ncrate-type=['rlib']\n").unwrap();
    fs::write(
        root.join("rlib-only/src/lib.rs"),
        "pub fn delta()->u32{2}\n",
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_mixed_crate_type_dependencies_preserve_rust_linking",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_MIXED_FIXTURE", &root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| temporary.path().join("cache")),
        )
        .env("CARGO_TARGET_DIR", temporary.path().join("cargo-target"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "mixed crate types:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn exercise(root: &Path) {
    let baseline = Command::new("cargo")
        .args([
            "build",
            "-vv",
            "--message-format=json",
            "--jobs",
            "4",
            "-p",
            "mixed-app",
        ])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let diagnostics = String::from_utf8_lossy(&baseline.stderr);
    assert!(
        diagnostics.contains("--crate-type lib --crate-type cdylib --crate-type staticlib"),
        "must observe Cargo compiling the declared mixed outputs"
    );
    // Cargo can place dependency outputs in its intermediate build directory.
    // Use the artifact paths it reports for both the dependency and executable.
    let messages: Vec<serde_json::Value> = String::from_utf8_lossy(&baseline.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let artifact = |target| {
        messages
            .iter()
            .find(|message| {
                message["reason"] == "compiler-artifact" && message["target"]["name"] == target
            })
            .unwrap_or_else(|| panic!("missing Cargo artifact for {target}"))
    };
    let outputs = artifact("mixed_sdk")["filenames"].as_array().unwrap();
    for extension in [
        "rlib",
        "a",
        if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        },
    ] {
        assert!(
            outputs.iter().any(|name| {
                let path = Path::new(name.as_str().unwrap());
                path.extension().is_some_and(|ext| ext == extension) && path.is_file()
            }),
            "Cargo output {extension} missing: {outputs:?}"
        );
    }
    let baseline_binary = artifact("mixed-app")["executable"].as_str().unwrap();
    let baseline = Command::new(baseline_binary)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(baseline.status.success());
    assert_eq!(baseline.stdout, b"42\n");
    let engine = Engine::new(root, root).unwrap();
    let _purge = Purge(&engine);
    let request =
        BuildRequest::from_cargo_args(&["build", "-p", "mixed-app", "--jobs", "4"], root, None)
            .unwrap();
    let binary = engine
        .build_binary(&request, "mixed-app", "mixed-app")
        .unwrap();
    assert_eq!(
        Command::new(&binary).output().unwrap().stdout,
        baseline.stdout
    );
    let warm = engine
        .build_binary(&request, "mixed-app", "mixed-app")
        .unwrap();
    assert_eq!(binary, warm);
    let metrics: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        metrics["action_count"], 0,
        "warm Rust dependency projection must compile nothing"
    );
    let primary =
        BuildRequest::from_cargo_args(&["build", "-p", "mixed-sdk", "--jobs", "4"], root, None)
            .unwrap();
    let error = engine.execute(&primary).unwrap_err();
    assert!(error.to_string().contains("primary library/ABI outputs"));
    assert!(error.to_string().contains("XTASK_BUILD_BACKEND=cargo"));
    eprintln!(
        "Cargo emitted rlib+foreign artifacts; native Rust consumer matched42, warm actions0, primary ABI outputs guarded"
    );
}
struct Purge<'a>(&'a Engine);
impl Drop for Purge<'_> {
    fn drop(&mut self) {
        if let Ok(config) = Config::load(self.0.workspace(), self.0.workspace()) {
            let _ = cache::purge_workspace(&config, self.0.workspace());
        }
    }
}
