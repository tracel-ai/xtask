use crate::{
    BuildOperation, BuildRequest,
    config::{Config, PackageConfig},
    metadata::{self, Metadata, Node, Package, Target},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const RULES_RUST_VERSION: &str = "0.74.0";
const GENERATOR_VERSION: u32 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GeneratedGraph {
    pub directory: PathBuf,
    pub labels: Vec<String>,
    pub test_outputs: Vec<TestOutput>,
    pub binary_labels: BTreeMap<String, String>,
    pub rust_version: String,
    pub host: String,
    pub target: String,
    pub profile_flags: Vec<String>,
    pub compilation_mode: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TestOutput {
    pub label: String,
    pub package_directory: PathBuf,
    pub package_name: String,
}

#[derive(Clone, Debug)]
struct Toolchain {
    version: String,
    host: String,
    target: String,
    cfg: BTreeSet<String>,
    host_cfg: BTreeSet<String>,
}

pub(crate) fn generate(
    discovery: &Metadata,
    request: &BuildRequest,
    config: &Config,
    root: &Path,
    output_base: &Path,
    cache_exclusions: &[PathBuf],
) -> Result<GeneratedGraph> {
    let cache_exclusions: Vec<_> = cache_exclusions
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    validate_cargo_configuration(&discovery.workspace_root, request)?;
    let toolchain = toolchain(request)?;
    let selected = metadata::selected_packages(discovery, request)?;
    let (profiles, release_profile) = profile_flags(&discovery.workspace_root, request)?;
    let mut profile_env = BTreeMap::from([
        (
            "OPT_LEVEL".into(),
            profiles
                .iter()
                .find_map(|f| f.strip_prefix("-Copt-level="))
                .unwrap_or("0")
                .to_owned(),
        ),
        (
            "DEBUG".into(),
            profiles
                .iter()
                .find_map(|f| f.strip_prefix("-Cdebuginfo="))
                .is_some_and(|v| !matches!(v, "0" | "no" | "none"))
                .to_string(),
        ),
        (
            "PROFILE".into(),
            if release_profile { "release" } else { "debug" }.to_owned(),
        ),
    ]);
    profile_env.extend(
        request
            .env
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "RUSTFLAGS"
                        | "CARGO_ENCODED_RUSTFLAGS"
                        | "CARGO_TERM_COLOR"
                        | "RUSTUP_TOOLCHAIN"
                )
            })
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    for key in request.env.keys() {
        if key.to_ascii_lowercase().contains("secret")
            || key.to_ascii_lowercase().contains("token")
            || key.to_ascii_lowercase().contains("password")
            || key == "AUTHORIZATION"
        {
            bail!(
                "credential-like environment variable '{key}' cannot be declared as a compiler input"
            );
        }
    }
    let fingerprint = fingerprint(discovery, request, config, &toolchain, &profiles)?;
    let resolution_directory = root.join("requests").join(fingerprint);
    fs::create_dir_all(&resolution_directory)?;
    let directory = root.join("workspace");
    fs::create_dir_all(&directory)?;
    // Locking by the caller makes graph updates atomic to concurrent xtasks.
    // Resolution is reused while all source manifests/lockfiles stay identical.
    let resolved_path = resolution_directory.join("resolved.json");
    let resolved: Metadata = if resolved_path.exists() {
        serde_json::from_slice(&fs::read(&resolved_path)?)?
    } else {
        let resolved = metadata::resolve_selected(
            discovery,
            request,
            &resolution_directory.join("resolution"),
        )?;
        fs::write(&resolved_path, serde_json::to_vec(&resolved)?)?;
        resolved
    };
    let nodes: BTreeMap<_, _> = resolved
        .resolve
        .as_ref()
        .context("missing Cargo resolve graph")?
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let local: Vec<_> = resolved
        .packages
        .iter()
        .filter(|p| p.source.is_none())
        .collect();
    if local.is_empty() {
        bail!("no local Rust packages resolved");
    }
    let packages: BTreeMap<_, _> = resolved
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let selected_ids: BTreeSet<_> = selected.iter().map(|p| p.id.as_str()).collect();
    let dirs: BTreeMap<_, _> = local
        .iter()
        .map(|p| (p.id.as_str(), format!("packages/{}-{}", p.name, p.version)))
        .collect();
    let mut labels = vec![];
    let mut test_outputs = vec![];
    let mut binary_labels = BTreeMap::new();
    for package in &local {
        let package_dir = &dirs[package.id.as_str()];
        let dest = directory.join(package_dir);
        mirror_package(
            package.manifest_path.parent().unwrap(),
            &dest,
            &cache_exclusions,
        )?;
        let uses_manifest_directory = source_uses_manifest_directory(&dest);
        let node = nodes
            .get(package.id.as_str())
            .context("missing resolved package")?;
        let mut annotation = config
            .bazel
            .packages
            .get(&package.name)
            .cloned()
            .unwrap_or_default();
        annotation.rustc_env.extend(
            request
                .env
                .iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "RUSTFLAGS"
                            | "CARGO_ENCODED_RUSTFLAGS"
                            | "CARGO_TERM_COLOR"
                            | "RUSTUP_TOOLCHAIN"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let configured_script_env = annotation.build_script_env.clone();
        annotation.build_script_env.extend(profile_env.clone());
        annotation.build_script_env.extend(configured_script_env);
        symlink_file(&package.manifest_path, &dest.join("Cargo.toml"))?;
        let selected = selected_ids.contains(package.id.as_str());
        let mut build = String::from(
            "# Generated by tracel-xtask; Cargo remains authoritative.\nload(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_binary\", \"rust_proc_macro\", \"rust_test\", \"rust_clippy\")\nload(\"@rules_rust//cargo:defs.bzl\", \"cargo_build_script\")\npackage(default_visibility = [\"//visibility:public\"])\nexports_files([\"Cargo.toml\"])\n",
        );
        let library = package
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "lib" || k == "proc-macro"));
        let build_script = package
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "custom-build"));
        if let Some(target) = build_script {
            let deps = deps_for(package, node, &packages, &dirs, &toolchain, "build", false)?;
            build.push_str(&format!("cargo_build_script(\n    name = \"build_script\",\n    pkg_name = {},\n    crate_root = {},\n    srcs = glob([\"*.rs\", \"src/**/*.rs\"], allow_empty = True),\n    crate_features = {},\n    edition = {},\n    version = {},\n    deps = {},\n    proc_macro_deps = {},\n    aliases = {},\n    data = glob({}, allow_empty = True) + {},\n    compile_data = glob({}, allow_empty = True),\n    build_script_env = {},\n    rustc_env = {},\n    use_default_shell_env = False,\n{}\n)\n",s(&package.name),s(&relative_source(package,target)?),list(&node.features),s(&package.edition),s(&package.version),list(&deps.normal),list(&deps.proc_macros),dict(&deps.aliases),list(&default_data_globs()),list(&annotation.build_script_data),list(&default_data_globs()),dict(&annotation.build_script_env),dict(&package_env(package,&annotation,uses_manifest_directory)),package.links.as_ref().map(|links|format!("    links = {},",s(links))).unwrap_or_default()));
        }
        for target in &package.targets {
            let kind = target.kind.first().map(String::as_str).unwrap_or("");
            if kind == "custom-build" || kind == "bench" {
                continue;
            }
            if !target
                .required_features
                .iter()
                .all(|f| node.features.contains(f))
            {
                continue;
            }
            if target
                .crate_types
                .iter()
                .any(|t| !matches!(t.as_str(), "lib" | "rlib" | "proc-macro" | "bin"))
            {
                bail!(
                    "package '{}' has unsupported crate types {:?}; select XTASK_BUILD_BACKEND=cargo",
                    package.name,
                    target.crate_types
                );
            }
            let target_name = match kind {
                "lib" | "proc-macro" => "lib".into(),
                "bin" => format!("bin_{}", metadata::sanitize(&target.name)),
                "example" => format!("example_{}", metadata::sanitize(&target.name)),
                "test" => format!("test_{}", metadata::sanitize(&target.name)),
                unsupported => bail!(
                    "unsupported Rust target kind '{unsupported}' in {}",
                    package.name
                ),
            };
            let label = format!("//{package_dir}:{target_name}");
            if kind == "bin" {
                binary_labels.insert(format!("{}/{}", package.name, target.name), label.clone());
            }
            let integration = kind == "test";
            let include_dev = integration || kind == "example";
            let mut deps = deps_for(
                package,
                node,
                &packages,
                &dirs,
                &toolchain,
                "normal",
                include_dev,
            )?;
            deps.normal.extend(annotation.deps.clone());
            if build_script.is_some() {
                deps.normal.push(":build_script".into());
            }
            if !matches!(kind, "lib" | "proc-macro") {
                if let Some(lib) = library {
                    if lib.kind.iter().any(|k| k == "proc-macro") {
                        deps.proc_macros.push(":lib".into());
                    } else {
                        deps.normal.push(":lib".into());
                    }
                }
            }
            let mut env = package_env(package, &annotation, uses_manifest_directory);
            let mut compile_data = annotation.data.clone();
            if integration {
                for bin in package
                    .targets
                    .iter()
                    .filter(|t| t.kind.iter().any(|k| k == "bin"))
                {
                    let name = format!(":bin_{}", metadata::sanitize(&bin.name));
                    compile_data.push(name.clone());
                    env.insert(
                        format!("CARGO_BIN_EXE_{}", bin.name),
                        format!(
                            "{}/execroot/_main/$(BINDIR)/$(rootpath {name})",
                            output_base.display()
                        ),
                    );
                }
            }
            let rule = match kind {
                "lib" => "rust_library",
                "proc-macro" => "rust_proc_macro",
                "test" => "rust_test",
                _ => "rust_binary",
            };
            let rustc_flags: Vec<String> = vec![];
            build.push_str(&format!("{rule}(\n    name = {},\n    crate_name = {},\n    crate_root = {},\n    srcs = {},\n    edition = {},\n    version = {},\n    crate_features = {},\n    deps = {},\n    proc_macro_deps = {},\n    aliases = {},\n    rustc_env = {},\n    rustc_flags = {},\n    compile_data = glob({}, exclude = [\"**/*.rs\"], allow_empty = True) + {},\n    tags = {},\n)\n",s(&target_name),s(&metadata::sanitize(&target.name)),s(&relative_source(package,target)?),source_glob(package,target)?,s(&package.edition),s(&package.version),list(&node.features),list(&deps.normal),list(&deps.proc_macros),dict(&deps.aliases),dict(&env),list(&rustc_flags),list(&target_data_globs(package,target)?),list(&compile_data),if selected {"[]"}else{"[\"no-clippy\"]"}));
            if selected && select_target(request, target, false) {
                labels.push(label.clone());
            }
            if selected && integration && select_target(request, target, false) {
                test_outputs.push(TestOutput {
                    label,
                    package_directory: package.manifest_path.parent().unwrap().to_owned(),
                    package_name: package.name.clone(),
                });
            }
            if target.test
                && matches!(kind, "lib" | "proc-macro" | "bin" | "example")
                && selected
                && select_target(request, target, true)
            {
                let test_name = format!("unit_{target_name}");
                let deps = deps_for(package, node, &packages, &dirs, &toolchain, "dev", false)?;
                build.push_str(&format!("rust_test(\n    name = {},\n    crate = {},\n    deps = {},\n    proc_macro_deps = {},\n    aliases = {},\n    crate_features = {},\n    rustc_env = {},\n    compile_data = {},\n)\n",s(&test_name),s(&format!(":{target_name}")),list(&deps.normal),list(&deps.proc_macros),dict(&deps.aliases),list(&node.features),dict(&package_env(package,&annotation,uses_manifest_directory)),list(&annotation.data)));
                let label = format!("//{package_dir}:{test_name}");
                labels.push(label.clone());
                test_outputs.push(TestOutput {
                    label,
                    package_directory: package.manifest_path.parent().unwrap().to_owned(),
                    package_name: package.name.clone(),
                });
            }
        }
        if request.operation == BuildOperation::Clippy && selected {
            let roots: Vec<_> = labels
                .iter()
                .filter(|label| label.starts_with(&format!("//{package_dir}:")))
                .cloned()
                .collect();
            if !roots.is_empty() {
                build.push_str(&format!(
                    "rust_clippy(name = \"clippy\", deps = {}, testonly = True)\n",
                    list(&roots)
                ));
                labels.retain(|label| !label.starts_with(&format!("//{package_dir}:")));
                labels.push(format!("//{package_dir}:clippy"));
            }
        }
        metadata::write_if_changed(&dest.join("BUILD.bazel"), &build)?;
    }
    if labels.is_empty() && request.operation != BuildOperation::Test {
        bail!("the requested Cargo target selection produced no Bazel targets");
    }
    let external = resolved.packages.iter().any(|p| p.source.is_some());
    metadata::write_if_changed(
        &directory.join("Cargo.toml"),
        "[workspace]\nmembers=[]\nresolver=\"2\"\n",
    )?;
    if resolution_directory.join("resolution/Cargo.lock").exists() {
        seed_generated_lockfile(
            &resolution_directory.join("resolution/Cargo.lock"),
            &directory,
        )?;
    }
    let mut target_flags = profiles.clone();
    target_flags.extend(request.rustc_flags.clone());
    let mut exec_flags = profiles.clone();
    exec_flags.retain(|flag| {
        ![
            "-Copt-level=",
            "-Cdebuginfo=",
            "-Cpanic=",
            "-Ccodegen-units=",
        ]
        .iter()
        .any(|prefix| flag.starts_with(prefix))
    });
    exec_flags.extend([
        "-Copt-level=0".into(),
        "-Cdebuginfo=0".into(),
        "-Cpanic=unwind".into(),
        "-Ccodegen-units=256".into(),
    ]);
    if request.target.is_none() {
        exec_flags.extend(request.rustc_flags.clone());
    }
    let mut module = format!(
        "module(name = \"xtask_workspace\", version = \"0.0.0\")\nbazel_dep(name = \"rules_rust\", version = \"{RULES_RUST_VERSION}\")\nbazel_dep(name = \"platforms\", version = \"1.1.0\")\nrust = use_extension(\"@rules_rust//rust:extensions.bzl\", \"rust\")\nrust.toolchain(edition = \"2024\", versions = [{}], rustfmt_version = {}, extra_target_triples = {}, extra_rustc_flags = {}, extra_exec_rustc_flags = {}, opt_level = {{\"fastbuild\": \"0\", \"dbg\": \"0\", \"opt\": \"3\"}})\nuse_repo(rust, \"rust_toolchains\")\nregister_toolchains(\"@rust_toolchains//:all\")\n",
        s(&toolchain.version),
        s(&toolchain.version),
        list(&if toolchain.target != toolchain.host {
            vec![toolchain.target.clone()]
        } else {
            vec![]
        }),
        list(&target_flags),
        list(&exec_flags)
    );
    if external {
        external_manifest(
            &resolved,
            &directory.join("registry_support"),
            &metadata::workspace_resolver(&discovery.workspace_root)?,
        )?;
        module.push_str(&format!("crate = use_extension(\"@rules_rust//crate_universe:extensions.bzl\", \"crate\")\ncrate.from_cargo(name = \"crates\", cargo_lockfile = \"//:Cargo.lock\", manifests = {}, supported_platform_triples = {}, skip_cargo_lockfile_overwrite = False)\n",list(&["//registry_support:Cargo.toml".to_owned()]),list(&vec![toolchain.host.clone(),toolchain.target.clone()].into_iter().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>())));
        for package in resolved.packages.iter().filter(|p| p.source.is_some()) {
            module.push_str(&format!("crate.annotation(crate = {}, version = {}, build_script_env = {}, rustc_env = {})\n",s(&package.name),s(&package.version),dict(&profile_env),dict(&request.env.iter().filter(|(k,_)|!matches!(k.as_str(),"RUSTFLAGS"|"CARGO_ENCODED_RUSTFLAGS"|"CARGO_TERM_COLOR"|"RUSTUP_TOOLCHAIN")).map(|(k,v)|(k.clone(),v.clone())).collect())));
        }
        module.push_str("use_repo(crate, \"crates\")\n");
    }
    metadata::write_if_changed(&directory.join("MODULE.bazel"), &module)?;
    metadata::write_if_changed(
        &directory.join("BUILD.bazel"),
        &format!(
            "exports_files([\"Cargo.toml\", \"Cargo.lock\"])\nplatform(name = \"target_platform\", constraint_values = {})\n",
            list(&platform_constraints(&toolchain.target)?)
        ),
    )?;
    Ok(GeneratedGraph {
        directory,
        labels,
        test_outputs,
        binary_labels,
        rust_version: toolchain.version,
        host: toolchain.host,
        target: toolchain.target,
        profile_flags: profiles,
        compilation_mode: if release_profile { "opt" } else { "fastbuild" }.into(),
    })
}

