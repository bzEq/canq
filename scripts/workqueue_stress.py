#!/usr/bin/env python3
"""Run seeded workqueue stress campaigns under QEMU.

The seed and iteration count select the producer operation stream.  A run
passes only when the kernel prints WORKQUEUE STRESS PASSED and exits cleanly.
Failures are re-run once automatically and written with a replay script under
stress-out/.
"""
import argparse
import concurrent.futures
import os
import secrets
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "stress-out")


def build_id():
    try:
        rev = subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, text=True
        ).strip()
        dirty = subprocess.check_output(
            ["git", "status", "--porcelain"], cwd=ROOT, text=True
        ).strip()
        return rev + ("-dirty" if dirty else "")
    except (OSError, subprocess.CalledProcessError):
        return "unknown"


def clean_env(timeout, iters, seed):
    env = dict(os.environ)
    for key in ("CANQ_STRESS_SEED", "CANQ_STRESS_ITERS", "CANQ_TIMEOUT"):
        env.pop(key, None)
    env["CANQ_STRESS_SEED"] = str(seed)
    env["CANQ_STRESS_ITERS"] = str(iters)
    env["CANQ_TIMEOUT"] = str(timeout)
    return env


class RunResult:
    def __init__(self, seed, iters, ok, rc, timed_out, elapsed, output):
        self.seed = seed
        self.iters = iters
        self.ok = ok
        self.rc = rc
        self.timed_out = timed_out
        self.elapsed = elapsed
        self.output = output


def run_once(seed, iters, timeout, script):
    start = time.monotonic()
    timed_out = False
    rc = None
    try:
        proc = subprocess.run(
            [os.path.join(ROOT, script)],
            cwd=ROOT,
            env=clean_env(timeout, iters, seed),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout + 30,
        )
        output = proc.stdout.decode("utf-8", "replace")
        rc = proc.returncode
    except subprocess.TimeoutExpired as error:
        output = (error.stdout or b"").decode("utf-8", "replace")
        timed_out = True
    elapsed = time.monotonic() - start
    ok = (
        not timed_out
        and rc == 0
        and "WORKQUEUE STRESS PASSED" in output
        and "WORKQUEUE STRESS FAILED" not in output
        and "PANIC" not in output
        and "panicked" not in output
    )
    return RunResult(seed, iters, ok, rc, timed_out, elapsed, output)


def write_artifact(result, replay, script):
    os.makedirs(OUT, exist_ok=True)
    log_path = os.path.join(OUT, f"seed-{result.seed}-iters-{result.iters}.log")
    replay_path = os.path.join(OUT, f"seed-{result.seed}-iters-{result.iters}.sh")
    replay_text = (
        "reproduced" if replay is not None and not replay.ok else
        "not reproduced" if replay is not None else
        "not checked"
    )
    header = (
        f"build={build_id()} seed={result.seed} iters={result.iters} "
        f"rc={result.rc} timeout={result.timed_out} "
        f"replay={replay_text} script={script}\n"
    )
    with open(log_path, "w", encoding="utf-8") as log:
        log.write(header)
        log.write(result.output)
    replay_script = f"""#!/bin/sh
# Replay one workqueue stress input.
# The seed and iteration count are the complete producer input stream.
# build: {build_id()}
cd {ROOT!r}
CANQ_STRESS_SEED={result.seed} \\
CANQ_STRESS_ITERS={result.iters} \\
CANQ_TIMEOUT={max(30, int(result.elapsed) + 60)} \\
    ./{script}
"""
    with open(replay_path, "w", encoding="utf-8") as replay_file:
        replay_file.write(replay_script)
    os.chmod(replay_path, 0o755)
    return log_path, replay_path, replay_text


def report(result, log_path, replay_path, replay_text):
    if result.ok:
        print(f"seed={result.seed} {result.elapsed:.1f}s ok", flush=True)
        return
    print(
        f"seed={result.seed} FAILED rc={result.rc} timeout={result.timed_out} "
        f"{result.elapsed:.1f}s",
        flush=True,
    )
    print(f"  log:    {log_path}")
    print(f"  replay: {replay_path} ({replay_text})", flush=True)


def campaign(args):
    base = args.seed if args.seed is not None else secrets.randbits(64)
    seeds = [(base + i) & ((1 << 64) - 1) for i in range(args.runs)]
    print(
        f"stress: build={build_id()} runs={args.runs} iters={args.iters} "
        f"timeout={args.timeout}s script={args.script} seed_base={base}",
        flush=True,
    )
    failures = 0
    flaky = 0

    def one(seed):
        result = run_once(seed, args.iters, args.timeout, args.script)
        replay = None
        if not result.ok:
            replay = run_once(seed, args.iters, args.timeout, args.script)
        log_path, replay_path, replay_text = (
            write_artifact(result, replay, args.script)
            if not result.ok
            else (None, None, None)
        )
        return result, replay, log_path, replay_path, replay_text

    if args.jobs == 1:
        results = (one(seed) for seed in seeds)
        for result, replay, log_path, replay_path, replay_text in results:
            report(result, log_path, replay_path, replay_text)
            if not result.ok:
                failures += 1
                if replay is not None and replay.ok:
                    flaky += 1
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
            futures = [pool.submit(one, seed) for seed in seeds]
            for future in concurrent.futures.as_completed(futures):
                result, replay, log_path, replay_path, replay_text = future.result()
                report(result, log_path, replay_path, replay_text)
                if not result.ok:
                    failures += 1
                    if replay is not None and replay.ok:
                        flaky += 1

    print(
        f"stress: {args.runs - failures} passed, {failures} failed "
        f"({flaky} not reproducible on automatic replay)",
        flush=True,
    )
    return 1 if failures else 0


def replay(args):
    if args.seed is None:
        sys.exit("--replay requires --seed")
    print(
        f"replay: seed={args.seed} iters={args.iters} timeout={args.timeout}s "
        f"script={args.script}",
        flush=True,
    )
    result = run_once(args.seed, args.iters, args.timeout, args.script)
    if result.ok:
        print("replay: PASSED (the input did not reproduce a failure)")
        return 2
    log_path, replay_path, _ = write_artifact(result, result, args.script)
    print(
        f"replay: REPRODUCED rc={result.rc} timeout={result.timed_out} "
        f"{result.elapsed:.1f}s",
        flush=True,
    )
    print(f"  log:    {log_path}")
    print(f"  replay: {replay_path}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=10, help="number of seeds")
    parser.add_argument("--iters", type=int, default=10_000, help="iterations per producer")
    parser.add_argument("--timeout", type=int, default=30, help="QEMU timeout in seconds")
    parser.add_argument("--jobs", type=int, default=1, help="parallel QEMU runs")
    parser.add_argument("--seed", type=int, default=None, help="first seed")
    parser.add_argument(
        "--script",
        default="run32.sh",
        help="QEMU runner script (default: run32.sh)",
    )
    parser.add_argument(
        "--replay",
        action="store_true",
        help="run one seed and report whether it reproduces a failure",
    )
    args = parser.parse_args()
    if not os.path.isfile(os.path.join(ROOT, args.script)):
        sys.exit(f"missing runner script: {args.script}")
    if args.replay:
        return replay(args)
    return campaign(args)


if __name__ == "__main__":
    sys.exit(main())
