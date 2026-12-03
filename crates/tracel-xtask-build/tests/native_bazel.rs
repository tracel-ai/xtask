//! Real native builds. Ignored by default because first setup downloads pinned
//! Bazel rules and Rust toolchains. CI explicitly runs these smoke tests.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine};

#[test]
#[ignore = "downloads pinned Bazel rules/toolchains; run explicitly"]
fn native_rust_actions_roundtrip() {
    if let Some(root) = std::env::var_os("XTASK_NATIVE_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("consumer");
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::create_dir_all(root.join("app/tests")).unwrap();
    fs::create_dir_all(root.join("derive/src")).unwrap();
    fs::create_dir_all(root.join("flags/src")).unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        r#"[target.wasm32-unknown-unknown]
rustflags = ['--cfg', 'getrandom_backend="wasm_js"']
"#,
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','derive','flags']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"),"[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nfixture-derive={path='../derive'}\nitoa='1.0'\nfixture-flags={path='../flags',default-features=false}\n[target.'cfg(any())'.dependencies]\nfixture-flags={path='../flags',features=['inactive'],default-features=false}\nitoa={version='1.0',features=['no-panic']}\n[features]\ndefault=['fast']\nfast=[]\n").unwrap();
    fs::write(root.join("app/build.rs"),"fn main(){println!(\"cargo:rustc-env=BUILD_MARKER=compiled\");println!(\"cargo:rerun-if-changed=build.rs\");}\n").unwrap();
    fs::write(root.join("flags/Cargo.toml"), "[package]\nname='fixture-flags'\nversion='0.1.0'\nedition='2021'\n[features]\ninactive=[]\n").unwrap();
    fs::write(root.join("flags/src/lib.rs"), "#[cfg(feature=\"inactive\")]compile_error!(\"inactive platform feature activated\");pub fn probe(){}\n").unwrap();
    fs::write(root.join("derive/Cargo.toml"),"[package]\nname='fixture-derive'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n").unwrap();
    fs::write(root.join("derive/src/lib.rs"),"extern crate proc_macro; #[proc_macro] pub fn seven(_:proc_macro::TokenStream)->proc_macro::TokenStream{\"7\".parse().unwrap()}\n").unwrap();
    fs::write(root.join("app/src/lib.rs"),"pub fn value()->u32{fixture_flags::probe();fixture_derive::seven!()}\n#[test]fn unit(){assert_eq!(value(),7);assert!(cfg!(feature=\"fast\"));assert_eq!(env!(\"BUILD_MARKER\"),\"compiled\");}\n").unwrap();
    fs::write(
        root.join("app/src/main.rs"),
        "fn main(){let mut buffer=itoa::Buffer::new();println!(\"{}\",buffer.format(app::value()));}\n",
    )
    .unwrap();
    fs::write(root.join("app/tests/parity.rs"),"#[test]fn cargo_runtime_parity(){let package=std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\"));assert_eq!(std::env::current_dir().unwrap(),package);assert!(package.join(\"Cargo.toml\").exists());let binary=env!(\"CARGO_BIN_EXE_app\");assert!(std::path::Path::new(binary).exists(),\"missing Cargo binary: {binary}\");let output=std::process::Command::new(binary).output().unwrap();assert_eq!(String::from_utf8(output.stdout).unwrap().trim(),\"7\");let counter=package.parent().unwrap().join(\"runs.txt\");let n=std::fs::read_to_string(&counter).ok().and_then(|s|s.parse::<u32>().ok()).unwrap_or(0);std::fs::write(counter,(n+1).to_string()).unwrap();}\n").unwrap();
    fs::write(
        root.join("app/.env.production.secrets"),
        "never cache this fixture token",
    )
    .unwrap();
    let cargo = Command::new("cargo")
        .args(["build", "-p", "app"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        cargo.status.success(),
        "Cargo baseline: {}",
        String::from_utf8_lossy(&cargo.stderr)
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_rust_actions_roundtrip",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_NATIVE_FIXTURE", &root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| temp.path().join("cache")),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "native smoke:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let build =
        BuildRequest::from_cargo_args(&["build", "-p", "app", "--bin", "app"], root, None).unwrap();
    let binary = engine.build_binary(&build, "app", "app").unwrap();
    assert_eq!(
        String::from_utf8(Command::new(binary).output().unwrap().stdout)
            .unwrap()
            .trim(),
        "7"
    );
    engine.build_binary(&build, "app", "app").unwrap();
    let summary: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        summary["action_count"], 0,
        "unchanged warm build must execute no actions: {summary}"
    );
    assert_compiler_features(&engine, root);
    let clean = BuildRequest::from_cargo_args(&["clean"], root, None).unwrap();
    assert!(engine.execute(&clean).unwrap().success());
    engine.build_binary(&build, "app", "app").unwrap();
    let restored: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert!(
        restored["disk_cache_hits"].as_u64().unwrap() > 0,
        "cleaned outputs must restore native actions from disk: {restored}"
    );
    let tests = BuildRequest::from_cargo_args(
        &["test", "-p", "app", "--", "--test-threads", "1"],
        root,
        None,
    )
    .unwrap();
    assert!(engine.execute(&tests).unwrap().success());
    assert!(engine.execute(&tests).unwrap().success());
    let warm_tests: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        warm_tests["action_count"], 0,
        "warm tests must reuse compiled harnesses: {warm_tests}"
    );
    assert_eq!(
        fs::read_to_string(root.join("runs.txt")).unwrap(),
        "2",
        "test execution must never be cached"
    );
    let check = BuildRequest::from_cargo_args(&["check", "-p", "app"], root, None).unwrap();
    assert!(engine.execute(&check).unwrap().success());
    let clippy = BuildRequest::from_cargo_args(
        &[
            "clippy",
            "-p",
            "app",
            "--no-deps",
            "--",
            "--deny",
            "warnings",
        ],
        root,
        None,
    )
    .unwrap();
    assert!(engine.execute(&clippy).unwrap().success());
    let generated = fs::read_to_string(
        engine
            .paths()
            .workspace_root
            .join("workspace/packages/app-0.1.0/BUILD.bazel"),
    )
    .unwrap();
    assert!(
        generated.contains("rust_binary(")
            && generated.contains("cargo_build_script(")
            && !generated.contains("genrule(")
    );
    assert!(
        !engine
            .paths()
            .workspace_root
            .join("workspace/packages/app-0.1.0/.env.production.secrets")
            .exists()
    );
    fs::write(root.join("app/src/lib.rs"), "pub fn value()->u32{8}\n").unwrap();
    let binary = engine.build_binary(&build, "app", "app").unwrap();
    assert_eq!(
        String::from_utf8(Command::new(binary).output().unwrap().stdout)
            .unwrap()
            .trim(),
        "8"
    );
    let changed: serde_json::Value = serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap();
    assert!(
        changed["action_count"].as_u64().unwrap() > 0,
        "changed source must execute native compilation"
    );
    let release = BuildRequest::from_cargo_args(
        &["build", "--locked", "--release", "-p", "app", "--lib"],
        root,
        None,
    )
    .unwrap();
    assert!(engine.execute(&release).unwrap().success());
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

fn assert_compiler_features(engine: &Engine, root: &Path) {
    let config = tracel_xtask_build::config::Config::load(root, root).unwrap();
    let bazel = tracel_xtask_build::runtime::ensure_bazel(&config, engine.paths()).unwrap();
    let query = Command::new(bazel)
        .args(
            tracel_xtask_build::runtime::startup_args(
                engine.paths(),
                &engine.paths().output_user_root,
            )
            .unwrap(),
        )
        .args([
            "aquery",
            "mnemonic(\"Rustc\",deps(\"//packages/app-0.1.0:bin_app\"))",
            "--output=jsonproto",
            "--include_param_files",
            "--platforms=//:target_platform",
            "--compilation_mode=fastbuild",
            "--nostamp",
            "--incompatible_strict_action_env=true",
            "--repo_env=CARGO_BAZEL_REPIN=1",
        ])
        .env("CARGO_BAZEL_REPIN", "1")
        .current_dir(engine.paths().workspace_root.join("workspace"))
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "native compiler query: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&query.stdout).unwrap();
    assert!(!value["actions"].as_array().unwrap().is_empty());
    fn assert_features(value: &serde_json::Value) {
        match value {
            serde_json::Value::String(argument) => {
                assert!(
                    !argument.contains("feature=\"inactive\""),
                    "inactive feature in compiler action: {argument}"
                );
                assert!(
                    !argument.contains("feature=\"no-panic\""),
                    "inactive external itoa feature in compiler action: {argument}"
                );
            }
            serde_json::Value::Array(values) => values.iter().for_each(assert_features),
            serde_json::Value::Object(values) => values.values().for_each(assert_features),
            _ => {}
        }
    }
    assert_features(&value);
}