fn seed_generated_lockfile(source: &Path, directory: &Path) -> Result<()> {
    let contents = fs::read(source)?;
    let origin = format!("{:x}", Sha256::digest(&contents));
    let marker = directory.join("cargo-lock-origin.sha256");
    // crate_universe replaces this managed lockfile with its external-only
    // graph. Preserve that lock on warm runs instead of repeatedly resetting
    // and re-pinning the same repository extension.
    if !directory.join("Cargo.lock").exists()
        || fs::read_to_string(&marker).ok().as_deref() != Some(&origin)
    {
        fs::write(directory.join("Cargo.lock"), contents)?;
        metadata::write_if_changed(&marker, &origin)?;
    }
    Ok(())
}

fn toolchain(request: &BuildRequest) -> Result<Toolchain> {
    let mut command = Command::new("rustc");
    if let Some(t) = &request.toolchain {
        command.arg(format!("+{t}"));
    }
    let output = command
        .arg("-vV")
        .current_dir(&request.cwd)
        .output()
        .context("discovering Rust compiler")?;
    if !output.status.success() {
        bail!(
            "Rust compiler discovery failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = String::from_utf8(output.stdout)?;
    let release = output
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .context("Rust release missing")?;
    let host = output
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .context("Rust host missing")?
        .to_owned();
    let version = if release.contains("nightly") {
        let active = if request.toolchain.is_none() {
            Command::new("rustup")
                .args(["show", "active-toolchain"])
                .current_dir(&request.cwd)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.split_whitespace().next().map(str::to_owned))
        } else {
            None
        };
        let spec = request
            .toolchain
            .as_deref()
            .or(active.as_deref())
            .unwrap_or("");
        let date=spec.strip_prefix("nightly-").filter(|d|d.len()>=10).context("Bazel requires a dated nightly toolchain, e.g. +nightly-2026-01-01; select XTASK_BUILD_BACKEND=cargo for undated nightly")?;
        format!("nightly/{}", &date[..10])
    } else if release.contains("beta") {
        bail!(
            "Bazel requires a pinned stable or dated nightly toolchain; select XTASK_BUILD_BACKEND=cargo for beta"
        );
    } else {
        release.to_owned()
    };
    let target = request.target.clone().unwrap_or_else(|| host.clone());
    platform_label(&target)?;
    if target != host {
        bail!(
            "cross-compilation to '{target}' requires XTASK_BUILD_BACKEND=cargo until target C/C++ linkers are managed explicitly"
        );
    }
    let read_cfg = |target: &str| -> Result<BTreeSet<String>> {
        let mut cmd = Command::new("rustc");
        if let Some(t) = &request.toolchain {
            cmd.arg(format!("+{t}"));
        }
        let output = cmd
            .args(["--print", "cfg", "--target", target])
            .current_dir(&request.cwd)
            .output()?;
        if !output.status.success() {
            bail!(
                "Rust target '{target}' is not supported: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8(output.stdout)?
            .lines()
            .map(|l| l.replace(' ', ""))
            .collect())
    };
    Ok(Toolchain {
        cfg: read_cfg(&target)?,
        host_cfg: read_cfg(&host)?,
        version,
        host,
        target,
    })
}
pub(crate) fn platform_label(target: &str) -> Result<String> {
    match target {
        "aarch64-apple-darwin"
        | "x86_64-apple-darwin"
        | "aarch64-unknown-linux-gnu"
        | "x86_64-unknown-linux-gnu" => Ok("//:target_platform".into()),
        _ => bail!(
            "Rust target '{target}' has no managed Bazel platform; select XTASK_BUILD_BACKEND=cargo"
        ),
    }
}

fn platform_constraints(target: &str) -> Result<Vec<String>> {
    platform_label(target)?;
    let cpu = if target.starts_with("aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    let os = if target.ends_with("apple-darwin") {
        "osx"
    } else {
        "linux"
    };
    Ok(vec![
        format!("@platforms//cpu:{cpu}"),
        format!("@platforms//os:{os}"),
    ])
}

fn fingerprint(
    metadata: &Metadata,
    request: &BuildRequest,
    config: &Config,
    toolchain: &Toolchain,
    profile: &[String],
) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(GENERATOR_VERSION.to_le_bytes());
    hash.update(RULES_RUST_VERSION);
    let mut identity = request.clone();
    identity.test_args.clear();
    identity
        .env
        .retain(|key, _| !matches!(key.as_str(), "CARGO_TERM_COLOR"));
    identity.jobs = None;
    identity.no_run = false;
    hash.update(serde_json::to_vec(&identity)?);
    hash.update(format!("{config:?}{toolchain:?}{profile:?}"));
    for package in &metadata.packages {
        hash.update(serde_json::to_vec(&package.targets)?);
    }
    let mut paths: BTreeSet<PathBuf> = metadata
        .packages
        .iter()
        .map(|p| p.manifest_path.clone())
        .collect();
    paths.insert(metadata.workspace_root.join("Cargo.toml"));
    paths.insert(metadata.workspace_root.join("Cargo.lock"));
    // Path dependencies outside workspace membership also affect resolution.
    let mut pending: Vec<_> = metadata
        .packages
        .iter()
        .flat_map(|p| p.dependencies.iter().filter_map(|d| d.path.clone()))
        .collect();
    while let Some(path) = pending.pop() {
        let manifest = path.join("Cargo.toml");
        if paths.insert(manifest.clone()) && manifest.exists() {
            let parsed: toml::Value = toml::from_str(&fs::read_to_string(&manifest)?)?;
            collect_manifest_paths(&parsed, &path, &mut pending);
        }
    }
    for path in paths {
        hash.update(path.as_os_str().as_encoded_bytes());
        if path.exists() {
            hash.update(fs::read(path)?);
        }
    }
    Ok(format!("{:x}", hash.finalize())[..24].to_owned())
}
fn collect_manifest_paths(value: &toml::Value, root: &Path, pending: &mut Vec<PathBuf>) {
    if let Some(table) = value.as_table() {
        for (key, value) in table {
            if key == "path" {
                if let Some(path) = value.as_str() {
                    let candidate = root.join(path);
                    if candidate.join("Cargo.toml").exists() {
                        pending.push(candidate);
                    }
                }
            } else {
                collect_manifest_paths(value, root, pending);
            }
        }
    }
}

fn mirror_package(source: &Path, dest: &Path, cache_exclusions: &[PathBuf]) -> Result<()> {
    let source = source.canonicalize()?;
    fs::create_dir_all(dest)?;
    let mut expected = BTreeSet::from(["Cargo.toml".to_owned(), "BUILD.bazel".to_owned()]);
    for entry in fs::read_dir(&source)? {
        let entry = entry?;
        if cache_exclusions.iter().any(|p| entry.path().starts_with(p)) {
            continue;
        }
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if matches!(
            text.as_ref(),
            ".git"
                | ".aws"
                | ".ssh"
                | ".azure"
                | "target"
                | ".cache"
                | ".codex"
                | ".agents"
                | "node_modules"
                | "Cargo.toml"
                | "BUILD"
                | "BUILD.bazel"
                | "MODULE.bazel"
                | "WORKSPACE"
                | "WORKSPACE.bazel"
        ) || text.starts_with(".env")
            || (text.to_ascii_lowercase().contains("secret")
                && !text.ends_with(".rs")
                && !entry.file_type()?.is_dir())
            || text.starts_with("bazel-")
        {
            continue;
        }
        expected.insert(text.into_owned());
        let output = dest.join(&name);
        // Directory symlinks would expose ignored nested secrets to broad globs.
        // Mirror directories recursively and symlink only individual safe files.
        if entry.file_type()?.is_dir() {
            mirror_data_directory(&entry.path(), &output, cache_exclusions)?;
        } else {
            symlink_file(&entry.path(), &output)?;
        }
    }
    for entry in fs::read_dir(dest)? {
        let entry = entry?;
        if !expected.contains(&entry.file_name().to_string_lossy().into_owned()) {
            remove_entry(&entry.path())?;
        }
    }
    Ok(())
}
fn mirror_data_directory(source: &Path, dest: &Path, cache_exclusions: &[PathBuf]) -> Result<()> {
    if fs::symlink_metadata(dest)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::remove_file(dest)?;
    }
    fs::create_dir_all(dest)?;
    let mut expected = BTreeSet::new();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if cache_exclusions.iter().any(|p| entry.path().starts_with(p)) {
            continue;
        }
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if matches!(
            text.as_ref(),
            ".git"
                | ".aws"
                | ".ssh"
                | ".azure"
                | "target"
                | ".cache"
                | "node_modules"
                | "BUILD"
                | "BUILD.bazel"
        ) || text.starts_with(".env")
            || (text.to_ascii_lowercase().contains("secret")
                && !text.ends_with(".rs")
                && !entry.file_type()?.is_dir())
        {
            continue;
        }
        expected.insert(name.clone());
        let path = dest.join(name);
        if entry.file_type()?.is_dir() {
            mirror_data_directory(&entry.path(), &path, cache_exclusions)?;
        } else {
            symlink_file(&entry.path(), &path)?;
        }
    }
    for entry in fs::read_dir(dest)? {
        let entry = entry?;
        if !expected.contains(&entry.file_name()) {
            remove_entry(&entry.path())?;
        }
    }
    Ok(())
}
fn symlink_file(source: &Path, dest: &Path) -> Result<()> {
    let source = source
        .canonicalize()
        .with_context(|| format!("source file {} is unavailable", source.display()))?;
    if source.is_dir() {
        bail!(
            "directory symlink '{}' is not supported as an undeclared Bazel input",
            source.display()
        );
    }
    if fs::read_link(dest).ok().as_ref() == Some(&source) {
        return Ok(());
    }
    if fs::symlink_metadata(dest).is_ok() {
        remove_entry(dest)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(source, dest)?;
    #[cfg(not(unix))]
    {
        fs::copy(source, dest)?;
    }
    Ok(())
}
fn remove_entry(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    if m.is_dir() && !m.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[derive(Default)]
struct Deps {
    normal: Vec<String>,
    proc_macros: Vec<String>,
    aliases: BTreeMap<String, String>,
}
fn deps_for(
    package: &Package,
    node: &Node,
    packages: &BTreeMap<&str, &Package>,
    dirs: &BTreeMap<&str, String>,
    toolchain: &Toolchain,
    kind: &str,
    include_dev: bool,
) -> Result<Deps> {
    let mut result = Deps::default();
    for edge in &node.deps {
        let matching = edge.dep_kinds.iter().any(|k| {
            let knd = k.kind.as_deref().unwrap_or("normal");
            (knd == kind || include_dev && knd == "dev")
                && k.target
                    .as_ref()
                    .map(|cfg| {
                        cfg_matches(
                            cfg,
                            if kind == "build" {
                                &toolchain.host_cfg
                            } else {
                                &toolchain.cfg
                            },
                            if kind == "build" {
                                &toolchain.host
                            } else {
                                &toolchain.target
                            },
                        )
                    })
                    .unwrap_or(true)
        });
        if !matching {
            continue;
        }
        let dep = packages
            .get(edge.pkg.as_str())
            .with_context(|| format!("missing dependency {} of {}", edge.pkg, package.name))?;
        let label = if let Some(path) = dirs.get(dep.id.as_str()) {
            format!("//{path}:lib")
        } else {
            format!("@crates//:{}-{}", dep.name, dep.version)
        };
        let proc_macro = dep
            .targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "proc-macro"));
        if proc_macro {
            result.proc_macros.push(label.clone());
        } else {
            result.normal.push(label.clone());
        }
        result.aliases.insert(label, edge.name.clone());
    }
    result.normal.sort();
    result.normal.dedup();
    result.proc_macros.sort();
    result.proc_macros.dedup();
    Ok(result)
}

