# Running Clang on Canq

**Status: the first Clang milestone is implemented.**  Canq boots Alpine's
riscv64 musl Clang 23.1.6 as a dynamically linked user process, runs
`clang --version`, and compiles a C file into an ELF object in a writable
tmpfs.  This document records the staged path and the remaining work towards
a self-hosting toolchain.

## Target

1. Run a `riscv64` Clang built for musl.
2. Run `clang --version`.
3. Run `clang -c hello.c -o /tmp/hello.o` with `-fintegrated-as`.
4. Later: link the object, grow a header/resource tree, and move towards a
   self-hosting toolchain.

Signals, threads and a full Linux `/proc` are not required for this
milestone.  Dynamic linking and shared libraries turned out to be the simpler
route for a prebuilt Clang and are implemented.

## Stage 0: process image replacement

**Status: implemented.**

- `execve` replaces the current process with an ELF from the initramfs (or an
  external QEMU `-initrd`) and destroys the old address space.
- The new image starts at a fresh user stack with `argc`/`argv`/`envp`.
- A kernel test execs the embedded freestanding program and verifies frame
  accounting.

## Stage 1: user ABI foundation

**FPU status: implemented.**  `sstatus.FS` is enabled at boot, and
`fpu_save`/`fpu_restore` preserve `f0..f31`/`fcsr` across task switches.
Two user FPU tasks alternate on one CPU in the self-test.

**argv/envp and auxv status: implemented.**  The initial process and
`execve` build `[argc, argv..., NULL, envp..., NULL, auxv..., AT_NULL]` on
the new user stack.  The auxv contains `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`,
`AT_PAGESZ`, `AT_BASE`, `AT_ENTRY`, `AT_RANDOM`, `AT_EXECFN` and the id
entries.  Static musl uses `AT_PHDR`/`AT_PHNUM` to find `PT_TLS` and sets
`tp` itself; the kernel does not need a TLS-specific syscall.  For a dynamic
image, `AT_ENTRY` is the program entry and `AT_BASE` is the interpreter load
bias.

**Static musl status: implemented.**  `user/musl/hello` is exec'd from the
initramfs; it verifies a `_Thread_local` variable, uses `malloc`/`free`,
`printf`/`dprintf`, a lazily protected `PROT_NONE` mapping and `munmap`.
This exercises the Linux generic ABI, auxv parsing, TLS and mallocng.

**Dynamic musl status: implemented.**  The kernel loader accepts `ET_DYN`,
loads a `PT_INTERP` program into the same address space, maps file-backed
segments and shared libraries, and passes the interpreter entry in
`sepc`/the task entry.  `user/musl/hello-dyn` is a PIE with
`PT_INTERP=/lib/ld-musl-riscv64.so.1`; `user/musl/hello-shared` links
against `libfoo.so` to exercise a second DSO.

### Binary layout constraint

The kernel remains identity-mapped in the low half and reserves root entry 4
for user space (`4 GiB .. 5 GiB`).  Every `PT_LOAD` segment and entry point
must lie in that window.  A static executable linked at the default
`0x10000` is rejected; the static musl fixture is linked with:

```text
-Wl,--image-base=0x100000000 -Wl,--defsym=_DYNAMIC=0x100000000
```

The `_DYNAMIC` definition avoids a PC-relative reference to zero outside the
±2 GiB range.  Dynamic executables are `ET_DYN` and are based at
`4 GiB + 1 MiB`; their interpreter is based at `4 GiB + 2 MiB`, so the
normal low-address link of a prebuilt Clang is not a problem.  A high-half
kernel or a larger user VA layout remains future work.

## Stage 2: VFS and file descriptors

**Status: implemented for the Clang smoke test.**

- `build.rs` creates a newc cpio archive; `src/fs.rs` parses it.  An optional
  QEMU `-initrd` archive is located through `/chosen`'s
  `linux,initrd-start/end` properties and replaces the embedded archive.
- Each mm has a 32-entry fd table with `0/1/2` on the UART and
  `openat`/`read`/`pread64`/`write`/`writev`/`lseek`/`close`/`fstat`/
  `newfstatat`/`faccessat`/`readlinkat`.
