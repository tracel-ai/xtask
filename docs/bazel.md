# Bazel builds and cache deployment

Enable `tracel-xtask/bazel` to select native compilation. Configuration changes the selected
backend's settings; it never enables the Cargo feature. `XTASK_BUILD_BACKEND=cargo` is the explicit
override for unsupported compilation workflows. Generated Bazel modules do not modify or load a
repository's existing Bazel configuration.

## Declared build inputs

Cargo manifests and lockfiles describe dependencies. Source files and supported build-script inputs
are declared in the generated Bazel graph. Files consumed by `include_str!`, `include_bytes!`,
procedural macros, tests, or code generators must be declared too. Additional package data and build
environment can be supplied in the workspace's `xtask.toml`:

```toml
[bazel.packages.my-crate]
data = ["fixtures/sample.json"]
build_script_data = ["schema/message.proto"]
build_script_env = { SCHEMA_VERSION = "2" }
rustc_env = { APPLICATION_VARIANT = "community" }
```

Use package-relative paths. Do not put credentials in compile-time environment settings. A build
script that reads undeclared files, probes an undeclared system installation, or relies on an
unrepresented Cargo setting needs an explicit annotation or the Cargo override. Native toolchain
and platform differences must produce distinct actions, even when using the same remote service.

The first use needs network access to fetch the pinned Bazel runtime, rules, and toolchains. A
preinstalled managed-version Bazel executable can be selected with `XTASK_BAZEL` or `bazel.executable`.
Provision dependencies first before expecting offline operation.

The native backend currently manages host builds on Linux and macOS with x86_64 or arm64 CPUs.
Undated nightly toolchains, private registries, locally patched dependencies of registry crates,
custom target specifications, distinct host/target feature contexts, and Cargo settings without a faithful native translation require
`XTASK_BUILD_BACKEND=cargo`. Keep the existing Cargo backend available for those workflows.

Crates that consume an absolute `CARGO_MANIFEST_DIR` retain the original package directory for
Cargo compatibility. That path becomes an action input and can limit reuse across distinct
checkouts. Declare portable resource inputs when the crate does not need checkout-specific paths.

For installed-CLI detection, enable `tracel-xtask/bazel` directly, through a local path dependency,
or through an explicitly forwarded `bazel` feature. A registry wrapper that hides this selection
entirely inside its own defaults may bootstrap with Cargo; supported commands still use the
backend compiled into that wrapper's xtask binary.

## Remote access

Local disk access always remains read/write. Remote caching uses Bazel's native protocol and defaults
to read-only. Only TLS endpoints (`https://` or `grpcs://`) are accepted. URL credentials and raw token
configuration are rejected. A credential helper is scoped to the configured host; it can obtain
short-lived credentials from your organization's existing identity service.

```toml
[bazel.cache]
mode = "remote"

[bazel.cache.remote]
url = "grpcs://cache.example.com:9092"
access = "read-write"
tls_certificate = "/absolute/path/to/organization-ca.pem"
tls_client_certificate = "/absolute/path/to/writer.pem"
tls_client_key = "/absolute/path/to/writer-key.pem"
```

Issue writer credentials only to authorized developers and trusted CI jobs. Untrusted pull-request
jobs must not receive those credentials. The cache server decides whether an identity can upload;
`access = "read-write"` cannot bypass its authorization. Protect credential files with operating-system
permissions. Workspace endpoint overrides replace inherited credential settings rather than reusing
them against a different service.

## Reference server policy

[bazel-remote](https://github.com/buchgr/bazel-remote) supports validated Bazel action results and
content-addressed storage. Keep both action-result validation and digest validation enabled. This
example permits reads to clients on a trusted private network and requires a certificate issued by
the writer CA for uploads:

```yaml
dir: /var/lib/xtask-cache
max_size: 100
http_address: 0.0.0.0:9090
grpc_address: 0.0.0.0:9092
tls_cert_file: /run/xtask-cache/server.pem
tls_key_file: /run/xtask-cache/server-key.pem
tls_ca_file: /run/xtask-cache/writer-ca.pem
min_tls_version: "1.2"
allow_unauthenticated_reads: true
```

This policy deliberately grants read access without a writer certificate. Keep the service inside
the intended network boundary. For private authenticated reads with separate writer roles, use a
service or authorization proxy that enforces those roles for both action-cache and content-store
operations. A path or instance name by itself is not an access-control boundary.

Verify deployment with an identity that has no upload permission: reading a seeded result must
succeed, and attempting to upload either a CAS blob or an action result must fail. Repeat with an
authorized writer and verify both uploads succeed. Test credential expiry and revocation before
granting CI access. Never disable server validation to accommodate xtask.

## Performance validation

Compare end-to-end elapsed time at the same commit, using identical Rust toolchains, target,
features, profiles, linker settings, and test scope. Measure Cargo with its ordinary incremental
settings, Cargo with sccache, and the native Bazel backend separately. Include bootstrap, dependency
resolution, graph generation, action hashing, downloads, and linking in elapsed time.

Run these scenarios at least five times, retaining the median and range:

1. Empty artifact cache and empty build outputs; report provisioning separately as well as included.
2. An unchanged warm build.
3. Empty build outputs with a populated local artifact cache.
4. One function edited in a leaf crate.
5. A shared dependency edited.
6. A branch switch and return to an already-built revision.
7. A fresh compatible checkout reading a populated remote cache.
8. Compilation of the repository's own xtask binary.

Use an isolated `XTASK_CACHE_HOME` for each backend and scenario. Cargo target directories are
separate from the Bazel artifact cache. Deleting mutable outputs must not count as deleting cached
artifacts. Do not include test execution in a compilation-only comparison, and do not claim that a
test-result cache hit measures faster compilation.

The native smoke test is opt-in because it provisions real Bazel dependencies. Its execution and
cache checks run alongside ordinary Rust unit tests in the Bazel CI workflow:

```bash
cargo test -p tracel-xtask-build --test native_bazel -- --ignored --nocapture
```

The remote test requires an isolated TLS-protected bazel-remote service configured for authenticated
writes and anonymous reads. Set `XTASK_TEST_REMOTE_CACHE_URL`, `XTASK_TEST_REMOTE_CACHE_CA`, and
`XTASK_TEST_REMOTE_CACHE_WRITER_HELPER`, then run:

```bash
cargo test -p tracel-xtask-build --test remote_cache -- --ignored --nocapture
```

See [the Bazel workflow](../.github/workflows/bazel.yml) for a complete ephemeral server fixture.
Performance results are measurements of the tested workloads, not a guarantee that Bazel wins for
every small local edit. The [local smoke measurement](bazel-benchmark-smoke.md) records one completed
comparison, including the observed overhead on a tiny warm workspace.

For a repeatable fresh-local and warm comparison from a consumer repository:

```bash
python3 /path/to/xtask/scripts/benchmark-bazel.py \
  --xtask /path/to/v6-capable/xtask --runs 5 --output /tmp/xtask-timings.json \
  -- build --release
```

Use `--backends cargo bazel` if sccache is unavailable. The runner requires the default
`bazel.cache.directory` so it can isolate the local artifact cache without clearing a user-managed
cache. The fresh-local measurement includes bootstrap and runtime provisioning unless a preinstalled
runtime is configured, and may still find results in a configured remote cache. The JSON report
records toolchain, platform, source state, executable and lockfile hashes, cache mode, and build
action counts. Retain existing Cargo incremental settings for the Cargo baseline. Source-edit and
branch-switch scenarios require separate runs at the corresponding revisions.
