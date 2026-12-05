# Virtual filesystems: devfs, procfs and symlinks

**Status: implemented.**  Canq 0.10.0 adds a small VFS layer with an implicit
mount table:

| mount  | backend |
|--------|---------|
| `/`    | read-only newc initramfs |
| `/tmp` | fixed-pool tmpfs |
| `/dev` | devtmpfs-like device nodes |
| `/proc`| generated procfs |

Path resolution, symlink following and directory enumeration are centralized
in `src/vfs.rs`; the syscall layer no longer dispatches to `fs`/`tmpfs`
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

- `/proc/version`, `/proc/cpuinfo`, `/proc/meminfo`, `/proc/mounts`,
  `/proc/stat`, `/proc/uptime`;
- `/proc/self` and `/proc/<pid>` directories for every live process (thread
  group leader);
- `/proc/<pid>/{stat,cmdline,status,comm}`;
- `/proc/<pid>/{exe,cwd}` symlinks;
- `/proc/<pid>/fd` and `/proc/<pid>/fd/<n>`;
- `/proc/<pid>/task` listing every thread in the group, with
  `/proc/<pid>/task/<tid>` mirroring the same files.

`/proc/<pid>/stat` includes the trailing fields BusyBox's fast parser expects
(`rss_rlim` through `exit_signal`) even though most are zero.  `status` reports
the live thread count for the group.  `cmdline` is the last `execve` path
followed by a NUL; `ps` turns it into the command column.

Example session:

```text
~ # ls /dev
console  full     null     random   tty      urandom  zero
~ # cat /proc/mounts
/dev/root / initramfs ro,relatime 0 0
tmpfs /tmp tmpfs rw,relatime 0 0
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
devtmpfs on /dev type devtmpfs (rw,relatime)
proc on /proc type proc (rw,relatime)
```

## tmpfs directories and symlinks

`/tmp` now has regular files, explicit empty directories and symlinks in one
fixed pool (16 entries, 64 KiB each, 1 MiB total).  Names may contain `/`, so
a file such as `a/b` also implies the directory `a`.  The following syscalls
are implemented:

- `mkdirat` (including `mkdir -p`), `unlinkat` with `AT_REMOVEDIR`;
- `symlinkat`, `readlinkat`;
- `renameat2` for files and symlinks (renaming directories is not supported).

Relative symlink targets are resolved against the link's directory; absolute
targets are used as-is.  `ln -s target link`, `cat link`, `cd` into a
symlinked directory, and executing a symlink all work.  The shell smoke test
exercises `mkdir -p`, `ln -s`, `cat` through a link, `ls -l`, and `rm -r`.

## Limitations

- Mounts are fixed at boot; there is no `mount(2)` or user-controlled mount
  table.  BusyBox `mount` lists `/proc/mounts` correctly.
- Only `/tmp` is writable.  `mkdir`/`symlink`/`unlink` elsewhere return
  `EROFS`.
- Hard links (`linkat`) and directory renames are not implemented.
- `/proc/<pid>/cwd` and `/proc/<pid>/fd` are only readable for the current
  process; other tasks can be inspected through `stat`/`cmdline`.
- `stat` does not expose real device numbers (`st_rdev` is zero), so
  `ls -l /dev` prints `0, 0` for every node.
- File modes are mostly synthetic; there is no permission enforcement.

## Verification

The embedded user-mode test opens `/proc/version` and `/dev/null`, checking
procfs/devfs from `make verify`.  The external BusyBox shell smoke test adds
`ls /dev`, `/proc/version`, `/proc/mounts`, `ps`, `mount`, `/dev/full`,
`mkdir -p`, symlink traversal and `rm -r`.
