#!/usr/bin/env python3
"""Measure xtask bootstrap plus repository compilation with isolated caches.

Run from a Bazel-enabled consumer repository, passing an installed v6-capable
xtask executable. The command after -- defaults to build --release. This script
does not modify sources or configuration. Remote caching follows xtask.toml;
use local mode for a genuinely cold-cache comparison.
"""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import tempfile
import time


def capture(command, workspace):
    result = subprocess.run(command, cwd=workspace, text=True, capture_output=True, check=False)
    return result.stdout.strip() if result.returncode == 0 else None


def file_hash(path):
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--xtask", required=True, help="path to the v6-capable xtask CLI")
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--backends", nargs="+", choices=["cargo", "cargo-sccache", "bazel"],
                        default=["cargo", "cargo-sccache", "bazel"])
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    executable = str(Path(args.xtask).resolve())
    command = args.command
    if command and command[0] == "--":
        command = command[1:]
    command = command or ["build", "--release"]
    if "cargo-sccache" in args.backends and not shutil.which("sccache"):
        parser.error("cargo-sccache requires sccache on PATH; select --backends cargo bazel otherwise")
    report = {
        "measured_at_utc": datetime.now(timezone.utc).isoformat(),
        "workspace": str(args.workspace.resolve()), "xtask": executable,
        "xtask_sha256": file_hash(Path(executable)),
        "command": command, "platform": platform.platform(),
        "rustc": capture(["rustc", "-vV"], args.workspace),
        "cargo": capture(["cargo", "--version"], args.workspace),
        "cargo_lock_sha256": file_hash(args.workspace / "Cargo.lock"),
        "revision": capture(["git", "rev-parse", "HEAD"], args.workspace),
        "working_tree_status": capture(["git", "status", "--porcelain"], args.workspace),
        "preinstalled_bazel_override": bool(os.environ.get("XTASK_BAZEL")),
        "backends": {},
    }
    with tempfile.TemporaryDirectory(prefix="xtask-build-benchmark-") as scratch:
        for backend in args.backends:
            cache = Path(scratch) / backend
            cache.mkdir()
            environment = os.environ.copy()
            # Do not inherit an unrelated compiler cache service configuration.
            for key in list(environment):
                if key.startswith("SCCACHE_") or key in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"]:
                    environment.pop(key)
            environment["XTASK_CACHE_HOME"] = str(cache / "xtask")
            environment["CARGO_TARGET_DIR"] = str(cache / "cargo-target")
            environment["XTASK_BUILD_BACKEND"] = "bazel" if backend == "bazel" else "cargo"
            cache_mode = None
            if backend == "bazel":
                status = subprocess.run([executable, "+cache", "status"], cwd=args.workspace,
                                        env=environment, text=True, capture_output=True, check=True)
                settings = dict(line.split(": ", 1) for line in status.stdout.splitlines() if ": " in line)
                artifact_cache = settings.get("Artifact cache")
                expected_cache = cache / "xtask/bazel/cache/v1"
                if not artifact_cache or Path(artifact_cache).resolve() != expected_cache.resolve():
                    parser.error("benchmark requires the default bazel.cache.directory so its local artifact cache is isolated")
                cache_mode = "remote+local" if settings.get("Cache mode", "").startswith("remote") else "local"
            if backend == "cargo-sccache":
                environment.update(RUSTC_WRAPPER=shutil.which("sccache"), CARGO_INCREMENTAL="0",
                                   SCCACHE_DIR=str(cache / "sccache"),
                                   SCCACHE_SERVER_UDS=str(cache / "sccache.sock"))
            timings = []
            build_summaries = []
            try:
                for run in range(args.runs + 1):
                    started = time.perf_counter()
                    subprocess.run([executable, *command], cwd=args.workspace, env=environment, check=True)
                    elapsed = time.perf_counter() - started
                    timings.append(elapsed)
                    if backend == "bazel":
                        summaries = list((cache / "xtask/bazel/workspaces").glob("*/last-build.json"))
                        latest = max(summaries, key=lambda path: path.stat().st_mtime_ns) if summaries else None
                        build_summaries.append(json.loads(latest.read_text()) if latest else None)
                    print(f"{backend} {'fresh-local' if run == 0 else 'warm'}: {elapsed:.3f}s", flush=True)
                report["backends"][backend] = {
                    "fresh_local_seconds": timings[0], "warm_seconds": timings[1:],
                    "warm_median_seconds": statistics.median(timings[1:]),
                    "warm_range_seconds": [min(timings[1:]), max(timings[1:])],
                }
                if backend == "bazel":
                    report["backends"][backend]["final_build_summaries"] = build_summaries
                    report["backends"][backend]["cache_mode"] = cache_mode
            finally:
                if backend == "cargo-sccache":
                    subprocess.run([shutil.which("sccache"), "--stop-server"], env=environment,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
                # Shut down native servers before deleting their mutable files.
                if backend == "bazel":
                    subprocess.run([executable, "+clean"], cwd=args.workspace, env=environment, check=False)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
