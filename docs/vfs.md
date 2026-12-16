# Virtual filesystems: devfs, procfs, tmpfs and persist

**Status: implemented.**  Canq 0.10.0 added the mount dispatcher, devfs,
procfs and tmpfs; 0.12.0 adds the disk-backed `/persist` store.  The implicit
mount table is:

| mount  | backend |
|--------|---------|
| `/`    | read-only newc initramfs |
| `/tmp` | 32 x 256 KiB tmpfs |
| `/run` | 16 x 64 KiB tmpfs |
| `/dev/shm` | 32 x 256 KiB tmpfs |
| `/dev` | devtmpfs-like device nodes |
| `/proc`| generated procfs |
| `/persist` | legacy virtio-blk persistent store |

Path resolution, symlink following and directory enumeration are centralized
in `arch/riscv64/src/vfs.rs`; the syscall layer no longer dispatches to `fs`/`tmpfs`
directly.  The VFS follows symlinks component by component with an eight-level
loop limit and returns the resolved path when opening a directory.

## Devices

`/dev` exposes character devices:

| node | behaviour |
|------|-----------|
| `null` | read EOF, discard writes |
| `zero` | read zeroes, discard writes |
| `full` | read zeroes, writes fail with `ENOSPC` |
| `console`, `tty` | the 16550 console with the termios line discipline |
| `random`, `urandom` | deterministic xorshift bytes (not a security boundary) |

Opening `console`/`tty` creates a console descriptor.  `O_RDONLY` gives a
read-capable descriptor, `O_WRONLY` a write-capable one, and `O_RDWR` supports
both directions on the same fd.  Device nodes report `S_IFCHR` from `stat`;
`ls -l /dev` displays them as character devices.

## procfs

Generated files:

- `/proc/version`, `/proc/cpuinfo`, `/proc/meminfo`, `/proc/slabinfo`,
  `/proc/mounts`, `/proc/stat`, `/proc/uptime`;
- `/proc/self` and `/proc/<pid>` directories for every live process (thread
  group leader);
- `/proc/<pid>/{stat,cmdline,status,comm}`;
- `/proc/<pid>/{exe,cwd}` symlinks;
- `/proc/<pid>/fd` and `/proc/<pid>/fd/<n>`;
- `/proc/<pid>/task` listing every thread in the group, with
  `/proc/<pid>/task/<tid>` mirroring the same files.

`/proc/<pid>/status` reports `VmSize`, `VmRSS` and `VmPTE`.
`/proc/<pid>/stat` includes the trailing fields BusyBox's fast parser expects
(`rss_rlim` through `exit_signal`) even though most are zero.  `status` reports
the live thread count for the group.  `cmdline` is the last `execve` path
followed by a NUL; `ps` turns it into the command column.

Example session:

```text
~ # ls /dev
console  full     null     random   shm      tty      urandom
zero
~ # cat /proc/mounts
/dev/root / initramfs ro,relatime 0 0
tmpfs /tmp tmpfs rw,relatime 0 0
tmpfs /run tmpfs rw,relatime 0 0
tmpfs /dev/shm tmpfs rw,relatime 0 0
devtmpfs /dev devtmpfs rw,relatime 0 0
proc /proc proc rw,relatime 0 0
~ # ls -l /proc/self/exe
lrwxrwxrwx    1 0        0                7 Jan  1 00:00 /proc/self/exe -> /bin/ls
~ # ps
PID   USER     TIME  COMMAND
  114 0         0:00 /bin/sh
  120 0         0:00 /bin/ps
~ # mount
/dev/root on / type initramfs (ro,relatime)
tmpfs on /tmp type tmpfs (rw,relatime)
tmpfs on /run type tmpfs (rw,relatime)
tmpfs on /dev/shm type tmpfs (rw,relatime)
devtmpfs on /dev type devtmpfs (rw,relatime)
proc on /proc type proc (rw,relatime)
```

## tmpfs directories, symlinks and hard links

`/tmp` has regular files, explicit empty directories and symlinks in a
64 x 256 KiB pool (16 MiB total).  `/run` uses 16 x 64 KiB and `/dev/shm`
32 x 256 KiB.  Names may contain `/`, so
a file such as `a/b` also implies the directory `a`.  The following syscalls
are implemented:

- `mkdirat` (including `mkdir -p`), `unlinkat` with `AT_REMOVEDIR`;
- `symlinkat`, `readlinkat`;
- `linkat` for files and symlinks (directories and `/persist` are rejected);
- `renameat2` for files and symlinks (renaming directories is not supported).

Relative symlink targets are resolved against the link's directory; absolute
targets are used as-is.  `ln -s target link`, `cat link`, `cd` into a
symlinked directory, and executing a symlink all work.  Hard links share the
same data slot and inode number; the data survives until the last name is
unlinked.  The shell smoke test exercises `mkdir -p`, `ln -s`, `cat` through a
link, `ls -l`, and `rm -r`.  A boot self-test checks that `linkat` shares
writes, survives an unlink of either name, and frees the slot after the last
name is removed.

## Limitations

- Mounts are fixed at boot; there is no `mount(2)` or user-controlled mount
  table.  BusyBox `mount` lists `/proc/mounts` correctly.
- Only `/tmp`, `/run`, `/dev/shm` and `/persist` are writable.
  `mkdir`/`symlink`/`unlink` elsewhere return `EROFS`.  `/persist` remains a
  fixed 16-entry store of 64 KiB files, with write-through metadata and data;
  see [`docs/persist.md`](persist.md).
- Hard links are limited to the in-memory `/tmp`, `/run` and `/dev/shm`
  stores; `/persist` returns `EOPNOTSUPP` and cross-mount links return
  `EXDEV`.  Directory renames are not implemented.
- `/proc/<pid>/cwd` and `/proc/<pid>/fd` are only readable for the current
  process; other tasks can be inspected through `stat`/`cmdline`.
- `stat` does not expose real device numbers (`st_rdev` is zero), so
  `ls -l /dev` prints `0, 0` for every node.
- File modes are mostly synthetic; there is no permission enforcement.

## Verification

The embedded user-mode test opens `/proc/version`, `/dev/null` and a
create/write/truncate/hole sequence on `/persist`, checking the VFS stores
from `make verify`.  The external BusyBox shell smoke test adds `ls /dev`,
`/proc/version`, `/proc/mounts`, `ps`, `mount`, `/dev/full`, `mkdir -p`,
symlink traversal, `/persist` nesting and `rm -r`.
