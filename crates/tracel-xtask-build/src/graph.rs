use crate::{
    BuildOperation, BuildRequest,
    config::{Config, PackageConfig},
    metadata::{self, CompilationContext, Metadata, Package, Target, UnitNode},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const RULES_RUST_VERSION: &str = "0.74.0";
const GENERATOR_VERSION: u32 = 16;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GeneratedGraph {
    pub directory: PathBuf,
    pub labels: Vec<String>,
    pub test_outputs: Vec<TestOutput>,
    pub doc_outputs: Vec<TestOutput>,
    pub binary_labels: BTreeMap<String, String>,
    pub example_labels: BTreeMap<String, String>,
    pub rust_version: String,
    pub host: String,
    pub target: String,
    pub profile_flags: Vec<String>,
    pub target_flags: Vec<String>,
    pub exec_flags: Vec<String>,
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
    flag_cfg: Option<BTreeSet<String>>,
    flag_host_cfg: Option<BTreeSet<String>>,
}

pub(crate) fn generate(
    discovery: &Metadata,
    request: &BuildRequest,
    config: &Config,
    root: &Path,
    output_base: &Path,
    cache_exclusions: &[PathBuf],
    timings: &crate::engine::StageTimings,
) -> Result<GeneratedGraph> {
    let cache_exclusions: Vec<_> = cache_exclusions
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    let toolchain = {
        let _timer = timings.stage("toolchain", false);
        toolchain(request)?
    };
    validate_cargo_configuration(&discovery.workspace_root, request, &toolchain)?;
    validate_dependency_cfg_flags(&discovery.packages, &toolchain)?;
    let selected = metadata::selected_packages(discovery, request)?;
    let (profiles, release_profile, build_overrides) =
        profile_flags(&discovery.workspace_root, request)?;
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
                        | "RUSTDOCFLAGS"
                        | "CARGO_ENCODED_RUSTDOCFLAGS"
                        | "CARGO_TERM_COLOR"
                        | "RUSTUP_TOOLCHAIN"
                        | "XTASK_BUILD_BACKEND"
                        | "XTASK_BUILD_BACKEND_CLI"
                        | "XTASK_BACKEND_VERBOSE"
                        | "XTASK_BACKEND_MODE"
                        | "XTASK_BACKEND_EXPLAIN"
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
    let fingerprint = {
        let _timer = timings.stage("fingerprint", false);
        fingerprint(discovery, request, config, &toolchain, &profiles)?
    };
    let resolution_directory = root.join("requests").join(fingerprint);
    fs::create_dir_all(&resolution_directory)?;
    let directory = root.join("workspace");
    fs::create_dir_all(&directory)?;
    // Locking by the caller makes graph updates atomic to concurrent xtasks.
    // Resolution is reused while all source manifests/lockfiles stay identical.
    let resolved_path = resolution_directory.join("resolved.json");
    let _resolution_timer = timings.stage("resolution", false);
    let resolved: Metadata = if resolved_path.exists() {
        serde_json::from_slice(&fs::read(&resolved_path)?)?
    } else {
        let resolved = metadata::resolve_selected_for_target(
            discovery,
            request,
            &resolution_directory.join("resolution"),
            &toolchain.target,
        )?;
        fs::write(&resolved_path, serde_json::to_vec(&resolved)?)?;
        resolved
    };
    drop(_resolution_timer);
    validate_dependency_cfg_flags(&resolved.packages, &toolchain)?;
    let nodes: BTreeMap<_, _> = resolved
        .resolve
        .as_ref()
        .context("missing Cargo resolve graph")?
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    if !resolved.packages.iter().any(|p| p.source.is_none()) {
        bail!("no local Rust packages resolved");
    }
    let packages: BTreeMap<_, _> = resolved
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let selected_ids: BTreeSet<_> = selected.iter().map(|p| p.id.as_str()).collect();
    let dirs: BTreeMap<_, _> = resolved
        .packages
        .iter()
        .map(|p| (p.id.as_str(), package_directory(p)))
        .collect();
    let mut labels = vec![];
    let mut test_outputs = vec![];
    let mut doc_outputs = vec![];
    let mut binary_labels = BTreeMap::new();
    let mut example_labels = BTreeMap::new();
    let mut manifest_lints = crate::lints::ManifestLints::default();
    let mut mirrors = MirrorInventory::load(&root.join("mirror-inventory.json"), &cache_exclusions);
    for package in &resolved.packages {
        let package_dir = &dirs[package.id.as_str()];
        let dest = directory.join(package_dir);
        let uses_manifest_directory = {
            let _timer = timings.stage("mirror", false);
            mirror_package_cached(
                package.manifest_path.parent().unwrap(),
                &dest,
                &cache_exclusions,
                &mut mirrors,
            )?;
            symlink_file(&package.manifest_path, &dest.join("Cargo.toml"))?;
            source_uses_manifest_directory(&dest)
        };
        let _emit_timer = timings.stage("emit", false);
        let node = nodes
            .get(package.id.as_str())
            .context("missing resolved package")?;
        let selected = selected_ids.contains(package.id.as_str());
        if selected {
            validate_selected_target_harnesses(package, request, &node.features)?;
        }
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
                            | "RUSTDOCFLAGS"
                            | "CARGO_ENCODED_RUSTDOCFLAGS"
                            | "CARGO_TERM_COLOR"
                            | "RUSTUP_TOOLCHAIN"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let external = package.source.is_some();
        let mut lint_flags = if external {
            vec!["--cap-lints=allow".into()]
        } else {
            manifest_lints.flags(&package.manifest_path)?
        };
        lint_flags.extend(cargo_check_cfg_flags(package));
        let mut build = String::from(
            "# Generated by tracel-xtask; Cargo remains authoritative.\nload(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_shared_library\", \"rust_binary\", \"rust_proc_macro\", \"rust_test\", \"rust_clippy\", \"rust_doc_test\", \"rust_lint_config\")\nload(\"@rules_rust//cargo:defs.bzl\", \"cargo_build_script\")\npackage(default_visibility = [\"//visibility:public\"])\nexports_files([\"Cargo.toml\"])\n",
        );
        if request.operation == BuildOperation::Clippy {
            // Cargo leaves ordinary warnings enabled unless the caller or
            // manifest selects a stricter lint level.
            build.push_str("rust_lint_config(name = \"cargo_clippy_defaults\")\n");
        }
        let library = package
            .targets
            .iter()
            .find(|t| matches!(target_kind(t), "lib" | "proc-macro"));
        let build_script = package
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "custom-build"));
        let primary_context = if node.contexts.contains_key(&CompilationContext::Target) {
            CompilationContext::Target
        } else {
            CompilationContext::Host
        };
        for (&context, unit) in &node.contexts {
            let suffix = context.suffix();
            if let Some(target) = build_script {
                let deps = deps_for(
                    package,
                    (unit, context),
                    &packages,
                    &dirs,
                    &toolchain,
                    "build",
                    false,
                )?;
                let mut script_env = cargo_package_env(package);
                let link_deps = deps_for(
                    package,
                    (unit, context),
                    &packages,
                    &dirs,
                    &toolchain,
                    "normal",
                    false,
                )?
                .link_deps;
                script_env.extend(profile_env.clone());
                if context == CompilationContext::Host {
                    script_env.insert(
                        "OPT_LEVEL".into(),
                        build_overrides
                            .iter()
                            .find_map(|f| f.strip_prefix("-Copt-level="))
                            .unwrap_or("0")
                            .into(),
                    );
                    script_env.insert("DEBUG".into(), "false".into());
                }
                script_env.extend(annotation.build_script_env.clone());
                let user_flags = if context == CompilationContext::Host && request.target.is_some()
                {
                    &[][..]
                } else {
                    request.rustc_flags.as_slice()
                };
                // Cargo exposes the user's vector alone. Its target cfg query
                // excludes profile flags; debug assertions/features are injected
                // separately from the run-custom-build unit's profile/features.
                script_env.insert("_XTASK_CARGO_USER_FLAGS_HEX".into(), flags_hex(user_flags));
                script_env.insert("_XTASK_CARGO_CFG_FLAGS_HEX".into(), flags_hex(user_flags));
                script_env.insert(
                    "_XTASK_CARGO_FEATURES_HEX".into(),
                    flags_hex(&unit.features),
                );
                script_env.insert(
                    "_XTASK_CARGO_DEBUG_ASSERTIONS".into(),
                    profiles
                        .iter()
                        .any(|flag| flag == "-Cdebug-assertions=yes")
                        .to_string(),
                );
                let data = if external {
                    vec!["**".into()]
                } else {
                    default_data_globs()
                };
                build.push_str(&format!("cargo_build_script(\n    name = {},\n    pkg_name = {},\n    crate_root = {},\n    srcs = glob([\"**/*.rs\"], allow_empty = True),\n    crate_features = {},\n    edition = {},\n    version = {},\n    deps = {},\n    proc_macro_deps = {},\n    aliases = {},\n    link_deps = {},\n    data = glob({}, exclude = [\"BUILD.bazel\"], allow_empty = True) + {},\n    compile_data = glob({}, exclude = [\"BUILD.bazel\"], allow_empty = True) + {},\n    build_script_env = {},\n    rustc_env = {},\n    rustc_flags = {},\n    use_default_shell_env = False,\n{}\n)\n",
                    s(&format!("build_script_{suffix}")), s(&package.name), s(&relative_source(package, target)?),
                    list(&unit.features), s(&package.edition), s(&package.version), list(&deps.normal), list(&deps.proc_macros), dict(&deps.aliases), list(&link_deps),
                    list(&data), list(&annotation.build_script_data), list(&data), list(&artifact_inputs(&deps.artifacts, request)), dict(&script_env),
                    dict(&package_env(package, &annotation, uses_manifest_directory)), list(&lint_flags),
                    package.links.as_ref().map(|links| format!("    links = {},", s(links))).unwrap_or_default()));
            }
            for target in &package.targets {
                let kind = target_kind(target);
                if kind == "custom-build" || kind == "bench" {
                    continue;
                }
                let is_library = matches!(kind, "lib" | "proc-macro");
                if !is_library && (external || context != primary_context) {
                    continue;
                }
                if !target
                    .required_features
                    .iter()
                    .all(|f| unit.features.contains(f))
                {
                    continue;
                }
                validate_crate_types(target, selected, request, &package.name)?;
                let target_name = match kind {
                    "lib" | "proc-macro" => format!("lib_{suffix}"),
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
                    binary_labels
                        .insert(format!("{}/{}", package.name, target.name), label.clone());
                }
                if kind == "example" {
                    example_labels
                        .insert(format!("{}/{}", package.name, target.name), label.clone());
                }
                let integration = kind == "test";
                let mut deps = deps_for(
                    package,
                    (unit, context),
                    &packages,
                    &dirs,
                    &toolchain,
                    "normal",
                    integration || kind == "example",
                )?;
                deps.normal.extend(annotation.deps.clone());
                if build_script.is_some() {
                    deps.normal.push(format!(":build_script_{suffix}"));
                }
                if !is_library {
                    if let Some(lib) = library.filter(|lib| rust_linkable_library(lib)) {
                        let own_context = if lib.kind.iter().any(|k| k == "proc-macro") {
                            CompilationContext::Host
                        } else {
                            context
                        };
                        if own_context == CompilationContext::Host
                            && lib.kind.iter().any(|k| k == "proc-macro")
                        {
                            deps.proc_macros
                                .push(format!(":lib_{}", own_context.suffix()));
                        } else {
                            deps.normal.push(format!(":lib_{}", own_context.suffix()));
                        }
                    }
                }
                let mut env = package_env(package, &annotation, uses_manifest_directory);
                let mut compile_data = annotation.data.clone();
                compile_data.extend(artifact_inputs(&deps.artifacts, request));
                if !is_library && library.is_some_and(|lib| !rust_linkable_library(lib)) {
                    // Cargo builds its C ABI library alongside binaries/tests,
                    // but does not pass it to rustc as a Rust --extern crate.
                    compile_data.extend(artifact_inputs(&[format!(":lib_{suffix}")], request));
                }
                if integration {
                    for bin in package.targets.iter().filter(|t| {
                        t.kind.iter().any(|k| k == "bin") && target_enabled(t, &unit.features)
                    }) {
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
                    "lib"
                        if !rust_linkable_library(target)
                            && target.crate_types.iter().any(|kind| kind == "cdylib") =>
                    {
                        "rust_shared_library"
                    }
                    "lib" => "rust_library",
                    "proc-macro" => "rust_proc_macro",
                    "test" => "rust_test",
                    _ => "rust_binary",
                };
                let data = if external {
                    vec!["**".into()]
                } else {
                    target_data_globs(package, target)?
                };
                let sources = if external {
                    "glob([\"**/*.rs\"], allow_empty = True)".into()
                } else {
                    source_glob(package, target)?
                };
                let target_rule = format!(
                    "{rule}(\n    name = {},\n    crate_name = {},\n    crate_root = {},\n    srcs = {},\n    edition = {},\n    version = {},\n    crate_features = {},\n    deps = {},\n    proc_macro_deps = {},\n    aliases = {},\n    rustc_env = {},\n    rustc_flags = {},\n    compile_data = glob({}, exclude = [\"**/*.rs\", \"BUILD.bazel\"], allow_empty = True) + {},\n    tags = {},\n{}\n)\n",
                    s(&target_name),
                    s(&metadata::sanitize(&target.name)),
                    s(&relative_source(package, target)?),
                    sources,
                    s(&package.edition),
                    s(&package.version),
                    list(&unit.features),
                    list(&deps.normal),
                    list(&deps.proc_macros),
                    dict(&deps.aliases),
                    dict(&env),
                    list(&lint_flags),
                    list(&data),
                    list(&compile_data),
                    if selected { "[]" } else { "[\"no-clippy\"]" },
                    cargo_lint_config(request)
                );
                build.push_str(&target_rule);
                if rule == "rust_shared_library" {
                    // Check-only consumers need the dependency's metadata,
                    // not a linked C ABI artifact through compile_data.
                    build.push_str(&format!(
                        "filegroup(name = {}, srcs = [{}], output_group = \"build_metadata\")\n",
                        s(&format!("check_{target_name}")),
                        s(&format!(":{target_name}"))
                    ));
                }
                // Keep Rust dependency/test linkage on the rlib and declare
                // the C ABI output separately. Declaring it does not build it
                // unless the caller selects the primary library outputs.
                let shared_name = (rule == "rust_library"
                    && target.crate_types.iter().any(|kind| kind == "cdylib"))
                .then(|| format!("cdylib_{suffix}"));
                if let Some(shared_name) = &shared_name {
                    let shared_rule = target_rule
                        .replacen("rust_library(", "rust_shared_library(", 1)
                        .replacen(
                            &format!("name = {}", s(&target_name)),
                            &format!("name = {}", s(shared_name)),
                            1,
                        );
                    build.push_str(&shared_rule);
                }
                if selected
                    && is_library
                    && rust_linkable_library(target)
                    && context == primary_context
                    && (target.doctest || request.documentation)
                    && request.selects_doctests()
                {
                    // rust_doc_test inherits aliases from its base CrateInfo.
                    // Give this private base the full dev alias/dependency map;
                    // ordinary library compilation retains its original graph.
                    let mut doc_deps = deps_for(
                        package,
                        (unit, context),
                        &packages,
                        &dirs,
                        &toolchain,
                        "normal",
                        true,
                    )?;
                    doc_deps.normal.extend(annotation.deps.clone());
                    if build_script.is_some() {
                        doc_deps.normal.push(format!(":build_script_{suffix}"));
                    }
                    let doc_crate = format!("doc_crate_{target_name}");
                    let mut doc_data = annotation.data.clone();
                    doc_data.extend(artifact_inputs(&doc_deps.artifacts, request));
                    let doc_rule = target_rule
                        .replacen(
                            &format!("name = {}", s(&target_name)),
                            &format!("name = {}", s(&doc_crate)),
                            1,
                        )
                        .replacen(
                            &format!("    deps = {},", list(&deps.normal)),
                            &format!("    deps = {},", list(&doc_deps.normal)),
                            1,
                        )
                        .replacen(
                            &format!("    proc_macro_deps = {},", list(&deps.proc_macros)),
                            &format!("    proc_macro_deps = {},", list(&doc_deps.proc_macros)),
                            1,
                        )
                        .replacen(
                            &format!("    aliases = {},", dict(&deps.aliases)),
                            &format!("    aliases = {},", dict(&doc_deps.aliases)),
                            1,
                        )
                        .replacen(
                            &format!(" + {},", list(&compile_data)),
                            &format!(" + {},", list(&doc_data)),
                            1,
                        );
                    build.push_str(&doc_rule);
                    let doc_name = format!("doc_{target_name}");
                    // Cargo does not forward compiler profiles/RUSTFLAGS to rustdoc
                    // doctest snippets. Override rules_rust compilation-mode defaults;
                    // linked libraries still use the target compiler settings.
                    let mut doc_flags = vec![
                        "-Copt-level=0".into(),
                        "-Cdebuginfo=0".into(),
                        "-Cembed-bitcode=no".into(),
                        "--test-run-directory".into(),
                        package
                            .manifest_path
                            .parent()
                            .unwrap()
                            .display()
                            .to_string(),
                    ];
                    doc_flags.extend(lint_flags.clone());
                    doc_flags.extend(request.rustdoc_flags.clone());
                    build.push_str(&format!("rust_doc_test(name = {}, crate = {}, deps = {}, proc_macro_deps = {}, crate_features = {}, rustdoc_flags = {})\n",
                        s(&doc_name), s(&format!(":{doc_crate}")), list(&doc_deps.normal.iter().filter(|d| !d.starts_with(":build_script_")).cloned().collect::<Vec<_>>()), list(&doc_deps.proc_macros), list(&unit.features), list(&doc_flags)));
                    let doc_label = format!("//{package_dir}:{doc_name}");
                    labels.push(doc_label.clone());
                    doc_outputs.push(TestOutput {
                        label: doc_label,
                        package_directory: package.manifest_path.parent().unwrap().to_owned(),
                        package_name: package.name.clone(),
                    });
                }
                if is_library && context == primary_context {
                    build.push_str(&format!(
                        "alias(name = \"lib\", actual = {})\n",
                        s(&format!(":{target_name}"))
                    ));
                }
                if selected && context == primary_context && select_target(request, target, false) {
                    labels.push(label.clone());
                    if let Some(shared_name) = &shared_name {
                        labels.push(format!("//{package_dir}:{shared_name}"));
                    }
                }
                if selected && integration && select_target(request, target, false) {
                    test_outputs.push(TestOutput {
                        label: label.clone(),
                        package_directory: package.manifest_path.parent().unwrap().to_owned(),
                        package_name: package.name.clone(),
                    });
                }
                if selected && context == primary_context && selected_unit_harness(request, target)
                {
                    let public_target_name = if is_library {
                        "lib".into()
                    } else {
                        target_name.clone()
                    };
                    let test_name = format!("unit_{public_target_name}");
                    let deps = deps_for(
                        package,
                        (unit, context),
                        &packages,
                        &dirs,
                        &toolchain,
                        "dev",
                        false,
                    )?;
                    let mut test_data = annotation.data.clone();
                    test_data.extend(artifact_inputs(&deps.artifacts, request));
                    build.push_str(&format!("rust_test(\n    name = {},\n    crate = {},\n    deps = {},\n    proc_macro_deps = {},\n    aliases = {},\n    crate_features = {},\n    rustc_env = {},\n    rustc_flags = {},\n    compile_data = {},\n{}\n)\n", s(&test_name), s(&format!(":{target_name}")), list(&deps.normal), list(&deps.proc_macros), dict(&deps.aliases), list(&unit.features), dict(&env), list(&lint_flags), list(&test_data), cargo_lint_config(request)));
                    let label = format!("//{package_dir}:{test_name}");
                    labels.push(label.clone());
                    test_outputs.push(TestOutput {
                        label,
                        package_directory: package.manifest_path.parent().unwrap().to_owned(),
                        package_name: package.name.clone(),
                    });
                }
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
    mirrors.save(&root.join("mirror-inventory.json"));
    let _module_timer = timings.stage("emit", false);
    metadata::write_if_changed(
        &directory.join("Cargo.toml"),
        "[workspace]\nmembers=[]\nresolver=\"2\"\n",
    )?;
    let (target_flags, exec_flags) = compiler_flags(&profiles, &build_overrides, request);
    write_rule_patches(&directory)?;
    let module = toolchain_module(&toolchain.version, &toolchain.host, &toolchain.target);
    metadata::write_if_changed(&directory.join("MODULE.bazel"), &module)?;
    metadata::write_if_changed(
        &directory.join("BUILD.bazel"),
        &format!(
            "exports_files([\"Cargo.toml\", \"rules_rust-check-cfg.patch\", \"rules_rust-clippy-defaults.patch\", \"rules_rust-settings-consumers.patch\", \"rules_rust-build-script-context.patch\", \"rules_rust-cdylib-link-args.patch\"])\nplatform(name = \"target_platform\", constraint_values = {})\n",
            list(&platform_constraints(&toolchain.target)?)
        ),
    )?;
    Ok(GeneratedGraph {
        directory,
        labels,
        test_outputs,
        doc_outputs,
        binary_labels,
        example_labels,
        rust_version: toolchain.version,
        host: toolchain.host,
        target: toolchain.target,
        profile_flags: profiles,
        target_flags,
        exec_flags,
        compilation_mode: if release_profile { "opt" } else { "fastbuild" }.into(),
    })
}

fn cargo_lint_config(request: &BuildRequest) -> &'static str {
    if request.operation == BuildOperation::Clippy {
        "    lint_config = \":cargo_clippy_defaults\","
    } else {
        ""
    }
}

fn compiler_flags(
    profiles: &[String],
    build_overrides: &[String],
    request: &BuildRequest,
) -> (Vec<String>, Vec<String>) {
    let mut target_flags = cargo_profile_compiler_flags(profiles);
    target_flags.extend(request.rustc_flags.clone());
    let mut exec_flags = profiles.to_vec();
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
    for flag in build_overrides {
        let prefix = flag
            .split_once('=')
            .map(|(key, _)| format!("{key}="))
            .unwrap();
        exec_flags.retain(|old| !old.starts_with(&prefix));
        exec_flags.push(flag.clone());
    }
    exec_flags = cargo_profile_compiler_flags(&exec_flags);
    if request.target.is_none() {
        exec_flags.extend(request.rustc_flags.clone());
    }
    (target_flags, exec_flags)
}

fn cargo_profile_compiler_flags(profiles: &[String]) -> Vec<String> {
    let option = |prefix: &str| {
        profiles
            .iter()
            .rev()
            .find_map(|flag| flag.strip_prefix(prefix))
    };
    let opt_zero = option("-Copt-level=").is_none_or(|value| value == "0");
    let debug =
        option("-Cdebug-assertions=").map(|value| matches!(value, "yes" | "on" | "true" | "1"));
    profiles
        .iter()
        .filter(|flag| {
            if flag.starts_with("-Cdebug-assertions=") {
                debug != Some(opt_zero)
            } else if let Some(value) = flag.strip_prefix("-Coverflow-checks=") {
                Some(matches!(value, "yes" | "on" | "true" | "1")) != debug
            } else {
                true
            }
        })
        .cloned()
        .collect()
}

fn flags_hex(flags: &[String]) -> String {
    flags
        .iter()
        .map(|flag| {
            flag.as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(":")
}

const RULE_PATCHES: [(&str, &str); 5] = [
    (
        "rules_rust-check-cfg.patch",
        include_str!("rules_rust/rules_rust-check-cfg.patch"),
    ),
    (
        "rules_rust-clippy-defaults.patch",
        include_str!("rules_rust/rules_rust-clippy-defaults.patch"),
    ),
    (
        "rules_rust-settings-consumers.patch",
        include_str!("rules_rust/rules_rust-settings-consumers.patch"),
    ),
    (
        "rules_rust-build-script-context.patch",
        include_str!("rules_rust/rules_rust-build-script-context.patch"),
    ),
    (
        "rules_rust-cdylib-link-args.patch",
        include_str!("rules_rust/rules_rust-cdylib-link-args.patch"),
    ),
];

fn write_rule_patches(directory: &Path) -> Result<()> {
    for (name, contents) in RULE_PATCHES {
        metadata::write_if_changed(&directory.join(name), contents)?;
    }
    Ok(())
}

fn toolchain_module(version: &str, host: &str, target: &str) -> String {
    // Profile and user compiler flags are configuration settings, not repository
    // attributes: changing them must not re-provision the same compiler archive.
    format!(
        "module(name = \"xtask_workspace\", version = \"0.0.0\")\nbazel_dep(name = \"rules_rust\", version = \"{RULES_RUST_VERSION}\")\nsingle_version_override(module_name = \"rules_rust\", version = \"{RULES_RUST_VERSION}\", patches = {}, patch_strip = 1)\nbazel_dep(name = \"platforms\", version = \"1.1.0\")\nrust = use_extension(\"@rules_rust//rust:extensions.bzl\", \"rust\")\nrust.toolchain(edition = \"2024\", versions = [{}], rustfmt_version = {}, extra_target_triples = {}, opt_level = {{\"fastbuild\": \"0\", \"dbg\": \"0\", \"opt\": \"3\"}})\nuse_repo(rust, \"rust_toolchains\")\nregister_toolchains(\"@rust_toolchains//:all\")\n",
        list(
            &RULE_PATCHES
                .iter()
                .map(|(name, _)| format!("//:{name}"))
                .collect::<Vec<_>>()
        ),
        s(version),
        s(version),
        list(&if target != host {
            vec![target.to_owned()]
        } else {
            vec![]
        })
    )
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
    if target.ends_with(".json") {
        bail!("custom Rust target JSON needs XTASK_BUILD_BACKEND=cargo");
    }
    platform_label(&target)?;
    if target != host {
        bail!(
            "cross-compilation to '{target}' requires XTASK_BUILD_BACKEND=cargo until target C/C++ linkers are managed explicitly"
        );
    }
    let read_cfg = |target: &str, flags: &[String]| -> Result<BTreeSet<String>> {
        let mut cmd = Command::new("rustc");
        if let Some(t) = &request.toolchain {
            cmd.arg(format!("+{t}"));
        }
        let output = cmd
            .args(["--print", "cfg", "--target", target])
            .args(flags)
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
            .filter(|line| *line != "proc_macro")
            .map(|l| l.replace(' ', ""))
            .collect())
    };
    let cfg = read_cfg(&target, &[])?;
    let host_cfg = if target == host {
        cfg.clone()
    } else {
        read_cfg(&host, &[])?
    };
    let flag_cfg = if request.rustc_flags.is_empty() {
        None
    } else {
        Some(read_cfg(&target, &request.rustc_flags)?)
    };
    let flag_host_cfg = if request.target.is_none() {
        if target == host {
            flag_cfg.clone()
        } else if request.rustc_flags.is_empty() {
            None
        } else {
            Some(read_cfg(&host, &request.rustc_flags)?)
        }
    } else {
        None
    };
    Ok(Toolchain {
        flag_cfg,
        flag_host_cfg,
        cfg,
        host_cfg,
        version,
        host,
        target,
    })
}
// Cargo's explicit-target tree projection cannot yet represent every
// flag-sensitive host edge/renamed conditional alias faithfully. Reject only
// changed predicates rather than silently using an unflagged dependency graph.
fn validate_dependency_cfg_flags(packages: &[Package], toolchain: &Toolchain) -> Result<()> {
    if toolchain.flag_cfg.is_none() && toolchain.flag_host_cfg.is_none() {
        return Ok(());
    }
    for package in packages {
        for dependency in &package.dependencies {
            let Some(predicate) = &dependency.target else {
                continue;
            };
            let changes = |base: &BTreeSet<String>,
                           flags: &Option<BTreeSet<String>>,
                           triple: &str| {
                flags.as_ref().is_some_and(|flagged| {
                    cfg_matches(predicate, base, triple) != cfg_matches(predicate, flagged, triple)
                })
            };
            let host_only = dependency.kind.as_deref() == Some("build")
                || package
                    .targets
                    .iter()
                    .any(|target| target.kind.iter().any(|kind| kind == "proc-macro"));
            if (!host_only && changes(&toolchain.cfg, &toolchain.flag_cfg, &toolchain.target))
                || changes(
                    &toolchain.host_cfg,
                    &toolchain.flag_host_cfg,
                    &toolchain.host,
                )
            {
                bail!(
                    "user Rust compiler flags change conditional dependency '{}' ({predicate}) in '{}'; flag-sensitive Cargo dependency activation requires XTASK_BUILD_BACKEND=cargo",
                    dependency.name,
                    package.name
                );
            }
        }
    }
    Ok(())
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
    identity.env.retain(|key, _| {
        !matches!(
            key.as_str(),
            "CARGO_TERM_COLOR"
                | "XTASK_BUILD_BACKEND"
                | "XTASK_BUILD_BACKEND_CLI"
                | "XTASK_BACKEND_VERBOSE"
                | "XTASK_BACKEND_MODE"
                | "XTASK_BACKEND_EXPLAIN"
        )
    });
    identity.jobs = None;
    identity.no_run = false;
    hash.update(serde_json::to_vec(&identity)?);
    hash.update(format!("{:?}{toolchain:?}{profile:?}", config.bazel));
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

#[derive(Default, Serialize, Deserialize)]
struct MirrorInventory {
    schema_version: u32,
    exclusions: Vec<PathBuf>,
    directories: BTreeMap<PathBuf, DirectoryRecord>,
}
#[derive(Clone, Serialize, Deserialize)]
struct DirectoryRecord {
    source: PathBuf,
    source_stamp: DirectoryStamp,
    destination_stamp: DirectoryStamp,
    directories: Vec<PathBuf>,
    symlinks: Vec<PathBuf>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirectoryStamp {
    modified: std::time::SystemTime,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}
fn directory_stamp(path: &Path) -> Result<DirectoryStamp> {
    let metadata = fs::metadata(path)?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(DirectoryStamp {
        modified: metadata.modified()?,
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}
impl MirrorInventory {
    fn load(path: &Path, exclusions: &[PathBuf]) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|value| value.schema_version == 2 && value.exclusions == exclusions)
            .unwrap_or_else(|| Self {
                schema_version: 2,
                exclusions: exclusions.to_vec(),
                directories: BTreeMap::new(),
            })
    }
    fn save(&self, path: &Path) {
        // This index is an optional acceleration: malformed, stale, or absent
        // state always results in a complete source/destination refresh.
        match serde_json::to_vec(self)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| {
                fs::write(path, bytes)?;
                Ok(())
            }) {
            Ok(()) => {}
            Err(error) => log::debug!("could not persist source mirror inventory: {error}"),
        }
    }
}
#[cfg(test)]
fn mirror_package(source: &Path, dest: &Path, cache_exclusions: &[PathBuf]) -> Result<()> {
    mirror_package_cached(
        source,
        dest,
        cache_exclusions,
        &mut MirrorInventory::default(),
    )
}
fn mirror_package_cached(
    source: &Path,
    dest: &Path,
    cache_exclusions: &[PathBuf],
    inventory: &mut MirrorInventory,
) -> Result<()> {
    mirror_directory(
        &source.canonicalize()?,
        dest,
        cache_exclusions,
        true,
        inventory,
    )
}
fn mirror_directory(
    source: &Path,
    dest: &Path,
    cache_exclusions: &[PathBuf],
    package_root: bool,
    inventory: &mut MirrorInventory,
) -> Result<()> {
    if fs::symlink_metadata(dest)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::remove_file(dest)?;
    }
    fs::create_dir_all(dest)?;
    let source_stamp = directory_stamp(source)?;
    let destination_stamp = directory_stamp(dest)?;
    if let Some(record) = inventory
        .directories
        .get(dest)
        .filter(|record| {
            cfg!(unix)
                && record.source == source
                && record.source_stamp == source_stamp
                && record.destination_stamp == destination_stamp
        })
        .cloned()
    {
        // Existing regular files are live symlinks, so content changes need no
        // remirroring. Every nested directory is still checked for membership
        // changes. Resolve source symlinks again even when their parent did not
        // change: an intermediate target outside the package may be retargeted.
        for child in &record.directories {
            mirror_directory(
                &source.join(child),
                &dest.join(child),
                cache_exclusions,
                false,
                inventory,
            )?;
        }
        for file in &record.symlinks {
            symlink_file(&source.join(file), &dest.join(file))?;
        }
        if source_stamp != directory_stamp(source)? {
            bail!(
                "source directory '{}' changed while mirroring; retry the build",
                source.display()
            );
        }
        inventory
            .directories
            .get_mut(dest)
            .unwrap()
            .destination_stamp = directory_stamp(dest)?;
        return Ok(());
    }
    let mut expected = BTreeSet::new();
    if package_root {
        expected.extend([
            std::ffi::OsString::from("Cargo.toml"),
            std::ffi::OsString::from("BUILD.bazel"),
        ]);
    }
    let mut directories = vec![];
    let mut symlinks = vec![];
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if cache_exclusions.iter().any(|p| entry.path().starts_with(p)) {
            continue;
        }
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let kind = entry.file_type()?;
        if matches!(
            text.as_ref(),
            ".git"
                | ".aws"
                | ".ssh"
                | ".azure"
                | ".cache"
                | ".codex"
                | ".agents"
                | "node_modules"
                | "BUILD"
                | "BUILD.bazel"
        ) || package_root
            && matches!(
                text.as_ref(),
                "Cargo.toml" | "MODULE.bazel" | "WORKSPACE" | "WORKSPACE.bazel" | "target"
            )
            || text.starts_with(".env")
            || (text.to_ascii_lowercase().contains("secret")
                && !text.ends_with(".rs")
                && !kind.is_dir())
            || text.starts_with("bazel-")
        {
            continue;
        }
        expected.insert(name.clone());
        if kind.is_dir() {
            directories.push(PathBuf::from(&name));
            mirror_directory(
                &entry.path(),
                &dest.join(&name),
                cache_exclusions,
                false,
                inventory,
            )?;
        } else {
            if kind.is_symlink() {
                symlinks.push(PathBuf::from(&name));
            }
            symlink_file(&entry.path(), &dest.join(&name))?;
        }
    }
    for entry in fs::read_dir(dest)? {
        let entry = entry?;
        if !expected.contains(&entry.file_name()) {
            remove_entry(&entry.path())?;
        }
    }
    if source_stamp != directory_stamp(source)? {
        bail!(
            "source directory '{}' changed while mirroring; retry the build",
            source.display()
        );
    }
    inventory.directories.insert(
        dest.to_owned(),
        DirectoryRecord {
            source: source.to_owned(),
            source_stamp,
            destination_stamp: directory_stamp(dest)?,
            directories,
            symlinks,
        },
    );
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

#[derive(Default, Clone)]
struct Deps {
    normal: Vec<String>,
    proc_macros: Vec<String>,
    aliases: BTreeMap<String, String>,
    artifacts: Vec<String>,
    link_deps: Vec<String>,
}

fn artifact_inputs(labels: &[String], request: &BuildRequest) -> Vec<String> {
    labels
        .iter()
        .map(|label| {
            if matches!(
                request.operation,
                BuildOperation::Check | BuildOperation::Clippy
            ) {
                // Host build dependencies still have to run while checking.
                if let Some(package) = label.strip_suffix(":lib_target") {
                    return format!("{package}:check_lib_target");
                }
            }
            label.clone()
        })
        .collect()
}

fn deps_for(
    package: &Package,
    unit: (&UnitNode, CompilationContext),
    packages: &BTreeMap<&str, &Package>,
    dirs: &BTreeMap<&str, String>,
    toolchain: &Toolchain,
    kind: &str,
    include_dev: bool,
) -> Result<Deps> {
    let (node, context) = unit;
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
                            if kind == "build" || context == CompilationContext::Host {
                                &toolchain.host_cfg
                            } else {
                                &toolchain.cfg
                            },
                            if kind == "build" || context == CompilationContext::Host {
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
        let proc_macro = dep
            .targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "proc-macro"));
        let child_context = if kind == "build" || proc_macro {
            CompilationContext::Host
        } else {
            context
        };
        let path = dirs
            .get(dep.id.as_str())
            .context("native dependency package directory missing")?;
        let label = format!("//{path}:lib_{}", child_context.suffix());
        // Cargo propagates DEP_* metadata through Rust-linkable libraries;
        // a pure cdylib dependency supplies an artifact without that channel.
        if dep.links.is_some() && dep.targets.iter().any(rust_linkable_library) {
            result.link_deps.push(label.clone());
        }
        if dep.targets.iter().any(|target| {
            target_kind(target) == "lib"
                && target.crate_types.iter().any(|kind| kind == "cdylib")
                && !rust_linkable_library(target)
        }) {
            result.artifacts.push(label);
            continue;
        }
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
    result.artifacts.sort();
    result.artifacts.dedup();
    result.link_deps.sort();
    result.link_deps.dedup();
    Ok(result)
}

fn package_directory(package: &Package) -> String {
    let name = format!("{}-{}", package.name, package.version);
    if let Some(source) = &package.source {
        let source_hash = format!("{:x}", Sha256::digest(source.as_bytes()));
        format!("dependencies/{name}-{}", &source_hash[..12])
    } else {
        format!("packages/{name}")
    }
}
fn cargo_check_cfg_flags(package: &Package) -> Vec<String> {
    vec![
        "--check-cfg=cfg(docsrs,test)".into(),
        format!(
            "--check-cfg=cfg(feature,values({}))",
            package
                .features
                .keys()
                .map(|f| s(f))
                .collect::<Vec<_>>()
                .join(",")
        ),
    ]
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
    let exclude = if matches!(target_kind(target), "lib" | "proc-macro") {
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
    scan_manifest_directory_usage(root, true)
}
fn scan_manifest_directory_usage(root: &Path, package_root: bool) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if matches!(
            name.to_string_lossy().as_ref(),
            ".git" | ".cache" | "node_modules"
        ) || package_root && name == "target"
        {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            if scan_manifest_directory_usage(&entry.path(), false) {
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
fn cargo_package_env(package: &Package) -> BTreeMap<String, String> {
    let plain_version = package.version.split('+').next().unwrap();
    let (core, pre) = plain_version.split_once('-').unwrap_or((plain_version, ""));
    let mut numbers = core.split('.');
    BTreeMap::from([
        ("CARGO_PKG_NAME".into(), package.name.clone()),
        ("CARGO_PKG_VERSION".into(), package.version.clone()),
        (
            "CARGO_PKG_VERSION_MAJOR".into(),
            numbers.next().unwrap_or("0").into(),
        ),
        (
            "CARGO_PKG_VERSION_MINOR".into(),
            numbers.next().unwrap_or("0").into(),
        ),
        (
            "CARGO_PKG_VERSION_PATCH".into(),
            numbers.next().unwrap_or("0").into(),
        ),
        ("CARGO_PKG_VERSION_PRE".into(), pre.into()),
        ("CARGO_PKG_AUTHORS".into(), package.authors.join(":")),
        (
            "CARGO_PKG_DESCRIPTION".into(),
            package.description.clone().unwrap_or_default(),
        ),
        (
            "CARGO_PKG_HOMEPAGE".into(),
            package.homepage.clone().unwrap_or_default(),
        ),
        (
            "CARGO_PKG_REPOSITORY".into(),
            package.repository.clone().unwrap_or_default(),
        ),
        (
            "CARGO_PKG_LICENSE".into(),
            package.license.clone().unwrap_or_default(),
        ),
        (
            "CARGO_PKG_LICENSE_FILE".into(),
            package.license_file.clone().unwrap_or_default(),
        ),
        (
            "CARGO_PKG_README".into(),
            package.readme.clone().unwrap_or_default(),
        ),
        (
            "CARGO_PKG_RUST_VERSION".into(),
            package.rust_version.clone().unwrap_or_default(),
        ),
    ])
}
fn package_env(
    package: &Package,
    annotation: &PackageConfig,
    uses_manifest_directory: bool,
) -> BTreeMap<String, String> {
    let mut env = cargo_package_env(package);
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
fn validate_selected_target_harnesses(
    package: &Package,
    request: &BuildRequest,
    features: &[String],
) -> Result<()> {
    if request.operation == BuildOperation::Test
        && package
            .targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "proc-macro"))
        && package
            .dependencies
            .iter()
            .any(|d| d.kind.as_deref() == Some("dev"))
        && package
            .targets
            .iter()
            .filter(|t| target_enabled(t, features))
            .any(|target| {
                selected_unit_harness(request, target)
                    || target.kind.iter().any(|k| k == "test" || k == "example")
                        && select_target(request, target, false)
                    || target.kind.iter().any(|k| k == "proc-macro") && request.selects_doctests()
            })
    {
        bail!(
            "selected proc-macro tests in '{}' require separate Cargo test-unit dev-dependency contexts; select XTASK_BUILD_BACKEND=cargo for this invocation",
            package.name
        );
    }
    let mut manifest = None;
    for target in &package.targets {
        if !target
            .required_features
            .iter()
            .all(|f| features.contains(f))
        {
            continue;
        }
        let kind = target_kind(target);
        if kind == "bench" && request.all_targets {
            bail!(
                "benchmark target '{}' in '{}' cannot yet be compiled faithfully by --all-targets; select XTASK_BUILD_BACKEND=cargo for this invocation",
                target.name,
                package.name
            );
        }
        let uses_test_rule = kind == "test" && select_target(request, target, false)
            || selected_unit_harness(request, target);
        if !uses_test_rule {
            continue;
        }
        if manifest.is_none() {
            manifest = Some(toml::from_str::<toml::Value>(&fs::read_to_string(
                &package.manifest_path,
            )?)?);
        }
        let manifest = manifest.as_ref().unwrap();
        let custom_harness = if matches!(kind, "lib" | "proc-macro") {
            manifest
                .get("lib")
                .and_then(|lib| lib.get("harness"))
                .and_then(toml::Value::as_bool)
                == Some(false)
        } else {
            manifest
                .get(kind)
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .any(|entry| {
                    let matches_target = entry.get("name").and_then(toml::Value::as_str)
                        == Some(target.name.as_str())
                        || entry
                            .get("path")
                            .and_then(toml::Value::as_str)
                            .is_some_and(|path| {
                                package.manifest_path.parent().unwrap().join(path)
                                    == target.src_path
                            });
                    matches_target
                        && entry.get("harness").and_then(toml::Value::as_bool) == Some(false)
                })
        };
        if custom_harness {
            bail!(
                "target '{}' in '{}' sets harness=false; select XTASK_BUILD_BACKEND=cargo until its custom test harness can be represented faithfully",
                target.name,
                package.name
            );
        }
    }
    Ok(())
}

// Cargo reports an explicitly declared rlib target with kind=["rlib"].
// Keep its Rust dependency role identical to the default kind=["lib"].
fn target_kind(target: &Target) -> &str {
    match target.kind.first().map(String::as_str).unwrap_or("") {
        "rlib" | "cdylib" | "staticlib" | "dylib" => "lib",
        kind => kind,
    }
}

fn rust_linkable_library(target: &Target) -> bool {
    target
        .crate_types
        .iter()
        .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "proc-macro"))
}

fn validate_crate_types(
    target: &Target,
    selected: bool,
    request: &BuildRequest,
    package: &str,
) -> Result<()> {
    if target.crate_types.iter().all(|kind| {
        matches!(kind.as_str(), "lib" | "rlib" | "proc-macro" | "bin")
            || kind == "cdylib" && target_kind(target) == "lib"
    }) {
        return Ok(());
    }
    let rust_library_projection = target_kind(target) == "lib"
        && target
            .crate_types
            .iter()
            .any(|kind| matches!(kind.as_str(), "lib" | "rlib"))
        && target
            .crate_types
            .iter()
            .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "cdylib" | "staticlib"));
    // A Rust consumer links the declared rlib. A mixed declaration containing
    // staticlib still needs Cargo when its primary outputs are requested.
    if rust_library_projection && !(selected && select_target(request, target, false)) {
        return Ok(());
    }
    bail!(
        "package '{package}' requests unsupported primary library/ABI outputs {:?}; native library outputs support lib/rlib and cdylib; staticlib is supported only as a mixed declaration's Rust dependency projection; select XTASK_BUILD_BACKEND=cargo",
        target.crate_types
    )
}

