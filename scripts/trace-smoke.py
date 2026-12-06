#!/usr/bin/env python3
"""Boot with `canq.trace` and validate the shootdown/timer event traces.

This checks runtime event ordering against the invariants used by the TLA+
shootdown and timer models: a request is published once, every target acks
once, the request retires only after all targeted harts acked, a timer is
armed once per (task, deadline), and it expires only at or after its
deadline.
"""
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TRACE = re.compile(r"^TRACE (\d+) (\d+) (\d+) (\d+)$")
SD_PUBLISH, SD_ACK, SD_DONE = 1, 2, 3
TM_ARM, TM_EXPIRE, TM_CANCEL = 10, 11, 12


def fail(message):
    print(f"trace-smoke: FAIL: {message}", file=sys.stderr)
    return 1


def main():
    env = dict(os.environ)
    env["CANQ_TRACE"] = "1"
    env.setdefault("CANQ_TIMEOUT", "240")
    proc = subprocess.run(
        [os.path.join(ROOT, "run.sh")],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=int(env["CANQ_TIMEOUT"]) + 60,
    )
    text = proc.stdout.decode("utf-8", "replace")
    if proc.returncode != 0 or "ALL TESTS PASSED" not in text:
        print("trace-smoke: boot failed", file=sys.stderr)
        tail = text.splitlines()[-40:]
        print("\n".join(tail), file=sys.stderr)
        return 1

    shootdown = {}
    shootdown_done = set()
    orphan_acks = {}
    timers = {}
    counts = {SD_PUBLISH: 0, SD_ACK: 0, SD_DONE: 0, TM_ARM: 0, TM_EXPIRE: 0, TM_CANCEL: 0}
    dropped = None
    saw_begin = False
    saw_end = False
    for line in text.splitlines():
        if line == "TRACE begin":
            saw_begin = True
            continue
        if line == "TRACE end":
            saw_end = True
            continue
        if line.startswith("TRACE dropped "):
            dropped = int(line.split()[-1])
            continue
        match = TRACE.match(line)
        if not match:
            continue
        kind, a, b, c = (int(value) for value in match.groups())
        if kind in counts:
            counts[kind] += 1
        if kind == SD_PUBLISH:
            key = (a, b)
            if key in shootdown or key in shootdown_done:
                return fail(f"duplicate publish slot={a} gen={b}")
            if b == 0:
                return fail("publish with generation 0")
            if c == 0:
                return fail(f"publish slot={a} gen={b} with empty mask")
            request = {"mask": c, "acks": set()}
            # A target may observe the slot and record its ACK before the
            # initiator records PUBLISH; the ring is a lock order, not a
            # causal order across harts.  Validate buffered acks now.
            for hart in orphan_acks.pop(key, []):
                if not (c >> hart) & 1:
                    return fail(f"ack from non-target hart={hart} slot={a} gen={b}")
                if hart in request["acks"]:
                    return fail(f"duplicate ack hart={hart} slot={a} gen={b}")
                request["acks"].add(hart)
            shootdown[key] = request
        elif kind == SD_ACK:
            key = (a, c)
            request = shootdown.get(key)
            hart = b
            if request is None:
                # PUBLISH may be recorded after a concurrent target already
                # acknowledged; buffer until it arrives.
                orphan_acks.setdefault(key, []).append(hart)
                continue
            if not (request["mask"] >> hart) & 1:
                return fail(f"ack from non-target hart={hart} slot={a} gen={c}")
            if hart in request["acks"]:
                return fail(f"duplicate ack hart={hart} slot={a} gen={c}")
            request["acks"].add(hart)
        elif kind == SD_DONE:
            key = (a, b)
            request = shootdown.get(key)
            if request is None:
                return fail(f"done for unknown slot={a} gen={b}")
            expected = {hart for hart in range(64) if (request["mask"] >> hart) & 1}
            if request["acks"] != expected:
                missing = sorted(expected - request["acks"])
                return fail(f"done before all acks slot={a} gen={b}: missing {missing}")
            del shootdown[key]
            shootdown_done.add(key)
        elif kind == TM_ARM:
            key = (a, b)
            if key in timers:
                return fail(f"duplicate timer arm task={a} deadline={b}")
            timers[key] = None
        elif kind in (TM_EXPIRE, TM_CANCEL):
            key = (a, b)
            if key not in timers:
                return fail(f"timer {'expire' if kind == TM_EXPIRE else 'cancel'} without arm task={a} deadline={b}")
            if kind == TM_EXPIRE and c < b:
                return fail(f"early timer expiry task={a} deadline={b} now={c}")
            del timers[key]

    if not (saw_begin and saw_end):
        return fail("missing trace begin/end")
    if dropped != 0:
        return fail(f"trace ring dropped {dropped} events")
    if shootdown:
        return fail(f"unfinished shootdown requests: {sorted(shootdown)}")
    if orphan_acks:
        return fail(f"acks without publish: {sorted(orphan_acks)}")
    if timers:
        return fail(f"unfinished timers: {sorted(timers)}")
    if counts[SD_PUBLISH] == 0 or counts[TM_ARM] == 0:
        return fail("trace did not cover shootdown and timer events")
    print(
        "trace-smoke: ok "
        f"(publish={counts[SD_PUBLISH]} ack={counts[SD_ACK]} done={counts[SD_DONE]} "
        f"arm={counts[TM_ARM]} expire={counts[TM_EXPIRE]} cancel={counts[TM_CANCEL]})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
