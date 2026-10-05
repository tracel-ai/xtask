# Local compilation smoke measurement

Measured on October 2, 2026 on macOS 27 arm64, using Rust/Cargo 1.98.0 and
the managed Bazel 8.4.2 executable. The consumer contained a trivial application
and an xtask depending on the actual local `tracel-xtask` v6 library with
`bazel`, `build`, `clean`, and `test` enabled. The workspace used resolver 2 and
`profile.dev.debug = 0`; xtask bootstrap used the ordinary release profile.

The measured command was `xtask build --exclude xtask`. Each backend received
fresh isolated xtask and Cargo target directories, followed by five unchanged
warm runs. Elapsed time includes xtask bootstrap and application compilation.
Cargo registry downloads were already available. Bazel was preinstalled;
Bazel rules and Rust toolchain provisioning were included in the fresh run.
There was no configured remote cache and no concurrent verification workload.

| Backend | One fresh run | Warm median | Warm range |
| --- | ---: | ---: | ---: |
| Cargo | 8.972 s | 0.198 s | 0.184–0.221 s |
| Native Bazel | 78.770 s | 0.777 s | 0.752–1.128 s |

All five warm Bazel invocations executed zero compilation actions for both
xtask bootstrap and the application. The final application build itself took
about 0.08 s; the end-to-end result also includes dependency discovery, graph
generation, frontend preparation, and command dispatch. Separate native and
TLS remote integration tests verified restoration after cleaning mutable
outputs and restoration into a fresh compatible checkout.

Cargo was faster for this tiny local workload. These results validate the
runner and warm action reuse; they do not establish a performance advantage
for large workspaces, source edits, branch switches, or remote CI. Those
workloads require the [full measurement protocol](bazel.md#performance-validation).
sccache was unavailable and was not measured.

Reproduce the comparison in an equivalent consumer with:

```bash
XTASK_BAZEL=/path/to/verified/bazel-8.4.2 \
python3 /path/to/xtask/scripts/benchmark-bazel.py \
  --xtask /path/to/v6-capable/xtask --workspace /path/to/consumer \
  --runs 5 --output /tmp/xtask-timings.json --backends cargo bazel \
  -- build --exclude xtask
```

The generated JSON retains all individual timings, tool versions, compiler
host, source state, executable and lockfile hashes, and final build action counts.
