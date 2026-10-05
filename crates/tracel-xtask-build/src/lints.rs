//! Preserve Cargo's package lint policy in native compiler actions.
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(crate) struct ManifestLints {
    manifests: BTreeMap<PathBuf, toml::Value>,
}

impl ManifestLints {
    fn read(&mut self, path: &Path) -> Result<toml::Value> {
        if let Some(value) = self.manifests.get(path) {
            return Ok(value.clone());
        }
        let value: toml::Value = toml::from_str(&fs::read_to_string(path)?)
            .with_context(|| format!("reading lint configuration from {}", path.display()))?;
        self.manifests.insert(path.to_owned(), value.clone());
        Ok(value)
    }

    pub(crate) fn flags(&mut self, manifest_path: &Path) -> Result<Vec<String>> {
        let manifest = self.read(manifest_path)?;
        let Some(mut lints) = manifest.get("lints").cloned() else {
            return Ok(vec![]);
        };
        if lints.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
            let directory = manifest_path.parent().context("manifest parent")?;
            let workspace = if let Some(relative) = manifest
                .get("package")
                .and_then(|p| p.get("workspace"))
                .and_then(toml::Value::as_str)
            {
                let value = self.read(&directory.join(relative).join("Cargo.toml"))?;
                value.get("workspace").cloned()
            } else {
                let mut found = None;
                for ancestor in directory.ancestors() {
                    let candidate = ancestor.join("Cargo.toml");
                    if candidate.is_file() {
                        let value = self.read(&candidate)?;
                        if let Some(workspace) = value.get("workspace") {
                            found = Some(workspace.clone());
                            break;
                        }
                    }
                }
                found
            };
            lints = workspace
                .and_then(|value| value.get("lints").cloned())
                .context("lints.workspace requires a workspace lint configuration")?;
        }
        render_flags(&lints)
    }
}

fn render_flags(lints: &toml::Value) -> Result<Vec<String>> {
    let mut entries = vec![];
    let mut check_cfg = vec![];
    for tool in ["rust", "clippy", "rustdoc"] {
        let Some(table) = lints.get(tool).and_then(toml::Value::as_table) else {
            continue;
        };
        for (name, value) in table {
            let (level, priority) = match value {
                toml::Value::String(level) => (level.as_str(), 0),
                toml::Value::Table(options) => {
                    let level = options
                        .get("level")
                        .and_then(toml::Value::as_str)
                        .context("lint configuration requires a level")?;
                    let priority = options
                        .get("priority")
                        .map(|value| {
                            value
                                .as_integer()
                                .context("lint priority must be a signed integer")
                        })
                        .transpose()?
                        .unwrap_or(0);
                    if tool == "rust" && name == "unexpected_cfgs" {
                        if let Some(cfgs) = options.get("check-cfg") {
                            for cfg in cfgs.as_array().context("check-cfg must be an array")? {
                                check_cfg.push(format!(
                                    "--check-cfg={}",
                                    cfg.as_str().context("check-cfg values must be strings")?
                                ));
                            }
                        }
                    }
                    (level, priority)
                }
                _ => bail!("invalid lint configuration for {tool}.{name}"),
            };
            if !matches!(level, "allow" | "warn" | "deny" | "forbid") {
                bail!("unsupported lint level for {tool}.{name}");
            }
            let qualified_name = if tool == "rust" {
                name.clone()
            } else {
                format!("{tool}::{name}")
            };
            entries.push((priority, name.clone(), qualified_name, level.to_owned()));
        }
    }
    // Cargo orders lower priorities first; equal priorities currently use
    // reverse alphabetical unqualified lint names (RFC 3389).
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut flags: Vec<_> = entries
        .into_iter()
        .map(|(_, _, name, level)| format!("--{level}={name}"))
        .collect();
    flags.extend(check_cfg);
    Ok(flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_lints_require_package_opt_in() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("member")).unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[workspace]\n[workspace.lints.rust]\nunsafe_code='forbid'\n[workspace.lints.clippy]\nredundant_field_names='allow'\n").unwrap();
        let member = temp.path().join("member/Cargo.toml");
        fs::write(
            &member,
            "[package]\nname='member'\n[lints]\nworkspace=true\n",
        )
        .unwrap();
        assert_eq!(
            ManifestLints::default().flags(&member).unwrap(),
            [
                "--forbid=unsafe_code",
                "--allow=clippy::redundant_field_names"
            ]
        );
        fs::write(&member, "[package]\nname='member'\n").unwrap();
        assert!(ManifestLints::default().flags(&member).unwrap().is_empty());
    }

    #[test]
    fn priority_and_check_cfg_are_preserved() {
        let lints: toml::Value = toml::from_str("[rust]\nunsafe_code='forbid'\nunexpected_cfgs={level='deny',check-cfg=['cfg(example, values(\"yes\"))']}\n[clippy]\nall={level='warn',priority=-1}\nredundant_field_names='allow'\n").unwrap();
        assert_eq!(
            render_flags(&lints).unwrap(),
            [
                "--warn=clippy::all",
                "--forbid=unsafe_code",
                "--deny=unexpected_cfgs",
                "--allow=clippy::redundant_field_names",
                "--check-cfg=cfg(example, values(\"yes\"))"
            ]
        );
    }

    #[test]
    fn path_dependency_inherits_its_own_explicit_workspace() {
        let temp = tempfile::tempdir().unwrap();
        for directory in ["outside", "owner"] {
            fs::create_dir(temp.path().join(directory)).unwrap();
        }
        fs::write(
            temp.path().join("owner/Cargo.toml"),
            "[workspace]\n[workspace.lints.rust]\nunsafe_code='deny'\n",
        )
        .unwrap();
        let member = temp.path().join("outside/Cargo.toml");
        fs::write(
            &member,
            "[package]\nworkspace='../owner'\n[lints]\nworkspace=true\n",
        )
        .unwrap();
        assert_eq!(
            ManifestLints::default().flags(&member).unwrap(),
            ["--deny=unsafe_code"]
        );
    }
}
