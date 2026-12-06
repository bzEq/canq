#!/usr/bin/env python3
"""Run randomized in-guest syscall fuzzing under QEMU.

Each run boots the kernel with a fuzz seed.  The seed and iteration count
fully determine the generated syscall stream, so a failure can be replayed
with the same two values.  A failing seed is re-run once automatically to
check that it is reproducible, and a replay script plus the full log are
written under fuzz-out/.
"""
import argparse
import concurrent.futures
import os
import secrets
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "fuzz-out")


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
    for key in (
        "CANQ_SHELL",
        "CANQ_INIT",
        "CANQ_GFX",
        "CANQ_INITRD",
        "CANQ_DISK",
        "CANQ_QMP",
        "CANQ_FUZZ_TRACE",
    ):
        env.pop(key, None)
    env["CANQ_FUZZ_SEED"] = str(seed)
    env["CANQ_FUZZ_ITERS"] = str(iters)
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


def run_once(seed, iters, timeout):
    start = time.monotonic()
    timed_out = False
    rc = None
    try:
        proc = subprocess.run(
            [os.path.join(ROOT, "run.sh")],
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
        and "FUZZ PASSED" in output
        and "FUZZ FAILED" not in output
        and "PANIC" not in output
        and "panicked" not in output
    )
    return RunResult(seed, iters, ok, rc, timed_out, elapsed, output)


def write_artifact(result, replay):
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
        f"replay={replay_text}\n"
    )
    with open(log_path, "w", encoding="utf-8") as log:
        log.write(header)
        log.write(result.output)
    script = f"""#!/bin/sh
# Replay the randomized syscall fuzz input that failed.
# The seed and iteration count are the complete input stream.
# build: {build_id()}
cd {ROOT!r}
CANQ_FUZZ_SEED={result.seed} \\
CANQ_FUZZ_ITERS={result.iters} \\
CANQ_TIMEOUT={max(30, int(result.elapsed) + 60)} \\
    ./run.sh
"""
    with open(replay_path, "w", encoding="utf-8") as replay_file:
        replay_file.write(script)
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
        f"fuzz: build={build_id()} runs={args.runs} iters={args.iters} "
        f"timeout={args.timeout}s seed_base={base}",
        flush=True,
    )
    failures = 0
    flaky = 0

    def one(seed):
        result = run_once(seed, args.iters, args.timeout)
        replay = None
        if not result.ok:
            replay = run_once(seed, args.iters, args.timeout)
        log_path, replay_path, replay_text = (
            write_artifact(result, replay) if not result.ok else (None, None, None)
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
        f"fuzz: {args.runs - failures} passed, {failures} failed "
        f"({flaky} not reproducible on automatic replay)",
        flush=True,
    )
    return 1 if failures else 0


def replay(args):
    if args.seed is None:
        sys.exit("--replay requires --seed")
    print(
        f"replay: seed={args.seed} iters={args.iters} timeout={args.timeout}s",
        flush=True,
    )
    result = run_once(args.seed, args.iters, args.timeout)
    if result.ok:
        print("replay: PASSED (the input did not reproduce a failure)")
        return 2
    log_path, replay_path, _ = write_artifact(result, result)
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
    parser.add_argument("--iters", type=int, default=10_000, help="model iterations")
    parser.add_argument("--timeout", type=int, default=30, help="QEMU timeout in seconds")
    parser.add_argument("--jobs", type=int, default=1, help="parallel QEMU runs")
    parser.add_argument("--seed", type=int, default=None, help="first seed")
    parser.add_argument(
        "--replay",
        action="store_true",
        help="run one seed and report whether it reproduces a failure",
    )
    args = parser.parse_args()
    if args.runs < 1 or args.iters < 1 or args.timeout < 1 or args.jobs < 1:
        sys.exit("runs, iters, timeout and jobs must be positive")
    return replay(args) if args.replay else campaign(args)


if __name__ == "__main__":
    sys.exit(main())
