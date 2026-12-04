#!/usr/bin/env python3
"""Same-seed rerun check (S2): simulated trace tests must write identical bytes.

Builds the given lifecycle-trace test binaries of spawned-concurrency with the
RUSTFLAGS in the environment (the simulator's cfgs) and
`--features lifecycle-trace,failpoints`, then runs every test twice, each run
writing its traces to its own directory:

  1. each binary in one process, its tests one after another
     (`--test-threads 1`) and each `sim_test` over its default seed sweep
     (0..8, or `SPAWNED_SIM_SEEDS`), so a trace file holds the last seed's
     world, which ran after every earlier test and seed of the binary;
  2. each test in a process of its own (as scripts/run-sim-tests.py runs
     them) with only that last seed (`SPAWNED_SIM_SEED`): the same world,
     run first in a fresh process.

The two directories must hold the same files with the same bytes. A
difference means a world depends on more than its seed: on what ran earlier
in the process (a process-global counter), the wall clock, OS entropy or an
unordered walk (docs/research/determinism-audit.md, D5).

Usage (docs/TESTING.md, "Same-seed reruns (S2)"):

  RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" \\
    python3 scripts/check-sim-rerun.py --jobs 4 \\
      --test supervision_trace --test cohort_trace ...

`--skip TARGET::TEST` leaves a test out of both runs. `--out DIR` keeps both runs' traces (default: a temporary
directory, removed on success).
"""
import argparse
import filecmp
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location(
    "run_sim_tests", os.path.join(HERE, "run-sim-tests.py"))
sim = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(sim)


def trace_env(directory):
    os.makedirs(directory, exist_ok=True)
    return dict(os.environ, LIFECYCLE_TRACE_DIR=os.path.abspath(directory))


def run_binary(target, exe, cwd, skip, timeout, env):
    """All of one binary's tests in one process, one after another."""
    cmd = [exe, "--test-threads", "1"]
    for name in skip:
        cmd += ["--skip", name]
    if skip:
        cmd.append("--exact")
    start = time.monotonic()
    try:
        out = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True,
                             text=True, timeout=timeout)
        status = "ok" if out.returncode == 0 else f"FAILED (exit {out.returncode})"
        text = out.stdout + out.stderr
    except subprocess.TimeoutExpired as e:
        status, text = f"TIMEOUT ({timeout:.0f}s)", str(e.stdout or "")
    return target, status, time.monotonic() - start, text


def differences(a, b):
    """Relative paths that are missing on one side or differ in bytes."""
    found = []
    stack = [("", filecmp.dircmp(a, b))]
    while stack:
        prefix, c = stack.pop()
        found += [os.path.join(prefix, n) + " (first run only)" for n in c.left_only]
        found += [os.path.join(prefix, n) + " (second run only)" for n in c.right_only]
        _, mismatch, errors = filecmp.cmpfiles(
            c.left, c.right, c.common_files, shallow=False)
        found += [os.path.join(prefix, n) for n in mismatch + errors]
        stack += [(os.path.join(prefix, n), sub) for n, sub in c.subdirs.items()]
    return sorted(found)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--test", action="append", required=True)
    ap.add_argument("--skip", action="append", default=[])
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--timeout", type=float, default=120)
    ap.add_argument("--out")
    ap.add_argument("--no-locked", action="store_true")
    args = ap.parse_args()

    bins = sim.build([("spawned-concurrency", False)], args.test,
                     not args.no_locked, "lifecycle-trace,failpoints")
    out = args.out or tempfile.mkdtemp(prefix="sim-rerun-")
    first, second = os.path.join(out, "first"), os.path.join(out, "second")
    for d in (first, second):
        shutil.rmtree(d, ignore_errors=True)
    start = time.monotonic()
    failed = []

    # 1. One process per binary, its tests in sequence.
    env = trace_env(first)
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for target, status, secs, text in pool.map(
            lambda b: run_binary(
                b[0], b[1], b[2],
                [s.split("::", 1)[1] for s in args.skip if s.startswith(b[0] + "::")],
                args.timeout * 10, env),
            bins,
        ):
            print(f"{status}: {target}, one process ({secs:.1f}s)", flush=True)
            if status != "ok":
                failed.append(target)
                print("\n".join(text.splitlines()[-60:]), flush=True)

    # 2. One process per test, the last seed only.
    seeds = int(os.environ.get("SPAWNED_SIM_SEEDS", "8"))
    env = dict(trace_env(second), SPAWNED_SIM_SEED=str(seeds - 1))
    jobs = []
    for target, exe, cwd in bins:
        jobs += [(target, exe, cwd, t) for t in sim.list_tests(exe, cwd)
                 if f"{target}::{t}" not in args.skip]
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for target, test, status, secs, text in pool.map(
            lambda j: sim.run_one(j, args.timeout, env), jobs
        ):
            if status != "ok":
                failed.append(f"{target}::{test}")
                print(f"{status}: {target}::{test} ({secs:.1f}s)", flush=True)
                print("\n".join(text.splitlines()[-60:]), flush=True)
    print(f"{len(jobs)} tests, one process each", flush=True)
    if failed:
        sys.exit(f"check-sim-rerun: {len(failed)} failed: {', '.join(failed)}")

    files = sum(len(f) for _, _, f in os.walk(first))
    diff = differences(first, second)
    secs = time.monotonic() - start
    if not files:
        sys.exit("check-sim-rerun: the tests wrote no traces")
    if diff:
        print(f"\n{len(diff)} of {files} trace files differ between the two runs:")
        for path in diff[:40]:
            print(f"  {path}")
            a, b = os.path.join(first, path), os.path.join(second, path)
            if os.path.isfile(a) and os.path.isfile(b):
                d = subprocess.run(["diff", "-u", a, b], capture_output=True, text=True)
                print("\n".join(l[:300] for l in d.stdout.splitlines()[:20]))
        print(f"traces kept in {out}")
        sys.exit(1)
    print(f"\n{files} trace files byte-identical across the two runs ({secs:.0f}s)")
    if not args.out:
        shutil.rmtree(out)


if __name__ == "__main__":
    main()
