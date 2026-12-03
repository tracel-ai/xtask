# Bazel builds and cache deployment

Enable `tracel-xtask/bazel` to opt into native compilation. Supported compilation then uses
Bazel by default. `--cargo`, `--bazel`, and `--auto` select the policy explicitly;
`XTASK_BUILD_BACKEND` and `[build].backend` provide lower-priority preferences.
Configuration never enables the Cargo feature. Without that feature, existing
Cargo behavior remains available and explicit `--bazel` or `--auto` is rejected.
Generated Bazel modules do not modify or load a repository's existing Bazel configuration.

See [backend modes](backend-modes.md) for source installation, consumer setup,
configuration precedence, separate bootstrap selection, and session comparisons.
Install the matching standalone CLI with
`cargo install tracel-xtask-cli --version 1.3.0 --locked`. The CLI requires Rust 1.88 or later. The framework requires Rust 1.89 or later.

## Compilation graph

Cargo resolves the selected packages and their locked dependencies. xtask translates that resolution
directly into native `rules_rust` library, executable, procedural-macro, and build-script rules. Cargo
does not run the cached compilation actions, and no second `crate_universe` dependency resolution is
used. Bazel hashes the declared inputs and reuses action results from its local or remote cache.

The graph preserves Cargo's active target-platform dependencies and separate host and target
compilation contexts. Build dependencies and procedural macros keep their host features; normal
dependencies keep their target features. A package used in both contexts receives separate generated
rules, rather than a combined feature set. Auto sends requests rejected by the native capability
check to Cargo before native execution. An explicit Bazel selection reports unsupported requests.
Unsupported or ambiguous translations discovered later during engine initialization or graph
construction produce an actionable error directing the caller to `--cargo`; auto does not retry
those failures. Compiler, test, authentication, and TLS errors are also returned without retrying
through another backend.

## Compilation scheduling

Native Rust library metadata pipelining is enabled by default. Dependent libraries
can begin compiling after metadata is ready while earlier libraries finish code generation.
A typed workspace setting can opt out:

```toml
[bazel]
pipelined_compilation = false
```

The same setting applies to builds and output queries. Set it to `false` to
restore the pinned rules' ordinary scheduling. Omitting it keeps pipelining enabled.
This changes when dependent libraries can begin compiling; it does not change Cargo's
selected packages, features, profiles, target platform, or test execution. Cargo backend
invocations ignore this Bazel setting.

## Compiler flags and diagnostics

Cargo profile flags and ordered user compiler flags are passed as repeatable target and exec
configuration settings. They remain compilation inputs without changing the fetched compiler
repository definition. User flags follow profile defaults, preserving their override order. Ordinary flag environment
variables use Cargo's literal-space parsing and retain quote/backslash bytes; encoded variables
retain exact argument boundaries and take precedence, including an explicitly empty vector.
With an explicit Cargo `--target`, user target flags do not apply to host compilation.
Changing profiles still changes Bazel's compilation mode and can discard its analysis cache;
this does not eliminate warm configuration-switch overhead.

The managed module applies five patches to the pinned `rules_rust` version. They preserve
build-script `cargo:rustc-check-cfg` and `cargo::rustc-check-cfg` declarations, keep Cargo's default
Clippy warning levels unless the manifest or caller changes them, and pass host compiler settings
to Clippy. Build scripts receive user-only `CARGO_ENCODED_RUSTFLAGS`, target cfg values and
Cargo's profile debug-assertion value through separate channels. Feature cfg values retain Cargo's
ordering, including user cfg values. Unknown cfg names and values still fail when their lint is denied.
`clippy -- --deny warnings` and manifest lint policies remain effective. The patches are embedded
in xtask and materialized only in its managed Bazel graph. Doctest snippets use separate
`RUSTDOCFLAGS` / `CARGO_ENCODED_RUSTDOCFLAGS` and Cargo's rustdoc defaults; the linked
libraries continue to use the requested compiler profile and `RUSTFLAGS`.

Native `cdylib` targets produce C ABI shared libraries. Mixed `lib`/`rlib` plus `cdylib`
targets produce both outputs when selected directly; Rust dependencies use the Rust library.
Pure `cdylib` dependencies are built as artifacts without a Rust `--extern` entry. Check and
Clippy use metadata instead of linking those artifacts, and unit tests remain supported.
Build-script `rustc-link-arg-cdylib` and legacy `rustc-cdylib-link-arg` directives apply only
to the owning shared library. Pure `cdylib` targets do not have Rust doctests.

Mixed declarations containing `staticlib` remain supported only as Rust dependencies.
Primary `staticlib` and Rust `dylib` output requests still require `XTASK_BUILD_BACKEND=cargo`.
For mixed declarations consumed only as Rust dependencies, xtask omits unused ABI artifacts
that Cargo also builds. Account for that difference when comparing compilation work or timings.

User compiler flags that change a declared conditional dependency predicate require
`XTASK_BUILD_BACKEND=cargo`. The native backend checks those predicates before active dependency
projection, including implicit host flags; it does not silently drop a Cargo-selected dependency.
Flags remain supported when the predicates retain their original truth values.

## Local cache and configuration

The feature works without an `xtask.toml`: local caching is read/write, shared across workspaces, and
bounded to 10 GiB of artifact storage. The repository-root configuration is read first, then the
selected workspace's configuration overrides it. Relative executable, cache, and credential-file
paths are relative to the configuration file that declares them.