fn target_enabled(target: &Target, features: &[String]) -> bool {
    target
        .required_features
        .iter()
        .all(|feature| features.contains(feature))
}
fn selected_unit_harness(request: &BuildRequest, target: &Target) -> bool {
    let kind = target_kind(target);
    if !matches!(kind, "lib" | "proc-macro" | "bin" | "example")
        || !select_target(request, target, true)
    {
        return false;
    }
    target.test
        || match kind {
            "lib" | "proc-macro" => request.library,
            "bin" => {
                request.binaries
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
            _ => false,
        }
}
fn select_target(request: &BuildRequest, target: &Target, unit: bool) -> bool {
    if request.documentation {
        return false;
    }
    let kind = target_kind(target);
    if unit && request.operation != BuildOperation::Test && !request.all_targets {
        return false;
    }
    if request.operation == BuildOperation::Test && !unit {
        if kind == "example" {
            let selected = !request.selects_targets()
                || request.all_targets
                || request.examples
                || request
                    .example_names
                    .iter()
                    .any(|p| metadata::pattern_matches(p, &target.name));
            return selected && !selected_unit_harness(request, target);
        }
        if kind != "test" {
            return false;
        }
    }
    if request.all_targets {
        return true;
    }
    if !request.selects_targets() {
        return if request.operation == BuildOperation::Test {
            true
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

fn profile_flags(root: &Path, request: &BuildRequest) -> Result<(Vec<String>, bool, Vec<String>)> {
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
    let mut build_overrides = Vec::new();
    for profile in chain.into_iter().rev() {
        for (key, value) in profile {
            if matches!(key.as_str(), "inherits" | "incremental") {
                continue;
            }
            if key == "build-override" {
                let overrides = value.as_table().context("build-override must be a table")?;
                for (key, value) in overrides {
                    ensure!(
                        key == "opt-level",
                        "Cargo build-override setting '{key}' needs XTASK_BUILD_BACKEND=cargo"
                    );
                    let level = match value {
                        toml::Value::Integer(n) if (0..=3).contains(n) => n.to_string(),
                        toml::Value::String(s) if matches!(s.as_str(), "s" | "z") => s.clone(),
                        _ => bail!("invalid Cargo build-override opt-level"),
                    };
                    build_overrides = vec![format!("-Copt-level={level}")];
                }
                continue;
            }
            if matches!(key.as_str(), "package" | "lto") {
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
    Ok((flags, release, build_overrides))
}
fn validate_cargo_configuration(
    root: &Path,
    request: &BuildRequest,
    toolchain: &Toolchain,
) -> Result<()> {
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
            for key in ["env", "source", "registries", "unstable"] {
                if config.get(key).is_some() {
                    bail!(
                        "Cargo configuration '{}' in {} requires XTASK_BUILD_BACKEND=cargo; native Bazel must declare these inputs explicitly",
                        key,
                        path.display()
                    );
                }
            }
            // Exact selectors for other triples cannot affect native actions.
            // Treat cfg selectors conservatively until we translate Cargo's
            // target configuration, including its host-side settings.
            if let Some(targets) = config.get("target") {
                let unrelated_targets = targets.as_table().is_some_and(|targets| {
                    targets.iter().all(|(selector, settings)| {
                        selector != &toolchain.host
                            && selector != &toolchain.target
                            && selector.contains('-')
                            && selector.split('-').all(|part| {
                                !part.is_empty()
                                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                            })
                            && settings.is_table()
                    })
                });
                ensure!(
                    unrelated_targets,
                    "Cargo configuration 'target' in {} requires XTASK_BUILD_BACKEND=cargo; native Bazel must declare these inputs explicitly",
                    path.display()
                );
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
    fn fixture_package(root: &Path, manifest: &str) -> Package {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        let path = root.join("Cargo.toml");
        fs::write(&path, manifest).unwrap();
        let manifest = path.canonicalize().unwrap();
        metadata::cargo_metadata(None, root, None, true, true)
            .unwrap()
            .packages
            .into_iter()
            .find(|package| package.manifest_path == manifest)
            .unwrap()
    }

    #[test]
    fn cargo_configuration_ignores_only_unrelated_exact_targets() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        fs::create_dir(root.join(".cargo")).unwrap();
        let config = root.join(".cargo/config.toml");
        let request = BuildRequest::from_cargo_args(&["build", "--release"], root, None).unwrap();
        let mut toolchain = Toolchain {
            version: "1.88.0".into(),
            host: "x86_64-unknown-linux-gnu".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            cfg: BTreeSet::new(),
            host_cfg: BTreeSet::new(),
            flag_cfg: None,
            flag_host_cfg: None,
        };
        let wasm = r#"[target.wasm32-unknown-unknown]
rustflags = ['--cfg', 'getrandom_backend="wasm_js"']
"#;
        fs::write(&config, wasm).unwrap();
        validate_cargo_configuration(root, &request, &toolchain).unwrap();
        toolchain.target = "wasm32-unknown-unknown".into();
        let error = validate_cargo_configuration(root, &request, &toolchain).unwrap_err();
        assert!(error.to_string().contains("Cargo configuration 'target'"));
        for section in [
            "x86_64-unknown-linux-gnu",
            "'cfg(unix)'",
            "'unrecognized selector'",
        ] {
            fs::write(
                &config,
                format!("[target.{section}]\nlinker = 'other-cc'\n"),
            )
            .unwrap();
            let error = validate_cargo_configuration(root, &request, &toolchain).unwrap_err();
            assert!(error.to_string().contains("Cargo configuration 'target'"));
        }
    }
    #[test]
    fn profile_and_user_flags_preserve_order_and_explicit_target_host_boundary() {
        let root = Path::new(".");
        let mut request = BuildRequest::from_cargo_args(&["build"], root, None).unwrap();
        let profiles = vec![
            "-Copt-level=3".into(),
            "-Cdebuginfo=2".into(),
            "-Cpanic=abort".into(),
            "-Ccodegen-units=1".into(),
            "-Coverflow-checks=no".into(),
        ];
        request.rustc_flags = vec![
            "--cfg".into(),
            r#"flavor="comma, quote\" slash\\ value""#.into(),
            "-Copt-level=1".into(),
        ];
        let (target, host) = compiler_flags(&profiles, &[], &request);
        assert_eq!(
            target,
            [profiles.clone(), request.rustc_flags.clone()].concat()
        );
        assert_eq!(
            host,
            [
                vec![
                    "-Coverflow-checks=no".into(),
                    "-Copt-level=0".into(),
                    "-Cdebuginfo=0".into(),
                    "-Cpanic=unwind".into(),
                    "-Ccodegen-units=256".into()
                ],
                request.rustc_flags.clone()
            ]
            .concat()
        );
        request.target = Some("aarch64-apple-darwin".into());
        let (explicit_target, explicit_host) = compiler_flags(&profiles, &[], &request);
        assert_eq!(target, explicit_target);
        assert_eq!(
            explicit_host,
            host[..host.len() - request.rustc_flags.len()]
        );
    }

    #[test]
    fn build_override_optimization_applies_only_to_host_compilation() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[workspace]\n[profile.dev.build-override]\nopt-level=3\n[profile.test.build-override]\nopt-level=1\n").unwrap();
        let request = BuildRequest::from_cargo_args(&["build"], temp.path(), None).unwrap();
        let (profiles, release, overrides) = profile_flags(temp.path(), &request).unwrap();
        assert!(!release);
        let (target, host) = compiler_flags(&profiles, &overrides, &request);
        assert!(target.iter().any(|f| f == "-Copt-level=0"));
        assert!(host.iter().any(|f| f == "-Copt-level=3"));
        assert!(!host.iter().any(|f| f == "-Copt-level=0"));
        assert!(host.iter().any(|f| f == "-Cdebug-assertions=yes"));
        let test = BuildRequest::from_cargo_args(&["test"], temp.path(), None).unwrap();
        let (_, _, overrides) = profile_flags(temp.path(), &test).unwrap();
        assert_eq!(overrides, ["-Copt-level=1"]);
        let release =
            BuildRequest::from_cargo_args(&["build", "--release"], temp.path(), None).unwrap();
        assert!(profile_flags(temp.path(), &release).unwrap().2.is_empty());
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\n[profile.dev.build-override]\nlto=true\n",
        )
        .unwrap();
        assert!(profile_flags(temp.path(), &request).is_err());
    }

    #[test]
    fn cargo_profile_defaults_leave_user_optimization_inference_intact() {
        // Cargo conditionally emits these flags; redundant defaults must not
        // override rustc's inference after later user optimization flags.
        let dev = vec![
            "-Copt-level=0".into(),
            "-Cdebug-assertions=yes".into(),
            "-Coverflow-checks=yes".into(),
        ];
        assert_eq!(cargo_profile_compiler_flags(&dev), ["-Copt-level=0"]);
        let custom = vec![
            "-Copt-level=1".into(),
            "-Cdebug-assertions=yes".into(),
            "-Coverflow-checks=no".into(),
        ];
        assert_eq!(cargo_profile_compiler_flags(&custom), custom);
        let release_host = vec![
            "-Copt-level=0".into(),
            "-Cdebug-assertions=no".into(),
            "-Coverflow-checks=no".into(),
        ];
        assert_eq!(
            cargo_profile_compiler_flags(&release_host),
            ["-Copt-level=0", "-Cdebug-assertions=no"]
        );
    }

    #[test]
    fn flag_sensitive_dependency_predicates_require_cargo_with_host_scope() {
        let temporary = tempfile::tempdir().unwrap();
        let mut package = fixture_package(
            temporary.path(),
            "[package]\nname='cfg-guard'\nversion='0.1.0'\nedition='2021'\n",
        );
        package.dependencies.push(
            serde_json::from_value(
                serde_json::json!({"name":"flagdep","req":"*","target":"cfg(xtask_probe)"}),
            )
            .unwrap(),
        );
        let mut toolchain = Toolchain {
            version: "1.98.0".into(),
            host: "aarch64-apple-darwin".into(),
            target: "aarch64-apple-darwin".into(),
            cfg: BTreeSet::new(),
            host_cfg: BTreeSet::new(),
            flag_cfg: Some(BTreeSet::from(["xtask_probe".into()])),
            flag_host_cfg: None,
        };
        assert!(
            validate_dependency_cfg_flags(std::slice::from_ref(&package), &toolchain)
                .unwrap_err()
                .to_string()
                .contains("XTASK_BUILD_BACKEND=cargo")
        );
        package.dependencies[0].kind = Some("build".into());
        assert!(
            validate_dependency_cfg_flags(std::slice::from_ref(&package), &toolchain).is_ok(),
            "explicit target flags do not affect build dependencies"
        );
        toolchain.flag_host_cfg = toolchain.flag_cfg.clone();
        assert!(
            validate_dependency_cfg_flags(std::slice::from_ref(&package), &toolchain).is_err(),
            "implicit host flags affect build dependencies"
        );
        package.dependencies[0].target = Some("cfg(unrelated)".into());
        assert!(
            validate_dependency_cfg_flags(&[package], &toolchain).is_ok(),
            "unchanged predicates remain supported"
        );
    }

    #[test]
    fn mixed_crate_types_only_project_rust_dependency_outputs() {
        let temporary = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temporary.path(),
            "[package]\nname='mixed-sdk'\nversion='0.1.0'\nedition='2021'\n[lib]\ncrate-type=['lib','cdylib','staticlib']\n",
        );
        let target = &package.targets[0];
        let request = BuildRequest::from_cargo_args(&["build"], temporary.path(), None).unwrap();
        assert_eq!(target_kind(target), "lib");
        assert!(validate_crate_types(target, false, &request, &package.name).is_ok());
        let error = validate_crate_types(target, true, &request, &package.name).unwrap_err();
        assert!(error.to_string().contains("XTASK_BUILD_BACKEND=cargo"));
        let bin =
            BuildRequest::from_cargo_args(&["build", "--bin", "consumer"], temporary.path(), None)
                .unwrap();
        assert!(validate_crate_types(target, true, &bin, &package.name).is_ok());
        let mut unsupported = target.clone();
        unsupported.crate_types = vec!["lib".into(), "dylib".into()];
        assert!(validate_crate_types(&unsupported, false, &request, &package.name).is_err());
        unsupported.kind = vec!["staticlib".into()];
        unsupported.crate_types = vec!["staticlib".into()];
        assert!(validate_crate_types(&unsupported, false, &request, &package.name).is_err());
        unsupported.kind = vec!["rlib".into()];
        unsupported.crate_types = vec!["rlib".into()];
        assert_eq!(target_kind(&unsupported), "lib");
        assert!(validate_crate_types(&unsupported, true, &request, &package.name).is_ok());
    }

    #[test]
    fn native_cdylib_outputs_preserve_rust_linkability() {
        let temporary = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temporary.path(),
            "[package]\nname='native-sdk'\nversion='0.1.0'\nedition='2021'\n[lib]\ncrate-type=['cdylib']\n",
        );
        let mut target = package.targets[0].clone();
        assert_eq!(target_kind(&target), "lib");
        assert!(!rust_linkable_library(&target));
        for operation in ["build", "check", "test", "clippy"] {
            let request =
                BuildRequest::from_cargo_args(&[operation, "--lib"], temporary.path(), None)
                    .unwrap();
            assert!(validate_crate_types(&target, true, &request, &package.name).is_ok());
        }
        target.crate_types.push("rlib".into());
        assert!(rust_linkable_library(&target));
        let request =
            BuildRequest::from_cargo_args(&["build", "--lib"], temporary.path(), None).unwrap();
        assert!(validate_crate_types(&target, true, &request, &package.name).is_ok());
        target.crate_types.push("staticlib".into());
        assert!(validate_crate_types(&target, true, &request, &package.name).is_err());
        assert!(validate_crate_types(&target, false, &request, &package.name).is_ok());
    }

    #[test]
    fn managed_module_embeds_pinned_patches_without_compiler_flag_repository_inputs() {
        let temporary = tempfile::tempdir().unwrap();
        write_rule_patches(temporary.path()).unwrap();
        let module = toolchain_module("1.98.0", "aarch64-apple-darwin", "aarch64-apple-darwin");
        assert!(module.contains("single_version_override"));
        assert!(module.contains("patch_strip = 1"));
        assert!(!module.contains("extra_rustc_flags"));
        assert!(!module.contains("extra_exec_rustc_flags"));
        for (name, contents) in RULE_PATCHES {
            assert!(module.contains(&format!("//:{name}")));
            assert_eq!(
                fs::read_to_string(temporary.path().join(name)).unwrap(),
                contents
            );
        }
        assert_eq!(
            toolchain_module("1.98.0", "aarch64-apple-darwin", "aarch64-apple-darwin"),
            module
        );
        let cross = toolchain_module("1.98.0", "aarch64-apple-darwin", "x86_64-apple-darwin");
        assert!(cross.contains("extra_target_triples = [\"x86_64-apple-darwin\"]"));
    }

    #[test]
    fn all_targets_does_not_silently_drop_benchmarks() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("benches")).unwrap();
        fs::write(temp.path().join("benches/custom.rs"), "fn main(){}").unwrap();
        let package = fixture_package(
            temp.path(),
            "[package]\nname='app'\nversion='0.1.0'\n[[bench]]\nname='custom'\nharness=false\n",
        );
        let all =
            BuildRequest::from_cargo_args(&["build", "--all-targets"], temp.path(), None).unwrap();
        let error = validate_selected_target_harnesses(&package, &all, &[]).unwrap_err();
        assert!(error.to_string().contains("benchmark target 'custom'"));
        let library =
            BuildRequest::from_cargo_args(&["build", "--lib"], temp.path(), None).unwrap();
        validate_selected_target_harnesses(&package, &library, &[]).unwrap();
    }
    #[test]
    fn selected_custom_harnesses_are_rejected_without_affecting_library_builds() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("tests")).unwrap();
        fs::write(temp.path().join("tests/custom.rs"), "fn main(){}").unwrap();
        let package = fixture_package(
            temp.path(),
            "[package]\nname='app'\nversion='0.1.0'\n[lib]\nharness=false\n[[test]]\nname='custom'\nharness=false\n",
        );
        let library =
            BuildRequest::from_cargo_args(&["build", "--lib"], temp.path(), None).unwrap();
        validate_selected_target_harnesses(&package, &library, &[]).unwrap();
        for args in [vec!["test", "--lib"], vec!["build", "--test", "custom"]] {
            let request = BuildRequest::from_cargo_args(&args, temp.path(), None).unwrap();
            assert!(
                validate_selected_target_harnesses(&package, &request, &[])
                    .unwrap_err()
                    .to_string()
                    .contains("harness=false")
            );
        }
    }
    #[test]
    fn cargo_package_environment_preserves_resolved_workspace_metadata() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[workspace]\nmembers=['app']\n[workspace.package]\nversion='2.3.4-beta.5+meta'\nauthors=['A','B']\ndescription='Inherited description'\nhomepage='https://example.com'\nrepository='https://example.com/repo'\nlicense='MIT'\nreadme='README.md'\nrust-version='1.85'\n").unwrap();
        fs::write(temp.path().join("README.md"), "workspace readme").unwrap();
        let package = fixture_package(
            &temp.path().join("app"),
            "[package]\nname='app'\nversion.workspace=true\nauthors.workspace=true\ndescription.workspace=true\nhomepage.workspace=true\nrepository.workspace=true\nlicense.workspace=true\nreadme.workspace=true\nrust-version.workspace=true\n",
        );
        let env = cargo_package_env(&package);
        for (key, value) in [
            ("VERSION", "2.3.4-beta.5+meta"),
            ("VERSION_MAJOR", "2"),
            ("VERSION_MINOR", "3"),
            ("VERSION_PATCH", "4"),
            ("VERSION_PRE", "beta.5"),
            ("AUTHORS", "A:B"),
            ("DESCRIPTION", "Inherited description"),
            ("HOMEPAGE", "https://example.com"),
            ("REPOSITORY", "https://example.com/repo"),
            ("LICENSE", "MIT"),
            ("LICENSE_FILE", ""),
            ("README", "../README.md"),
            ("RUST_VERSION", "1.85"),
        ] {
            assert_eq!(env[&format!("CARGO_PKG_{key}")], value);
        }
    }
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
    fn nested_target_modules_are_preserved_but_package_build_outputs_are_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let mirror = temp.path().join("mirror");
        let index = temp.path().join("inventory.json");
        fs::create_dir_all(source.join("src/target/nested")).unwrap();
        fs::create_dir_all(source.join("target/build")).unwrap();
        fs::write(source.join("src/lib.rs"), "mod target;").unwrap();
        fs::write(source.join("src/target/mod.rs"), "mod nested;").unwrap();
        fs::write(
            source.join("src/target/nested/mod.rs"),
            "pub const DIRECTORY:&str=env!(\"CARGO_MANIFEST_DIR\");",
        )
        .unwrap();
        fs::write(source.join("target/build/generated.rs"), "build output").unwrap();
        fs::write(
            &index,
            r#"{"schema_version":1,"exclusions":[],"directories":{}}"#,
        )
        .unwrap();
        let mut inventory = MirrorInventory::load(&index, &[]);
        assert_eq!(inventory.schema_version, 2);
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert_eq!(
            fs::read_to_string(mirror.join("src/target/mod.rs")).unwrap(),
            "mod nested;"
        );
        assert!(mirror.join("src/target/nested/mod.rs").exists());
        assert!(!mirror.join("target").exists());
        assert!(source_uses_manifest_directory(&mirror));
        inventory.save(&index);
        let mut inventory = MirrorInventory::load(&index, &[]);
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        fs::write(source.join("src/target/new.rs"), "new target module").unwrap();
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert!(mirror.join("src/target/new.rs").exists());
    }
    #[test]
    fn explicit_example_tests_only_select_the_harness_and_defaults_compile_opt_out_examples() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "[package]\nname='example-selection'\nversion='0.1.0'\n[[example]]\nname='demo'\npath='src/lib.rs'\ntest=false\n",
        );
        let example = package
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "example"))
            .unwrap();
        let explicit =
            BuildRequest::from_cargo_args(&["test", "--example", "demo"], temp.path(), None)
                .unwrap();
        assert!(!select_target(&explicit, example, false));
        assert!(selected_unit_harness(&explicit, example));
        let default = BuildRequest::from_cargo_args(&["test"], temp.path(), None).unwrap();
        assert!(select_target(&default, example, false));
        assert!(!selected_unit_harness(&default, example));
        let only_library =
            BuildRequest::from_cargo_args(&["test", "--lib"], temp.path(), None).unwrap();
        assert!(!select_target(&only_library, example, false));
    }
    #[test]
    fn proc_macro_test_dev_dependencies_are_rejected_before_emitting_wrong_contexts() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("dev/src")).unwrap();
        fs::write(temp.path().join("dev/src/lib.rs"), "").unwrap();
        fs::write(
            temp.path().join("dev/Cargo.toml"),
            "[package]\nname='dev-helper'\nversion='0.1.0'\n",
        )
        .unwrap();
        let package = fixture_package(
            temp.path(),
            "[package]\nname='macro-selection'\nversion='0.1.0'\n[workspace]\n[lib]\nproc-macro=true\n[dev-dependencies]\ndev-helper={path='dev'}\n",
        );
        let test = BuildRequest::from_cargo_args(&["test", "--lib"], temp.path(), None).unwrap();
        assert!(
            validate_selected_target_harnesses(&package, &test, &[])
                .unwrap_err()
                .to_string()
                .contains("XTASK_BUILD_BACKEND=cargo")
        );
        let build = BuildRequest::from_cargo_args(&["build", "--lib"], temp.path(), None).unwrap();
        validate_selected_target_harnesses(&package, &build, &[]).unwrap();
    }
    #[test]
    fn disabled_binary_targets_are_not_declared_for_integration_tests() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "[package]\nname='binary-selection'\nversion='0.1.0'\n[features]\ncli=[]\n[[bin]]\nname='cli'\npath='src/lib.rs'\nrequired-features=['cli']\n",
        );
        let binary = package
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "bin"))
            .unwrap();
        assert!(!target_enabled(binary, &[]));
        assert!(target_enabled(binary, &["cli".into()]));
    }
    #[test]
    fn cached_mirrors_refresh_live_files_nested_membership_and_destination_damage() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let mirror = temp.path().join("mirror");
        let index = temp.path().join("inventory.json");
        fs::create_dir_all(source.join("src/nested")).unwrap();
        fs::write(source.join("src/lib.rs"), "pub const VALUE:u8=1;").unwrap();
        fs::write(source.join("src/nested/old.rs"), "old").unwrap();
        let mut inventory = MirrorInventory::load(&index, &[]);
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        inventory.save(&index);
        let mut inventory = MirrorInventory::load(&index, &[]);
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        // Editing an existing regular file leaves directory membership unchanged.
        // The cached mirror must nevertheless expose its current contents.
        fs::write(source.join("src/lib.rs"), "pub const VALUE:u8=2;").unwrap();
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert_eq!(
            fs::read_to_string(mirror.join("src/lib.rs")).unwrap(),
            "pub const VALUE:u8=2;"
        );
        fs::rename(
            source.join("src/nested/old.rs"),
            source.join("src/nested/renamed.rs"),
        )
        .unwrap();
        fs::write(source.join("src/new.rs"), "new").unwrap();
        fs::create_dir(source.join("src/created")).unwrap();
        fs::write(source.join("src/created/mod.rs"), "new directory").unwrap();
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert!(!mirror.join("src/nested/old.rs").exists());
        assert_eq!(
            fs::read_to_string(mirror.join("src/nested/renamed.rs")).unwrap(),
            "old"
        );
        assert!(mirror.join("src/new.rs").exists());
        assert!(mirror.join("src/created/mod.rs").exists());
        fs::remove_file(source.join("src/new.rs")).unwrap();
        fs::remove_dir_all(source.join("src/created")).unwrap();
        // Cached destination membership is also checked, so externally removed
        // links or injected files cannot survive a supposedly unchanged source.
        fs::remove_file(mirror.join("src/lib.rs")).unwrap();
        fs::write(mirror.join("src/injected.rs"), "stale").unwrap();
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert!(!mirror.join("src/new.rs").exists());
        assert!(!mirror.join("src/created").exists());
        assert!(!mirror.join("src/injected.rs").exists());
        assert!(mirror.join("src/lib.rs").exists());
        inventory.save(&index);
        let mut stale: serde_json::Value =
            serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        stale["schema_version"] = 999.into();
        fs::write(&index, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(MirrorInventory::load(&index, &[]).directories.is_empty());
        fs::write(&index, "incomplete inventory").unwrap();
        assert!(MirrorInventory::load(&index, &[]).directories.is_empty());
        assert!(
            MirrorInventory::load(&temp.path().join("missing"), &[])
                .directories
                .is_empty()
        );
    }
    #[cfg(unix)]
    #[test]
    fn cached_mirrors_resolve_retargeted_intermediate_source_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let mirror = temp.path().join("mirror");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("first"), "first").unwrap();
        fs::write(outside.join("second"), "second").unwrap();
        symlink(outside.join("first"), outside.join("current")).unwrap();
        symlink(outside.join("current"), source.join("resource.txt")).unwrap();
        let mut inventory = MirrorInventory::default();
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert_eq!(
            fs::read_to_string(mirror.join("resource.txt")).unwrap(),
            "first"
        );
        let unchanged_source_directory = directory_stamp(&source).unwrap();
        fs::remove_file(outside.join("current")).unwrap();
        symlink(outside.join("second"), outside.join("current")).unwrap();
        assert!(unchanged_source_directory == directory_stamp(&source).unwrap());
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert_eq!(
            fs::read_to_string(mirror.join("resource.txt")).unwrap(),
            "second"
        );
        // A direct source-link replacement also refreshes correctly.
        fs::remove_file(source.join("resource.txt")).unwrap();
        symlink(outside.join("first"), source.join("resource.txt")).unwrap();
        mirror_package_cached(&source, &mirror, &[], &mut inventory).unwrap();
        assert_eq!(
            fs::read_to_string(mirror.join("resource.txt")).unwrap(),
            "first"
        );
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
