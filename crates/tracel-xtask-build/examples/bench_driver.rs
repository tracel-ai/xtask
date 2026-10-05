//! Native build benchmark entry point. Not part of the public API.
//! Set XTASK_BENCH_DRIVER_METRICS to an absolute output path to retain timings.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, time::Instant};
use tracel_xtask_build::{
    BuildRequest, Engine,
    cache::{CacheOperation, manage_cache},
};

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let workspace = PathBuf::from(args.next().context("usage: bench_driver WORKSPACE REPOSITORY [--bootstrap PACKAGE BIN|--cache-clear|--cache-purge] -- CARGO_ARGS...")?);
    let repository = PathBuf::from(args.next().context("missing repository")?);
    let remaining: Vec<_> = args.collect();
    let boundary = remaining
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(remaining.len());
    let options = &remaining[..boundary];
    let cargo_args = remaining.get(boundary + 1..).unwrap_or_default();
    let started = Instant::now();
    let mut metrics = json!({"schema_version":1,"workspace":workspace,"cargo_args":cargo_args});
    let timing_enabled = env::var_os("XTASK_BUILD_TIMINGS").is_some_and(|value| value == "1");
    let mut stage_snapshot = None;
    let result: Result<i32> = (|| {
        if options == ["--cache-clear"] || options == ["--cache-purge"] {
            println!(
                "{}",
                manage_cache(
                    &repository,
                    &workspace,
                    if options == ["--cache-purge"] {
                        CacheOperation::Purge
                    } else {
                        CacheOperation::Clear
                    }
                )?
            );
            return Ok(0);
        }
        let initialize = Instant::now();
        let mut engine = Engine::new(&workspace, &repository)?;
        metrics["initialization_seconds"] = json!(initialize.elapsed().as_secs_f64());
        metrics["paths"] = json!({
            "workspace_root":engine.paths().workspace_root,
            "output_base":engine.paths().output_user_root,
            "artifact_cache":engine.paths().artifact_cache,
            "binaries":engine.paths().binaries,
        });
        let summary_path = engine.paths().workspace_root.join("last-build.json");
        let before = fs::read(&summary_path).ok();
        if timing_enabled {
            let path = engine.paths().workspace_root.join("last-stages.json");
            let before = fs::read(&path).ok();
            stage_snapshot = Some((path, before));
        }
        let refs: Vec<_> = cargo_args.iter().map(String::as_str).collect();
        let request = BuildRequest::from_cargo_args(&refs, &workspace, None)?;
        let invoke = Instant::now();
        let status = match options {
            [] => engine.execute(&request)?.code().unwrap_or(1),
            [flag, package, binary] if flag == "--bootstrap" => {
                engine = engine.for_bootstrap();
                let path = engine.build_binary(&request, package, binary)?;
                println!("Persistent xtask binary: {}", path.display());
                metrics["binary"] = json!(path);
                0
            }
            _ => bail!(
                "unsupported driver options; use --bootstrap PACKAGE BIN, --cache-clear, or --cache-purge"
            ),
        };
        metrics["engine_invocation_seconds"] = json!(invoke.elapsed().as_secs_f64());
        if let Ok(after) = fs::read(summary_path) {
            if before.as_ref() != Some(&after) {
                let summary: Value = serde_json::from_slice(&after)?;
                if let Some(compilation) = summary["elapsed_seconds"].as_f64() {
                    metrics["bazel_build_seconds"] = json!(compilation);
                    metrics["setup_materialization_and_test_seconds"] =
                        json!((invoke.elapsed().as_secs_f64() - compilation).max(0.0));
                }
                metrics["build_summary"] = summary;
            }
        }
        Ok(status)
    })();
    let stages = stage_snapshot.and_then(|(path, before)| {
        let after = fs::read(path).ok()?;
        if before.as_ref() == Some(&after) {
            return None;
        }
        serde_json::from_slice::<Value>(&after).ok()
    });
    if let Some(stages) = stages {
        metrics["engine_stages"] = stages;
    }
    metrics["driver_wall_seconds"] = json!(started.elapsed().as_secs_f64());
    metrics["success"] = json!(matches!(&result, Ok(0)));
    if let Err(error) = &result {
        metrics["error"] = json!(format!("{error:#}"));
    }
    if let Some(path) = env::var_os("XTASK_BENCH_DRIVER_METRICS") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            bail!("XTASK_BENCH_DRIVER_METRICS must be an absolute path");
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_vec_pretty(&metrics)?)?;
    }
    match result {
        Ok(0) => Ok(()),
        Ok(code) => std::process::exit(code),
        Err(error) => Err(error),
    }
}
