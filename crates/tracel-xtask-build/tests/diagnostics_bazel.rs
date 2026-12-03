//! Native build-script cfg diagnostics and Cargo Clippy lint-level parity.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config};

const CFG_SCRIPT: &str = r###"fn main() {
    println!("cargo:rustc-check-cfg=cfg(enabled)");
    println!("cargo::rustc-check-cfg=cfg(disabled)");
    println!(r#"cargo::rustc-check-cfg=cfg(mode, values("cpu", "metal", "quote\"value", "path\\value"))"#);
    println!("cargo::rustc-cfg=enabled");
    println!(r#"cargo::rustc-cfg=mode="cpu""#);
}
"###;
const CFG_SOURCE: &str = r###"#![deny(warnings)]

#[cfg(enabled)]
pub fn enabled() {}
#[cfg(disabled)]
pub fn disabled() {}
#[cfg(mode = "cpu")]
pub fn cpu() {}
#[cfg(mode = "metal")]
pub fn metal() {}
#[cfg(mode = "quote\"value")]
pub fn escaped_quote() {}
#[cfg(mode = "path\\value")]
pub fn escaped_backslash() {}

/// ```
/// assert_eq!(dynamic_cfg::answer(), 42);
/// ```
pub fn answer() -> u32 { 42 }
"###;
const WARNING_SOURCE: &str = "pub fn ordinary(value: bool) -> bool { value == true }\n";
const WARNING_MANIFEST: &str =
    "[package]\nname='ordinary-warning'\nversion='0.1.0'\nedition='2021'\n";

#[test]
#[ignore = "requires pinned Bazel rules/toolchains; run explicitly"]
fn native_diagnostics_preserve_build_script_cfg_and_cargo_lint_levels() {
    if let Some(root) = std::env::var_os("XTASK_DIAGNOSTICS_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    for package in ["dynamic", "warning"] {
        fs::create_dir_all(root.join(package).join("src")).unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['dynamic','warning']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(
        root.join("dynamic/Cargo.toml"),
        "[package]\nname='dynamic-cfg'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("dynamic/build.rs"), CFG_SCRIPT).unwrap();
    fs::write(root.join("dynamic/src/lib.rs"), CFG_SOURCE).unwrap();
    fs::write(root.join("warning/Cargo.toml"), WARNING_MANIFEST).unwrap();
    fs::write(root.join("warning/src/lib.rs"), WARNING_SOURCE).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_diagnostics_preserve_build_script_cfg_and_cargo_lint_levels",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_DIAGNOSTICS_FIXTURE", &root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| temporary.path().join("cache")),
        )
        .env("CARGO_TARGET_DIR", temporary.path().join("cargo-target"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "native diagnostic parity:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("bool_comparison"),
        "ordinary Clippy warning must remain visible"
    );
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let run = |args: &[&str], success: bool, diagnostic: Option<&str>| {
        let cargo = Command::new("cargo")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(
            cargo.status.success(),
            success,
            "Cargo {args:?}: {}",
            String::from_utf8_lossy(&cargo.stderr)
        );
        if let Some(expected) = diagnostic {
            assert!(String::from_utf8_lossy(&cargo.stderr).contains(expected));
        }
        let native = engine
            .execute(&BuildRequest::from_cargo_args(args, root, None).unwrap())
            .unwrap();
        assert_eq!(native.success(), success, "native {args:?}");
    };
    run(&["check", "-p", "dynamic-cfg", "--jobs", "4"], true, None);
    run(
        &[
            "clippy",
            "-p",
            "dynamic-cfg",
            "--jobs",
            "4",
            "--",
            "--deny",
            "warnings",
        ],
        true,
        None,
    );
    run(
        &["test", "-p", "dynamic-cfg", "--doc", "--jobs", "4"],
        true,
        None,
    );
    for negative in [
        "\n#[cfg(unknown_name)] pub fn unknown(){}\n",
        "\n#[cfg(mode=\"unknown_value\")] pub fn unknown(){}\n",
    ] {
        fs::write(
            root.join("dynamic/src/lib.rs"),
            format!("{CFG_SOURCE}{negative}"),
        )
        .unwrap();
        run(
            &["check", "-p", "dynamic-cfg", "--jobs", "4"],
            false,
            Some("unexpected_cfgs"),
        );
        fs::write(root.join("dynamic/src/lib.rs"), CFG_SOURCE).unwrap();
    }
    run(&["check", "-p", "dynamic-cfg", "--jobs", "4"], true, None);
    run(
        &["clippy", "-p", "ordinary-warning", "--jobs", "4"],
        true,
        Some("bool_comparison"),
    );
    run(
        &[
            "clippy",
            "-p",
            "ordinary-warning",
            "--jobs",
            "4",
            "--",
            "--deny",
            "warnings",
        ],
        false,
        Some("bool_comparison"),
    );
    fs::write(
        root.join("warning/Cargo.toml"),
        format!("{WARNING_MANIFEST}\n[lints.clippy]\nbool_comparison='deny'\n"),
    )
    .unwrap();
    run(
        &["clippy", "-p", "ordinary-warning", "--jobs", "4"],
        false,
        Some("bool_comparison"),
    );
    fs::write(
        root.join("warning/Cargo.toml"),
        format!("{WARNING_MANIFEST}\n[lints.rust]\nunsafe_code='forbid'\n"),
    )
    .unwrap();
    fs::write(
        root.join("warning/src/lib.rs"),
        "pub unsafe fn forbidden(){}\n",
    )
    .unwrap();
    run(
        &["clippy", "-p", "ordinary-warning", "--jobs", "4"],
        false,
        Some("unsafe"),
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
