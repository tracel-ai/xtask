//! Native C ABI libraries remain usable from C, with Rust linkage for mixed outputs.
//! Set XTASK_KEEP_CDYLIB_FIXTURE_ON_FAILURE to retain a failing fixture for diagnosis.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config, runtime};

#[test]
#[ignore = "requires pinned native Bazel toolchains and a C compiler; run explicitly"]
fn native_cdylibs_preserve_c_abi_rust_consumers_and_cached_outputs() {
    if let Some(root) = std::env::var_os("XTASK_CDYLIB_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    for member in ["cdylib-only", "mixed-sdk", "app", "abi-app", "helper"] {
        fs::create_dir_all(root.join(member).join("src")).unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['cdylib-only','mixed-sdk','app','abi-app','helper']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    for (name, types, delta) in [
        ("cdylib-only", "['cdylib']", 2),
        ("mixed-sdk", "['rlib','cdylib']", 3),
    ] {
        let links = if name == "cdylib-only" {
            "links='cdylib_fixture'\n"
        } else {
            "links='mixed_fixture'\n"
        };
        fs::write(
            root.join(name).join("Cargo.toml"),
            format!(
                "[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{links}[lib]\ncrate-type={types}\n[dependencies]\nhelper={{path='../helper'}}\n"
            ),
        )
        .unwrap();
        fs::write(
            root.join(name).join("src/lib.rs"),
            format!(
                "#[no_mangle]pub extern \"C\" fn cdylib_answer()->u32{{helper::base()+{delta}}}\n#[test]fn exported_answer(){{assert_eq!(cdylib_answer(),{});}}\n",
                40 + delta
            ),
        )
        .unwrap();
        fs::write(
            root.join(name).join("build.rs"),
            r#"fn main() {
    println!("cargo::rustc-cfg=cdylib_fixture");
    println!("cargo::metadata=TOKEN=present");
    if cfg!(target_os = "macos") {
        println!("cargo::rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libxtask_cdylib_fixture.dylib");
        println!("cargo:rustc-cdylib-link-arg=-Wl,-current_version,7.0.0");
    } else {
        println!("cargo::rustc-link-arg-cdylib=-Wl,-soname,libxtask_cdylib_fixture.so");
        println!("cargo:rustc-cdylib-link-arg=-Wl,--no-undefined");
    }
}
"#,
        )
        .unwrap();
    }
    // Cargo does not inject a Rust dependency on a cdylib-only package's library.
    fs::write(
        root.join("cdylib-only/src/main.rs"),
        "fn main(){println!(\"17\");}\n",
    )
    .unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='cdylib-app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmixed-sdk={path='../mixed-sdk'}\n").unwrap();
    fs::write(
        root.join("app/src/main.rs"),
        "fn main(){println!(\"{}\",mixed_sdk::cdylib_answer());}\n",
    )
    .unwrap();
    fs::write(
        root.join("app/build.rs"),
        "fn main(){assert_eq!(std::env::var(\"DEP_MIXED_FIXTURE_TOKEN\").unwrap(),\"present\");}\n",
    )
    .unwrap();
    fs::write(root.join("abi-app/Cargo.toml"), "[package]\nname='cdylib-abi-app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ncdylib-only={path='../cdylib-only'}\n").unwrap();
    fs::write(
        root.join("abi-app/src/main.rs"),
        "fn main(){println!(\"19\");}\n",
    )
    .unwrap();
    // Cargo propagates links metadata from a Rust-linkable dependency, but not
    // from a pure cdylib; the two consumer build scripts test that distinction.
    fs::write(
        root.join("abi-app/build.rs"),
        "fn main(){assert!(std::env::var_os(\"DEP_CDYLIB_FIXTURE_TOKEN\").is_none());}\n",
    )
    .unwrap();
    fs::write(
        root.join("helper/Cargo.toml"),
        "[package]\nname='helper'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("helper/src/lib.rs"), "pub fn base()->u32{40}\n").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_cdylibs_preserve_c_abi_rust_consumers_and_cached_outputs",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_CDYLIB_FIXTURE", &root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| temporary.path().join("cache")),
        )
        .env("CARGO_TARGET_DIR", temporary.path().join("cargo-target"))
        .output()
        .unwrap();
    if !output.status.success()
        && std::env::var_os("XTASK_KEEP_CDYLIB_FIXTURE_ON_FAILURE").is_some()
    {
        eprintln!(
            "Retained failed cdylib fixture: {}",
            temporary.keep().display()
        );
    }
    assert_success(output, "native cdylib fixture");
}

