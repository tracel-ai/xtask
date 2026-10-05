//! Native check must type-check every selected target and reject invalid Rust.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine};

#[test]
#[ignore = "downloads pinned Bazel rules/toolchains; run explicitly"]
fn native_check_rejects_invalid_rust() {
    if let Some(root) = std::env::var_os("XTASK_CHECK_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers=['library','macros','binary']\nresolver='2'\n[profile.dev]\ndebug=0\n").unwrap();
    for (directory, package, source, configuration) in [
        ("library", "check-library", "pub fn answer()->u32{42}\n", ""),
        (
            "macros",
            "check-macros",
            "extern crate proc_macro; #[proc_macro] pub fn echo(input:proc_macro::TokenStream)->proc_macro::TokenStream{input}\n",
            "[lib]\nproc-macro=true\n",
        ),
        (
            "binary",
            "check-binary",
            "fn main(){println!(\"42\");}\n",
            "",
        ),
    ] {
        fs::create_dir_all(root.join(directory).join("src")).unwrap();
        fs::write(
            root.join(directory).join("Cargo.toml"),
            format!(
                "[package]\nname='{package}'\nversion='0.1.0'\nedition='2021'\n{configuration}"
            ),
        )
        .unwrap();
        fs::write(
            root.join(directory).join(if directory == "binary" {
                "src/main.rs"
            } else {
                "src/lib.rs"
            }),
            source,
        )
        .unwrap();
    }
    for mode in ["default", "disabled"] {
        if mode == "disabled" {
            fs::write(
                root.join("xtask.toml"),
                "[bazel]\npipelined_compilation=false\n",
            )
            .unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native_check_rejects_invalid_rust",
                "--ignored",
                "--nocapture",
            ])
            .env("XTASK_CHECK_FIXTURE", &root)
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
            "native check parity with pipelining {mode}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let request =
        BuildRequest::from_cargo_args(&["check", "--workspace", "--jobs", "4"], root, None)
            .unwrap();
    assert!(engine.execute(&request).unwrap().success());
    for (directory, package) in [
        ("library", "check-library"),
        ("macros", "check-macros"),
        ("binary", "check-binary"),
    ] {
        let path = root.join(directory).join(if directory == "binary" {
            "src/main.rs"
        } else {
            "src/lib.rs"
        });
        let original = fs::read(&path).unwrap();
        let _restore = Restore {
            path: &path,
            contents: original.clone(),
        };
        fs::write(
            &path,
            [
                original.as_slice(),
                b"\ncompile_error!(\"xtask-check-negative\");\n",
            ]
            .concat(),
        )
        .unwrap();
        let cargo = Command::new("cargo")
            .args(["check", "-p", package, "--jobs", "4"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            !cargo.status.success(),
            "Cargo must reject invalid {package}"
        );
        assert!(String::from_utf8_lossy(&cargo.stderr).contains("xtask-check-negative"));
        let native =
            BuildRequest::from_cargo_args(&["check", "-p", package, "--jobs", "4"], root, None)
                .unwrap();
        assert!(
            !engine.execute(&native).unwrap().success(),
            "Bazel check must compile and reject invalid {package}"
        );
    }
    assert!(
        engine.execute(&request).unwrap().success(),
        "restored source must check successfully"
    );
}

struct Restore<'a> {
    path: &'a Path,
    contents: Vec<u8>,
}
impl Drop for Restore<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.path, &self.contents);
    }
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
