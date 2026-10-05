//! Flag-sensitive dependency activation fails explicitly rather than dropping Cargo edges.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config};

#[test]
#[ignore = "requires pinned native Bazel toolchains; run explicitly"]
fn native_conditional_dependency_flags_are_guarded_with_cargo_controls() {
    if let Some(root) = std::env::var_os("XTASK_CONDITIONAL_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    for member in ["app", "flagdep", "hostdep"] {
        fs::create_dir_all(root.join(member).join("src")).unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','flagdep','hostdep']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='conditional-app'\nversion='0.1.0'\nedition='2021'\n[target.'cfg(xtask_probe)'.dependencies]\nflagdep={path='../flagdep'}\n[target.'cfg(xtask_host_probe)'.build-dependencies]\nhostdep={path='../hostdep'}\n[lints.rust]\nunexpected_cfgs={level='deny',check-cfg=['cfg(xtask_probe)','cfg(xtask_host_probe)']}\n").unwrap();
    fs::write(root.join("app/build.rs"), "fn main(){#[cfg(xtask_host_probe)]let value=hostdep::value();#[cfg(not(xtask_host_probe))]let value=0;println!(\"cargo:rustc-env=HOST_VALUE={value}\");}\n").unwrap();
    fs::write(root.join("app/src/main.rs"), "fn main(){#[cfg(xtask_probe)]let value=flagdep::value();#[cfg(not(xtask_probe))]let value=0;println!(\"{value}:{}\",env!(\"HOST_VALUE\"));}\n").unwrap();
    for member in ["flagdep", "hostdep"] {
        fs::write(
            root.join(member).join("Cargo.toml"),
            format!("[package]\nname='{member}'\nversion='0.1.0'\nedition='2021'\n"),
        )
        .unwrap();
        fs::write(
            root.join(member).join("src/lib.rs"),
            "pub fn value()->u32{42}\n",
        )
        .unwrap();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_conditional_dependency_flags_are_guarded_with_cargo_controls",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_CONDITIONAL_FIXTURE", &root)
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
        "conditional cfg:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _purge = Purge(&engine);
    if std::env::var_os("XTASK_CONDITIONAL_AMBIENT").is_some() {
        let flags = "--cfg=unrelated";
        let baseline = Command::new("cargo")
            .args(["run", "--quiet", "-p", "conditional-app", "--jobs", "4"])
            .current_dir(root)
            .env("CARGO_ENCODED_RUSTFLAGS", flags)
            .output()
            .unwrap();
        assert!(baseline.status.success());
        let request = BuildRequest::from_cargo_args(
            &["build", "-p", "conditional-app", "--jobs", "4"],
            root,
            Some(HashMap::from([("CARGO_ENCODED_RUSTFLAGS", flags)])),
        )
        .unwrap();
        let binary = engine
            .build_binary(&request, "conditional-app", "conditional-app")
            .unwrap();
        assert_eq!(
            Command::new(binary).output().unwrap().stdout,
            baseline.stdout
        );
        assert!(
            !engine
                .paths()
                .workspace_root
                .join("workspace/packages/flagdep-0.1.0/BUILD.bazel")
                .exists(),
            "ambient cfg must not activate an undeclared request dependency"
        );
        return;
    }
    let version = Command::new("rustc").arg("-vV").output().unwrap();
    let text = String::from_utf8(version.stdout).unwrap();
    let host = text
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    for (flags, explicit, expected, guarded) in [
        ("", false, "0:0", false),
        ("--cfg=xtask_probe", false, "42:0", true),
        ("--cfg=xtask_host_probe", false, "0:42", true),
        ("--cfg=xtask_host_probe", true, "0:0", false),
        ("", false, "0:0", false),
    ] {
        let mut cargo = vec!["run", "--quiet", "-p", "conditional-app", "--jobs", "4"];
        let mut args = vec!["build", "-p", "conditional-app", "--jobs", "4"];
        if explicit {
            cargo.extend(["--target", host]);
            args.extend(["--target", host]);
        }
        let baseline = Command::new("cargo")
            .args(&cargo)
            .current_dir(root)
            .env("CARGO_ENCODED_RUSTFLAGS", flags)
            .output()
            .unwrap();
        assert!(
            baseline.status.success(),
            "{}",
            String::from_utf8_lossy(&baseline.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&baseline.stdout).trim(), expected);
        // API map deliberately differs from the process ambient env; the guard
        // must inspect the normalized request vector, including inactive edges.
        let request = BuildRequest::from_cargo_args(
            &args,
            root,
            Some(HashMap::from([("CARGO_ENCODED_RUSTFLAGS", flags)])),
        )
        .unwrap();
        let result = engine.build_binary(&request, "conditional-app", "conditional-app");
        if guarded {
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("flag-sensitive Cargo dependency activation")
            );
            assert!(error.to_string().contains("XTASK_BUILD_BACKEND=cargo"));
        } else {
            let output = Command::new(result.unwrap()).output().unwrap();
            assert_eq!(output.stdout, baseline.stdout);
        }
    }
    let conflicting = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_conditional_dependency_flags_are_guarded_with_cargo_controls",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_CONDITIONAL_AMBIENT", "1")
        .env("CARGO_ENCODED_RUSTFLAGS", "--cfg=xtask_probe")
        .output()
        .unwrap();
    assert!(
        conflicting.status.success(),
        "ambient override control:\n{}\n{}",
        String::from_utf8_lossy(&conflicting.stdout),
        String::from_utf8_lossy(&conflicting.stderr)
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
