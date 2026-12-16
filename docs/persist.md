# Persistent storage and user-space init

**Status: implemented.**  Canq 0.12.0 adds a legacy virtio-mmio block driver,
a small disk-backed filesystem mounted at `/persist`, and a minimal
`/sbin/init`.  The driver moved to PLIC interrupts in 0.18.0.

## virtio-blk

`arch/riscv64/src/virtio_blk.rs` scans the eight legacy virtio-mmio transports at
`0x1000_1000`.  QEMU's `virt` machine attaches `virtio-blk-device` to the
last free slot.  The driver:

- negotiates no optional features and uses the fixed 512-byte legacy sector
  size;
- builds one split virtqueue with eight descriptors (descriptor/available
  rings in the first page, used ring in the second);
- copies requests through two aligned bounce pages;
- registers the transport's PLIC source (`slot + 1`).  The top half reads
  `InterruptStatus`, writes `InterruptACK` and posts a semaphore; the
  submitting task blocks until the used ring advances or the request
  deadline expires;
- supports read and write requests of at most 4 KiB.

`run.sh` attaches a disk when `CANQ_DISK` is set and creates a 2 MiB sparse
image if the path does not exist:

```sh
CANQ_DISK=/tmp/canq.img CANQ_INIT=1 CANQ_INITRD=/path/to/initramfs ./run.sh
```

With the embedded archive, `/sbin/init` exists but `/bin/sh` does not; use the
external BusyBox initramfs for an interactive init boot.

The boot-time `/persist` load runs before the scheduler starts, so it still
polls the used ring.  Once tasks are running, requests sleep on the
completion semaphore instead of spinning with interrupts disabled.  Only one
request is in flight; the completing top half never touches the used ring.
The `/persist` store lock and the fd table use sleeping mutexes because they
are held across a write; the memory-only stores keep their IRQ spin lock.

## `/persist`

The persistent filesystem (`pfs`) is an instance of the same fixed file store
used by `/tmp`.  It is mounted at `/persist` and supports up to 16 entries,
names of at most 64 bytes (including `/`), directories and symlinks.  A file
or symlink holds at most 64 KiB.

On-disk layout:

| offset | contents |
|--------|----------|
| sector 0 | 4 KiB metadata block: `CANQPFS1`, version 1, 16 entry records |
| sector 8 | 1 MiB data pool: 16 slots of 64 KiB |

Each metadata record stores `used`, `kind` (file/dir/link), `name_len`, `len`
and the 64-byte name.  Directory entries are names; directories may be
implied by a nested name or created explicitly with `mkdir`.

Writes are write-through: changed 4 KiB data pages are written first, then
the metadata block (for size changes, creation, rename and unlink).
Truncate and holes created by seeking past EOF are zero-filled and persisted.
There is no journal or fsync; a crash can tear a metadata update, and the next
boot formats an image whose metadata fails validation.

A blank or invalid image is formatted automatically.  If no block device is
present, the device is read-only, or the image is too small, `/persist` is
mounted as a volatile in-memory store instead; boot logs the fallback.

`/proc/mounts` reports:

```text
pfs /persist pfs rw,relatime 0 0
```

## Init

With the `canq.init` boot argument (`CANQ_INIT=1` in `run.sh`), the kernel
skips its test suite and starts `/sbin/init` as the only user process.  The
embedded initramfs contains `/sbin/init` and a default `/etc/init.conf`:

```text
sysinit /bin/sh /etc/rcS
shell
```

The init program recognizes these actions:

- `sysinit <program> [args...]` — run and wait before other actions;
- `once <program> [args...]` — run and wait;
- `shell` — fork `/bin/sh -i` and wait for it.

The process is a normal Canq user task: it forks, execs and reaps its direct
children, and exits with the shell's status.  The kernel prints
`ALL TESTS PASSED` and exits QEMU when init exits zero.

`/etc` comes from the read-only initramfs.  `/persist` is the writable
persistent area.  Init is not a special PID 1; the kernel reaper still owns
children orphaned by other processes.

## Tests

- `make verify` runs the embedded `/persist` create/write/truncate/hole test
  on the volatile fallback.
- `scripts/init-smoke.py` boots twice with the same disk image, runs init's
  `rcS` and interactive shell, writes a file, reboots, and checks that the
  file survived.  `scripts/shell-smoke.sh` runs it after the ordinary shell
  smoke test.
