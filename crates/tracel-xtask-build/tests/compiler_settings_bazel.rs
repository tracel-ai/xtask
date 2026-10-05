//! Profile/user settings stay ordered, keep host boundaries and reuse compiler repositories.
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tracel_xtask_build::{BuildRequest, Engine, cache, config::Config};

const VALUE: &str = "comma, space";

#[test]
#[ignore = "requires pinned Bazel rules/toolchains; run explicitly"]
fn native_compiler_settings_preserve_flags_profiles_and_toolchain_repository() {
    if let Some(root) = std::env::var_os("XTASK_SETTINGS_FIXTURE") {
        exercise(Path::new(&root));
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("consumer");
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::create_dir_all(root.join("macros/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['app','macros']\nresolver='2'\n[profile.dev]\ndebug=0\n[profile.release]\npanic='abort'\n",
    )
    .unwrap();
    fs::write(root.join("macros/Cargo.toml"), "[package]\nname='settings-macros'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n[lints.rust]\nunexpected_cfgs={level='deny',check-cfg=['cfg(xtask_user)']}\n").unwrap();
    fs::write(root.join("macros/src/lib.rs"), "extern crate proc_macro; #[proc_macro] pub fn host(_:proc_macro::TokenStream)->proc_macro::TokenStream{format!(\"pub const HOST_SEES_USER:bool={};\",cfg!(xtask_user)).parse().unwrap()}\n").unwrap();
    fs::write(root.join("app/Cargo.toml"), "[package]\nname='settings-app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nsettings-macros={path='../macros'}\n[lints.rust]\nunexpected_cfgs={level='deny',check-cfg=['cfg(xtask_user)','cfg(flavor,values(\"comma, space\",\"plain\"))']}\n").unwrap();
    fs::write(
        root.join("app/src/lib.rs"),
        r##"settings_macros::host!();
/// ```
/// assert!(cfg!(xtask_user));
/// assert!(cfg!(any(flavor = "comma, space", flavor = "plain")));
/// assert!(settings_app::target_sees_user());
/// assert!(cfg!(debug_assertions));
/// ```
pub fn target_sees_user()->bool{cfg!(xtask_user)}
pub fn marker()->bool{cfg!(flavor = "comma, space")}
"##,
    )
    .unwrap();
    fs::write(root.join("app/src/main.rs"), "fn main(){println!(\"{}:{}:{}:{}\",settings_app::target_sees_user(),settings_app::HOST_SEES_USER,settings_app::marker(),cfg!(debug_assertions));}\n").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_compiler_settings_preserve_flags_profiles_and_toolchain_repository",
            "--ignored",
            "--nocapture",
        ])
        .env("XTASK_SETTINGS_FIXTURE", &root)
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
        "native settings:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn exercise(root: &Path) {
    let engine = Engine::new(root, root).unwrap();
    let _shutdown = Shutdown(&engine);
    let rustc = Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()
        .unwrap();
    let version = String::from_utf8(rustc.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let flags = [
        "--cfg".to_owned(),
        "xtask_user".into(),
        "--cfg".into(),
        format!("flavor={VALUE:?}"),
        "-Copt-level=1".into(),
        r#"--remap-path-prefix=unused, quote" slash\path=unused, quote" slash\path"#.into(),
    ];
    let encoded = flags.join("\u{1f}");
    let mut original_repository = None;
    let mut original_module = None;
    for (release, explicit_target) in [(false, false), (true, false), (false, false), (false, true)]
    {
        let mut build = vec!["build", "-p", "settings-app", "--jobs", "4"];
        let mut cargo = vec!["run", "--quiet", "-p", "settings-app", "--jobs", "4"];
        if release {
            build.push("--release");
            cargo.push("--release");
        }
        if explicit_target {
            build.extend(["--target", host]);
            cargo.extend(["--target", host]);
        }
        let baseline = Command::new("cargo")
            .args(cargo)
            .current_dir(root)
            .env("CARGO_ENCODED_RUSTFLAGS", &encoded)
            .output()
            .unwrap();
        assert!(
            baseline.status.success(),
            "{}",
            String::from_utf8_lossy(&baseline.stderr)
        );
        let request = BuildRequest::from_cargo_args(
            &build,
            root,
            Some(HashMap::from([(
                "CARGO_ENCODED_RUSTFLAGS",
                encoded.as_str(),
            )])),
        )
        .unwrap();
        let binary = engine
            .build_binary(&request, "settings-app", "settings-app")
            .unwrap();
        let output = Command::new(binary).output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout, baseline.stdout,
            "release={release}, explicit_target={explicit_target}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("true:{}:true:false", !explicit_target)
        );
        let repositories = compiler_repositories(&engine.paths().output_user_root);
        assert!(
            !repositories.is_empty(),
            "must inspect real extracted compiler repositories"
        );
        if let Some(original) = &original_repository {
            assert_eq!(
                &repositories, original,
                "profile/flags must not reextract a distinct compiler repository"
            );
        } else {
            original_repository = Some(repositories);
        }
        let module =
            fs::read_to_string(engine.paths().workspace_root.join("workspace/MODULE.bazel"))
                .unwrap();
        if let Some(original) = &original_module {
            assert_eq!(
                &module, original,
                "profile/user flags must not change repository definitions"
            );
        } else {
            original_module = Some(module);
        }
    }
    let profile_only = flags
        .iter()
        .filter(|flag| !flag.starts_with("-Copt-level="))
        .cloned()
        .collect::<Vec<_>>()
        .join("\u{1f}");
    for release in [false, true, false] {
        let mut build = vec!["build", "-p", "settings-app", "--jobs", "4"];
        let mut cargo = vec!["run", "--quiet", "-p", "settings-app", "--jobs", "4"];
        if release {
            build.push("--release");
            cargo.push("--release");
        }
        let baseline = Command::new("cargo")
            .args(cargo)
            .current_dir(root)
            .env("CARGO_ENCODED_RUSTFLAGS", &profile_only)
            .output()
            .unwrap();
        assert!(
            baseline.status.success(),
            "{}",
            String::from_utf8_lossy(&baseline.stderr)
        );
        let request = BuildRequest::from_cargo_args(
            &build,
            root,
            Some(HashMap::from([(
                "CARGO_ENCODED_RUSTFLAGS",
                profile_only.as_str(),
            )])),
        )
        .unwrap();
        let binary = engine
            .build_binary(&request, "settings-app", "settings-app")
            .unwrap();
        let observed = Command::new(binary).output().unwrap();
        assert_eq!(observed.stdout, baseline.stdout);
        assert_eq!(
            String::from_utf8_lossy(&observed.stdout).trim(),
            format!("true:true:true:{}", !release)
        );
        assert_eq!(
            Some(compiler_repositories(&engine.paths().output_user_root)),
            original_repository,
            "profile/user flag switches must reuse compiler extraction"
        );
    }
    let flags_changed = encoded.replace("xtask_user", "other_user");
    let request = BuildRequest::from_cargo_args(
        &["build", "-p", "settings-app", "--jobs", "4"],
        root,
        Some(HashMap::from([(
            "CARGO_ENCODED_RUSTFLAGS",
            flags_changed.as_str(),
        )])),
    )
    .unwrap();
    let changed = engine
        .build_binary(&request, "settings-app", "settings-app")
        .unwrap();
    let cargo_changed = Command::new("cargo")
        .args(["run", "--quiet", "-p", "settings-app", "--jobs", "4"])
        .current_dir(root)
        .env("CARGO_ENCODED_RUSTFLAGS", &flags_changed)
        .output()
        .unwrap();
    assert!(cargo_changed.status.success());
    let changed_output = Command::new(changed).output().unwrap();
    assert_eq!(changed_output.stdout, cargo_changed.stdout);
    assert_eq!(
        changed_output.stdout, b"false:false:true:false\n",
        "changed cfg must produce different target/host output"
    );
    let request = BuildRequest::from_cargo_args(
        &["build", "-p", "settings-app", "--jobs", "4"],
        root,
        Some(HashMap::from([("CARGO_ENCODED_RUSTFLAGS", "")])),
    )
    .unwrap();
    let binary = engine
        .build_binary(&request, "settings-app", "settings-app")
        .unwrap();
    assert_eq!(
        Command::new(binary).output().unwrap().stdout,
        b"false:false:false:true\n",
        "removing cfg must change compiler output"
    );
    let ordinary_flags =
        r#"--cfg=xtask_user --cfg=flavor="plain" --remap-path-prefix=unused\quote=unused\quote"#;
    let baseline = Command::new("cargo")
        .args(["run", "--quiet", "-p", "settings-app", "--jobs", "4"])
        .current_dir(root)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("RUSTFLAGS", ordinary_flags)
        .output()
        .unwrap();
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let request = BuildRequest::from_cargo_args(
        &["build", "-p", "settings-app", "--jobs", "4"],
        root,
        Some(HashMap::from([("RUSTFLAGS", ordinary_flags)])),
    )
    .unwrap();
    let binary = engine
        .build_binary(&request, "settings-app", "settings-app")
        .unwrap();
    let output = Command::new(binary).output().unwrap();
    assert_eq!(output.stdout, baseline.stdout);
    assert_eq!(
        output.stdout, b"true:true:false:true\n",
        "ordinary cfg quotes/backslashes must survive Cargo parsing"
    );
    let doc_flags = ["--cfg", "xtask_user", "--cfg", "flavor=\"comma, space\""].join("\u{1f}");
    for release in [false, true] {
        for rustdoc_flags in ["", doc_flags.as_str()] {
            let mut args = vec!["test", "-p", "settings-app", "--doc", "--jobs", "4"];
            if release {
                args.push("--release");
            }
            let cargo_doc = Command::new("cargo")
                .args(&args)
                .current_dir(root)
                .env("CARGO_ENCODED_RUSTFLAGS", &encoded)
                .env("CARGO_ENCODED_RUSTDOCFLAGS", rustdoc_flags)
                .output()
                .unwrap();
            eprintln!(
                "Cargo doctest control: release={release}, separate_doc_flags={}, status={}\n{}\n{}",
                !rustdoc_flags.is_empty(),
                cargo_doc.status,
                String::from_utf8_lossy(&cargo_doc.stdout),
                String::from_utf8_lossy(&cargo_doc.stderr)
            );
            assert_eq!(cargo_doc.status.success(), !rustdoc_flags.is_empty());
            let request = BuildRequest::from_cargo_args(
                &args,
                root,
                Some(HashMap::from([
                    ("CARGO_ENCODED_RUSTFLAGS", encoded.as_str()),
                    ("CARGO_ENCODED_RUSTDOCFLAGS", rustdoc_flags),
                ])),
            )
            .unwrap();
            assert_eq!(
                engine.execute(&request).unwrap().success(),
                cargo_doc.status.success(),
                "native doctest flag forwarding must match Cargo: release={release}"
            );
        }
    }
    for release in [false, true] {
        let mut args = vec!["test", "-p", "settings-app", "--doc", "--jobs", "4"];
        if release {
            args.push("--release");
        }
        let ordinary_docs = r#"--cfg=xtask_user --cfg=flavor="plain""#;
        let baseline = Command::new("cargo")
            .args(&args)
            .current_dir(root)
            .env("CARGO_ENCODED_RUSTFLAGS", &encoded)
            .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
            .env("RUSTDOCFLAGS", ordinary_docs)
            .output()
            .unwrap();
        assert!(
            baseline.status.success(),
            "{}",
            String::from_utf8_lossy(&baseline.stderr)
        );
        let request = BuildRequest::from_cargo_args(
            &args,
            root,
            Some(HashMap::from([
                ("CARGO_ENCODED_RUSTFLAGS", encoded.as_str()),
                ("RUSTDOCFLAGS", ordinary_docs),
            ])),
        )
        .unwrap();
        assert!(
            engine.execute(&request).unwrap().success(),
            "ordinary RUSTDOCFLAGS quotes must match Cargo"
        );
    }
}
fn compiler_repositories(output_base: &Path) -> BTreeSet<PathBuf> {
    fs::read_dir(output_base.join("external"))
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with("__stable_tools"))
                .then(|| entry.path().canonicalize().unwrap())
        })
        .collect()
}
struct Shutdown<'a>(&'a Engine);
impl Drop for Shutdown<'_> {
    fn drop(&mut self) {
        if let Ok(config) = Config::load(self.0.workspace(), self.0.workspace()) {
            let _ = cache::purge_workspace(&config, self.0.workspace());
        }
    }
}