fn exercise(root: &Path) {
    let checker = compile_c_checker(root);
    let cargo_target = PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
    cargo(root, &["build", "--workspace", "--lib", "--jobs", "4"]);
    for (package, answer) in [("cdylib_only", "42"), ("mixed_sdk", "43")] {
        let path = cargo_target
            .join("debug")
            .join(format!("lib{package}.{}", library_extension()));
        assert_c_abi(&checker, &path, answer);
    }
    cargo(root, &["test", "--workspace", "--lib", "--jobs", "4"]);
    let cargo_app = cargo(root, &["run", "--quiet", "-p", "cdylib-app", "--jobs", "4"]);
    assert_eq!(cargo_app.stdout, b"43\n");
    let cargo_bin = cargo(
        root,
        &["run", "--quiet", "-p", "cdylib-only", "--jobs", "4"],
    );
    assert_eq!(cargo_bin.stdout, b"17\n");
    let cargo_abi = cargo(
        root,
        &["run", "--quiet", "-p", "cdylib-abi-app", "--jobs", "4"],
    );
    assert_eq!(cargo_abi.stdout, b"19\n");

    let engine = Engine::new(root, root).unwrap();
    let _cleanup = Purge(&engine);
    let build = request(root, &["build", "--workspace", "--lib", "--jobs", "4"]);
    assert!(engine.execute(&build).unwrap().success());
    for (package, answer, rust_output) in [("cdylib-only", "42", false), ("mixed-sdk", "43", true)]
    {
        let outputs = package_outputs(&engine, package);
        let shared: Vec<_> = outputs
            .iter()
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext == library_extension())
            })
            .collect();
        assert_eq!(shared.len(), 1, "shared outputs for {package}: {outputs:?}");
        assert_c_abi(&checker, shared[0], answer);
        assert_eq!(
            outputs
                .iter()
                .any(|path| path.extension().is_some_and(|ext| ext == "rlib")),
            rust_output,
            "Rust outputs for {package}: {outputs:?}"
        );
    }
    assert!(engine.execute(&build).unwrap().success());
    assert_eq!(metrics(&engine)["action_count"], 0, "warm library build");
    let clean = request(root, &["clean"]);
    assert!(engine.execute(&clean).unwrap().success());
    assert!(engine.execute(&build).unwrap().success());
    assert!(
        metrics(&engine)["disk_cache_hits"].as_u64().unwrap() > 0,
        "cdylib compilation must restore from disk cache after clean"
    );
    for (package, answer) in [
        ("cdylib-app", &cargo_app.stdout),
        ("cdylib-only", &cargo_bin.stdout),
        ("cdylib-abi-app", &cargo_abi.stdout),
    ] {
        if package == "cdylib-abi-app" {
            assert!(engine.execute(&clean).unwrap().success());
        }
        let build = request(root, &["build", "-p", package, "--jobs", "4"]);
        let binary = engine.build_binary(&build, package, package).unwrap();
        let output = Command::new(binary).output().unwrap();
        assert!(output.status.success());
        assert_eq!(&output.stdout, answer);
        if package == "cdylib-abi-app" {
            assert_artifact_input(&engine, package, false);
            // Cached consumers need not download their intermediate inputs. Request
            // the library itself before checking its C ABI on the filesystem.
            let materialize = request(
                root,
                &["build", "-p", "cdylib-only", "--lib", "--jobs", "4"],
            );
            assert!(engine.execute(&materialize).unwrap().success());
            let outputs = package_outputs(&engine, "cdylib-only");
            let shared = outputs
                .iter()
                .find(|path| {
                    path.extension()
                        .is_some_and(|ext| ext == library_extension())
                })
                .unwrap_or_else(|| panic!("pure cdylib dependency must be compiled without Rust linkage; existing outputs: {outputs:?}"));
            assert_c_abi(&checker, shared, "42");
        }
    }
    let tests = request(root, &["test", "--workspace", "--lib", "--jobs", "4"]);
    assert!(engine.execute(&tests).unwrap().success());
    assert!(engine.execute(&tests).unwrap().success());
    assert_eq!(metrics(&engine)["action_count"], 0, "warm unit harnesses");
    assert_link_arg_scope(&engine);
    let check = request(root, &["check", "--workspace", "--lib", "--jobs", "4"]);
    assert!(engine.execute(&check).unwrap().success());
    let clippy = request(
        root,
        &[
            "clippy",
            "--workspace",
            "--lib",
            "--no-deps",
            "--jobs",
            "4",
            "--",
            "-D",
            "warnings",
        ],
    );
    assert!(engine.execute(&clippy).unwrap().success());
    for (operation, package) in [
        ("check", "cdylib-abi-app"),
        ("check", "cdylib-only"),
        ("clippy", "cdylib-abi-app"),
        ("clippy", "cdylib-only"),
    ] {
        assert!(engine.execute(&clean).unwrap().success());
        let analysis_request = request(
            root,
            &[operation, "-p", package, "--bin", package, "--jobs", "4"],
        );
        assert!(engine.execute(&analysis_request).unwrap().success());
        assert_artifact_input(&engine, package, true);
        let outputs = package_outputs(&engine, "cdylib-only");
        assert!(
            !outputs.iter().any(|path| path
                .extension()
                .is_some_and(|ext| ext == library_extension())),
            "{operation} for {package} must not link its cdylib artifact dependency: {outputs:?}"
        );
    }
    let docs = request(root, &["test", "-p", "cdylib-only", "--doc", "--jobs", "4"]);
    assert!(engine.execute(&docs).unwrap().success());
    eprintln!(
        "Cargo and Bazel C ABI exports agree (42/43); Rust consumers and links metadata agree; warm builds and test harnesses execute zero actions; clean restores cached outputs; check and Clippy use metadata without linking"
    );
}