fn external_manifest(resolved: &Metadata, directory: &Path, resolver: &str) -> Result<()> {
    fs::create_dir_all(directory.join("src"))?;
    metadata::write_if_changed(&directory.join("src/lib.rs"), "")?;
    let mut dependencies = toml::map::Map::new();
    for package in resolved.packages.iter().filter(|p| p.source.is_some()) {
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == package.id)
            .context("external dependency resolve node missing")?;
        if node.deps.iter().any(|e| {
            resolved
                .packages
                .iter()
                .any(|p| p.id == e.pkg && p.source.is_none())
        }) {
            bail!(
                "external package '{}' depends on a locally patched crate; select XTASK_BUILD_BACKEND=cargo",
                package.name
            );
        }
        let mut dependency = toml::map::Map::new();
        dependency.insert("package".into(), toml::Value::String(package.name.clone()));
        dependency.insert("default-features".into(), toml::Value::Boolean(false));
        dependency.insert(
            "features".into(),
            toml::Value::Array(
                node.features
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        metadata::set_source(
            &mut dependency,
            package.source.as_deref().unwrap(),
            &format!("={}", package.version),
        )?;
        dependencies.insert(
            format!(
                "{}_{}",
                metadata::sanitize(&package.name),
                metadata::sanitize(&package.version)
            ),
            toml::Value::Table(dependency),
        );
    }
    let mut manifest = toml::map::Map::new();
    manifest.insert(
        "package".into(),
        toml::Value::Table(toml::map::Map::from_iter([
            (
                "name".into(),
                toml::Value::String("xtask-external-dependencies".into()),
            ),
            ("version".into(), toml::Value::String("0.0.0".into())),
            ("edition".into(), toml::Value::String("2021".into())),
        ])),
    );
    manifest.insert(
        "workspace".into(),
        toml::Value::Table(toml::map::Map::from_iter([(
            "resolver".into(),
            toml::Value::String(resolver.into()),
        )])),
    );
    manifest.insert("dependencies".into(), toml::Value::Table(dependencies));
    metadata::write_if_changed(
        &directory.join("Cargo.toml"),
        &toml::to_string(&toml::Value::Table(manifest))?,
    )?;
    metadata::write_if_changed(
        &directory.join("BUILD.bazel"),
        "exports_files([\"Cargo.toml\",\"src/lib.rs\"])\n",
    )
}
fn relative_source(package: &Package, target: &Target) -> Result<String> {
    Ok(target
        .src_path
        .strip_prefix(package.manifest_path.parent().unwrap())
        .with_context(|| {
            format!(
                "target '{}' lies outside its package; select XTASK_BUILD_BACKEND=cargo",
                target.name
            )
        })?
        .to_string_lossy()
        .replace('\\', "/"))
}
fn source_glob(package: &Package, target: &Target) -> Result<String> {
    let source = relative_source(package, target)?;
    let parent = Path::new(&source).parent().unwrap();
    let path = parent.to_string_lossy();
    let pattern = if path.is_empty() {
        "*.rs".to_owned()
    } else {
        format!("{path}/**/*.rs")
    };
    let exclude = if target.kind.iter().any(|k| k == "lib" || k == "proc-macro") {
        vec!["src/main.rs".to_owned(), "src/bin/**".to_owned()]
    } else {
        vec![]
    };
    Ok(format!(
        "glob({}, exclude = {}, allow_empty = True)",
        list(&[pattern]),
        list(&exclude)
    ))
}
fn default_data_globs() -> Vec<String> {
    ["Cargo.toml", "src/**", "*.rs"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}
fn target_data_globs(package: &Package, target: &Target) -> Result<Vec<String>> {
    let source = relative_source(package, target)?;
    let parent = Path::new(&source).parent().unwrap().display().to_string();
    Ok(vec![
        "Cargo.toml".into(),
        if parent.is_empty() {
            "Cargo.toml".into()
        } else {
            format!("{parent}/**")
        },
    ])
}
fn source_uses_manifest_directory(root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if matches!(
            name.to_string_lossy().as_ref(),
            "target" | ".git" | ".cache" | "node_modules"
        ) {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            if source_uses_manifest_directory(&entry.path()) {
                return true;
            }
        } else if entry.path().extension().is_some_and(|e| e == "rs")
            && fs::read_to_string(entry.path())
                .map(|s| s.contains("CARGO_MANIFEST_DIR"))
                .unwrap_or(false)
        {
            return true;
        }
    }
    false
}
fn package_env(
    package: &Package,
    annotation: &PackageConfig,
    uses_manifest_directory: bool,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("CARGO_PKG_NAME".into(), package.name.clone()),
        ("CARGO_PKG_VERSION".into(), package.version.clone()),
        ("CARGO_PKG_AUTHORS".into(), package.authors.join(":")),
        (
            "CARGO_PKG_DESCRIPTION".into(),
            package.description.clone().unwrap_or_default(),
        ),
    ]);
    if uses_manifest_directory {
        env.insert(
            "CARGO_MANIFEST_DIR".into(),
            package
                .manifest_path
                .parent()
                .unwrap()
                .display()
                .to_string(),
        );
    }
    env.extend(annotation.rustc_env.clone());
    env
}
fn select_target(request: &BuildRequest, target: &Target, unit: bool) -> bool {
    let kind = target.kind.first().map(String::as_str).unwrap_or("");
    if unit && request.operation != BuildOperation::Test && !request.all_targets {
        return false;
    }
    if request.operation == BuildOperation::Test && !unit && kind != "test" {
        return false;
    }
    if request.all_targets {
        return true;
    }
    if !request.selects_targets() {
        return if request.operation == BuildOperation::Test {
            kind != "example"
        } else {
            matches!(kind, "lib" | "proc-macro" | "bin")
        };
    }
    match kind {
        "lib" | "proc-macro" => request.library || request.tests,
        "bin" => {
            request.binaries
                || request.tests
                || request
                    .binary_names
                    .iter()
                    .any(|p| metadata::pattern_matches(p, &target.name))
        }
        "example" => {
            request.examples
                || request
                    .example_names
                    .iter()
                    .any(|p| metadata::pattern_matches(p, &target.name))
        }
        "test" => {
            request.tests
                || request
                    .test_names
                    .iter()
                    .any(|p| metadata::pattern_matches(p, &target.name))
        }
        _ => false,
    }
}
fn s(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}
fn list(values: &[String]) -> String {
    serde_json::to_string(values).unwrap()
}
fn dict(values: &BTreeMap<String, String>) -> String {
    serde_json::to_string(values).unwrap()
}

