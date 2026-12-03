# tracel-xtask

Tracel xtask provides reusable build, check, test, and repository maintenance
commands for Rust projects. It requires Rust 1.89 or later.

Install the standalone launcher for framework v6:

```sh
cargo install tracel-xtask-cli --version 1.3.0 --locked
```

Add the framework to your repository's xtask crate. The `bazel` feature opts in
to native Bazel compilation on supported Linux and macOS hosts.

```toml
[dependencies]
tracel-xtask = { version = "=6.0.0", features = ["build", "compile", "check", "test", "bazel"] }
```

From the consumer repository, run a supported command through Bazel:

```sh
xtask --bazel build --target crates --only my-crate
xtask +cache status
```

Local read/write caching is enabled by default. xtask shares cached artifacts
across your workspaces and keeps each checkout's mutable build state separate.
Set `mode = "remote"` under `[bazel.cache]` in `xtask.toml` to configure an
optional authenticated HTTPS or gRPC cache.

[Set up a consumer](https://github.com/tracel-ai/xtask/blob/v6.0.0/docs/backend-modes.md)
and read the [Bazel cache guide](https://github.com/tracel-ai/xtask/blob/v6.0.0/docs/bazel.md)
for configuration examples and supported build inputs.
