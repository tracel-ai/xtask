# Burn compilation benchmark: Cargo, Bazel and Auto

Recorded on 2026-10-05 for the xtask **6.0.0 framework**. This is a finite local CPU comparison, not a claim that one backend is universally fastest. Backend configuration and compatibility are described in [the Bazel guide](bazel.md); selection policy and limits are in [Choosing Cargo or Bazel](backend-modes.md).

Cargo had the lowest fresh-edit median. Bazel reused the earlier compiled result much faster after source reversion. Auto selected Cargo for fresh edits and Bazel for reversion. Its editing session was **56.51 seconds**, versus Cargo's **62.39 seconds**: an observed **9.4% reduction** on this workload. That result is qualified by background load and three dependent edits. Including preparation and **26.09 seconds of explicit Bazel calibration**, Auto took **97.95 seconds**, versus Cargo's **74.31 seconds**. The short session did not repay the calibration cost.

## Workload and method

The public command built Burn Train with default features disabled. From an equivalent Burn checkout whose xtask enables the `bazel` feature:

```sh
CARGO_BUILD_JOBS=4 XTASK_BACKEND_VERBOSE=1 xtask --cargo build --target crates --only burn-train --no-default-features
CARGO_BUILD_JOBS=4 XTASK_BACKEND_VERBOSE=1 xtask --bazel build --target crates --only burn-train --no-default-features
CARGO_BUILD_JOBS=4 XTASK_BACKEND_VERBOSE=1 xtask --auto build --target crates --only burn-train --no-default-features
```

Each mode had independent private Cargo targets, native outputs, action caches and timing history. Only the backend actually chosen by that mode updated its state. This measured actual chronological sessions rather than choosing the minimum from independently warmed Cargo/Bazel rows. r5 continued retained private states from earlier investigation runs; tools/downloads were already provisioned. Preparation is included below but is not a globally cold installation measurement.

After preparation, each mode executed six timed commands: an unchanged warm build, three sequential distinct edits, restoration of the exact original source, and an unchanged warm build of that restored source. The edits changed a semantically equivalent expression in `crates/burn-std/src/id.rs`, affecting Train through its dependency chain. Output state was retained between these commands. Mode order rotated across edits; preparation order was fixed. Three dependent edits are not independent benchmark repetitions.

Reported values are full process wall time, including standalone CLI bootstrap, backend selection, frontend dispatch and compilation. Cargo bootstrap compiles xtask and then uses a warm `cargo run`; both are counted. Bootstrap and the requested Burn build have separate decisions. Cargo retained its normal incremental behavior; native Bazel used compiled-action reuse. No experimental native incremental worker is included.

Auto's two explicit Bazel calibration commands populated its own private native state. They are real counted costs, not automatic exploration performed by Auto. An existing successful explicit Bazel build can provide history without repeating this protocol's calibration, but that different adoption cost was not measured here.

## Final measured session

Seconds. Fresh-edit cells show the median and full minimum–maximum range of the three edits. The editing-session column sums all six commands; the full-total column also includes preparation and calibration.

| Mode | Preparation | Explicit calibration | Warm | Fresh edit median (range) | Revert | Warm revert | Six-command editing session | Full total |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Cargo | 11.92 | — | 2.72 | 13.88 (13.05–16.25) | 12.92 | 3.57 | 62.39 | 74.31 |
| Bazel | 19.11 | — | 2.97 | 19.06 (17.93–20.95) | 4.23 | 4.10 | 69.24 | 88.35 |
| Auto | 15.35 | 26.09 | 3.61 | 14.39 (14.07–15.41) | 4.73 | 4.31 | 56.51 | 97.95 |

The Auto warm request chose Bazel for bootstrap and Cargo for the Burn build. All three fresh edits chose Cargo for both scopes; both reversion requests chose Bazel for both. Successful timing observations were retained for both scopes in every command: **46 confirmed history entries across 23 successful commands**, with no skipped/disabled history entries. The normalized effective toolchain identity let each scope compare its own Cargo/Bazel history. This does not guarantee that future input scans or predictions will succeed.

## Environment, noise and limits

The host was an **Apple M4 Pro, 12 logical CPUs, 24 GiB RAM, macOS 27 on arm64**. Tools were Rust/Cargo **1.98.0**, Bazel **8.4.2** and rules_rust **0.74.0**. All compilation used **four jobs**. Sources, tool stores, targets, caches and temporary files were confined to the same external volume. That storage placement and the actively used laptop affect absolute timings.

All **23 final-session commands** had background-CPU and high-host-load flags; **12** also had swap-out activity. No row was removed. The 9.4% reduction is descriptive, not a significance claim or reliable tail-latency estimate. Resource sampling is retained in the archive; sampled CPU is a lower bound and summed resident memory can count shared pages twice.

This session covers one CPU build and its edit/revert history using private local caches. It does not measure WAN caches, GPU execution, a clean toolchain installation, every Burn feature, or every repository. Calibration may amortize differently over a longer session. Auto's hints are not action-cache keys, and the selected backend still checks its inputs. No perfect prediction or universal speedup is asserted.

## Provenance and retained evidence

The final measurement revision is **r5**, an investigation identifier rather than a released xtask version. The framework is **6.0.0**; the measured standalone CLI is a local unpublished build with manifest version **1.3.0**. The r5 manifest binds its source inputs, runner, tool binary and prior state:

- Measured CLI SHA-256: `1ebfac58e5642f0e3f2a341990ee8baa5c1bc8beead4049661865f49b57120f8`.
- Session runner SHA-256: `ac1526bf4809a51dc8fa6ef60a8ed9a6c0e2478197d86855b845b40586f4fbc2`.
- Original edited fixture SHA-256: `977e3bb0fc26991c7f70c92dc6142a10c4d5150faf1876e3be52480f9383c96e`.

The local archive retains **112 successful command records from r2–r5**, including preparation, calibration and all noise. The r1 trial remains archived but is excluded because rewriting unchanged bytes altered mtimes and invalidated Cargo's warm state. Earlier compilation/cache/incremental experiments are also preserved separately; their different revisions and methods are not pooled into this table.

Raw records, manifests, logs and historical reports are retained locally and are **not published with this repository**. This document therefore has no machine-specific evidence links. Final source audits matched all 146 framework and 2,261 Burn file bindings; edited source was restored exactly and owned Bazel servers were shut down with outputs preserved.

Final framework validation passed **320 workspace tests** (13 native fixtures ignored in that workspace invocation), strict all-features/all-targets Clippy with warnings denied, formatting, and release builds. The operational smoke passed all **27 Burn einsum unit tests in each mode**. A feature-off consumer passed legacy and forced Cargo routes even with a Bazel environment preference; explicit Bazel/Auto failed with the expected feature-required error. These checks establish tested behavior, not a universal performance advantage.