- `src/tmpfs.rs` provides a small writable pool (four 256 KiB files) for
  `/tmp`, with `O_CREAT`/`O_TRUNC`/`O_APPEND`, `renameat2` and `unlinkat`.
- File-backed `mmap` maps initramfs bytes; `MAP_FIXED` replaces a previous
  reservation/mapping for the dynamic loader.
- `execve` still resets the fd table; close-on-exec inheritance is future
  work.

Acceptance: Clang reads `/hello.c` and writes/renames `/tmp/hello.o`.
**Met.**

## Stage 3: memory and syscall surface

**Status: implemented for the smoke test.**

- QEMU boots with 1 GiB of RAM; the per-process user stack is 1 MiB and the
  user window is 1 GiB (image + stack, 64 MiB .. 768 MiB mmap window, 256 MiB
  `brk` heap at the top).
- Linux `brk` and `mmap` support mallocng's guard-page and lazy
  `PROT_NONE`/`mprotect` patterns.
- The loader/runtime syscall surface includes `pread64`, `fstat`,
  `newfstatat`, `faccessat`, `readlinkat`, `getcwd`, `fcntl`, `ioctl`,
  `renameat2`, `unlinkat`, `clock_gettime`, `gettimeofday`, `nanosleep`,
  `getrandom`, `uname`, `sysinfo`, `getrusage`, `getuid`/`geteuid`/`getgid`/
  `getegid`, `gettid`, `prlimit64`, `sigaltstack`, `rt_sigaction`,
  `rt_sigprocmask`, `sched_getaffinity`, `madvise` and `prctl`.
- `getcwd` is Linux 17; the Canq-only close/lseek calls were moved out of
  that number.

Still to do:

- A larger or growable tmpfs for general compilation and linking.
- A persistent writable filesystem (the current tmpfs is per boot).
- Signal delivery and a real `rt_sigreturn` if the chosen toolchain needs it.
- `futex`/threads only if a future Clang build needs them.
- `statx`, `getdents` and broader `/proc` support for tools that need them.

## Stage 4: Clang smoke test

**Status: implemented.**  `scripts/clang-smoke.sh`:

1. fetches pinned Alpine riscv64 packages with `scripts/fetch-clang.sh`
   (Clang, `libclang-cpp`, `libLLVM`, libstdc++, libgcc, musl, libffi, zlib,
   zstd, libxml2 and xz);
2. extracts them into a staging tree together with the embedded test files;
3. writes a newc archive with `scripts/mkinitramfs.py`;
4. boots QEMU with `CANQ_INITRD` so the kernel reserves and parses the
   external archive;
5. runs `clang --version`, then
   `clang -c /hello.c -o /tmp/hello.o -fintegrated-as -fintegrated-cc1
   -resource-dir /usr/lib/clang/23`, and checks the object's ELF magic.

Observed output:

```text
[user] clang test: exec /bin/clang --version
Alpine clang version 23.1.6
Target: riscv64-alpine-linux-musl
Thread model: posix
[user] clang: --version exited cleanly
[user] clang compile test: -c /hello.c -o /tmp/hello.o
[user] clang: -c wrote a 1352-byte ELF object
```

Reproduce with:

```sh
scripts/fetch-clang.sh /tmp/opencode/clang-apks
CANQ_CLANG_APKS=/tmp/opencode/clang-apks scripts/clang-smoke.sh
```

A closer Alpine mirror can be selected with
`CANQ_ALPINE_MIRROR=https://mirrors.tuna.tsinghua.edu.cn/alpine`.  The
normal `make verify` gate does not need these packages; it uses the small
embedded archive and skips the optional Clang phase.

## Stage 5: verification

- `make verify` remains the gate for the kernel: QEMU, heap, Loom, TLC,
  Kani and ten QEMU stress boots.
- The embedded self-test covers the static/dynamic musl fixtures and the
  shared-library load.
- The external-initramfs smoke test covers `clang --version` and `-c`.
- The next verification step is to parse/inspect the object (sections,
  machine, relocations) and link it with the same toolchain.

## Non-goals for the first Clang milestone

- Full Linux ABI compatibility.
- Signals as a user-visible feature.
- SMP load balancing and demand paging.
- Self-hosting Clang.
- A persistent writable root filesystem.
