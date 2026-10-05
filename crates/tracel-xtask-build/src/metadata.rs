use crate::{BuildOperation, BuildRequest};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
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
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Edge {
    pub name: String,
    pub pkg: String,
    pub dep_kinds: Vec<DepKind>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    let mut command = Command::new("cargo");
    if let Some(toolchain) = toolchain {
        command.arg(format!("+{toolchain}"));
    }
    command.args(["metadata", "--format-version", "1"]);
    if let Some(manifest) = manifest {
        command.arg("--manifest-path").arg(manifest);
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
    fs::create_dir_all(directory)?;
    let selected = selected_packages(metadata, request)?;
    let mut dependencies = toml::map::Map::new();
    let mut binary_projections = BTreeMap::new();
    for package in &selected {
        let mut dep = toml::map::Map::new();
        dep.insert("package".into(), toml::Value::String(package.name.clone()));
        let dependency_path = if !package
            .targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "lib" || k == "proc-macro"))
        {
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
        if request.operation == BuildOperation::Test || request.tests || request.all_targets {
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
    let mut resolved = cargo_metadata(
        Some(&directory.join("Cargo.toml")),
        directory,
        request.toolchain.as_deref(),
        false,
        request.offline,
    )?;
    // Cargo metadata merges resolver-v2/v3 host and target features. Refuse
    // distinct unit contexts rather than compiling that merged feature set.
    let mut tree = Command::new("cargo");
    if let Some(toolchain) = &request.toolchain {
        tree.arg(format!("+{toolchain}"));
    }
    tree.args([
        "tree",
        "--prefix",
        "depth",
        "--format",
        "|{p}|{f}",
        "--edges",
        "normal,build",
        "--locked",
    ]);
    if request.offline {
        tree.arg("--offline");
    }
    if let Some(target) = &request.target {
        tree.arg("--target").arg(target);
    }
    let output = tree
        .current_dir(directory)
        .output()
        .context("inspecting Cargo compilation feature contexts")?;
    if !output.status.success() {
        bail!(
            "Cargo compilation feature inspection failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut contexts = BTreeMap::new();
    let mut active_edges = BTreeSet::new();
    let mut stack: Vec<String> = Vec::new();
    for line in String::from_utf8(output.stdout)?.lines() {
        if let Some((depth, remaining)) = line.split_once('|') {
            let (package, features) = remaining
                .split_once('|')
                .context("Cargo tree package delimiter missing")?;
            let depth: usize = depth
                .parse()
                .context("Cargo tree dependency depth missing")?;
            if depth > stack.len() {
                bail!("Cargo tree dependency depths are inconsistent");
            }
            stack.truncate(depth);
            if let Some(parent) = stack.last() {
                active_edges.insert((parent.clone(), package.to_owned()));
            }
            stack.push(package.to_owned());
            let features = features.trim_end_matches(" (*)").trim();
            if let Some(previous) = contexts.insert(package.to_owned(), features.to_owned()) {
                if previous != features {
                    bail!(
                        "package '{package}' has distinct host/target feature sets; select XTASK_BUILD_BACKEND=cargo until separate Cargo compilation units are supported"
                    );
                }
            }
        }
    }
    let mut active_packages = BTreeSet::new();
    let mut active_names = BTreeMap::new();
    for package in &resolved.packages {
        let prefix = format!("{} v{}", package.name, package.version);
        let active = contexts
            .iter()
            .filter(|(name, _)| name.as_str() == prefix || name.starts_with(&format!("{prefix} ")))
            .collect::<Vec<_>>();
        if active.is_empty() {
            continue;
        }
        if active.len() != 1 {
            bail!(
                "package '{prefix}' has ambiguous Cargo source contexts; select XTASK_BUILD_BACKEND=cargo"
            );
        }
        active_packages.insert(package.id.clone());
        active_names.insert(package.id.clone(), active[0].0.clone());
        let features: BTreeSet<_> = active[0]
            .1
            .split(',')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect();
        let node = resolved
            .resolve
            .as_mut()
            .unwrap()
            .nodes
            .iter_mut()
            .find(|n| n.id == package.id)
            .context("Cargo feature node missing")?;
        // cargo tree supplies the selected platform's actual unit features;
        // metadata includes inactive platforms. Distinct host/target contexts
        // were rejected above, so this remaining projection is unambiguous.
        node.features = features.into_iter().collect();
    }
    // Do not make inactive dependencies direct roots of crate_universe: doing
    // that would activate their optional features again in the external graph.
    resolved
        .packages
        .retain(|package| active_packages.contains(&package.id));
    let nodes = &mut resolved.resolve.as_mut().unwrap().nodes;
    nodes.retain(|node| active_packages.contains(&node.id));
    for node in nodes {
        let package = resolved
            .packages
            .iter()
            .find(|p| p.id == node.id)
            .context("active Cargo package missing")?;
        let mut active_optional: BTreeSet<String> = node.features.iter().cloned().collect();
        for feature in &node.features {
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
        node.deps.retain_mut(|edge| {
            let Some(child) = resolved.packages.iter().find(|p| p.id == edge.pkg) else {
                return false;
            };
            if !active_edges.contains(&(
                active_names[&node.id].clone(),
                active_names[&edge.pkg].clone(),
            )) {
                return false;
            }
            edge.dep_kinds.retain(|kind| {
                package.dependencies.iter().any(|d| {
                    d.name == child.name
                        && d.rename
                            .as_deref()
                            .is_none_or(|alias| sanitize(alias) == edge.name)
                        && d.kind.as_deref().unwrap_or("normal")
                            == kind.kind.as_deref().unwrap_or("normal")
                        && d.target == kind.target
                        && (!d.optional || active_optional.contains(d.alias()))
                })
            });
            !edge.dep_kinds.is_empty()
        });
    }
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
        for edge in &mut node.deps {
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
    if request.operation == BuildOperation::Test || request.tests || request.all_targets {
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
                    node.deps.push(Edge {
                        name: dependency.alias().replace('-', "_"),
                        pkg: edge.pkg.clone(),
                        dep_kinds: vec![DepKind {
                            kind: Some("dev".into()),
                            target: None,
                        }],
                    });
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
    fn resolution_rejects_merged_host_target_features() {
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
        let error = resolve_selected(&discovery, &request, &root.join("resolved")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("distinct host/target feature sets")
        );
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