fn profile_flags(root: &Path, request: &BuildRequest) -> Result<(Vec<String>, bool)> {
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    let profiles = manifest.get("profile").and_then(toml::Value::as_table);
    let profile_name = if request.operation == BuildOperation::Test && request.profile == "dev" {
        "test"
    } else {
        &request.profile
    };
    let mut chain = vec![];
    let mut current = profile_name;
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(current.to_owned()) {
            bail!("Cargo profile inheritance cycle");
        }
        let value = profiles
            .and_then(|p| p.get(current))
            .and_then(toml::Value::as_table);
        if let Some(value) = value {
            chain.push(value.clone());
        }
        if let Some(parent) = value
            .and_then(|v| v.get("inherits"))
            .and_then(toml::Value::as_str)
        {
            current = parent;
            continue;
        }
        if current == "test" {
            current = "dev";
            continue;
        }
        break;
    }
    if !matches!(current, "dev" | "release") {
        bail!(
            "custom profile '{}' must inherit dev or release",
            request.profile
        );
    }
    let release = current == "release";
    let mut values = BTreeMap::from([
        (
            "opt-level".into(),
            toml::Value::Integer(if release { 3 } else { 0 }),
        ),
        (
            "debug".into(),
            toml::Value::Integer(if release { 0 } else { 2 }),
        ),
        ("debug-assertions".into(), toml::Value::Boolean(!release)),
        ("overflow-checks".into(), toml::Value::Boolean(!release)),
        ("panic".into(), toml::Value::String("unwind".into())),
    ]);
    for profile in chain.into_iter().rev() {
        for (key, value) in profile {
            if matches!(key.as_str(), "inherits" | "incremental") {
                continue;
            }
            if matches!(key.as_str(), "package" | "build-override" | "lto") {
                if key == "lto" && value == toml::Value::Boolean(false) {
                    continue;
                }
                bail!(
                    "Cargo profile setting '{key}' needs XTASK_BUILD_BACKEND=cargo; it cannot be safely represented by this managed toolchain"
                );
            }
            values.insert(key, value);
        }
    }
    let mut flags = vec![];
    for (key, value) in values {
        let rendered = match &value {
            toml::Value::String(s) => s.clone(),
            toml::Value::Integer(i) => i.to_string(),
            toml::Value::Boolean(b) => if *b { "yes" } else { "no" }.into(),
            _ => bail!("invalid Cargo profile setting '{key}'"),
        };
        let option = match key.as_str() {
            "opt-level" => "opt-level",
            "debug" => "debuginfo",
            "debug-assertions" => "debug-assertions",
            "overflow-checks" => "overflow-checks",
            "panic" => {
                if request.operation == BuildOperation::Test {
                    flags.push("-Cpanic=unwind".into());
                    continue;
                }
                "panic"
            }
            "codegen-units" => "codegen-units",
            "rpath" => "rpath",
            "strip" => "strip",
            "split-debuginfo" => "split-debuginfo",
            other => bail!(
                "unsupported Cargo profile setting '{other}'; select XTASK_BUILD_BACKEND=cargo"
            ),
        };
        let rendered = if key == "debug" && matches!(rendered.as_str(), "yes" | "no") {
            if rendered == "yes" { "2" } else { "0" }.to_owned()
        } else {
            rendered
        };
        flags.push(format!("-C{option}={rendered}"));
    }
    Ok((flags, release))
}
fn validate_cargo_configuration(root: &Path, request: &BuildRequest) -> Result<()> {
    for (key, value) in
        std::env::vars().chain(request.env.iter().map(|(k, v)| (k.clone(), v.clone())))
    {
        if key.starts_with("CARGO_PROFILE_")
            || key.starts_with("CARGO_TARGET_")
                && (key.ends_with("_LINKER")
                    || key.ends_with("_RUNNER")
                    || key.ends_with("_RUSTFLAGS"))
            || matches!(
                key.as_str(),
                "CARGO_BUILD_TARGET"
                    | "CARGO_BUILD_RUSTFLAGS"
                    | "CARGO_BUILD_RUSTC_WRAPPER"
                    | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                    | "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
            ) && !value.is_empty()
            || key == "RUSTC" && value != "rustc" && !value.is_empty()
        {
            bail!(
                "Cargo compiler environment '{key}' requires XTASK_BUILD_BACKEND=cargo; declare native Bazel compiler inputs explicitly"
            );
        }
    }
    let mut configuration_directories: BTreeSet<PathBuf> = root
        .ancestors()
        .chain(request.cwd.ancestors())
        .map(|d| d.join(".cargo"))
        .collect();
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
    {
        configuration_directories.insert(cargo_home);
    }
    for directory in configuration_directories {
        for name in ["config", "config.toml"] {
            let path = directory.join(name);
            if !path.exists() {
                continue;
            }
            let config: toml::Value =
                toml::from_str(&fs::read_to_string(&path)?).map_err(|_| {
                    anyhow::anyhow!("invalid Cargo configuration in {}", path.display())
                })?;
            for key in ["target", "env", "source", "registries", "unstable"] {
                if config.get(key).is_some() {
                    bail!(
                        "Cargo configuration '{}' in {} requires XTASK_BUILD_BACKEND=cargo; native Bazel must declare these inputs explicitly",
                        key,
                        path.display()
                    );
                }
            }
            if let Some(build) = config.get("build").and_then(toml::Value::as_table) {
                if build.keys().any(|k| !matches!(k.as_str(), "target-dir")) {
                    bail!(
                        "Cargo build configuration in {} needs an explicit Bazel translation",
                        path.display()
                    );
                }
            }
        }
    }
    if let Some(target) = &request.target {
        if target.ends_with(".json") {
            bail!("custom Rust target JSON needs XTASK_BUILD_BACKEND=cargo");
        }
    }
    Ok(())
}