fn request(root: &Path, arguments: &[&str]) -> BuildRequest {
    BuildRequest::from_cargo_args(arguments, root, None).unwrap()
}

fn cargo(root: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("cargo")
        .args(arguments)
        .current_dir(root)
        .output()
        .unwrap();
    assert_success(output, &format!("Cargo {arguments:?}"))
}

fn assert_success(output: Output, context: &str) -> Output {
    assert!(
        output.status.success(),
        "{context}:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn library_extension() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    }
}

fn compile_c_checker(root: &Path) -> PathBuf {
    let source = root.join("check-cdylib.c");
    let binary = root.join("check-cdylib");
    fs::write(
        &source,
        r#"#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
int main(int argc, char **argv) {
    if (argc != 2) return 2;
    void *library = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!library) { fprintf(stderr, "%s\n", dlerror()); return 3; }
    uint32_t (*answer)(void) = (uint32_t (*)(void))dlsym(library, "cdylib_answer");
    if (!answer) { fprintf(stderr, "%s\n", dlerror()); dlclose(library); return 4; }
    printf("%u\n", answer());
    return dlclose(library) ? 5 : 0;
}
"#,
    )
    .unwrap();
    let mut command = Command::new(std::env::var_os("CC").unwrap_or_else(|| "cc".into()));
    command.arg(&source).arg("-o").arg(&binary);
    if cfg!(target_os = "linux") {
        command.arg("-ldl");
    }
    assert_success(command.output().unwrap(), "compile C dlopen checker");
    binary
}

