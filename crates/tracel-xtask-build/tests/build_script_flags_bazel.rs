//! Compare Cargo's exact user flag and target-cfg build-script environment.
//! This fixture must establish parity before a forwarding fix is claimed.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config};

const SCRIPT: &str = r###"fn main(){
    let keys=["CARGO_CFG_XTASK_USER","CARGO_CFG_XTASK_VALUE","CARGO_CFG_FEATURE","CARGO_CFG_TEST","CARGO_CFG_PROC_MACRO","CARGO_CFG_TARGET_FEATURE","CARGO_CFG_DEBUG_ASSERTIONS","CARGO_CFG_PANIC","DEBUG","OPT_LEVEL","PROFILE","TARGET","HOST"];
    let mut record=keys.into_iter().map(|key|(key.to_string(),std::env::var(key).ok())).collect::<Vec<_>>();
    let flags=std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default().split('\u{1f}').filter(|value|!value.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    record.push(("USER_FLAGS".into(),Some(format!("{flags:?}"))));
    let output=std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("record.rs");
    std::fs::write(output,format!("pub const RECORD: &str = {:?};\n",format!("{record:?}"))).unwrap();
}"###;

#[test]
#[ignore = "requires pinned Bazel rules/toolchains; establish build-script flag parity explicitly"]
fn native_build_script_user_flags_and_target_cfg_match_cargo() {
    if let Some(root) = std::env::var_os("XTASK_SCRIPT_FLAGS_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("host/src")).unwrap();
    fs::write(root.join("Cargo.toml"),"[package]\nname='script-flags'\nversion='0.1.0'\nedition='2021'\n[features]\ndefault=['application']\napplication=[]\n[build-dependencies]\nhost-flags={path='host'}\n[workspace]\nmembers=['host']\n[profile.dev]\ndebug=0\n[profile.release]\npanic='abort'\n").unwrap();
    fs::write(root.join("host/Cargo.toml"),"[package]\nname='host-flags'\nversion='0.1.0'\nedition='2021'\n[features]\ndefault=['build-helper']\nbuild-helper=[]\n").unwrap();
    fs::write(root.join("host/build.rs"), SCRIPT).unwrap();
    fs::write(
        root.join("host/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"),\"/record.rs\"));\n",
    )
    .unwrap();
    let target_script = SCRIPT.replace(
        "let output=",
        "record.push((\"BUILD_DEPENDENCY\".into(),Some(host_flags::RECORD.into())));let output=",
    );
    fs::write(root.join("build.rs"), target_script).unwrap();
    fs::write(
        root.join("src/main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"),\"/record.rs\"));fn main(){println!(\"{}\",RECORD);}\n",
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_build_script_user_flags_and_target_cfg_match_cargo",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_SCRIPT_FLAGS_FIXTURE", &root)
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
        "build-script flag parity:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let version = Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()
        .unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let cpu = if host.starts_with("aarch64") {
        if host.contains("apple") {
            "apple-m1"
        } else {
            "generic"
        }
    } else {
        "x86-64-v2"
    };
    let flag_vectors = vec![
        vec![],
        vec![
            "--cfg".to_owned(),
            "xtask_user".into(),
            "--cfg".into(),
            r#"xtask_value="comma, space""#.into(),
            r#"--remap-path-prefix=unused\x1fpath=unused\x1fpath"#.into(),
        ],
        vec![format!("-Ctarget-cpu={cpu}")],
        vec!["-Ctarget-feature=+aes".into()],
    ];
    let mut differences = Vec::new();
    let cases = flag_vectors.into_iter().map(|flags| (flags, false)).chain([
        (vec![], true),
        (vec!["--cfg".into(), "feature=\"manual\"".into()], false),
        (
            vec![
                "--cfg".into(),
                "feature=\"aaa\"".into(),
                "--cfg".into(),
                "feature=\"default\"".into(),
            ],
            false,
        ),
        (vec!["-Cpanic=abort".into()], false),
    ]);
    for (user_flags, no_default) in cases {
        let encoded = user_flags.join("\u{1f}");
        for (release, explicit_target) in [(false, false), (true, false), (false, true)] {
            let mut cargo = vec!["run", "--quiet", "--jobs", "4"];
            let mut native = vec!["build", "--jobs", "4"];
            if no_default {
                cargo.push("--no-default-features");
                native.push("--no-default-features");
            }
            if release {
                cargo.push("--release");
                native.push("--release");
            }
            if explicit_target {
                cargo.extend(["--target", host]);
                native.extend(["--target", host]);
            }
            let baseline = Command::new("cargo")
                .args(cargo)
                .current_dir(root)
                .env("CARGO_ENCODED_RUSTFLAGS", &encoded)
                .output()
                .unwrap();
            assert!(
                baseline.status.success(),
                "Cargo flag probe: {}",
                String::from_utf8_lossy(&baseline.stderr)
            );
            let request = BuildRequest::from_cargo_args(
                &native,
                root,
                Some(HashMap::from([(
                    "CARGO_ENCODED_RUSTFLAGS",
                    encoded.as_str(),
                )])),
            )
            .unwrap();
            let binary = engine
                .build_binary(&request, "script-flags", "script-flags")
                .unwrap();
            let observed = Command::new(binary).output().unwrap();
            assert!(observed.status.success());
            eprintln!(
                "user_flags={user_flags:?} no_default={no_default} release={release} explicit_target={explicit_target}\nCargo: {}\nNative: {}",
                String::from_utf8_lossy(&baseline.stdout),
                String::from_utf8_lossy(&observed.stdout)
            );
            if observed.stdout != baseline.stdout {
                differences.push(format!("user_flags={user_flags:?}, release={release}, explicit_target={explicit_target}"));
            }
        }
    }
    assert!(
        differences.is_empty(),
        "build-script environment parity differences: {differences:?}"
    );
}
struct Shutdown<'a>(&'a Engine);
impl Drop for Shutdown<'_> {
    fn drop(&mut self) {
        if let Ok(config) = Config::load(self.0.workspace(), self.0.workspace()) {
            let _ = cache::purge_workspace(&config, self.0.workspace());
        }
    }
}
