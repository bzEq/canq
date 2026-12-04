#!/usr/bin/env python3
"""Build a newc cpio archive from a directory tree.

The kernel's initramfs parser only needs regular files; directories are
implicit.  Symlinks are resolved so the archive works with the current
lookup-only VFS.
"""
import os
import sys
import zlib


def add(out, ino, name, mode, data):
    name_bytes = name.encode() + b"\0"
    fields = [
        ino & 0xFFFFFFFF,
        mode,
        0,  # uid
        0,  # gid
        1,  # nlink
        0,  # mtime
        len(data),
        0,  # devmajor
        0,  # devminor
        0,  # rdevmajor
        0,  # rdevminor
        len(name_bytes),
        0,  # check
    ]
    out.extend(b"070701")
    for field in fields:
        out.extend(f"{field:08x}".encode())
    out.extend(name_bytes)
    while len(out) % 4:
        out.append(0)
    out.extend(data)
    while len(out) % 4:
        out.append(0)


def main():
    if len(sys.argv) != 3:
        sys.exit("usage: mkinitramfs.py <root-dir> <output.cpio>")
    root, output = sys.argv[1], sys.argv[2]
    out = bytearray()
    ino = 1
    for dirpath, _dirnames, filenames in os.walk(root):
        for filename in sorted(filenames):
            path = os.path.join(dirpath, filename)
            real = os.path.realpath(path)
            if not os.path.isfile(real):
                continue
            rel = os.path.relpath(path, root).replace(os.sep, "/")
            with open(real, "rb") as f:
                data = f.read()
            mode = 0o100755 if os.access(real, os.X_OK) else 0o100644
            # Identical files (the libc/loader aliases) share an inode so
            # ld.so's dev/ino duplicate check sees one mapping.
            file_ino = zlib.crc32(data) or 1
            add(out, file_ino, rel, mode, data)
            ino += 1
    add(out, 0, "TRAILER!!!", 0, b"")
    with open(output, "wb") as f:
        f.write(out)
    print(f"wrote {output}: {len(out)} bytes, {ino - 1} files")


if __name__ == "__main__":
    main()