fn assert_c_abi(checker: &Path, library: &Path, answer: &str) {
    assert!(
        library.is_file(),
        "missing shared library: {}",
        library.display()
    );
    let output = assert_success(
        Command::new(checker).arg(library).output().unwrap(),
        &format!("C dlopen {}", library.display()),
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), answer);
}

fn metrics(engine: &Engine) -> serde_json::Value {
    serde_json::from_slice(
        &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
    )
    .unwrap()
}

fn package_outputs(engine: &Engine, package: &str) -> Vec<PathBuf> {
    let config = Config::load(engine.workspace(), engine.workspace()).unwrap();
    let bazel = runtime::ensure_bazel(&config, engine.paths()).unwrap();
    let output = Command::new(bazel)
        .args(runtime::startup_args(engine.paths(), &engine.paths().output_user_root).unwrap())
        .args([
            "cquery",
            &format!("//packages/{package}-0.1.0:all"),
            "--output=files",
            "--platforms=//:target_platform",
            "--compilation_mode=fastbuild",
            "--nostamp",
            "--incompatible_strict_action_env=true",
            "--repo_env=CARGO_BAZEL_REPIN=1",
        ])
        .args(last_compiler_settings(engine))
        .env("CARGO_BAZEL_REPIN", "1")
        .current_dir(engine.paths().workspace_root.join("workspace"))
        .output()
        .unwrap();
    let output = assert_success(output, "query native library outputs");
    let paths: Vec<_> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            engine
                .paths()
                .output_user_root
                .join("execroot/_main")
                .join(line)
        })
        .collect();
    eprintln!("Native output query for {package}: {paths:?}");
    paths.into_iter().filter(|path| path.is_file()).collect()
}

fn assert_artifact_input(engine: &Engine, package: &str, metadata_only: bool) {
    let config = Config::load(engine.workspace(), engine.workspace()).unwrap();
    let bazel = runtime::ensure_bazel(&config, engine.paths()).unwrap();
    let query = format!(
        "mnemonic(\"Rustc\", //packages/{package}-0.1.0:bin_{})",
        package.replace('-', "_")
    );
    let output = Command::new(bazel)
        .args(runtime::startup_args(engine.paths(), &engine.paths().output_user_root).unwrap())
        .args([
            "aquery",
            &query,
            "--output=text",
            "--include_artifacts",
            "--platforms=//:target_platform",
            "--compilation_mode=fastbuild",
            "--nostamp",
            "--incompatible_strict_action_env=true",
            "--repo_env=CARGO_BAZEL_REPIN=1",
        ])
        .args(last_compiler_settings(engine))
        .env("CARGO_BAZEL_REPIN", "1")
        .current_dir(engine.paths().workspace_root.join("workspace"))
        .output()
        .unwrap();
    let output = assert_success(output, "query cdylib artifact input");
    let actions = String::from_utf8(output.stdout).unwrap();
    let inputs: Vec<_> = actions
        .lines()
        .filter(|line| line.trim_start().starts_with("Inputs: ["))
        .collect();
    assert!(!inputs.is_empty(), "missing compiler inputs: {actions}");
    let expected = if metadata_only {
        "lib_target.cdylib.rmeta".to_owned()
    } else {
        format!("libcdylib_only.{}", library_extension())
    };
    for input in inputs {
        assert!(
            input.contains(&expected),
            "missing cdylib artifact {expected}: {input}"
        );
        if metadata_only {
            assert!(
                !input.contains(&format!("libcdylib_only.{}", library_extension())),
                "check must use metadata instead of linking its cdylib input: {input}"
            );
        }
    }
}

