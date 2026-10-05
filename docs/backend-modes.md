# Choosing Cargo or Bazel

The `bazel` Cargo feature enables native Bazel compilation. It does not remove
Cargo. Three mutually exclusive global flags select the backend policy:

```sh
xtask --cargo build --target crates --only my-crate
xtask --bazel build --target crates --only my-crate
xtask --auto build --target crates --only my-crate
```

An explicit flag takes precedence over `XTASK_BUILD_BACKEND`, which takes
precedence over the workspace's `xtask.toml`. Repository configuration is
inherited by workspaces and may be overridden at the workspace root:

```toml
[build]
backend = "auto" # cargo, bazel, or auto
```

Without a selection, existing behavior is retained: Cargo when the feature is
absent, native Bazel for supported compilation operations when it is enabled.
Explicit `--bazel` and `--auto` require the consumer's Bazel feature. `--cargo`
remains available without it. Flags after a literal `--` belong to the underlying
command or test harness and are not intercepted by the standalone CLI.

## Automatic selection

Auto is a conservative local policy, not a guarantee of the fastest build. It
uses the median of up to three recent successful observations for the requested
command and source state, with a switching margin to avoid small timing swings.
History is local, bounded to 128 records per workspace, and expires after seven
days. It stores digests and timings, not raw environment values. Unknown
or changed inputs favor Cargo; previously observed Bazel builds can provide
useful evidence for restoring earlier states. Timings describe the backend that
actually ran: xtask does not race two builds or infer the other backend's runtime.
Both backends still validate their own inputs, and tests still execute.

The selector also checks Cargo's most recently observed source state. An older
fast Cargo timing is not treated as warm when Cargo last compiled a different
edit, even after Bazel has restored the requested state.

Use `XTASK_BACKEND_VERBOSE=1` to inspect decisions. Compiling the cached xtask
frontend and running its requested build have separate decisions. A Cargo
bootstrap in auto mode does not force the later build to use Cargo. Switching
modes retains both backends' caches. Auto routes requests rejected by the native
capability check to Cargo before native execution. This includes unsupported
Cargo operations or arguments recognized by that check. Errors discovered later
while initializing the native engine or building its graph are reported.
Compiler, test, authentication, and TLS failures are also reported; none triggers
a retry through another backend. An explicit Bazel selection reports unsupported
requests instead of silently choosing Cargo.

Verbose diagnostics also explain whether timing history was recorded or skipped.
Dependency discovery and each repository snapshot have a one second scan budget;
these are individual scan budgets, not a total command deadline. Laptop load can
exhaust a budget, leaving selection without hints or skipping a successful build's
history entry. Repeating an explicit Bazel command with unchanged inputs can
establish warm observations when an earlier attempt could not record them.
Auto never runs extra calibration or exploration builds on its own.

Full-workspace auto clean clears both mutable output sets and retains the shared
Bazel artifacts. A package/profile-restricted Cargo clean remains scoped to
Cargo; it must not erase a broader native workspace. The standalone
`xtask --auto +clean` cleans the persistent Cargo frontend target and native
workspace outputs, including the Bazel frontend.

Initial limits: the hint covers Git state and external Git path dependencies,
not a guaranteed remote-cache hit. Untracked nonignored files are included;
ignored or dynamic build-script inputs are still checked by the selected backend
and can spoil a prediction. Warm-output detection is coarse. Auto may legitimately
stay on Cargo until a successful explicit Bazel invocation gives it native history.

For compatibility with Cargo target runners and dynamic-library environment,
explicit/auto Cargo bootstrap first compiles xtask, then uses a warm `cargo run`
to launch it. End-to-end wall time includes both Cargo invocations. Bootstrap
history currently measures the compilation stage, so it understates that second
launch cost. No-flag legacy Cargo launch remains a single `cargo run`.

## Set up a consumer

The framework crates are version 6.0.0. The standalone `tracel-xtask-cli` keeps its
independent version, 1.3.0. These backend-mode changes are currently available in
this source checkout; installing a registry release labelled 1.3.0 does not by
itself establish that it includes them. Until these changes are published,
install the CLI from the framework checkout:

```sh
cargo install --path crates/tracel-xtask-cli --locked
```

If an existing installation prevents replacement, add `--force`. In the
consumer's repository-local `xtask/Cargo.toml`, use the framework source path and
explicitly enable its Bazel feature alongside the commands you need:

```toml
[dependencies]
tracel-xtask = { path = "/path/to/xtask/crates/tracel-xtask", version = "=6.0.0", features = ["build", "compile", "check", "test", "clean", "bazel"] }
```

Replace the path with your framework checkout, or use an appropriate relative
path. Once framework v6 is published, remove the temporary `path` to use the
registry dependency. The `bazel` feature is an explicit opt-in: existing command
features, `all`, and `utils-all` do not enable it. With it enabled and no backend
override, supported compilation uses native Bazel, including the standalone
CLI's cached xtask build. Set `[build].backend = "auto"` only when you want
automatic selection as the repository or workspace preference.

From the consumer repository, run the same command with each mode:

```sh
xtask --cargo build --target crates --only my-crate
xtask --bazel build --target crates --only my-crate
xtask --auto build --target crates --only my-crate
```

Replace `my-crate` with a selected package. Keep any feature/profile arguments
identical between modes. `XTASK_BACKEND_VERBOSE=1` adds decision and history
diagnostics without changing the selected policy.

The standalone CLI selects the mode before compiling xtask itself. With a
repository's `cargo xtask --auto ...` alias, Cargo has already chosen how to
compile xtask before its flags can be parsed; the flag controls downstream
commands only. Use the standalone CLI to compare the complete pipeline.

## Compare modes over an editing session

Repeat the same command while unchanged, after a real source edit, and after
restoring the original bytes. Keep the same package, features, profile,
toolchain, and job count. Record the first invocation separately from warm runs.
Repeat each scenario and retain noisy observations when the machine is also
used for other work. Compare elapsed time for the entire command and editing
session; cache hits alone do not establish a speedup.

An untrained auto policy may choose Cargo throughout a session. Explicit Bazel
runs can provide local history, but the time spent establishing that history is
part of the adoption cost. Keep caches intact while switching within an auto
session; do not combine independently warmed per-backend timings and present
their minimum as an observed automatic result.

For independent sessions, give each mode a separate absolute `XTASK_CACHE_HOME`
and `CARGO_TARGET_DIR`, then retain those directories through that session's
edits and restores. This isolates Cargo outputs, native outputs, shared artifact
storage, and selection history between comparisons. Declare any custom
`bazel.cache.directory` separately: it overrides the artifact-cache location and
can otherwise make supposedly independent sessions share artifacts. Provisioning,
remote cache state, and background machine load also affect the comparison.
