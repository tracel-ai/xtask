use crate::{BuildOperation, BuildRequest};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Metadata {
    pub packages: Vec<Package>,
    pub workspace_members: Vec<String>,
    #[serde(default)]
    pub workspace_default_members: Vec<String>,
    pub workspace_root: PathBuf,
    pub resolve: Option<Resolve>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Package {
    pub name: String,
    pub version: String,
    pub id: String,
    pub source: Option<String>,
    pub manifest_path: PathBuf,
    pub edition: String,
    #[serde(default)]
    pub authors: Vec<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub repository: Option<String>,
    pub license: Option<String>,
    pub license_file: Option<String>,
    pub readme: Option<String>,
    pub rust_version: Option<String>,
    pub links: Option<String>,
    pub targets: Vec<Target>,
    pub dependencies: Vec<Dependency>,
    pub features: BTreeMap<String, Vec<String>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Target {
    pub name: String,
    pub kind: Vec<String>,
    pub crate_types: Vec<String>,
    pub src_path: PathBuf,
    #[serde(default)]
    pub test: bool,
    #[serde(default)]
    pub doctest: bool,
    #[serde(default, rename = "required-features")]
    pub required_features: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Dependency {
    pub name: String,
    pub source: Option<String>,
    pub req: String,
    pub kind: Option<String>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub uses_default_features: bool,
    #[serde(default)]
    pub features: Vec<String>,
    pub target: Option<String>,
    pub rename: Option<String>,
    pub path: Option<PathBuf>,
}
impl Dependency {
    pub fn alias(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }

    fn extern_name(&self, package: &Package) -> String {
        // Manifest keys activate optional dependencies, but an unrenamed Rust
        // dependency is imported under its library target name (xml-rs -> xml).
        // Explicit Cargo renames take precedence over that target name.
        self.rename
            .as_deref()
            .or_else(|| {
                package.targets.iter().find_map(|target| {
                    target
                        .kind
                        .iter()
                        .any(|kind| {
                            matches!(
                                kind.as_str(),
                                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
                            )
                        })
                        .then_some(target.name.as_str())
                })
            })
            .unwrap_or(&self.name)
            .replace('-', "_")
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Resolve {
    pub nodes: Vec<Node>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Node {
    pub id: String,
    pub deps: Vec<Edge>,
    pub features: Vec<String>,
    #[serde(default)]
    pub contexts: BTreeMap<CompilationContext, UnitNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CompilationContext {
    Target,
    Host,
}
impl CompilationContext {
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Host => "host",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UnitNode {
    pub features: Vec<String>,
    pub deps: Vec<Edge>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Edge {
    pub name: String,
    pub pkg: String,
    pub dep_kinds: Vec<DepKind>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DepKind {
    pub kind: Option<String>,
    pub target: Option<String>,
}

pub(crate) fn cargo_metadata(
    manifest: Option<&Path>,
    cwd: &Path,
    toolchain: Option<&str>,
    no_deps: bool,
    offline: bool,
) -> Result<Metadata> {
    cargo_metadata_for_platform(manifest, cwd, toolchain, no_deps, offline, None)
}

// The graph guard accepts user flags only when declared dependency predicates
// keep their unflagged truth values. Make discovery independent of inherited
// flags and API environment overrides, rather than resolving a different graph.
fn unflagged_dependency_query(command: &mut Command) {
    command
        .env_remove("RUSTFLAGS")
        .env("CARGO_ENCODED_RUSTFLAGS", "");
}

fn cargo_metadata_for_platform(
    manifest: Option<&Path>,
    cwd: &Path,
    toolchain: Option<&str>,
    no_deps: bool,
    offline: bool,
    platform: Option<&str>,
) -> Result<Metadata> {
    let mut command = Command::new("cargo");
    unflagged_dependency_query(&mut command);
    if let Some(toolchain) = toolchain {
        command.arg(format!("+{toolchain}"));
    }
    command.args(["metadata", "--format-version", "1"]);
    if let Some(manifest) = manifest {
        command.arg("--manifest-path").arg(manifest);
    }
    if let Some(platform) = platform {
        command.arg("--filter-platform").arg(platform);
    }
    if no_deps {
        command.arg("--no-deps");
    }
    if offline {
        command.arg("--offline");
    }
    let output = command
        .current_dir(cwd)
        .output()
        .context("running Cargo dependency discovery")?;
    if !output.status.success() {
        bail!(
            "Cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).context("reading Cargo metadata")
}

pub(crate) fn selected_packages<'a>(
    metadata: &'a Metadata,
    request: &BuildRequest,
) -> Result<Vec<&'a Package>> {
    let members: BTreeSet<_> = metadata.workspace_members.iter().collect();
    let mut result = vec![];
    let cwd = request
        .cwd
        .canonicalize()
        .unwrap_or_else(|_| request.cwd.clone());
    let nearest = metadata
        .packages
        .iter()
        .filter(|p| cwd.starts_with(p.manifest_path.parent().unwrap()))
        .max_by_key(|p| p.manifest_path.components().count());
    for package in &metadata.packages {
        if !members.contains(&package.id) {
            continue;
        }
        let selected = if request.workspace {
            true
        } else if !request.packages.is_empty() {
            request
                .packages
                .iter()
                .any(|pattern| pattern_matches(pattern, &package.name))
        } else if let Some(nearest) = nearest {
            nearest.id == package.id
        } else {
            metadata.workspace_default_members.contains(&package.id)
                || metadata.workspace_default_members.is_empty()
        };
        if selected
            && !request
                .excludes
                .iter()
                .any(|pattern| pattern_matches(pattern, &package.name))
        {
            result.push(package);
        }
    }
    for pattern in &request.packages {
        if !result.iter().any(|p| pattern_matches(pattern, &p.name)) {
            bail!("package selection '{pattern}' did not match a workspace member");
        }
    }
    if result.is_empty() {
        bail!("no workspace packages selected");
    }
    Ok(result)
}

pub(crate) fn pattern_matches(pattern: &str, value: &str) -> bool {
    // Cargo's commonly used wildcard selectors; brackets/question marks rejected.
    if !pattern.contains('*') {
        return pattern == value;
    }
    let parts: Vec<_> = pattern.split('*').collect();
    let mut rest = value;
    for (index, part) in parts.iter().enumerate() {
        if index == 0 {
            if !rest.starts_with(part) {
                return false;
            }
            rest = &rest[part.len()..];
        } else if let Some(at) = rest.find(part) {
            rest = &rest[at + part.len()..];
        } else {
            return false;
        }
    }
    pattern.ends_with('*') || rest.is_empty()
}

/// Resolve only the selected packages, avoiding features from unrelated workspace
/// members. The synthetic root lives outside the checkout and inherits lockfile
/// versions. Test dependencies are added explicitly because dependency packages'
/// dev-dependencies are otherwise excluded by Cargo.
pub(crate) fn resolve_selected(
    metadata: &Metadata,
    request: &BuildRequest,
    directory: &Path,
) -> Result<Metadata> {
    let mut rustc = Command::new("rustc");
    if let Some(toolchain) = &request.toolchain {
        rustc.arg(format!("+{toolchain}"));
    }
    let output = rustc.arg("-vV").current_dir(&request.cwd).output()?;
    if !output.status.success() {
        bail!("cannot discover the active Rust host for Cargo dependency resolution");
    }
    let version = String::from_utf8(output.stdout)?;
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .context("Rust compiler host triple missing")?;
    resolve_selected_for_target(
        metadata,
        request,
        directory,
        request.target.as_deref().unwrap_or(host),
    )
}

pub(crate) fn resolve_selected_for_target(
    metadata: &Metadata,
    request: &BuildRequest,
    directory: &Path,
    target: &str,
) -> Result<Metadata> {
    fs::create_dir_all(directory)?;
    // Cargo reports canonical manifest paths, including the manifests of
    // projected binary packages inside this generated workspace.
    let directory = directory.canonicalize()?;
    let directory = directory.as_path();
    let selected = selected_packages(metadata, request)?;
    let mut dependencies = toml::map::Map::new();
    let mut binary_projections = BTreeMap::new();
    // Cargo allows CLI features on an unselected workspace dependency, e.g.
    // `-p burn-nn --features burn-core/flex`. The synthetic root must retain
    // that request rather than silently dropping it. Only add feature roots
    // along unconditional, nonoptional normal workspace edges: adding a root
    // for a host-only or inactive dependency would change Cargo's contexts.
    let mut reachable: BTreeSet<String> = selected.iter().map(|p| p.name.clone()).collect();
    loop {
        let before = reachable.len();
        for package in &metadata.packages {
            if !reachable.contains(&package.name)
                || package
                    .targets
                    .iter()
                    .any(|t| t.kind.iter().any(|k| k == "proc-macro"))
            {
                continue;
            }
            for dependency in &package.dependencies {
                if dependency.kind.is_none()
                    && dependency.target.is_none()
                    && !dependency.optional
                    && metadata.packages.iter().any(|p| {
                        p.name == dependency.name
                            && dependency.path.as_deref() == p.manifest_path.parent()
                    })
                {
                    reachable.insert(dependency.name.clone());
                }
            }
        }
        if before == reachable.len() {
            break;
        }
    }
    let mut qualified: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for feature in &request.features {
        let Some((name, feature)) = feature.split_once('/') else {
            continue;
        };
        if selected.iter().any(|p| p.name == name) {
            continue;
        }
        let package = metadata.packages.iter().find(|p| p.name == name && reachable.contains(name))
            .with_context(|| format!("qualified feature '{name}/{feature}' requires a selected package or an unconditional normal workspace dependency; use XTASK_BUILD_BACKEND=cargo for other feature contexts"))?;
        ensure!(
            package.features.contains_key(feature),
            "feature '{feature}' is not defined by dependency '{name}'"
        );
        qualified
            .entry(name.into())
            .or_default()
            .insert(feature.into());
    }
    for package in &selected {
        let mut dep = toml::map::Map::new();
        dep.insert("package".into(), toml::Value::String(package.name.clone()));
        let dependency_path = if !package.targets.iter().any(|t| {
            t.kind
                .iter()
                .any(|k| matches!(k.as_str(), "lib" | "rlib" | "proc-macro" | "cdylib"))
        }) {
            let projection = directory.join("binary-roots").join(&package.name);
            project_binary_resolution(package, &projection)?;
            binary_projections.insert(projection.join("Cargo.toml"), (*package).clone());
            projection
        } else {
            package.manifest_path.parent().unwrap().to_owned()
        };
        dep.insert(
            "path".into(),
            toml::Value::String(dependency_path.display().to_string()),
        );
        dep.insert(
            "default-features".into(),
            toml::Value::Boolean(!request.no_default_features),
        );
        let features: Vec<_> = if request.all_features {
            package.features.keys().cloned().collect()
        } else {
            request
                .features
                .iter()
                .filter_map(|f| match f.split_once('/') {
                    Some((name, feature)) if name == package.name => Some(feature.to_owned()),
                    Some(_) => None,
                    None => Some(f.clone()),
                })
                .collect()
        };
        for feature in &features {
            if !package.features.contains_key(feature) {
                bail!(
                    "feature '{feature}' is not defined by selected package '{}'; qualify features as package/feature",
                    package.name
                );
            }
        }
        dep.insert(
            "features".into(),
            toml::Value::Array(features.into_iter().map(toml::Value::String).collect()),
        );
        dependencies.insert(
            format!("root_{}", dependencies.len()),
            toml::Value::Table(dep),
        );
        if request.operation == BuildOperation::Test
            || request.tests
            || request.all_targets
            || request.examples
            || !request.example_names.is_empty()
        {
            for dependency in &package.dependencies {
                if dependency.kind.as_deref() != Some("dev") {
                    continue;
                }
                if dependency.target.is_some() {
                    bail!(
                        "target-specific dev-dependency '{}' requires XTASK_BUILD_BACKEND=cargo until its Cargo test configuration can be represented",
                        dependency.name
                    );
                }
                dependencies.insert(
                    format!(
                        "dev_{}_{}",
                        sanitize(&package.name),
                        sanitize(dependency.alias())
                    ),
                    dependency_value(dependency)?,
                );
            }
        }
    }
    for (name, features) in qualified {
        let package = metadata.packages.iter().find(|p| p.name == name).unwrap();
        let path = package
            .manifest_path
            .parent()
            .unwrap()
            .display()
            .to_string();
        if let Some((_, existing)) = dependencies.iter_mut().find(|(_, dep)| {
            dep.get("package").and_then(toml::Value::as_str) == Some(name.as_str())
                && dep.get("path").and_then(toml::Value::as_str) == Some(path.as_str())
        }) {
            // The package may already be a selected crate's dev-dependency.
            // Cargo rejects depending on it again under a second root alias.
            let enabled = existing
                .as_table_mut()
                .unwrap()
                .entry("features")
                .or_insert_with(|| toml::Value::Array(Vec::new()))
                .as_array_mut()
                .unwrap();
            for feature in features {
                let feature = toml::Value::String(feature);
                if !enabled.contains(&feature) {
                    enabled.push(feature);
                }
            }
            continue;
        }
        let dep = toml::map::Map::from_iter([
            ("package".into(), toml::Value::String(name)),
            ("path".into(), toml::Value::String(path)),
            ("default-features".into(), toml::Value::Boolean(false)),
            (
                "features".into(),
                toml::Value::Array(features.into_iter().map(toml::Value::String).collect()),
            ),
        ]);
        dependencies.insert(
            format!("feature_root_{}", dependencies.len()),
            toml::Value::Table(dep),
        );
    }
    let mut package = toml::map::Map::new();
    package.insert(
        "name".into(),
        toml::Value::String("xtask-bazel-resolution".into()),
    );
    package.insert("version".into(), toml::Value::String("0.0.0".into()));
    package.insert("edition".into(), toml::Value::String("2021".into()));
    let mut workspace = toml::map::Map::new();
    workspace.insert(
        "resolver".into(),
        toml::Value::String(workspace_resolver(&metadata.workspace_root)?),
    );
    let mut manifest = toml::map::Map::new();
    manifest.insert("package".into(), toml::Value::Table(package));
    manifest.insert("workspace".into(), toml::Value::Table(workspace));
    manifest.insert("dependencies".into(), toml::Value::Table(dependencies));
    // Preserve workspace patches that affect local or registry dependencies.
    let original: toml::Value = toml::from_str(&fs::read_to_string(
        metadata.workspace_root.join("Cargo.toml"),
    )?)?;
    if let Some(patches) = original.get("patch") {
        let mut patches = patches.clone();
        absolutize_patch_paths(&mut patches, &metadata.workspace_root);
        manifest.insert("patch".into(), patches);
    }
    write_if_changed(
        &directory.join("Cargo.toml"),
        &toml::to_string(&toml::Value::Table(manifest))?,
    )?;
    fs::create_dir_all(directory.join("src"))?;
    write_if_changed(&directory.join("src/lib.rs"), "")?;
    let lock = metadata.workspace_root.join("Cargo.lock");
    if lock.exists() {
        fs::copy(&lock, directory.join("Cargo.lock"))?;
    } else if request.locked {
        bail!("--locked requires a Cargo.lock in the source workspace");
    }
    // Metadata otherwise fetches dependencies of every target platform, even
    // when no selected action can use them. Cargo tree below still supplies
    // authoritative active features and rejects distinct compilation contexts.
    let mut resolved = cargo_metadata_for_platform(
        Some(&directory.join("Cargo.toml")),
        directory,
        request.toolchain.as_deref(),
        false,
        request.offline,
        Some(target),
    )?;
    // Cargo deduplicates package ID + features + CompileKind, and still prints
    // each incoming edge. An explicit target keeps Target(host-triple) distinct
    // from Host even when the two units have identical features. Expanding every
    // dependency path with --no-dedupe is exponential on large diamond graphs.
    // Retain each context's first expansion plus every reference edge instead.
    let mut tree = Command::new("cargo");
    unflagged_dependency_query(&mut tree);
    if let Some(toolchain) = &request.toolchain {
        tree.arg(format!("+{toolchain}"));
    }
    tree.args([
        "tree",
        "--prefix",
        "indent",
        "--charset",
        "ascii",
        "--color",
        "never",
        "--format",
        "|{p}|{f}|",
        "--edges",
        "normal,build",
        "--locked",
    ]);
    if request.offline {
        tree.arg("--offline");
    }
    tree.arg("--target").arg(target);
    let output = bounded_tree_output(
        tree.current_dir(directory),
        directory,
        Duration::from_secs(120),
        64 * 1024 * 1024,
        2 * 1024 * 1024,
        None,
    )
    .context("inspecting Cargo compilation feature contexts")?;
    if !output.status.success() {
        bail!(
            "Cargo compilation feature inspection failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    project_compilation_units(&mut resolved, &String::from_utf8(output.stdout)?)?;
    if lock.exists() {
        let pinned: toml::Value = toml::from_str(&fs::read_to_string(&lock)?)?;
        let entries = pinned
            .get("package")
            .and_then(toml::Value::as_array)
            .context("Cargo.lock packages missing")?;
        for package in resolved.packages.iter().filter(|p| p.source.is_some()) {
            if !entries.iter().any(|entry| {
                entry.get("name").and_then(toml::Value::as_str) == Some(&package.name)
                    && entry.get("version").and_then(toml::Value::as_str) == Some(&package.version)
                    && entry.get("source").and_then(toml::Value::as_str)
                        == package.source.as_deref()
            }) {
                bail!(
                    "resolved dependency '{} {}' is absent from the source Cargo.lock; run cargo update explicitly before using Bazel",
                    package.name,
                    package.version
                );
            }
        }
    }
    let mut remap = BTreeMap::new();
    for pkg in &mut resolved.packages {
        if let Some(original) = binary_projections.get(&pkg.manifest_path) {
            remap.insert(pkg.id.clone(), original.id.clone());
            *pkg = original.clone();
        }
    }
    for node in &mut resolved.resolve.as_mut().unwrap().nodes {
        if let Some(original) = remap.get(&node.id) {
            node.id = original.clone();
        }
        for edge in node
            .deps
            .iter_mut()
            .chain(node.contexts.values_mut().flat_map(|u| &mut u.deps))
        {
            if let Some(original) = remap.get(&edge.pkg) {
                edge.pkg = original.clone();
            }
        }
    }
    let root = resolved
        .packages
        .iter()
        .find(|p| {
            p.name == "xtask-bazel-resolution" && p.manifest_path == directory.join("Cargo.toml")
        })
        .context("missing synthetic root")?
        .id
        .clone();
    let root_node = resolved
        .resolve
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .find(|n| n.id == root)
        .unwrap()
        .clone();
    // Add dev edges back to their source package for generated test rules.
    if request.operation == BuildOperation::Test
        || request.tests
        || request.all_targets
        || request.examples
        || !request.example_names.is_empty()
    {
        for package in selected {
            let Some(node) = resolved
                .resolve
                .as_mut()
                .unwrap()
                .nodes
                .iter_mut()
                .find(|n| n.id == package.id)
            else {
                continue;
            };
            for dependency in &package.dependencies {
                if dependency.kind.as_deref() != Some("dev") {
                    continue;
                }
                let alias = format!(
                    "dev_{}_{}",
                    sanitize(&package.name),
                    sanitize(dependency.alias())
                );
                if let Some(edge) = root_node.deps.iter().find(|edge| edge.name == alias) {
                    let child = resolved
                        .packages
                        .iter()
                        .find(|package| package.id == edge.pkg)
                        .context("resolved dev dependency package missing")?;
                    let dev_edge = Edge {
                        name: dependency.extern_name(child),
                        pkg: edge.pkg.clone(),
                        dep_kinds: vec![DepKind {
                            kind: Some("dev".into()),
                            target: None,
                        }],
                    };
                    node.deps.push(dev_edge.clone());
                    // The synthetic root resolves dev dependencies in the same
                    // target configuration as tests/examples of this package.
                    let context = if package
                        .targets
                        .iter()
                        .any(|t| t.kind.iter().any(|k| k == "proc-macro"))
                    {
                        CompilationContext::Host
                    } else {
                        CompilationContext::Target
                    };
                    if let Some(unit) = node.contexts.get_mut(&context) {
                        unit.deps.push(dev_edge);
                    }
                }
            }
        }
    }
    resolved.packages.retain(|p| p.id != root);
    resolved
        .resolve
        .as_mut()
        .unwrap()
        .nodes
        .retain(|n| n.id != root);
    Ok(resolved)
}

#[cfg(unix)]
fn resolve_group_kill(candidates: &[PathBuf]) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    candidates
        .iter()
        .find(|path| {
            path.is_absolute()
                && fs::metadata(path).is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
        })
        .cloned()
        .context("an executable Unix kill utility is required before native feature inspection; use XTASK_BUILD_BACKEND=cargo")
}

// Deduplicated output is linear in active nodes/edges. File-backed capture
// avoids reader threads that could hang on inherited pipes after Cargo exits.
// Guard both elapsed time and bytes, then kill/reap the isolated process group.
fn bounded_tree_output(
    command: &mut Command,
    directory: &Path,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
    kill_candidates: Option<&[PathBuf]>,
) -> Result<Output> {
    #[cfg(not(unix))]
    {
        let _ = (
            command,
            directory,
            timeout,
            stdout_limit,
            stderr_limit,
            kill_candidates,
        );
        bail!(
            "native Cargo feature inspection requires Unix process groups; use XTASK_BUILD_BACKEND=cargo"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
        // Prefer standard locations, then PATH for Unix layouts such as NixOS.
        // Resolve and validate before spawning Cargo, so absent tools cannot
        // leave helpers running after a later timeout. Tests inject candidates
        // directly instead of mutating process-global PATH.
        let current_directory =
            std::env::current_dir().context("resolving Unix kill utility cwd")?;
        let candidates = kill_candidates.map(<[PathBuf]>::to_vec).unwrap_or_else(|| {
            let mut paths = vec![PathBuf::from("/bin/kill"), PathBuf::from("/usr/bin/kill")];
            if let Some(path) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&path).map(|entry| {
                    if entry.is_absolute() {
                        entry.join("kill")
                    } else {
                        current_directory.join(entry).join("kill")
                    }
                }));
            }
            paths
        });
        let group_kill = resolve_group_kill(&candidates)?;
        struct Captures {
            stdout: PathBuf,
            stderr: PathBuf,
        }
        impl Drop for Captures {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.stdout);
                let _ = fs::remove_file(&self.stderr);
            }
        }
        static NEXT_CAPTURE: AtomicU64 = AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let sequence = NEXT_CAPTURE.fetch_add(1, Ordering::Relaxed);
        let prefix = format!(".cargo-tree-{}-{nonce}-{sequence}", std::process::id());
        let captures = Captures {
            stdout: directory.join(format!("{prefix}.stdout")),
            stderr: directory.join(format!("{prefix}.stderr")),
        };
        let create = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        };
        command
            .process_group(0)
            .stdout(create(&captures.stdout)?)
            .stderr(create(&captures.stderr)?);
        let mut child = command.spawn()?;
        // Close the parent's capture descriptors; only subprocesses retain them.
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let started = Instant::now();
        let status: Result<_> = (|| loop {
            let stdout_bytes = fs::metadata(&captures.stdout)?.len();
            let stderr_bytes = fs::metadata(&captures.stderr)?.len();
            if stdout_bytes > stdout_limit as u64 || stderr_bytes > stderr_limit as u64 {
                let (stream, limit) = if stdout_bytes > stdout_limit as u64 {
                    ("stdout", stdout_limit)
                } else {
                    ("stderr", stderr_limit)
                };
                bail!(
                    "Cargo tree {stream} exceeded {limit} bytes; use XTASK_BUILD_BACKEND=cargo for this dependency graph"
                );
            }
            if started.elapsed() >= timeout {
                bail!(
                    "Cargo tree exceeded its {} second limit; use XTASK_BUILD_BACKEND=cargo for this dependency graph",
                    timeout.as_secs_f64()
                );
            }
            if let Some(status) = child.try_wait()? {
                break Ok(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        })();
        // Also tear down helpers after a successful parent exit: a wrapper can
        // exit while a background child still owns the capture descriptors.
        let group = format!("-{}", child.id());
        let group_result = Command::new(&group_kill)
            .args(["-KILL", "--", &group])
            .env("LC_ALL", "C")
            .output();
        // Exit can race with kill. Always wait to reap Cargo itself.
        let _ = child.kill();
        let _ = child.wait();
        let group_output = group_result.context("Cargo tree process-group teardown tool failed")?;
        if !group_output.status.success()
            && !String::from_utf8_lossy(&group_output.stderr)
                .to_ascii_lowercase()
                .contains("no such process")
        {
            bail!("Cargo tree process-group teardown failed; use XTASK_BUILD_BACKEND=cargo");
        }
        let read_capture = |path: &Path, limit: usize, stream: &str| -> Result<Vec<u8>> {
            let mut bytes = Vec::new();
            fs::File::open(path)?
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > limit {
                bail!(
                    "Cargo tree {stream} exceeded {limit} bytes; use XTASK_BUILD_BACKEND=cargo for this dependency graph"
                );
            }
            Ok(bytes)
        };
        Ok(Output {
            status: status?,
            stdout: read_capture(&captures.stdout, stdout_limit, "stdout")?,
            stderr: read_capture(&captures.stderr, stderr_limit, "stderr")?,
        })
    }
}

#[derive(Default)]
struct CargoUnits {
    features: BTreeMap<(String, CompilationContext), BTreeSet<String>>,
    edges: BTreeSet<(
        String,
        CompilationContext,
        String,
        CompilationContext,
        String,
    )>,
}
fn parse_compilation_units(output: &str) -> Result<CargoUnits> {
    struct Parent {
        name: String,
        context: CompilationContext,
        build_dependencies: bool,
    }
    let mut result = CargoUnits::default();
    let mut parents: Vec<Parent> = vec![];
    let mut expanded = BTreeSet::new();
    for line in output.lines().filter(|line| !line.is_empty()) {
        if let Some(prefix) = line.strip_suffix("[build-dependencies]") {
            if prefix.len() % 4 != 0 {
                bail!("Cargo tree build dependency indentation is inconsistent");
            }
            let depth = prefix.len() / 4;
            parents.truncate(depth + 1);
            let parent = parents
                .get_mut(depth)
                .context("Cargo tree build dependency parent missing")?;
            parent.build_dependencies = true;
            continue;
        }
        let (fields, suffix) = line
            .rsplit_once('|')
            .context("Cargo tree package terminator missing")?;
        let reference = match suffix.trim() {
            "" => false,
            "(*)" => true,
            suffix => bail!("unrecognized Cargo tree package suffix '{suffix}'"),
        };
        let (prefix_and_package, features) = fields
            .rsplit_once('|')
            .context("Cargo tree feature delimiter missing")?;
        // The package delimiter follows ASCII tree indentation, whose width is
        // exactly four characters per level (including the branch marker).
        let mut delimiter = 0;
        while ["    ", "|   ", "|-- ", "`-- "]
            .iter()
            .any(|segment| prefix_and_package[delimiter..].starts_with(segment))
        {
            delimiter += 4;
        }
        if !prefix_and_package[delimiter..].starts_with('|') {
            bail!("Cargo tree package delimiter missing: {line}");
        }
        let depth = delimiter / 4;
        if depth > parents.len() {
            bail!("Cargo tree dependency depths are inconsistent at depth {depth}: {line}");
        }
        parents.truncate(depth);
        let displayed = &prefix_and_package[delimiter + 1..];
        let proc_macro = displayed.contains(" (proc-macro)");
        let name = displayed.replace(" (proc-macro)", "");
        let context = if proc_macro
            || parents
                .last()
                .is_some_and(|p| p.context == CompilationContext::Host || p.build_dependencies)
        {
            CompilationContext::Host
        } else {
            CompilationContext::Target
        };
        if let Some(parent) = parents.last() {
            result.edges.insert((
                parent.name.clone(),
                parent.context,
                name.clone(),
                context,
                if parent.build_dependencies {
                    "build"
                } else {
                    "normal"
                }
                .into(),
            ));
        }
        let enabled: BTreeSet<_> = features
            .split(',')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect();
        if let Some(previous) = result
            .features
            .insert((name.clone(), context), enabled.clone())
        {
            if previous != enabled {
                bail!(
                    "package '{name}' has distinct feature sets within its {} compilation configuration",
                    context.suffix()
                );
            }
        }
        let key = (name.clone(), context);
        if reference {
            if !expanded.contains(&key) {
                bail!(
                    "Cargo tree referenced '{name}' before expanding its {} compilation configuration; use XTASK_BUILD_BACKEND=cargo",
                    context.suffix()
                );
            }
        } else {
            expanded.insert(key);
        }
        parents.push(Parent {
            name,
            context,
            build_dependencies: false,
        });
    }
    Ok(result)
}

fn project_compilation_units(metadata: &mut Metadata, output: &str) -> Result<()> {
    let units = parse_compilation_units(output)?;
    let mut active_names = BTreeMap::new();
    let mut active_ids = BTreeSet::new();
    for package in &metadata.packages {
        let prefix = format!("{} v{}", package.name, package.version);
        let names: BTreeSet<_> = units
            .features
            .keys()
            .filter(|(name, _)| {
                if package.source.is_none() {
                    name == &format!(
                        "{prefix} ({})",
                        package.manifest_path.parent().unwrap().display()
                    )
                } else if package
                    .source
                    .as_ref()
                    .is_some_and(|s| s.starts_with("registry+") || s.starts_with("sparse+"))
                {
                    name == &prefix
                } else {
                    let source = package
                        .source
                        .as_deref()
                        .unwrap()
                        .trim_start_matches("git+");
                    let reference = source.rsplit_once('#').map_or(source, |(url, _)| url);
                    name.starts_with(&format!("{prefix} ({reference}#"))
                }
            })
            .map(|(name, _)| name.clone())
            .collect();
        if names.is_empty() {
            continue;
        }
        if names.len() != 1 {
            bail!("package '{prefix}' has ambiguous Cargo source contexts");
        }
        active_names.insert(package.id.clone(), names.into_iter().next().unwrap());
        active_ids.insert(package.id.clone());
    }
    metadata.packages.retain(|p| active_ids.contains(&p.id));
    let packages: BTreeMap<_, _> = metadata
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let nodes = &mut metadata
        .resolve
        .as_mut()
        .context("Cargo resolution missing")?
        .nodes;
    nodes.retain(|n| active_ids.contains(&n.id));
    for node in nodes {
        let package = packages[&node.id.as_str()];
        let name = &active_names[&node.id];
        for context in [CompilationContext::Target, CompilationContext::Host] {
            let Some(features) = units.features.get(&(name.clone(), context)) else {
                continue;
            };
            let mut active_optional = features.clone();
            for feature in features {
                for item in package.features.get(feature).into_iter().flatten() {
                    if let Some(alias) = item.strip_prefix("dep:") {
                        active_optional.insert(alias.into());
                    } else if let Some((alias, _)) = item.split_once('/') {
                        if !alias.ends_with('?') {
                            active_optional.insert(alias.into());
                        }
                    }
                }
            }
            let mut deps = node.deps.clone();
            deps.retain_mut(|edge| {
                let Some(child) = packages.get(edge.pkg.as_str()) else {
                    return false;
                };
                let proc_macro = child
                    .targets
                    .iter()
                    .any(|t| t.kind.iter().any(|k| k == "proc-macro"));
                edge.dep_kinds.retain(|kind| {
                    let kind_name = kind.kind.as_deref().unwrap_or("normal");
                    let child_context = if kind_name == "build" || proc_macro {
                        CompilationContext::Host
                    } else {
                        context
                    };
                    units.edges.contains(&(
                        name.clone(),
                        context,
                        active_names[&edge.pkg].clone(),
                        child_context,
                        kind_name.into(),
                    )) && package.dependencies.iter().any(|dependency| {
                        dependency.name == child.name
                            && dependency.extern_name(child) == edge.name
                            && dependency.kind.as_deref().unwrap_or("normal") == kind_name
                            && dependency.target == kind.target
                            && (!dependency.optional
                                || active_optional.contains(dependency.alias()))
                    })
                });
                !edge.dep_kinds.is_empty()
            });
            node.contexts.insert(
                context,
                UnitNode {
                    features: features.iter().cloned().collect(),
                    deps,
                },
            );
        }
        node.features = node
            .contexts
            .get(&CompilationContext::Target)
            .or_else(|| node.contexts.get(&CompilationContext::Host))
            .context("active Cargo unit missing")?
            .features
            .clone();
        node.deps = node
            .contexts
            .values()
            .flat_map(|unit| unit.deps.iter().cloned())
            .fold(Vec::new(), |mut deps, edge| {
                if !deps.contains(&edge) {
                    deps.push(edge);
                }
                deps
            });
    }
    Ok(())
}

pub(crate) fn workspace_resolver(root: &Path) -> Result<String> {
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    if let Some(resolver) = manifest
        .get("workspace")
        .and_then(|w| w.get("resolver"))
        .or_else(|| manifest.get("package").and_then(|p| p.get("resolver")))
        .and_then(toml::Value::as_str)
    {
        return Ok(resolver.to_owned());
    }
    let edition = manifest
        .get("package")
        .and_then(|p| p.get("edition"))
        .and_then(toml::Value::as_str)
        .unwrap_or("2015");
    Ok(match edition {
        "2024" => "3",
        "2021" => "2",
        _ => "1",
    }
    .into())
}

fn project_binary_resolution(package: &Package, directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    write_if_changed(&directory.join("empty.rs"), "")?;
    let mut root = toml::map::Map::new();
    let mut pkg = toml::map::Map::new();
    for (key, value) in [
        ("name", &package.name),
        ("version", &package.version),
        ("edition", &package.edition),
    ] {
        pkg.insert(key.into(), toml::Value::String(value.clone()));
    }
    pkg.insert(
        "build".into(),
        package
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "custom-build"))
            .map(|t| toml::Value::String(t.src_path.display().to_string()))
            .unwrap_or(toml::Value::Boolean(false)),
    );
    root.insert("package".into(), toml::Value::Table(pkg));
    root.insert(
        "lib".into(),
        toml::Value::Table(toml::map::Map::from_iter([(
            "path".into(),
            toml::Value::String("empty.rs".into()),
        )])),
    );
    root.insert(
        "features".into(),
        toml::Value::Table(
            package
                .features
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        toml::Value::Array(v.iter().cloned().map(toml::Value::String).collect()),
                    )
                })
                .collect(),
        ),
    );
    for dep in &package.dependencies {
        let key = match dep.kind.as_deref() {
            Some("build") => "build-dependencies",
            Some("dev") => "dev-dependencies",
            _ => "dependencies",
        };
        let mut value = dependency_value(dep)?;
        if dep.optional {
            value
                .as_table_mut()
                .unwrap()
                .insert("optional".into(), toml::Value::Boolean(true));
        }
        let table = if let Some(target) = &dep.target {
            root.entry("target")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .unwrap()
                .entry(target.clone())
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .unwrap()
        } else {
            &mut root
        };
        table
            .entry(key)
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .unwrap()
            .insert(dep.alias().into(), value);
    }
    write_if_changed(
        &directory.join("Cargo.toml"),
        &toml::to_string(&toml::Value::Table(root))?,
    )
}

fn dependency_value(dep: &Dependency) -> Result<toml::Value> {
    let mut value = toml::map::Map::new();
    value.insert("package".into(), toml::Value::String(dep.name.clone()));
    value.insert(
        "default-features".into(),
        toml::Value::Boolean(dep.uses_default_features),
    );
    value.insert(
        "features".into(),
        toml::Value::Array(
            dep.features
                .iter()
                .cloned()
                .map(toml::Value::String)
                .collect(),
        ),
    );
    if let Some(path) = &dep.path {
        value.insert(
            "path".into(),
            toml::Value::String(path.display().to_string()),
        );
    } else if let Some(source) = &dep.source {
        set_source(&mut value, source, &dep.req)?;
    } else {
        value.insert("version".into(), toml::Value::String(dep.req.clone()));
    }
    Ok(toml::Value::Table(value))
}
pub(crate) fn set_source(
    value: &mut toml::map::Map<String, toml::Value>,
    source: &str,
    version: &str,
) -> Result<()> {
    if let Some(source) = source.strip_prefix("git+") {
        let (reference, revision) = source
            .rsplit_once('#')
            .map_or((source, None), |(url, rev)| (url, Some(rev)));
        let (url, query) = reference
            .split_once('?')
            .map_or((reference, None), |(url, query)| (url, Some(query)));
        value.insert("git".into(), toml::Value::String(url.into()));
        if let Some(revision) = revision {
            value.insert("rev".into(), toml::Value::String(revision.into()));
        } else if let Some(query) = query {
            for (key, reference) in query.split('&').filter_map(|p| p.split_once('=')) {
                if matches!(key, "rev" | "branch" | "tag") {
                    value.insert(
                        key.into(),
                        toml::Value::String(reference.replace("%2F", "/").replace("%2f", "/")),
                    );
                }
            }
        }
    } else if source.contains("crates.io") {
        value.insert("version".into(), toml::Value::String(version.into()));
    } else {
        bail!(
            "private registry '{source}' requires XTASK_BUILD_BACKEND=cargo; explicit registry mapping is not configured"
        );
    }
    Ok(())
}
fn absolutize_patch_paths(value: &mut toml::Value, root: &Path) {
    if let Some(table) = value.as_table_mut() {
        for (key, child) in table {
            if key == "path" {
                if let Some(path) = child.as_str() {
                    *child = toml::Value::String(root.join(path).display().to_string());
                }
            } else {
                absolutize_patch_paths(child, root);
            }
        }
    }
}
pub(crate) fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
pub(crate) fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    if fs::read_to_string(path).ok().as_deref() != Some(content) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
    }
    Ok(())
}

/// Detect the selected xtask package's reachable features without the unrelated
/// workspace feature union produced by normal `cargo metadata` resolution.
pub fn discover_bazel_feature(
    manifest: &Path,
    package: &str,
    toolchain: Option<&str>,
) -> Result<bool> {
    let mut host_cfg = None;
    let mut registry_bazel_intent = false;
    let path = find_static_manifest(manifest, package)?;
    let selected = static_package(&path)?;
    let mut packages = BTreeMap::from([(path, selected.clone())]);
    let mut pending = vec![(
        selected.manifest_path.clone(),
        BTreeSet::from(["default".to_owned()]),
    )];
    let mut visited: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    while let Some((path, incoming)) = pending.pop() {
        let first = !visited.contains_key(&path);
        let previous = visited.entry(path.clone()).or_default();
        let before = previous.len();
        previous.extend(incoming);
        if !first && previous.len() == before {
            continue;
        }
        let incoming = previous.clone();
        if !packages.contains_key(&path) {
            if !path.exists() {
                continue;
            } // Preserve legacy bootstrap error ownership.
            packages.insert(path.clone(), static_package(&path)?);
        }
        let current = packages
            .get(&path)
            .with_context(|| format!("package manifest {} missing", path.display()))?;
        if current.name == "tracel-xtask" && incoming.contains("bazel") {
            return Ok(true);
        }
        let mut dependencies = vec![];
        for dependency in &current.dependencies {
            if let Some(target) = &dependency.target {
                if host_cfg.is_none() {
                    host_cfg = Some(bootstrap_cfg(toolchain, manifest.parent().unwrap())?);
                }
                let (cfg, host) = host_cfg.as_ref().unwrap();
                if !crate::graph::cfg_matches(target, cfg, host) {
                    continue;
                }
            }
            dependencies.push(dependency);
        }
        let mut active: BTreeSet<String> = dependencies
            .iter()
            .filter(|d| d.kind.is_none() && !d.optional)
            .map(|d| d.alias().into())
            .collect();
        let mut features = incoming;
        let mut dependency_features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        loop {
            let before = (
                features.len(),
                active.len(),
                dependency_features
                    .values()
                    .map(BTreeSet::len)
                    .sum::<usize>(),
            );
            for feature in features.clone() {
                if let Some(items) = current.features.get(&feature) {
                    for item in items {
                        if let Some(alias) = item.strip_prefix("dep:") {
                            active.insert(alias.into());
                        } else if let Some((alias, feature)) = item.split_once('/') {
                            let weak = alias.ends_with('?');
                            let alias = alias.trim_end_matches('?');
                            if !weak {
                                active.insert(alias.into());
                            }
                            if active.contains(alias) {
                                dependency_features
                                    .entry(alias.into())
                                    .or_default()
                                    .insert(feature.into());
                            }
                        } else if current.features.contains_key(item) {
                            features.insert(item.clone());
                        } else {
                            active.insert(item.clone());
                        }
                    }
                }
            }
            if before
                == (
                    features.len(),
                    active.len(),
                    dependency_features
                        .values()
                        .map(BTreeSet::len)
                        .sum::<usize>(),
                )
            {
                break;
            }
        }
        if current.name == "tracel-xtask" && features.contains("bazel") {
            return Ok(true);
        }
        for dependency in dependencies {
            if dependency.kind.is_some() || !active.contains(dependency.alias()) {
                continue;
            }
            let mut selected = dependency_features
                .get(dependency.alias())
                .cloned()
                .unwrap_or_default();
            selected.extend(dependency.features.iter().cloned());
            if dependency.uses_default_features {
                selected.insert("default".into());
            }
            if dependency.name == "tracel-xtask" && selected.contains("bazel") {
                return Ok(true);
            }
            if let Some(path) = &dependency.path {
                pending.push((path.join("Cargo.toml"), selected));
            } else if selected.contains("bazel") {
                registry_bazel_intent = true;
            }
        }
    }
    if registry_bazel_intent {
        let discovery = cargo_metadata(
            Some(manifest),
            manifest.parent().unwrap(),
            toolchain,
            true,
            false,
        )?;
        let mut request = BuildRequest::from_cargo_args(
            &["build", "-p", package],
            manifest.parent().unwrap(),
            None,
        )?;
        request.toolchain = toolchain.map(str::to_owned);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "xtask-feature-discovery-{}-{nonce}",
            std::process::id()
        ));
        let resolved = resolve_selected(&discovery, &request, &directory);
        let _ = fs::remove_dir_all(directory);
        let resolved = resolved?;
        return Ok(resolved.packages.iter().any(|p| {
            p.name == "tracel-xtask"
                && resolved
                    .resolve
                    .as_ref()
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|n| n.id == p.id && n.features.iter().any(|f| f == "bazel"))
        }));
    }
    Ok(false)
}

