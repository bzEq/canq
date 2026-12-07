#!/usr/bin/env python3
"""Flash a UF2 to the Pico 2 W by waiting for the BOOTSEL mass-storage drive.

Workflow: hold BOOTSEL while plugging in (or press reset with BOOTSEL held),
then run this script; it waits for the RP2350 drive to appear, copies the UF2,
waits for the drive to disappear (the board resets itself after flashing) and
exits 0.

Usage:
    python3 scripts/hil_flash.py [path/to/canq-rp2350.uf2]

Options:
    --timeout N   seconds to wait for the drive (default 180)
"""

import argparse
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path


def find_mount_points():
    """Return paths under /media/*/ that look like an RP2350 BOOTSEL drive."""
    media = Path("/media")
    found = []
    if not media.is_dir():
        return found
    for user in media.iterdir():
        if not user.is_dir():
            continue
        for mount in user.iterdir():
            if mount.is_dir() and "RP2350" in mount.name.upper():
                found.append(mount)
    return found


def wait_for_drive(timeout):
    """Block until an RP2350 BOOTSEL drive appears; return its path."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        drives = find_mount_points()
        if drives:
            print(f"bootloader drive: {drives[0]}")
            return drives[0]
        time.sleep(0.5)
    return None


def wait_for_unmount(path, timeout):
    """Block until the drive disappears (board resets after flashing)."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not path.exists():
            return True
        time.sleep(0.5)
    return False


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("uf2", nargs="?", default=None, help="UF2 file to flash")
    ap.add_argument("--timeout", type=int, default=180,
                    help="seconds to wait for the BOOTSEL drive (default 180)")
    args = ap.parse_args()

    uf2 = Path(args.uf2) if args.uf2 else \
        Path(__file__).resolve().parent.parent / "target/rp2350/canq-rp2350.uf2"
    if not uf2.is_file():
        print(f"error: UF2 not found: {uf2}", file=sys.stderr)
        return 1

    print(f"waiting for RP2350 BOOTSEL drive (timeout {args.timeout}s)...")
    print("hold BOOTSEL while plugging in / pressing reset if it is not already up")
    drive = wait_for_drive(args.timeout)
    if drive is None:
        print("error: no RP2350 bootloader drive appeared", file=sys.stderr)
        return 1

    # Make sure the copy lands fully before the board resets itself.
    tmp = drive / uf2.name
    shutil.copy2(uf2, tmp)
    subprocess.run(["sync"], check=True)
    print(f"copied {tmp} ({tmp.stat().st_size} bytes), waiting for reset...")

    if not wait_for_unmount(drive, timeout=30):
        print("error: drive did not disappear after copy", file=sys.stderr)
        return 1
    print("flash done; board should be running the new firmware")
    return 0


if __name__ == "__main__":
    sys.exit(main())
