#!/usr/bin/env python3
"""Build an uncompressed newc CPIO archive for the x86_64 test initramfs."""
import os
import stat
import sys


def entry(name: str, data: bytes, mode: int) -> bytes:
    name_bytes = name.encode() + b"\0"
    header = (
        "070701"
        + f"{1:08x}"  # ino
        + f"{mode:08x}"
        + f"{0:08x}"  # uid
        + f"{0:08x}"  # gid
        + f"{1:08x}"  # nlink
        + f"{0:08x}"  # mtime
        + f"{len(data):08x}"
        + f"{0:08x}"  # devmajor
        + f"{0:08x}"  # devminor
        + f"{0:08x}"  # rdevmajor
        + f"{0:08x}"  # rdevminor
        + f"{len(name_bytes):08x}"
        + f"{0:08x}"  # check
    ).encode()
    assert len(header) == 110
    out = header + name_bytes
    out += b"\0" * (-len(out) % 4)
    out += data
    out += b"\0" * (-len(out) % 4)
    return out


def main() -> int:
    if len(sys.argv) < 4 or (len(sys.argv) - 2) % 2 != 0:
        print(
            "usage: mkcpio.py OUTPUT ARCHIVE_PATH HOST_PATH [ARCHIVE_PATH HOST_PATH ...]",
            file=sys.stderr,
        )
        return 2
    output = sys.argv[1]
    out = bytearray()
    for i in range(2, len(sys.argv), 2):
        name = sys.argv[i].lstrip("/")
        host = sys.argv[i + 1]
        with open(host, "rb") as f:
            data = f.read()
        out += entry(name, data, stat.S_IFREG | 0o755)
    out += entry("TRAILER!!!", b"", 0)
    with open(output, "wb") as f:
        f.write(out)
    print(f"built {output} ({len(out)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
