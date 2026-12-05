#!/usr/bin/env python3
"""Resolve the Alpine package closure for the XFCE initramfs.

Reads the cached APKINDEX files (main and community) and prints pinned
``repo package-file`` lines for the requested root packages.  Usage:

    scripts/xfce-packages.py > scripts/xfce-packages.txt
"""
import sys

INDEXES = (
    ("main", "/tmp/opencode/apkindex/APKINDEX"),
    ("community", "/tmp/opencode/apkindex-community/APKINDEX"),
)

ROOTS = (
    "xfce4-session",
    "xfwm4",
    "xfce4-panel",
    "xfdesktop",
    "xfce4-settings",
    "xfce4-terminal",
    "thunar",
)


def parse(path):
    records = []
    cur = {}
    with open(path, errors="replace") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line:
                if cur:
                    records.append(cur)
                    cur = {}
                continue
            if len(line) > 1 and line[1] == ":":
                cur[line[0]] = line[2:]
    if cur:
        records.append(cur)
    return records


def version_key(v):
    parts = []
    for chunk in v.replace("_", ".").replace("-", ".").split("."):
        if chunk.isdigit():
            parts.append((0, int(chunk)))
        else:
            parts.append((1, chunk))
    return parts


def main():
    providers = {}
    packages = {}
    for repo, path in INDEXES:
        for rec in parse(path):
            name = rec.get("P")
            if not name:
                continue
            version = rec.get("V", "")
            arch = rec.get("A", "")
            if arch not in ("riscv64", "noarch"):
                continue
            packages[name] = (repo, name, version, rec)
            keys = {name}
            for token in rec.get("p", "").split():
                keys.add(token.split("=", 1)[0])
            for key in keys:
                old = providers.get(key)
                if old is None or version_key(version) > version_key(
                    packages[old][2]
                ):
                    providers[key] = name

    chosen = {}

    def add(name):
        if name in chosen:
            return
        if name not in packages:
            print(f"missing package {name}", file=sys.stderr)
            return
        chosen[name] = packages[name]
        repo, _, version, rec = packages[name]
        for token in rec.get("D", "").split():
            if token.startswith("!"):
                continue
            dep = token.split("=", 1)[0]
            for sep in (">", "<", "~"):
                dep = dep.split(sep, 1)[0]
            if dep.startswith(("so:", "pc:", "cmd:")):
                target = providers.get(dep)
                if target is None:
                    print(f"unresolved {dep} for {name}", file=sys.stderr)
            elif dep in packages:
                target = dep
            else:
                target = providers.get(dep)
                if target is None:
                    print(f"unresolved {dep} for {name}", file=sys.stderr)
            if target:
                add(target)

    for root in ROOTS:
        add(root)

    for name in sorted(chosen):
        repo, _, version, _ = chosen[name]
        print(f"{repo} {name}-{version}.apk")


if __name__ == "__main__":
    main()