```toml
[bazel.cache]
mode = "local"
max_bytes = 10737418240
# directory = "/absolute/path/to/shared-artifacts"
```

By default xtask manages these directories beneath `~/.cache/xtask`:

| Directory | Contents |
| --- | --- |
| `bazel/cache/v1` | Shared Bazel action results and content-addressed artifacts |
| `bazel/workspaces/<checkout-id>` | Generated graphs, cached Cargo resolution, and checkout-specific build outputs |
| `bazel/runtime` | Verified pinned Bazel executables |
| `bazel/server` | Bazel installation and repository download caches |
| `bazel/repository-contents-v1` | Shared extracted reproducible repository trees |
| `bazel/tmp/bazel-jvm` | Managed JVM temporary files |
| `targets/bazel-v1/<checkout-id>` | Materialized xtask and other executable outputs |

Set `XTASK_CACHE_HOME` to an absolute directory to relocate the managed root, including JVM temporary
files. `bazel.cache.directory` relocates only the artifact cache. It must be empty or already marked
as an xtask-managed cache before xtask can prune or clear it. The `bazel-v1` target namespace lets
Bazel-built xtask executables coexist with existing cached Cargo target directories. Bootstrap and
workspace commands retain separate mutable outputs while sharing cached artifacts.

Ordinary native clean uses synchronous `bazel clean` for the workspace and bootstrap outputs, then
removes materialized executables. It retains generated graphs, cached Cargo resolution, downloaded
repositories, and Bazel servers, as well as the shared artifact cache. The next build can restore
cached compilation without repeating dependency provisioning. Failed maintenance preserves the
generated state and materialized binaries instead of falling back to a full purge.

`xtask +cache status` reports the artifact cache and last build; `doctor` checks the configuration and
runtime, `prune` applies the configured artifact size limit, and `clear` removes managed local
artifacts. `purge` explicitly stops this workspace's managed servers and removes its entire generated
state and materialized executables, preserving shared artifacts and provisioned runtimes. Use
`clear` and `purge` when both artifact entries and mutable state should be discarded. These commands
never delete repository sources or remote cache contents.

## Shared extracted repository cache

Bazel 8.4.2's local cache for reproducible fetched repository trees, including eligible
Rust toolchains, is enabled by default. Set `bazel.repository_contents_cache = false`
to opt out. The cache lives in `bazel/repository-contents-v1` under the managed root and is
shared by bootstrap and workspace commands, including separate checkouts. It avoids
repeated extraction and provisioning; compiled action results still use the artifact cache.

```toml
[bazel]
repository_contents_cache = false
```

Bazel checks each repository's rule and recorded inputs before reuse. Eligible repository
contents move into the shared cache, and checkout-specific external directories point to them.
Normal clean, workspace purge, artifact clear, and artifact prune preserve this storage.
Disabling the option stops new reuse without deleting the existing trees.

This extracted storage is outside `bazel.cache.max_bytes`. Bazel 8.4.2 applies age-based
collection after five minutes idle, with a fourteen-day unused-entry limit. It has no byte
budget for this cache. Its shared/exclusive locks coordinate builds and collection across
servers. Avoid deleting extracted trees during active builds; reclaim them through Bazel's
collection policy or after shutting down every server using the cache. Archive downloads,
extracted toolchains, generated state, and compiled artifacts are separate storage costs.

## Executables and tests

Named examples use their Cargo dev dependencies and required features. Native executable builds
materialize outputs atomically in the Bazel target namespace; rebuilding an example creates an
immutable output so an earlier returned executable remains usable until explicitly cleaned.

Rust test binaries execute on every invocation in their original package directory. Default test
selection and explicit `--doc` requests also execute supported documentation tests through stable
rustdoc. Library and dependency compilation can be cached; snippet compilation and execution run
again. Target selectors such as `--lib` and `--no-run` omit documentation tests, following Cargo's
selection rules. Explicit `--doc` overrides `doctest = false`; incompatible target selectors or
`--doc --no-run` produce an actionable error. Test filters, runtime arguments, and declared build
environment are forwarded to the test runner. Do not treat a warm test invocation as cached test
execution.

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
Undated nightly or beta toolchains, private registry mappings, custom target specifications,
cross-compilation that requires unmanaged target linkers, and Cargo settings without a faithful
native translation require `XTASK_BUILD_BACKEND=cargo`. Examples include custom runners or compiler
wrappers, per-package profile overrides, LTO, incremental compiler flags, and undeclared build
environment. The backend applies `build-override.opt-level` to host compilation. Other
build-override settings require Cargo.

Cargo configuration for an unrelated exact target triple is allowed. For example, a
`[target.wasm32-unknown-unknown]` Rust flag can coexist with a native Linux build.
Applicable target settings and conditional target selectors still require Cargo.

`RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` selecting `target-cpu=native` require the Cargo
override: the actual CPU model is not represented by the portable shared-cache platform key.
An explicit named CPU remains a declared compiler input and can use the native backend.

Selected procedural-macro tests with dev-dependencies also require the Cargo override until their
separate test-unit dependency contexts are represented. This includes unit, integration, and
documentation tests of that procedural-macro package.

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