fn assert_link_arg_scope(engine: &Engine) {
    let config = Config::load(engine.workspace(), engine.workspace()).unwrap();
    let bazel = runtime::ensure_bazel(&config, engine.paths()).unwrap();
    let output = Command::new(bazel)
        .args(runtime::startup_args(engine.paths(), &engine.paths().output_user_root).unwrap())
        .args([
            "aquery",
            "mnemonic(\"Rustc\", deps(//packages/cdylib-only-0.1.0:all + //packages/mixed-sdk-0.1.0:all))",
            "--output=jsonproto",
            "--include_param_files",
            "--platforms=//:target_platform",
            "--compilation_mode=fastbuild",
            "--nostamp",
            "--incompatible_strict_action_env=true",
            "--repo_env=CARGO_BAZEL_REPIN=1",
        ])
        .args(last_compiler_settings(engine))
        .env("CARGO_BAZEL_REPIN", "1")
        .current_dir(engine.paths().workspace_root.join("workspace"))
        .output()
        .unwrap();
    let output = assert_success(output, "query scoped cdylib linker arguments");
    let query: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut shared_actions = 0;
    let mut test_actions = 0;
    for action in query["actions"].as_array().unwrap() {
        let arguments: Vec<_> = action["arguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|argument| argument.as_str().unwrap())
            .collect();
        let is_test = arguments.contains(&"--test");
        let shared = arguments.contains(&"--crate-type=cdylib") && !is_test;
        let scoped = arguments.iter().any(|arg| arg.ends_with(".cdylibflags"));
        assert_eq!(scoped, shared, "scoped linker flags: {arguments:?}");
        shared_actions += usize::from(shared);
        test_actions += usize::from(is_test);
        for argument in arguments {
            if !argument.ends_with(".flags") && !argument.ends_with(".cdylibflags") {
                continue;
            }
            let path = engine
                .paths()
                .output_user_root
                .join("execroot/_main")
                .join(argument);
            if !path.is_file() {
                continue;
            }
            let flags = fs::read_to_string(path).unwrap();
            let expected = argument.ends_with(".cdylibflags");
            assert_eq!(
                flags.contains("libxtask_cdylib_fixture"),
                expected,
                "{flags}"
            );
            let legacy = if cfg!(target_os = "macos") {
                "-current_version,7.0.0"
            } else {
                "--no-undefined"
            };
            assert_eq!(flags.contains(legacy), expected, "{flags}");
        }
    }
    assert!(shared_actions >= 2, "must inspect both owning cdylibs");
    assert!(test_actions >= 2, "must inspect both unit test harnesses");
}

// Query the exact build configuration so output paths refer to files that were built.
fn last_compiler_settings(engine: &Engine) -> Vec<String> {
    let events = fs::read_to_string(
        engine
            .paths()
            .workspace_root
            .join("workspace/build-events.json"),
    )
    .unwrap();
    for line in events.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        if let Some(arguments) = event
            .pointer("/unstructuredCommandLine/args")
            .and_then(|v| v.as_array())
        {
            return arguments
                .iter()
                .filter_map(|argument| argument.as_str())
                .filter(|argument| argument.starts_with("--@rules_rust//rust/settings:"))
                .map(str::to_owned)
                .collect();
        }
    }
    panic!("missing native build command in build event log");
}

struct Purge<'a>(&'a Engine);
impl Drop for Purge<'_> {
    fn drop(&mut self) {
        if std::thread::panicking()
            && std::env::var_os("XTASK_KEEP_CDYLIB_FIXTURE_ON_FAILURE").is_some()
        {
            eprintln!(
                "Retained failed cdylib Bazel workspace: {}",
                self.0.paths().workspace_root.display()
            );
            return;
        }
        if let Ok(config) = Config::load(self.0.workspace(), self.0.workspace()) {
            let _ = cache::purge_workspace(&config, self.0.workspace());
        }
    }
}
