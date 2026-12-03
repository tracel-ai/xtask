//! Opt-in native integration coverage for inherited package metadata in Git dependencies.
use std::{fs, path::Path, process::Command};
use tracel_xtask_build::{BuildRequest, Engine, cache};

const KEYS: &[&str] = &[
    "CARGO_PKG_NAME",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_PKG_AUTHORS",
    "CARGO_PKG_DESCRIPTION",
    "CARGO_PKG_HOMEPAGE",
    "CARGO_PKG_REPOSITORY",
    "CARGO_PKG_LICENSE",
    "CARGO_PKG_LICENSE_FILE",
    "CARGO_PKG_README",
    "CARGO_PKG_RUST_VERSION",
];

fn run(mut command: Command) -> std::process::Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
fn git(directory: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new("git");
    command.current_dir(directory).args(args);
    run(command)
}

#[test]
#[ignore = "requires the native Bazel runtime and public rules/toolchain downloads"]
fn native_git_workspace_package_metadata_matches_cargo() {
    if let Ok(workspace) = std::env::var("XTASK_GIT_METADATA_FIXTURE") {
        let workspace = Path::new(&workspace);
        let engine = Engine::new(workspace, workspace).unwrap();
        struct Clean<'a>(&'a Engine);
        impl Drop for Clean<'_> {
            fn drop(&mut self) {
                let config = tracel_xtask_build::config::Config::load(
                    self.0.workspace(),
                    self.0.workspace(),
                )
                .unwrap();
                cache::purge_workspace(&config, self.0.workspace()).unwrap();
            }
        }
        let _clean = Clean(&engine);
        let request = BuildRequest::from_cargo_args(
            &["build", "-p", "consumer", "--locked", "--jobs", "4"],
            workspace,
            None,
        )
        .unwrap();
        let binary = engine
            .build_binary(&request, "consumer", "consumer")
            .unwrap();
        let native = run(Command::new(binary));
        assert_eq!(
            native.stdout,
            fs::read(workspace.join("expected.txt")).unwrap()
        );
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let dependency = root.join("git-dependency");
    let package = dependency.join("crates/inherited");
    fs::create_dir_all(package.join("src")).unwrap();
    fs::write(dependency.join("Cargo.toml"), "[workspace]\nmembers=['crates/inherited']\nresolver='3'\n[workspace.package]\nversion='2.3.4-beta.5+meta'\nedition='2024'\nauthors=['A','B']\ndescription='Inherited description'\nhomepage='https://example.com'\nrepository='https://example.com/repo'\nlicense='MIT'\nreadme='README.md'\nrust-version='1.85'\n").unwrap();
    fs::write(dependency.join("README.md"), "Workspace README\n").unwrap();
    fs::write(package.join("Cargo.toml"), "[package]\nname='inherited'\nversion.workspace=true\nedition.workspace=true\nauthors.workspace=true\ndescription.workspace=true\nhomepage.workspace=true\nrepository.workspace=true\nlicense.workspace=true\nreadme.workspace=true\nrust-version.workspace=true\n").unwrap();
    let compile_values = KEYS
        .iter()
        .map(|key| format!("env!({key:?})"))
        .collect::<Vec<_>>()
        .join(",");
    fs::write(package.join("src/lib.rs"), format!("pub fn metadata()->String {{ format!(\"{{}}\\n{{}}\\n\", [{compile_values}].join(\"|\"), env!(\"SCRIPT_METADATA\")) }}\n")).unwrap();
    let runtime_values = KEYS
        .iter()
        .map(|key| format!("std::env::var({key:?}).unwrap()"))
        .collect::<Vec<_>>()
        .join(",");
    fs::write(package.join("build.rs"), format!("fn main() {{ println!(\"cargo::rustc-env=SCRIPT_METADATA={{}}\", [{runtime_values}].join(\"|\")); }}\n")).unwrap();
    git(&dependency, &["init", "--quiet"]);
    git(&dependency, &["add", "."]);
    git(
        &dependency,
        &[
            "-c",
            "user.name=xtask fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "Inherited package metadata",
        ],
    );
    let revision = String::from_utf8(git(&dependency, &["rev-parse", "HEAD"]).stdout).unwrap();
    let workspace = root.join("consumer");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(workspace.join("Cargo.toml"), format!("[package]\nname='consumer'\nversion='0.1.0'\nedition='2024'\n[workspace]\nresolver='3'\n[dependencies]\ninherited={{git='file://{}',rev='{}'}}\n", dependency.display(), revision.trim())).unwrap();
    fs::write(
        workspace.join("src/main.rs"),
        "fn main(){print!(\"{}\", inherited::metadata());}\n",
    )
    .unwrap();
    let mut cargo = Command::new("cargo");
    cargo
        .current_dir(&workspace)
        .args(["run", "--quiet", "--jobs", "4"])
        .env("CARGO_TARGET_DIR", root.join("cargo-target"));
    let expected = run(cargo);
    assert!(String::from_utf8_lossy(&expected.stdout).contains("../../README.md"));
    fs::write(workspace.join("expected.txt"), expected.stdout).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--ignored",
            "--exact",
            "native_git_workspace_package_metadata_matches_cargo",
            "--nocapture",
        ])
        .env("XTASK_GIT_METADATA_FIXTURE", &workspace)
        .env(
            "XTASK_CACHE_HOME",
            std::env::var_os("XTASK_FIXTURE_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| root.join("native-cache")),
        );
    run(child);
}
