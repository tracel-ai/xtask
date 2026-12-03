//! Opt-in native checks for Cargo resolver-v2 host/application feature isolation.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config};

#[test]
#[ignore = "requires the native Bazel runtime and public toolchain/rules downloads"]
fn native_build_scripts_and_proc_macros_keep_host_features_isolated() {
    if let Ok(workspace) = std::env::var("XTASK_UNIT_CONTEXT_FIXTURE") {
        let workspace = Path::new(&workspace);
        let engine = Engine::new(workspace, workspace).unwrap();
        struct Clean<'a>(&'a Engine);
        impl Drop for Clean<'_> {
            fn drop(&mut self) {
                let config = Config::load(self.0.workspace(), self.0.workspace()).unwrap();
                cache::purge_workspace(&config, self.0.workspace()).unwrap();
            }
        }
        let _clean = Clean(&engine);
        // A fresh fixture must be able to provision its native toolchain.
        let mut request =
            BuildRequest::from_cargo_args(&["build", "-p", "app", "--jobs", "4"], workspace, None)
                .unwrap();
        let binary = engine.build_binary(&request, "app", "app").unwrap();
        let output = Command::new(&binary).output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"host-isolated\n");
        // The graph must remain cached while preserving the two compilations.
        request.offline = true;
        engine.build_binary(&request, "app", "app").unwrap();
        let summary: serde_json::Value = serde_json::from_slice(
            &fs::read(engine.paths().workspace_root.join("last-build.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(summary["action_count"], 0);
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','flags','macros','bridge','left','right']\nresolver='2'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    for package in ["app", "flags", "macros", "bridge", "left", "right"] {
        fs::create_dir_all(root.join(package).join("src")).unwrap();
    }
    fs::write(root.join("flags/Cargo.toml"), "[package]\nname='flags'\nversion='0.1.0'\nedition='2024'\n[features]\napplication=[]\nhost=[]\n").unwrap();
    fs::write(root.join("flags/src/lib.rs"), "#[cfg(all(feature=\"application\",feature=\"host\"))] compile_error!(\"host/application features were merged\");\npub const APPLICATION:bool=cfg!(feature=\"application\");\npub const HOST:bool=cfg!(feature=\"host\");\n").unwrap();
    fs::write(root.join("macros/Cargo.toml"), "[package]\nname='macros'\nversion='0.1.0'\nedition='2024'\n[lib]\nproc-macro=true\n[dependencies]\nflags={path='../flags',features=['host']}\nbridge={path='../bridge'}\n").unwrap();
    fs::write(root.join("macros/src/lib.rs"), "extern crate proc_macro;\n#[proc_macro] pub fn host(_input:proc_macro::TokenStream)->proc_macro::TokenStream { assert!(flags::HOST && !flags::APPLICATION && bridge::HOST && !bridge::APPLICATION); \"pub const MACRO_OK:bool=true;\".parse().unwrap() }\n").unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nflags={path='../flags',features=['application']}\nmacros={path='../macros'}\nbridge={path='../bridge'}\nleft={path='../left'}\nright={path='../right'}\n[build-dependencies]\nflags={path='../flags',features=['host']}\nbridge={path='../bridge'}\n").unwrap();
    fs::write(root.join("app/build.rs"), "fn main(){assert!(flags::HOST && !flags::APPLICATION && bridge::HOST && !bridge::APPLICATION);println!(\"cargo::rustc-env=BUILD_OK=yes\");}\n").unwrap();
    fs::write(root.join("app/src/main.rs"), "macros::host!();\nfn main(){assert!(flags::APPLICATION && !flags::HOST && MACRO_OK && bridge::APPLICATION && !bridge::HOST && left::APPLICATION && right::APPLICATION);assert_eq!(env!(\"BUILD_OK\"),\"yes\");println!(\"host-isolated\");}\n").unwrap();
    // The bridge has identical empty feature sets in host and target contexts,
    // while its transitive flags differ. Both diamond references must retain it.
    fs::write(root.join("bridge/Cargo.toml"), "[package]\nname='bridge'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nflags={path='../flags'}\n").unwrap();
    fs::write(
        root.join("bridge/src/lib.rs"),
        "pub const APPLICATION:bool=flags::APPLICATION;\npub const HOST:bool=flags::HOST;\n",
    )
    .unwrap();
    for name in ["left", "right"] {
        fs::write(root.join(name).join("Cargo.toml"), format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nbridge={{path='../bridge'}}\n")).unwrap();
        fs::write(
            root.join(name).join("src/lib.rs"),
            "pub const APPLICATION:bool=bridge::APPLICATION;\n",
        )
        .unwrap();
    }
    let cargo = Command::new("cargo")
        .current_dir(root)
        .args(["run", "--offline", "--quiet", "--jobs", "4", "-p", "app"])
        .env("CARGO_TARGET_DIR", root.join("cargo-target"))
        .output()
        .unwrap();
    assert!(
        cargo.status.success(),
        "{}",
        String::from_utf8_lossy(&cargo.stderr)
    );
    assert_eq!(cargo.stdout, b"host-isolated\n");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "native_build_scripts_and_proc_macros_keep_host_features_isolated",
            "--nocapture",
        ])
        .env("XTASK_UNIT_CONTEXT_FIXTURE", root)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| root.join("native-cache")),
        )
        .status()
        .unwrap();
    assert!(status.success());
}