fn bootstrap_cfg(toolchain: Option<&str>, cwd: &Path) -> Result<(BTreeSet<String>, String)> {
    let run = |args: &[&str]| -> Result<String> {
        let mut command = Command::new("rustc");
        if let Some(toolchain) = toolchain {
            command.arg(format!("+{toolchain}"));
        }
        let output = command.args(args).current_dir(cwd).output()?;
        if !output.status.success() {
            bail!(
                "cannot inspect bootstrap Rust target: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8(output.stdout)?)
    };
    let cfg = run(&["--print", "cfg"])?;
    let version = run(&["-vV"])?;
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .context("Rust host triple missing")?
        .to_owned();
    Ok((
        cfg.lines().map(|line| line.replace(' ', "")).collect(),
        host,
    ))
}

fn find_static_manifest(manifest: &Path, name: &str) -> Result<PathBuf> {
    let value: toml::Value = toml::from_str(&fs::read_to_string(manifest)?)?;
    if value
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        == Some(name)
    {
        return Ok(manifest.canonicalize()?);
    }
    let root = manifest.parent().context("manifest directory")?;
    if let Some(members) = value
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
    {
        for member in members.iter().filter_map(toml::Value::as_str) {
            let candidates = if member.contains('*') {
                let pattern = root.join(member);
                let parent = pattern.parent().unwrap_or(root).to_owned();
                fs::read_dir(&parent)
                    .map(|entries| {
                        entries
                            .filter_map(|e| e.ok())
                            .filter(|e| e.path().is_dir())
                            .map(|e| e.path())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            } else {
                vec![root.join(member)]
            };
            for candidate in candidates {
                let path = candidate.join("Cargo.toml");
                if !path.exists() {
                    continue;
                }
                let value: toml::Value = toml::from_str(&fs::read_to_string(&path)?)?;
                if value
                    .get("package")
                    .and_then(|p| p.get("name"))
                    .and_then(toml::Value::as_str)
                    == Some(name)
                {
                    return Ok(path.canonicalize()?);
                }
            }
        }
    }
    bail!("xtask package '{name}' not found")
}
fn static_package(manifest: &Path) -> Result<Package> {
    let root = manifest.parent().context("manifest directory")?;
    let value: toml::Value = toml::from_str(&fs::read_to_string(manifest)?)?;
    let package = value.get("package").context("package manifest expected")?;
    let name = package
        .get("name")
        .and_then(toml::Value::as_str)
        .context("package name")?
        .to_owned();
    let mut workspace_root = root.to_owned();
    let mut workspace = toml::Value::Table(Default::default());
    for ancestor in root.ancestors() {
        let candidate = ancestor.join("Cargo.toml");
        if !candidate.exists() {
            continue;
        }
        let candidate: toml::Value = toml::from_str(&fs::read_to_string(candidate)?)?;
        if let Some(w) = candidate.get("workspace") {
            workspace = w.clone();
            workspace_root = ancestor.to_owned();
            break;
        }
    }
    let mut dependencies = vec![];
    let mut add = |values: Option<&toml::Value>, target: Option<&str>| -> Result<()> {
        if let Some(values) = values.and_then(toml::Value::as_table) {
            for (alias, local) in values {
                let inherited = local
                    .get("workspace")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                let base = if inherited {
                    workspace
                        .get("dependencies")
                        .and_then(|d| d.get(alias))
                        .with_context(|| format!("workspace dependency '{alias}' not found"))?
                } else {
                    local
                };
                let depname = base
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(alias)
                    .to_owned();
                let mut features: Vec<String> = base
                    .get("features")
                    .and_then(toml::Value::as_array)
                    .map(|v| {
                        v.iter()
                            .filter_map(toml::Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if inherited {
                    features.extend(
                        local
                            .get("features")
                            .and_then(toml::Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(toml::Value::as_str)
                            .map(str::to_owned),
                    );
                }
                let path = base
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .map(|p| {
                        if inherited {
                            workspace_root.join(p)
                        } else {
                            root.join(p)
                        }
                    })
                    .map(|p| p.canonicalize().unwrap_or(p));
                dependencies.push(Dependency {
                    name: depname,
                    source: None,
                    req: String::new(),
                    kind: None,
                    optional: local
                        .get("optional")
                        .and_then(toml::Value::as_bool)
                        .unwrap_or(false),
                    uses_default_features: local
                        .get("default-features")
                        .or_else(|| base.get("default-features"))
                        .and_then(toml::Value::as_bool)
                        .unwrap_or(true),
                    features,
                    target: target.map(str::to_owned),
                    rename: Some(alias.clone()),
                    path,
                });
            }
        }
        Ok(())
    };
    add(value.get("dependencies"), None)?;
    // Cargo's platform-specific normal dependencies participate in feature
    // propagation; builds diagnose unsupported custom platform settings later.
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for (cfg, target) in targets {
            add(target.get("dependencies"), Some(cfg))?;
        }
    }
    let features = value
        .get("features")
        .and_then(toml::Value::as_table)
        .map(|features| {
            features
                .iter()
                .map(|(name, list)| {
                    (
                        name.clone(),
                        list.as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(toml::Value::as_str)
                            .map(str::to_owned)
                            .collect(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Package {
        name,
        version: String::new(),
        id: manifest.display().to_string(),
        source: None,
        manifest_path: manifest.to_owned(),
        edition: "2021".into(),
        authors: vec![],
        description: None,
        homepage: None,
        repository: None,
        license: None,
        license_file: None,
        readme: None,
        rust_version: None,
        links: None,
        targets: vec![],
        dependencies,
        features,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deduped_diamonds_preserve_all_edges_and_both_identical_parent_contexts() {
        let parsed = parse_compilation_units(concat!(
            "|root v0.1.0||\n",
            "|-- |bridge v0.1.0||\n",
            "|   `-- |leaf v0.1.0|application|\n",
            "|-- |left v0.1.0||\n",
            "|   `-- |bridge v0.1.0|| (*)\n",
            "|-- |right v0.1.0||\n",
            "|   `-- |bridge v0.1.0|| (*)\n",
            "|-- |macros v0.1.0 (proc-macro)||\n",
            "|   `-- |bridge v0.1.0||\n",
            "|       `-- |leaf v0.1.0|host|\n",
            "|-- |other_macros v0.1.0 (proc-macro)||\n",
            "|   `-- |bridge v0.1.0|| (*)\n",
            "[build-dependencies]\n",
            "`-- |bridge v0.1.0|| (*)\n",
        ))
        .unwrap();
        for context in [CompilationContext::Target, CompilationContext::Host] {
            assert!(parsed.features[&("bridge v0.1.0".into(), context)].is_empty());
            assert!(parsed.edges.contains(&(
                "bridge v0.1.0".into(),
                context,
                "leaf v0.1.0".into(),
                context,
                "normal".into(),
            )));
        }
        assert_eq!(
            parsed.features[&("leaf v0.1.0".into(), CompilationContext::Target)],
            BTreeSet::from(["application".into()])
        );
        assert_eq!(
            parsed.features[&("leaf v0.1.0".into(), CompilationContext::Host)],
            BTreeSet::from(["host".into()])
        );
        for parent in ["left", "right"] {
            assert!(parsed.edges.contains(&(
                format!("{parent} v0.1.0"),
                CompilationContext::Target,
                "bridge v0.1.0".into(),
                CompilationContext::Target,
                "normal".into(),
            )));
        }
        assert!(parsed.edges.contains(&(
            "other_macros v0.1.0".into(),
            CompilationContext::Host,
            "bridge v0.1.0".into(),
            CompilationContext::Host,
            "normal".into(),
        )));
        assert!(parsed.edges.contains(&(
            "root v0.1.0".into(),
            CompilationContext::Target,
            "bridge v0.1.0".into(),
            CompilationContext::Host,
            "build".into(),
        )));
    }

    #[test]
    fn deduped_reference_cannot_reuse_the_other_compilation_context() {
        let error = parse_compilation_units(concat!(
            "|root v0.1.0||\n",
            "|-- |bridge v0.1.0||\n",
            "|   `-- |leaf v0.1.0||\n",
            "`-- |macros v0.1.0 (proc-macro)||\n",
            "    `-- |bridge v0.1.0|| (*)\n",
        ))
        .err()
        .unwrap();
        assert!(error.to_string().contains("before expanding its host"));
    }

    #[test]
    fn deduped_reference_cannot_union_different_features() {
        let error = parse_compilation_units(concat!(
            "|root v0.1.0||\n",
            "|-- |leaf v0.1.0|a|\n",
            "`-- |leaf v0.1.0|b| (*)\n",
        ))
        .err()
        .unwrap();
        assert!(error.to_string().contains("distinct feature sets"));
    }

    #[cfg(unix)]
    #[test]
    fn group_kill_resolver_skips_missing_nonexecutables_and_directories() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let nonexecutable = root.join("not-executable");
        fs::write(&nonexecutable, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&nonexecutable, fs::Permissions::from_mode(0o600)).unwrap();
        let directory = root.join("directory");
        fs::create_dir(&directory).unwrap();
        let executable = root.join("kill");
        fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let candidates = [
            root.join("missing"),
            nonexecutable,
            directory,
            executable.clone(),
        ];
        assert_eq!(resolve_group_kill(&candidates).unwrap(), executable);
    }

    #[cfg(unix)]
    #[test]
    fn missing_group_kill_fails_before_spawning_cargo() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let nonexecutable = root.join("not-executable");
        fs::write(&nonexecutable, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&nonexecutable, fs::Permissions::from_mode(0o600)).unwrap();
        let marker = root.join("cargo-was-spawned");
        let mut command = Command::new("sh");
        command
            .args(["-c", "printf started > \"$1\"", "resolver-fixture"])
            .arg(&marker);
        let error = bounded_tree_output(
            &mut command,
            root,
            Duration::from_secs(5),
            1024,
            1024,
            Some(&[root.join("missing"), nonexecutable]),
        )
        .unwrap_err();
        assert!(error.to_string().contains("executable Unix kill utility"));
        assert!(
            !marker.exists(),
            "Cargo started before group teardown was available"
        );
        assert_eq!(
            fs::read_dir(root).unwrap().count(),
            1,
            "no capture files created before tool validation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_tree_output_terminates_and_reaps_timeouts() {
        let temporary = tempfile::tempdir().unwrap();
        let pid_file = temporary.path().join("pid");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "sleep 30 & printf '%s %s' $$ $! > \"$1\"; wait",
                "resolver-fixture",
            ])
            .arg(&pid_file);
        let started = Instant::now();
        let error = bounded_tree_output(
            &mut command,
            temporary.path(),
            Duration::from_millis(100),
            1024,
            1024,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("limit"));
        assert!(started.elapsed() < Duration::from_secs(5));
        if pid_file.exists() {
            let pids = fs::read_to_string(pid_file).unwrap();
            for pid in pids.split_whitespace() {
                let output = Command::new("ps")
                    .args(["-o", "stat=", "-p", pid])
                    .output()
                    .unwrap();
                let state = String::from_utf8(output.stdout).unwrap();
                assert!(
                    state.trim().is_empty() || state.trim().starts_with('Z'),
                    "resolver or inherited-handle child {pid} remained running: {state}"
                );
            }
            assert_eq!(
                fs::read_dir(temporary.path()).unwrap().count(),
                1,
                "capture files must be removed on failure"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_tree_output_terminates_inherited_handle_children_after_success() {
        let temporary = tempfile::tempdir().unwrap();
        let pid_file = temporary.path().join("pid");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "sleep 30 & printf '%s' $! > \"$1\"; exit 0",
                "resolver-fixture",
            ])
            .arg(&pid_file);
        let output = bounded_tree_output(
            &mut command,
            temporary.path(),
            Duration::from_secs(5),
            1024,
            1024,
            None,
        )
        .unwrap();
        assert!(output.status.success());
        let pid = fs::read_to_string(pid_file).unwrap();
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()
            .unwrap();
        let state = String::from_utf8(output.stdout).unwrap();
        assert!(
            state.trim().is_empty() || state.trim().starts_with('Z'),
            "inherited-handle child {pid} remained running: {state}"
        );
        assert_eq!(fs::read_dir(temporary.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_tree_output_terminates_on_output_limit_and_captures_both_streams() {
        let temporary = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "while :; do printf '0123456789abcdef'; done"]);
        let started = Instant::now();
        let error = bounded_tree_output(
            &mut command,
            temporary.path(),
            Duration::from_secs(5),
            1024,
            1024,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("stdout exceeded 1024"));
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'out'; printf 'err' >&2"]);
        let output = bounded_tree_output(
            &mut command,
            temporary.path(),
            Duration::from_secs(5),
            1024,
            1024,
            None,
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
        assert_eq!(fs::read_dir(temporary.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_binary_package_through_symlinked_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("consumer");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='app'\nversion='0.1.0'\n",
        )
        .unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();

        let cache = fixture.path().join("cache");
        fs::create_dir(&cache).unwrap();
        let alias = fixture.path().join("cache-alias");
        std::os::unix::fs::symlink(&cache, &alias).unwrap();

        let discovery = cargo_metadata(None, &root, None, true, true).unwrap();
        let request = BuildRequest::from_cargo_args(&["build", "--offline"], &root, None).unwrap();
        let resolved = resolve_selected(&discovery, &request, &alias.join("resolution")).unwrap();
        assert_eq!(resolved.packages.len(), 1);
        assert_eq!(resolved.packages[0].id, discovery.packages[0].id);
        assert_eq!(
            resolved.packages[0].manifest_path,
            root.join("Cargo.toml").canonicalize().unwrap()
        );
    }

    #[test]
    fn qualified_features_on_unselected_workspace_dependencies_are_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for name in ["app", "engine", "runtime"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['app','engine','runtime']\nresolver='2'\n",
        )
        .unwrap();
        fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nengine={path='../engine',default-features=false}\n").unwrap();
        fs::write(root.join("engine/Cargo.toml"), "[package]\nname='engine'\nversion='0.1.0'\n[features]\nflex=['dep:runtime']\ndefault=['unwanted']\nunwanted=[]\n[dependencies]\nruntime={path='../runtime',optional=true}\n").unwrap();
        fs::write(
            root.join("runtime/Cargo.toml"),
            "[package]\nname='runtime'\nversion='0.1.0'\n",
        )
        .unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request = BuildRequest::from_cargo_args(
            &[
                "test",
                "-p",
                "app",
                "--features",
                "engine/flex",
                "--offline",
            ],
            root,
            None,
        )
        .unwrap();
        let resolved = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap();
        let engine = resolved
            .packages
            .iter()
            .find(|p| p.name == "engine")
            .unwrap();
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == engine.id)
            .unwrap();
        assert!(node.features.iter().any(|f| f == "flex"));
        assert!(!node.features.iter().any(|f| f == "unwanted"));
        assert!(resolved.packages.iter().any(|p| p.name == "runtime"));
        let app = root.join("app/Cargo.toml");
        fs::write(
            &app,
            fs::read_to_string(&app).unwrap()
                + "[dev-dependencies]\nengine={path='../engine',default-features=false}\n",
        )
        .unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let with_dev = resolve_selected(&discovery, &request, &root.join("resolved-dev")).unwrap();
        let engine = with_dev
            .packages
            .iter()
            .find(|p| p.name == "engine")
            .unwrap();
        assert!(
            with_dev
                .resolve
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|n| n.id == engine.id)
                .unwrap()
                .features
                .iter()
                .any(|f| f == "flex")
        );
        let mut invalid = request;
        invalid.features = vec!["runtime/nonexistent".into()];
        assert!(
            resolve_selected(&discovery, &invalid, &root.join("invalid"))
                .unwrap_err()
                .to_string()
                .contains("qualified feature")
        );
    }

    #[test]
    fn ascii_tree_branches_preserve_host_features_and_build_edges() {
        let parsed = parse_compilation_units("|root v0.1.0||\n|-- |flags v0.1.0|target|\n|   `-- |leaf v0.1.0||\n|-- |macros v0.1.0 (proc-macro)||\n|   `-- |flags v0.1.0|host|\n|       `-- |leaf v0.1.0||\n`-- |app v0.1.0||\n    [build-dependencies]\n    `-- |flags v0.1.0|host|\n        `-- |leaf v0.1.0||\n").unwrap();
        assert_eq!(
            parsed.features[&("flags v0.1.0".into(), CompilationContext::Target)],
            BTreeSet::from(["target".into()])
        );
        assert_eq!(
            parsed.features[&("flags v0.1.0".into(), CompilationContext::Host)],
            BTreeSet::from(["host".into()])
        );
        assert!(parsed.edges.contains(&(
            "app v0.1.0".into(),
            CompilationContext::Target,
            "flags v0.1.0".into(),
            CompilationContext::Host,
            "build".into()
        )));
        assert!(parsed.edges.contains(&(
            "flags v0.1.0".into(),
            CompilationContext::Host,
            "leaf v0.1.0".into(),
            CompilationContext::Host,
            "normal".into()
        )));
    }
    #[test]
    fn inactive_optional_alias_does_not_keep_a_normal_edge_active_as_build_dependency() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['consumer','app','flags']\nresolver='2'\n",
        )
        .unwrap();
        for name in ["consumer", "app", "flags"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(root.join("consumer/Cargo.toml"), "[package]\nname='consumer'\nversion='0.1.0'\n[dependencies]\napp={path='../app'}\n[target.'cfg(any())'.dependencies]\napp={path='../app',features=['b']}\n").unwrap();
        fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nextra={package='flags',path='../flags',optional=true,default-features=false}\n[build-dependencies]\nextra={package='flags',path='../flags',features=['a'],default-features=false}\n[features]\nb=['dep:extra']\n").unwrap();
        fs::write(root.join("app/build.rs"), "fn main(){}").unwrap();
        fs::write(
            root.join("flags/Cargo.toml"),
            "[package]\nname='flags'\nversion='0.1.0'\n[features]\na=[]\n",
        )
        .unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "-p", "consumer", "--offline"], root, None)
                .unwrap();
        let resolved = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap();
        let app = resolved.packages.iter().find(|p| p.name == "app").unwrap();
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == app.id)
            .unwrap();
        assert!(!node.features.iter().any(|f| f == "b"));
        let extra = node.deps.iter().find(|d| d.name == "extra").unwrap();
        assert_eq!(extra.dep_kinds.len(), 1);
        assert_eq!(extra.dep_kinds[0].kind.as_deref(), Some("build"));
    }
    #[test]
    fn dependency_queries_override_ambient_compiler_flags_without_global_env_changes() {
        let mut command = Command::new("not-executed");
        command
            .env("RUSTFLAGS", "--cfg=old")
            .env("CARGO_ENCODED_RUSTFLAGS", "--cfg=old")
            .env("RUSTUP_TOOLCHAIN", "stable");
        unflagged_dependency_query(&mut command);
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "RUSTFLAGS" && value.is_none())
        );
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "CARGO_ENCODED_RUSTFLAGS"
                    && value == Some(std::ffi::OsStr::new("")))
        );
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "RUSTUP_TOOLCHAIN"
                    && value == Some(std::ffi::OsStr::new("stable")))
        );
    }

    #[test]
    fn explicit_rlib_uses_its_original_library_manifest_for_resolution() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn selected() {}\n").unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='explicit-rlib'\nversion='0.1.0'\nedition='2021'\n[lib]\ncrate-type=['rlib']\n[features]\ndefault=['chosen']\nchosen=[]\n[workspace]\n",
        )
        .unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "--lib", "--offline"], root, None).unwrap();
        let resolution = root.join("resolved");
        let resolved = resolve_selected(&discovery, &request, &resolution).unwrap();
        let package = resolved
            .packages
            .iter()
            .find(|p| p.name == "explicit-rlib")
            .unwrap();
        assert_eq!(
            package.manifest_path,
            root.join("Cargo.toml").canonicalize().unwrap()
        );
        assert_eq!(package.targets[0].kind, ["rlib"]);
        assert!(!resolution.join("binary-roots").exists());
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == package.id)
            .unwrap();
        assert!(node.features.iter().any(|feature| feature == "chosen"));
    }

    #[test]
    fn cdylib_workspace_root_and_dependency_share_one_cargo_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['sdk','consumer']\nresolver='2'\n",
        )
        .unwrap();
        for name in ["sdk", "consumer"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(root.join("sdk/Cargo.toml"), "[package]\nname='sdk'\nversion='0.1.0'\n[lib]\ncrate-type=['cdylib']\n[features]\nchosen=[]\n").unwrap();
        fs::write(root.join("consumer/Cargo.toml"), "[package]\nname='consumer'\nversion='0.1.0'\n[dependencies]\nsdk={path='../sdk',features=['chosen']}\n").unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "--workspace", "--offline"], root, None)
                .unwrap();
        let resolution = root.join("resolved");
        let resolved = resolve_selected(&discovery, &request, &resolution).unwrap();
        let packages: Vec<_> = resolved
            .packages
            .iter()
            .filter(|p| p.name == "sdk")
            .collect();
        assert_eq!(packages.len(), 1);
        assert_eq!(
            packages[0].manifest_path,
            root.join("sdk/Cargo.toml").canonicalize().unwrap()
        );
        assert!(!resolution.join("binary-roots/sdk").exists());
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == packages[0].id)
            .unwrap();
        assert!(node.features.iter().any(|f| f == "chosen"));
    }

    #[test]
    fn resolution_preserves_library_target_names_and_explicit_renames() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let members = ["xml-rs", "app", "renamed-app", "dev-app", "build-app"];
        fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nmembers={members:?}\nresolver='2'\n"),
        )
        .unwrap();
        for name in members {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(
            root.join("xml-rs/Cargo.toml"),
            "[package]\nname='xml-rs'\nversion='0.1.0'\n[lib]\nname='xml'\n",
        )
        .unwrap();
        fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nxml-rs={path='../xml-rs',optional=true}\n[features]\ndefault=['dep:xml-rs']\n").unwrap();
        fs::write(root.join("renamed-app/Cargo.toml"), "[package]\nname='renamed-app'\nversion='0.1.0'\n[dependencies]\ncustom-xml={package='xml-rs',path='../xml-rs'}\n").unwrap();
        fs::write(root.join("dev-app/Cargo.toml"), "[package]\nname='dev-app'\nversion='0.1.0'\n[dev-dependencies]\nxml-rs={path='../xml-rs'}\n").unwrap();
        fs::write(root.join("build-app/Cargo.toml"), "[package]\nname='build-app'\nversion='0.1.0'\n[build-dependencies]\nxml-rs={path='../xml-rs'}\n").unwrap();
        fs::write(root.join("build-app/build.rs"), "fn main() {}\n").unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        for (name, operation, expected_name, kind) in [
            ("app", "build", "xml", None),
            ("renamed-app", "build", "custom_xml", None),
            ("dev-app", "test", "xml", Some("dev")),
            ("build-app", "build", "xml", Some("build")),
        ] {
            let request =
                BuildRequest::from_cargo_args(&[operation, "-p", name, "--offline"], root, None)
                    .unwrap();
            let resolved =
                resolve_selected(&discovery, &request, &root.join(format!("resolved-{name}")))
                    .unwrap();
            let package_id = &resolved
                .packages
                .iter()
                .find(|p| p.name == name)
                .unwrap()
                .id;
            let node = resolved
                .resolve
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|node| &node.id == package_id)
                .unwrap();
            let edges = &node.contexts[&CompilationContext::Target].deps;
            assert_eq!(edges.len(), 1, "dependency edge for {name}: {edges:?}");
            assert_eq!(edges[0].name, expected_name, "extern name for {name}");
            assert_eq!(edges[0].dep_kinds[0].kind.as_deref(), kind);
        }
    }

    #[test]
    fn resolution_preserves_deduped_diamond_adjacency() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        const LAYERS: usize = 12;
        let mut members = vec!["app".to_owned(), "leaf".to_owned()];
        for level in 0..LAYERS {
            for side in ["left", "right"] {
                members.push(format!("layer_{level}_{side}"));
            }
        }
        fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nmembers={members:?}\nresolver='2'\n"),
        )
        .unwrap();
        for name in &members {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(
            root.join("leaf/Cargo.toml"),
            "[package]\nname='leaf'\nversion='0.1.0'\n",
        )
        .unwrap();
        for level in 0..LAYERS {
            for side in ["left", "right"] {
                let name = format!("layer_{level}_{side}");
                let dependencies = if level == 0 {
                    "leaf={path='../leaf'}\n".to_owned()
                } else {
                    let previous = level - 1;
                    format!(
                        "layer_{previous}_left={{path='../layer_{previous}_left'}}\nlayer_{previous}_right={{path='../layer_{previous}_right'}}\n"
                    )
                };
                fs::write(
                    root.join(&name).join("Cargo.toml"),
                    format!(
                        "[package]\nname='{name}'\nversion='0.1.0'\n[dependencies]\n{dependencies}"
                    ),
                )
                .unwrap();
            }
        }
        let last = LAYERS - 1;
        fs::write(root.join("app/Cargo.toml"), format!("[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nlayer_{last}_left={{path='../layer_{last}_left'}}\nlayer_{last}_right={{path='../layer_{last}_right'}}\n")).unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "-p", "app", "--offline"], root, None)
                .unwrap();
        let resolved = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap();
        assert_eq!(resolved.packages.len(), 2 * LAYERS + 2);
        let nodes = &resolved.resolve.as_ref().unwrap().nodes;
        assert_eq!(nodes.len(), 2 * LAYERS + 2);
        assert_eq!(
            nodes
                .iter()
                .map(|node| node.contexts[&CompilationContext::Target].deps.len())
                .sum::<usize>(),
            4 * LAYERS
        );
        assert!(nodes.iter().all(|node| node.contexts.len() == 1));
    }

    #[test]
    fn resolution_keeps_identical_parent_features_separate_across_host_target_diamonds() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let names = ["app", "bridge", "leaf", "left", "right", "macros"];
        fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nmembers={names:?}\nresolver='2'\n"),
        )
        .unwrap();
        for name in names {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nbridge={path='../bridge'}\nleft={path='../left'}\nright={path='../right'}\nleaf={path='../leaf',features=['application']}\nmacros={path='../macros'}\n[build-dependencies]\nbridge={path='../bridge'}\nleaf={path='../leaf',features=['host']}\n").unwrap();
        fs::write(root.join("app/build.rs"), "fn main(){}").unwrap();
        fs::write(
            root.join("leaf/Cargo.toml"),
            "[package]\nname='leaf'\nversion='0.1.0'\n[features]\napplication=[]\nhost=[]\n",
        )
        .unwrap();
        fs::write(
            root.join("bridge/Cargo.toml"),
            "[package]\nname='bridge'\nversion='0.1.0'\n[dependencies]\nleaf={path='../leaf'}\n",
        )
        .unwrap();
        fs::write(root.join("macros/Cargo.toml"), "[package]\nname='macros'\nversion='0.1.0'\n[lib]\nproc-macro=true\n[dependencies]\nbridge={path='../bridge'}\nleaf={path='../leaf',features=['host']}\n").unwrap();
        for name in ["left", "right"] {
            fs::write(root.join(name).join("Cargo.toml"), format!("[package]\nname='{name}'\nversion='0.1.0'\n[dependencies]\nbridge={{path='../bridge'}}\n")).unwrap();
        }
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "-p", "app", "--offline"], root, None)
                .unwrap();
        let resolved = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap();
        let package = |name: &str| resolved.packages.iter().find(|p| p.name == name).unwrap();
        let node = |name: &str| {
            resolved
                .resolve
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|n| n.id == package(name).id)
                .unwrap()
        };
        let bridge = node("bridge");
        assert_eq!(bridge.contexts.len(), 2);
        for context in [CompilationContext::Target, CompilationContext::Host] {
            assert!(bridge.contexts[&context].features.is_empty());
            assert_eq!(bridge.contexts[&context].deps[0].pkg, package("leaf").id);
        }
        assert_eq!(
            node("leaf").contexts[&CompilationContext::Target].features,
            ["application"]
        );
        assert_eq!(
            node("leaf").contexts[&CompilationContext::Host].features,
            ["host"]
        );
        for name in ["left", "right"] {
            assert_eq!(
                node(name).contexts[&CompilationContext::Target].deps[0].pkg,
                package("bridge").id
            );
        }
        assert!(
            node("macros").contexts[&CompilationContext::Host]
                .deps
                .iter()
                .any(|edge| edge.pkg == package("bridge").id)
        );
        assert!(
            node("app").contexts[&CompilationContext::Target]
                .deps
                .iter()
                .any(|edge| edge.pkg == package("bridge").id
                    && edge
                        .dep_kinds
                        .iter()
                        .any(|kind| kind.kind.as_deref() == Some("build")))
        );
    }

    #[test]
    fn resolution_preserves_distinct_host_target_features() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['app','flags']\nresolver='2'\n",
        )
        .unwrap();
        for name in ["app", "flags"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nflags={path='../flags',features=['a']}\n[build-dependencies]\nflags={path='../flags',features=['b']}\n").unwrap();
        fs::write(root.join("app/build.rs"), "fn main(){}").unwrap();
        fs::write(
            root.join("flags/Cargo.toml"),
            "[package]\nname='flags'\nversion='0.1.0'\n[features]\na=[]\nb=[]\n",
        )
        .unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "-p", "app", "--offline"], root, None)
                .unwrap();
        let resolved = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap();
        let flags = resolved
            .packages
            .iter()
            .find(|p| p.name == "flags")
            .unwrap();
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == flags.id)
            .unwrap();
        assert_eq!(node.contexts[&CompilationContext::Target].features, ["a"]);
        assert_eq!(node.contexts[&CompilationContext::Host].features, ["b"]);
        let app = resolved.packages.iter().find(|p| p.name == "app").unwrap();
        let app_node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == app.id)
            .unwrap();
        let edges = &app_node.contexts[&CompilationContext::Target].deps;
        assert_eq!(edges.iter().flat_map(|e| &e.dep_kinds).count(), 2);
    }
    #[test]
    fn resolution_projects_active_features_and_prunes_inactive_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['app','flags','inactive']\nresolver='2'\n",
        )
        .unwrap();
        for name in ["app", "flags", "inactive"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(root.join("app/Cargo.toml"), "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nflags={path='../flags',features=['a']}\n[target.'cfg(any())'.dependencies]\nflags={path='../flags',features=['b']}\ninactive={path='../inactive'}\n").unwrap();
        fs::write(
            root.join("flags/Cargo.toml"),
            "[package]\nname='flags'\nversion='0.1.0'\n[features]\na=[]\nb=[]\n",
        )
        .unwrap();
        fs::write(root.join("inactive/Cargo.toml"), "[package]\nname='inactive'\nversion='0.1.0'\n[dependencies]\nflags={path='../flags',features=['b']}\n").unwrap();
        let discovery = cargo_metadata(None, root, None, true, true).unwrap();
        let request =
            BuildRequest::from_cargo_args(&["build", "-p", "app", "--offline"], root, None)
                .unwrap();
        let resolved = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap();
        let flags = resolved
            .packages
            .iter()
            .find(|p| p.name == "flags")
            .unwrap();
        let node = resolved
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == flags.id)
            .unwrap();
        assert_eq!(node.features, ["a"]);
        assert!(!resolved.packages.iter().any(|p| p.name == "inactive"));
        assert!(resolved.resolve.as_ref().unwrap().nodes.iter().all(|n| {
            n.deps
                .iter()
                .all(|d| resolved.packages.iter().any(|p| p.id == d.pkg))
        }));
    }
    #[test]
    fn static_detection_handles_empty_feature_cycles_and_local_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("helper")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname='xtask'\nversion='1.0.0'\n[dependencies]\nhelper={path='helper',default-features=false}\n").unwrap();
        fs::write(root.join("helper/Cargo.toml"), "[package]\nname='helper'\nversion='1.0.0'\n[dependencies]\nxtask={path='..',default-features=false}\n").unwrap();
        assert!(!discover_bazel_feature(&root.join("Cargo.toml"), "xtask", None).unwrap());
        fs::write(root.join("Cargo.toml"), "[package]\nname='xtask'\nversion='1.0.0'\n[dependencies]\ntracel-xtask={path='helper'}\n").unwrap();
        fs::write(root.join("helper/Cargo.toml"), "[package]\nname='tracel-xtask'\nversion='1.0.0'\n[features]\ndefault=['cache']\ncache=['bazel']\nbazel=[]\n").unwrap();
        assert!(discover_bazel_feature(&root.join("Cargo.toml"), "xtask", None).unwrap());
    }
    #[test]
    fn static_detection_ignores_inactive_platform_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[package]\nname='xtask'\nversion='1.0.0'\n[target.'cfg(any())'.dependencies]\ntracel-xtask={version='1',features=['bazel']}\n").unwrap();
        assert!(!discover_bazel_feature(&temp.path().join("Cargo.toml"), "xtask", None).unwrap());
    }
    #[test]
    fn wildcard_matches() {
        assert!(pattern_matches("hello-*", "hello-world"));
        assert!(!pattern_matches("hello-*", "world"));
        assert!(pattern_matches("*", "anything"));
    }
    #[test]
    fn ignores_unrelated_workspace_feature_union() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("Cargo.toml"),"[workspace]\nmembers=['xtask','unrelated','lib']\nresolver='2'\n[workspace.dependencies]\nrenamed={package='tracel-xtask',path='lib',default-features=false}\n").unwrap();
        for name in ["xtask", "unrelated", "lib"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(
            root.join("lib/Cargo.toml"),
            "[package]\nname='tracel-xtask'\nversion='1.0.0'\n[features]\nbazel=[]\n",
        )
        .unwrap();
        fs::write(root.join("xtask/Cargo.toml"),"[package]\nname='xtask'\nversion='1.0.0'\n[dependencies]\nrenamed.workspace=true\n[features]\ndefault=['cache']\ncache=['renamed/bazel']\n").unwrap();
        fs::write(root.join("unrelated/Cargo.toml"),"[package]\nname='unrelated'\nversion='1.0.0'\n[dependencies]\nrenamed={workspace=true,features=['bazel']}\n").unwrap();
        assert!(discover_bazel_feature(&root.join("Cargo.toml"), "xtask", None).unwrap());
        fs::write(
            root.join("xtask/Cargo.toml"),
            "[package]\nname='xtask'\nversion='1.0.0'\n[dependencies]\nrenamed.workspace=true\n",
        )
        .unwrap();
        assert!(!discover_bazel_feature(&root.join("Cargo.toml"), "xtask", None).unwrap());
    }
}