pub(crate) fn cfg_matches(expression: &str, cfg: &BTreeSet<String>, target: &str) -> bool {
    if !expression.starts_with("cfg(") {
        return expression == target;
    }
    eval_cfg(
        expression
            .strip_prefix("cfg(")
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(""),
        cfg,
    )
}
fn eval_cfg(expression: &str, cfg: &BTreeSet<String>) -> bool {
    let expression = expression.trim();
    if let Some(body) = expression
        .strip_prefix("not(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return !eval_cfg(body, cfg);
    }
    for (name, all) in [("all(", true), ("any(", false)] {
        if let Some(body) = expression
            .strip_prefix(name)
            .and_then(|s| s.strip_suffix(')'))
        {
            let mut nesting = 0;
            let mut start = 0;
            let mut items = vec![];
            for (i, c) in body.char_indices() {
                match c {
                    '(' => nesting += 1,
                    ')' => nesting -= 1,
                    ',' if nesting == 0 => {
                        items.push(&body[start..i]);
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            if !body[start..].trim().is_empty() {
                items.push(&body[start..]);
            }
            return if all {
                items.iter().all(|item| eval_cfg(item, cfg))
            } else {
                items.iter().any(|item| eval_cfg(item, cfg))
            };
        }
    }
    cfg.contains(&expression.replace(' ', ""))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_engine_artifact_and_binary_caches_are_not_mirrored() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("src/lib.rs"), "pub fn source(){}").unwrap();
        let engine_cache = source.join("storage/managed-bazel");
        let artifacts = source.join("storage/artifacts");
        let binaries = source.join("executables/bazel-v1");
        let legacy = source.join("executables/v1");
        let mirror = engine_cache.join("workspaces/project/workspace/packages/app");
        for path in [&engine_cache, &artifacts, &binaries, &legacy, &mirror] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(artifacts.join("cache-entry"), "cached output").unwrap();
        fs::write(binaries.join("xtask"), "cached binary").unwrap();
        fs::write(legacy.join("legacy.rs"), "CARGO_MANIFEST_DIR").unwrap();
        fs::write(artifacts.join("cache.rs"), "CARGO_MANIFEST_DIR").unwrap();
        // A stale mirrored cache from an older generator must also disappear.
        fs::create_dir_all(mirror.join("storage/artifacts")).unwrap();
        fs::write(mirror.join("storage/artifacts/stale"), "stale").unwrap();
        let exclusions = [&engine_cache, &artifacts, &binaries, &legacy]
            .iter()
            .map(|p| p.canonicalize().unwrap())
            .collect::<Vec<_>>();
        mirror_package(&source, &mirror, &exclusions).unwrap();
        assert!(mirror.join("src/lib.rs").exists());
        assert!(!mirror.join("storage/managed-bazel").exists());
        assert!(!mirror.join("storage/artifacts").exists());
        assert!(!mirror.join("executables/bazel-v1").exists());
        assert!(!mirror.join("executables/v1").exists());
        assert!(!source_uses_manifest_directory(&mirror));
        assert_eq!(
            fs::read_to_string(artifacts.join("cache-entry")).unwrap(),
            "cached output"
        );
        assert_eq!(
            fs::read_to_string(binaries.join("xtask")).unwrap(),
            "cached binary"
        );
    }
    #[test]
    fn warm_lockfile_preserves_crate_universe_projection_until_source_changes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.lock");
        let generated = temp.path().join("generated");
        fs::create_dir_all(&generated).unwrap();
        fs::write(&source, "source lock v1").unwrap();
        seed_generated_lockfile(&source, &generated).unwrap();
        fs::write(generated.join("Cargo.lock"), "crate_universe projection").unwrap();
        seed_generated_lockfile(&source, &generated).unwrap();
        assert_eq!(
            fs::read_to_string(generated.join("Cargo.lock")).unwrap(),
            "crate_universe projection"
        );
        fs::write(&source, "source lock v2").unwrap();
        seed_generated_lockfile(&source, &generated).unwrap();
        assert_eq!(
            fs::read_to_string(generated.join("Cargo.lock")).unwrap(),
            "source lock v2"
        );
    }
    #[test]
    fn cfg_expressions_select_platform_edges() {
        let cfg = BTreeSet::from(["unix".into(), "target_os=\"linux\"".into()]);
        assert!(cfg_matches(
            "cfg(all(unix, not(target_os = \"macos\")))",
            &cfg,
            "x86_64-unknown-linux-gnu"
        ));
        assert!(!cfg_matches(
            "cfg(windows)",
            &cfg,
            "x86_64-unknown-linux-gnu"
        ));
    }
    #[test]
    fn source_mirror_excludes_secrets_and_refreshes_files() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let mirror = tmp.path().join("mirror");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("src/lib.rs"), "one").unwrap();
        fs::write(source.join(".env.production.secrets"), "secret").unwrap();
        fs::write(source.join("src/token.secrets"), "secret").unwrap();
        fs::create_dir_all(source.join("src/secrets")).unwrap();
        fs::write(source.join("src/secrets/mod.rs"), "pub fn secret_name(){} ").unwrap();
        fs::write(source.join("src/aws_secrets.rs"), "pub fn helper(){}").unwrap();
        mirror_package(&source, &mirror, &[]).unwrap();
        assert!(!mirror.join(".env.production.secrets").exists());
        assert!(!mirror.join("src/token.secrets").exists());
        assert!(mirror.join("src/secrets/mod.rs").exists());
        assert!(mirror.join("src/aws_secrets.rs").exists());
        assert_eq!(
            fs::read_to_string(mirror.join("src/lib.rs")).unwrap(),
            "one"
        );
        fs::write(source.join("src/lib.rs"), "two").unwrap();
        assert_eq!(
            fs::read_to_string(mirror.join("src/lib.rs")).unwrap(),
            "two"
        );
        fs::remove_file(source.join("src/lib.rs")).unwrap();
        mirror_package(&source, &mirror, &[]).unwrap();
        assert!(!mirror.join("src/lib.rs").exists());
    }
}
