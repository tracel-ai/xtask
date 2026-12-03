//! Workspace configuration and secure Bazel cache arguments.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::cache::CachePaths;

pub const DEFAULT_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub build: BuildConfig,
    pub bazel: BazelConfig,
}

/// Backend preference; explicit flags and environment overrides take priority.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildConfig {
    pub backend: Option<crate::selection::BackendMode>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BazelConfig {
    /// Optional preinstalled executable. It must match the managed version.
    pub executable: Option<PathBuf>,
    /// Enable native Rust library metadata pipelining; enabled by default.
    pub pipelined_compilation: bool,
    pub cache: CacheConfig,
    /// Reuse reproducible fetched repository trees across workspaces; enabled by default.
    pub repository_contents_cache: bool,
    pub packages: BTreeMap<String, PackageConfig>,
}

impl Default for BazelConfig {
    fn default() -> Self {
        Self {
            executable: None,
            pipelined_compilation: true,
            cache: CacheConfig::default(),
            repository_contents_cache: true,
            packages: BTreeMap::new(),
        }
    }
}

/// Additional declared inputs needed by packages with build scripts or native code.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackageConfig {
    pub data: Vec<String>,
    pub build_script_data: Vec<String>,
    pub build_script_env: BTreeMap<String, String>,
    pub rustc_env: BTreeMap<String, String>,
    pub deps: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub mode: CacheMode,
    /// Overrides the shared artifact-cache directory, not mutable build outputs.
    pub directory: Option<PathBuf>,
    pub max_bytes: u64,
    pub remote: Option<RemoteConfig>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            mode: CacheMode::Local,
            directory: None,
            max_bytes: DEFAULT_CACHE_MAX_BYTES,
            remote: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheMode {
    #[default]
    Local,
    Remote,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteConfig {
    pub url: String,
    pub access: RemoteAccess,
    pub credential_helper: Option<PathBuf>,
    pub tls_certificate: Option<PathBuf>,
    pub tls_client_certificate: Option<PathBuf>,
    pub tls_client_key: Option<PathBuf>,
    pub instance_name: Option<String>,
    pub timeout_seconds: u32,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            access: RemoteAccess::ReadOnly,
            credential_helper: None,
            tls_certificate: None,
            tls_client_certificate: None,
            tls_client_key: None,
            instance_name: None,
            timeout_seconds: 10,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

impl Config {
    /// Read repository defaults followed by the selected workspace's overrides.
    /// Remote settings are replaced as a unit to prevent inheriting credentials
    /// while switching the cache endpoint.
    pub fn load(repository_root: &Path, workspace: &Path) -> Result<Self> {
        let mut value = toml::Value::Table(toml::map::Map::new());
        let repo =
            fs::canonicalize(repository_root).unwrap_or_else(|_| repository_root.to_path_buf());
        let workspace = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let root_file = repo.join("xtask.toml");
        if let Some(layer) = read_layer(&root_file)? {
            merge(&mut value, layer, "");
        }
        let workspace_layer = if workspace != repo {
            read_layer(&workspace.join("xtask.toml"))?
        } else {
            None
        };
        if let Some(layer) = workspace_layer {
            merge(&mut value, layer, "");
        }
        // Serde may include invalid field values verbatim. A pasted secret
        // must not leak through errors even when it is in an unsupported field.
        let config: Self = value.try_into().map_err(|_| {
            anyhow::anyhow!(
                "invalid xtask.toml build/cache configuration; check field names and value types"
            )
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.bazel.cache.max_bytes == 0 {
            bail!("bazel.cache.max_bytes must be greater than zero");
        }
        if self.bazel.cache.mode == CacheMode::Remote {
            let remote = self
                .bazel
                .cache
                .remote
                .as_ref()
                .context("remote cache mode requires bazel.cache.remote")?;
            remote.host()?;
            if remote.timeout_seconds == 0 {
                bail!("remote cache timeout_seconds must be greater than zero");
            }
            if remote.tls_client_certificate.is_some() != remote.tls_client_key.is_some() {
                bail!("remote mTLS requires both tls_client_certificate and tls_client_key");
            }
            if remote.access == RemoteAccess::ReadWrite
                && remote.credential_helper.is_none()
                && remote.tls_client_key.is_none()
            {
                bail!(
                    "remote read-write access requires a credential_helper or mTLS client credentials; the cache server must authorize writes"
                );
            }
        }
        Ok(())
    }

    pub fn remote(&self) -> Option<&RemoteConfig> {
        (self.bazel.cache.mode == CacheMode::Remote)
            .then_some(self.bazel.cache.remote.as_ref())
            .flatten()
    }

    /// Native Bazel disk-cache flags remain active even with a remote cache.
    pub fn local_bazel_args(&self, paths: &CachePaths) -> Vec<OsString> {
        let mut args = vec![
            path_arg("--disk_cache=", &paths.artifact_cache),
            format!(
                "--experimental_disk_cache_gc_max_size={}",
                self.bazel.cache.max_bytes
            )
            .into(),
            "--remote_verify_downloads=true".into(),
            "--guard_against_concurrent_changes=full".into(),
        ];
        if let Some(directory) = &paths.repository_contents_cache {
            args.push(path_arg("--repo_contents_cache=", directory));
        }
        args
    }

    /// Cache settings have no unrestricted flag escape hatch: credentials and
    /// policy cannot accidentally be replaced by a tracked Bazel RC file.
    pub fn bazel_args(&self, paths: &CachePaths) -> Result<Vec<OsString>> {
        self.validate()?;
        let mut args = self.local_bazel_args(paths);
        if let Some(remote) = self.remote() {
            args.push(format!("--remote_cache={}", remote.url).into());
            args.push(
                format!(
                    "--remote_upload_local_results={}",
                    remote.access == RemoteAccess::ReadWrite
                )
                .into(),
            );
            // Bazel 8 always treats remote upload policy independently from
            // disk-cache writes. The former ignore-disk flag was removed.
            args.push(format!("--remote_timeout={}s", remote.timeout_seconds).into());
            args.push("--remote_cache_compression".into());
            if let Some(helper) = crate::runtime::credential_helper(self, paths)? {
                let mut value = OsString::from(format!("--credential_helper={}=", remote.host()?));
                value.push(helper);
                args.push(value);
            }
            for (flag, path) in [
                ("--tls_certificate=", &remote.tls_certificate),
                ("--tls_client_certificate=", &remote.tls_client_certificate),
                ("--tls_client_key=", &remote.tls_client_key),
            ] {
                if let Some(path) = path {
                    args.push(path_arg(flag, path));
                }
            }
            if let Some(instance) = &remote.instance_name {
                args.push(format!("--remote_instance_name={instance}").into());
            }
        }
        Ok(args)
    }
}

impl RemoteConfig {
    /// Parse the endpoint without ever including its possibly secret contents
    /// in an error. Only TLS endpoints without userinfo, query or fragment pass.
    pub fn host(&self) -> Result<String> {
        let rest = self
            .url
            .strip_prefix("https://")
            .or_else(|| self.url.strip_prefix("grpcs://"))
            .context("remote cache URL must use https:// or grpcs://")?;
        if rest.chars().any(|c| c.is_whitespace() || c.is_control())
            || rest.contains(['@', '?', '#', '\\'])
        {
            bail!(
                "remote cache URL cannot contain credentials, whitespace, query parameters or fragments"
            );
        }
        let authority = rest.split('/').next().unwrap_or_default();
        let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
            let end = bracketed.find(']').context("invalid remote cache host")?;
            let host = &bracketed[..end];
            host.parse::<std::net::Ipv6Addr>()
                .context("invalid remote cache IPv6 host")?;
            let remaining = &bracketed[end + 1..];
            let port = if remaining.is_empty() {
                None
            } else {
                Some(
                    remaining
                        .strip_prefix(':')
                        .context("invalid remote cache port")?,
                )
            };
            (format!("[{host}]"), port)
        } else {
            let (host, port) = authority
                .split_once(':')
                .map_or((authority, None), |(host, port)| (host, Some(port)));
            if host.is_empty()
                || !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
            {
                bail!("invalid remote cache host");
            }
            (host.to_owned(), port)
        };
        if port.is_some_and(|port| port.parse::<u16>().ok().filter(|p| *p != 0).is_none()) {
            bail!("invalid remote cache port");
        }
        Ok(host)
    }
}

fn path_arg(prefix: &str, path: &Path) -> OsString {
    let mut result = OsString::from(prefix);
    result.push(path);
    result
}

fn read_layer(file: &Path) -> Result<Option<toml::Value>> {
    let contents = match fs::read_to_string(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
    };
    // Parser diagnostics may quote raw configuration, which might contain a
    // mistakenly pasted token. Keep these diagnostics value-free.
    let mut value: toml::Value = toml::from_str(&contents)
        .map_err(|_| anyhow::anyhow!("invalid TOML in {}", file.display()))?;
    let declaring_dir = file.parent().context("configuration file has no parent")?;
    for keys in [
        &["bazel", "executable"][..],
        &["bazel", "cache", "directory"][..],
        &["bazel", "cache", "remote", "credential_helper"][..],
        &["bazel", "cache", "remote", "tls_certificate"][..],
        &["bazel", "cache", "remote", "tls_client_certificate"][..],
        &["bazel", "cache", "remote", "tls_client_key"][..],
    ] {
        resolve_path(&mut value, keys, declaring_dir)?;
    }
    Ok(Some(value))
}

fn resolve_path(value: &mut toml::Value, keys: &[&str], dir: &Path) -> Result<()> {
    let mut item = value;
    for key in keys {
        let Some(next) = item.get_mut(*key) else {
            return Ok(());
        };
        item = next;
    }
    let Some(path) = item.as_str() else {
        return Ok(());
    };
    let path = PathBuf::from(path);
    if path.is_relative() {
        *item = toml::Value::String(
            dir.join(path)
                .to_str()
                .context("Bazel configuration paths must be UTF-8")?
                .to_owned(),
        );
    }
    Ok(())
}

fn merge(base: &mut toml::Value, overlay: toml::Value, path: &str) {
    if path == "bazel.cache.remote" {
        *base = overlay;
        return;
    }
    if let (toml::Value::Table(base), toml::Value::Table(overlay)) = (&mut *base, &overlay) {
        for (key, value) in overlay {
            let child = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            if let Some(existing) = base.get_mut(key) {
                merge(existing, value.clone(), &child);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    } else {
        *base = overlay;
    }
}

/// Only availability errors permit retrying locally. Authentication, TLS and
/// configuration errors must remain visible and never downgrade silently.
pub fn remote_failure_is_unavailable(stderr: &str) -> bool {
    let message = stderr.to_ascii_lowercase();
    if [
        "unauthenticated",
        "permission_denied",
        "permission denied",
        "unauthorized",
        "forbidden",
        "401",
        "403",
        "certificate",
        "ssl",
        "tls",
        "credential",
        "invalid_argument",
        "invalid argument",
        "unrecognized option",
    ]
    .iter()
    .any(|needle| message.contains(needle))
    {
        return false;
    }
    [
        "unavailable",
        "deadline_exceeded",
        "deadline exceeded",
        "connection refused",
        "connection reset",
        "timed out",
        "timeout",
        "unknownhostexception",
        "could not resolve",
        "503",
        "502",
        "504",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_configuration_defaults_to_local_read_write() {
        let root = tempfile::tempdir().unwrap();
        let config = Config::load(root.path(), root.path()).unwrap();
        assert_eq!(config.bazel.cache.mode, CacheMode::Local);
        assert_eq!(config.bazel.cache.max_bytes, DEFAULT_CACHE_MAX_BYTES);
        assert!(config.remote().is_none());
    }

    #[test]
    fn pipelining_is_typed_and_workspace_overrides_repository_defaults() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("sub");
        fs::create_dir(&workspace).unwrap();
        let unspecified = Config::load(root.path(), &workspace).unwrap();
        assert!(Config::default().bazel.pipelined_compilation);
        assert!(unspecified.bazel.pipelined_compilation);
        fs::write(
            root.path().join("xtask.toml"),
            "[bazel]\npipelined_compilation=false\n",
        )
        .unwrap();
        let inherited = Config::load(root.path(), &workspace).unwrap();
        assert!(!inherited.bazel.pipelined_compilation);
        fs::write(
            workspace.join("xtask.toml"),
            "[bazel]\npipelined_compilation=true\n",
        )
        .unwrap();
        assert!(
            Config::load(root.path(), &workspace)
                .unwrap()
                .bazel
                .pipelined_compilation
        );
        fs::write(
            workspace.join("xtask.toml"),
            "[bazel]\npipelined_compilation=false\n",
        )
        .unwrap();
        let overridden = Config::load(root.path(), &workspace).unwrap();
        assert!(!overridden.bazel.pipelined_compilation);
        fs::write(
            workspace.join("xtask.toml"),
            "[bazel]\npipelined_compilation='PASTED_SECRET'\n",
        )
        .unwrap();
        let error = Config::load(root.path(), &workspace).unwrap_err();
        assert!(!format!("{error:#}").contains("PASTED_SECRET"));
    }

    #[test]
    fn repository_contents_cache_is_typed_inherited_and_explicitly_disabled() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("sub");
        fs::create_dir(&workspace).unwrap();
        let defaults = Config::load(root.path(), &workspace).unwrap();
        assert!(Config::default().bazel.repository_contents_cache);
        assert!(defaults.bazel.repository_contents_cache);
        fs::write(
            root.path().join("xtask.toml"),
            "[bazel]\nrepository_contents_cache=true\n",
        )
        .unwrap();
        assert!(
            Config::load(root.path(), &workspace)
                .unwrap()
                .bazel
                .repository_contents_cache
        );
        fs::write(
            workspace.join("xtask.toml"),
            "[bazel]\nrepository_contents_cache=false\n",
        )
        .unwrap();
        let overridden = Config::load(root.path(), &workspace).unwrap();
        assert!(!overridden.bazel.repository_contents_cache);
        fs::write(
            workspace.join("xtask.toml"),
            "[bazel]\nrepository_contents_cache='not-a-boolean'\n",
        )
        .unwrap();
        assert!(Config::load(root.path(), &workspace).is_err());
    }

    #[test]
    fn enabled_repository_cache_flag_is_present_in_local_and_remote_arguments() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.bazel.repository_contents_cache = true;
        let paths = CachePaths::under(root.path(), &config, root.path()).unwrap();
        let flag = path_arg(
            "--repo_contents_cache=",
            paths.repository_contents_cache.as_ref().unwrap(),
        );
        assert!(config.local_bazel_args(&paths).contains(&flag));
        config.bazel.cache.mode = CacheMode::Remote;
        config.bazel.cache.remote = Some(RemoteConfig {
            url: "https://cache.example.com".into(),
            ..Default::default()
        });
        assert!(config.bazel_args(&paths).unwrap().contains(&flag));
    }

    #[test]
    fn workspace_remote_replaces_credentials_and_paths_resolve_at_declaration() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("sub");
        fs::create_dir(&workspace).unwrap();
        fs::write(root.path().join("xtask.toml"), "[bazel.cache]\nmode='remote'\ndirectory='artifacts'\n[bazel.cache.remote]\nurl='https://first.example.com'\naccess='read-write'\ncredential_helper='bin/auth'\n").unwrap();
        fs::write(
            workspace.join("xtask.toml"),
            "[bazel.cache.remote]\nurl='grpcs://second.example.com'\n",
        )
        .unwrap();
        let config = Config::load(root.path(), &workspace).unwrap();
        assert_eq!(
            config.bazel.cache.directory,
            Some(fs::canonicalize(root.path()).unwrap().join("artifacts"))
        );
        let remote = config.remote().unwrap();
        assert_eq!(remote.access, RemoteAccess::ReadOnly);
        assert!(remote.credential_helper.is_none());
    }

    #[test]
    fn secrets_and_insecure_endpoints_are_rejected_without_echoing_input() {
        for url in [
            "http://example.com",
            "grpc://example.com",
            "https://user:SECRET@example.com",
            "https://example.com?token=SECRET",
            "https://example.com:bad",
            "https://",
        ] {
            let remote = RemoteConfig {
                url: url.to_owned(),
                ..Default::default()
            };
            let error = remote.host().unwrap_err().to_string();
            assert!(!error.contains("SECRET"));
        }
    }

    #[test]
    fn invalid_configuration_diagnostics_never_echo_values() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("xtask.toml"),
            "[bazel.cache]\nmode='PASTED_SECRET'\n",
        )
        .unwrap();
        let error = Config::load(root.path(), root.path()).unwrap_err();
        assert!(!format!("{error:#}").contains("PASTED_SECRET"));
    }

    #[test]
    fn unauthenticated_remote_writes_are_rejected() {
        let config = Config {
            build: BuildConfig::default(),
            bazel: BazelConfig {
                cache: CacheConfig {
                    mode: CacheMode::Remote,
                    remote: Some(RemoteConfig {
                        url: "https://cache.example.com".into(),
                        access: RemoteAccess::ReadWrite,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn remote_read_only_keeps_disk_cache_writable_and_helper_scoped() {
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            build: BuildConfig::default(),
            bazel: BazelConfig {
                cache: CacheConfig {
                    mode: CacheMode::Remote,
                    remote: Some(RemoteConfig {
                        url: "https://cache.example.com:443/path".into(),
                        credential_helper: Some(root.path().join("auth")),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        let paths = CachePaths::under(root.path(), &config, root.path()).unwrap();
        let args = config.bazel_args(&paths).unwrap();
        assert!(args.contains(&OsString::from("--remote_upload_local_results=false")));
        assert!(args.iter().any(|a| {
            a.to_string_lossy()
                .starts_with("--credential_helper=cache.example.com=")
        }));
        assert!(
            args.iter()
                .any(|a| a.to_string_lossy().starts_with("--disk_cache="))
        );
    }

    #[test]
    fn availability_retry_never_hides_auth_or_tls_errors() {
        assert!(remote_failure_is_unavailable(
            "remote cache UNAVAILABLE: connection refused"
        ));
        assert!(!remote_failure_is_unavailable(
            "UNAVAILABLE: TLS certificate invalid"
        ));
        assert!(!remote_failure_is_unavailable(
            "request timed out; credential helper unauthorized"
        ));
        assert!(!remote_failure_is_unavailable("rustc compile error"));
    }
}
