# Running Clang on Canq

The next milestone is to run a real Clang binary in Canq user mode and compile
a C file on the machine.  This is a much larger target than a single syscall;
this document records the staged path so each kernel change has a concrete,
testable purpose.

## Target

1. Boot a statically linked Clang for `riscv64` (musl first).
2. Run `clang --version`.
3. Run `clang -c hello.c -o hello.o` with `-fintegrated-as`.
4. Later: link the object and grow towards a self-hosting toolchain.

Dynamic linking, signals, threads and a full Linux `/proc` are not required
for the first milestone.

## Stage 0: process image replacement

**Status: implemented.**

- `execve` replaces the current process with an ELF from the read-only image
  backend.
- The old address space is destroyed and its VMA/page tables/frames reclaimed.
- The new image starts at a fresh user stack.
- A kernel test execs the embedded freestanding program and verifies frame
  accounting.

Still missing for Clang: a file-backed VFS and a loader/runtime layout for
binaries linked outside the 4 GiB user window (see below).

## Stage 1: user ABI foundation

**FPU status: implemented.**  `sstatus.FS` is enabled at boot, and
`fpu_save`/`fpu_restore` preserve `f0..f31`/`fcsr` across task switches.
Two user FPU tasks alternate on one CPU in the self-test.

**argv/envp and auxv status: implemented.**  The initial process and
`execve` build the standard `[argc, argv..., NULL, envp..., NULL,
auxv..., AT_NULL]` layout on the new user stack; user-provided argv/envp are
copied from the old address space.  The auxv contains `AT_PHDR`, `AT_PHENT`,
`AT_PHNUM`, `AT_PAGESZ`, `AT_ENTRY`, `AT_RANDOM`, `AT_EXECFN` and the id
entries.  Static musl uses `AT_PHDR`/`AT_PHNUM` to find `PT_TLS` and then
sets `tp` itself, so the kernel does not need a TLS-specific syscall.

**Static musl status: implemented.**  A checked-in riscv64 musl hello
(`user/musl/hello`, rebuilt by `user/musl/build.sh`) is exec'd from the
initramfs, prints from `main`, verifies a `_Thread_local` variable and exits
through `exit_group`.  This exercises the Linux generic syscall numbers,
auxv parsing, TLS initialization and Linux-style `mmap`.

### Binary layout constraint

The current address space keeps the kernel identity-mapped in the low half
and reserves root entry 4 for user space (`4 GiB .. 5 GiB`).  Every
`PT_LOAD` segment and the entry point must lie in that window.  `ld.lld`
normally links a static executable at `0x10000`, which the loader rejects,
so the smoke-test binary is linked with:

```text
-Wl,--image-base=0x100000000 -Wl,--defsym=_DYNAMIC=0x100000000
```

The `_DYNAMIC` definition is needed because musl's `crt1.o` takes the
address of that weak symbol; resolving it to zero would need a PC-relative
range larger than 2 GiB.  A prebuilt Clang distribution will normally be
linked at the default low address.  There are three ways forward:

1. obtain/rebuild Clang with the same 4 GiB image base;
2. add a static-PIE/ET_DYN loader and let the runtime relocate the image;
3. move the kernel to the high half and support a normal low-address user
   layout.

Option 1 is the least kernel work and is the preferred first attempt.
Option 2 is also useful for shared libraries later.  Option 3 is the
long-term Linux-compatible layout but is a much larger paging change.

Acceptance: a static musl `hello` runs from `execve` and exits cleanly.
**Met by the checked-in hello fixture.**

## Stage 2: VFS and file descriptors

**Read-only status: implemented.**  `build.rs` creates a newc cpio archive
containing `/bin/canq-user` and `/hello.txt`; `src/fs.rs` parses it.  Each mm
has a 32-entry fd table with `0/1/2` on the UART and `openat`/`read`/`close`/
`lseek` for initramfs files.  The self-test opens, reads, seeks and closes
`/hello.txt` and checks missing paths/bad fds.

Still to do:

- `fstat`, `stat`, `getdents`, `readlinkat` and directory traversal.
- A writable in-memory filesystem for `/tmp` and compiler output.
- File-backed `mmap` for a dynamic loader and for Clang's shared libraries.
- A dynamic ELF loader (`PT_INTERP`, ET_DYN mappings) if the chosen Clang
  build is not static.
- Preserve/close-on-exec fd semantics; the current `execve` resets the mm's
  fd table.

Acceptance: a user program can open, read and write a file; Clang can read its
input and write an object file under `/tmp`.

## Stage 3: memory and syscall surface

**Memory status: partially implemented.**  QEMU now boots with 1 GiB of RAM,
the frame bitmap covers 262144 frames, the per-process user stack is 1 MiB,
and one anonymous `mmap` may request up to 64 MiB.

**File/syscall status: partial.**  The Linux generic numbers for
`openat`, `close`, `lseek`, `read`, `write`, `writev`, `exit`, `exit_group`,
`getpid`, `brk`, `mmap`, `munmap`, `mprotect`, `execve`, `wait4`,
`set_tid_address` and `set_robust_list` are dispatched.  The musl hello
proves the startup path.

**Allocator status: implemented.**  Linux `brk` maps the top 256 MiB of the
user window.  Anonymous `mmap(PROT_NONE)` reserves a VMA without a leaf PTE;
`mprotect` allocates frames when the range becomes accessible.  `MAP_FIXED`
PROT_NONE is supported over untracked `brk` pages, which is the guard-page
pattern musl's mallocng uses.  The musl hello exercises `malloc`/`free`,
`printf`/`dprintf` (`writev`) and a lazily protected `PROT_NONE` mapping.

Still to do:

- Add `clock_gettime`, `getrandom`, `uname`, `getuid`/`geteuid`/`getgid`/
  `getegid`, `prlimit64`, `rt_sigaction`, `rt_sigprocmask`, `ioctl`,
  `fcntl`, `fstat`/`newfstatat`, `readlinkat`, `getcwd` and
  `sched_getaffinity` as `--version` requires them.
- Add file-backed mappings if the chosen Clang build requires them.
- Add `futex`/threads only if the chosen Clang build needs them.

**Allocator acceptance met for musl mallocng.**  Still missing for Clang's
runtime: time/random/uname/stat/ioctl syscalls, writable output, and the
binary-layout decision above.

Acceptance: static Clang starts its runtime and reaches `--version`.

## Stage 4: Clang smoke test

- Obtain or rebuild a statically linked `riscv64` Clang whose image base is
  inside the 4 GiB user window (or add an ET_DYN/static-PIE loader first).
- Put the compiler, its resource headers and a minimal `hello.c` in the
  initramfs.  The current build embeds the initramfs in the kernel; a
  larger Clang image should move to QEMU `-initrd` loaded from the DTB.
- Run `clang --version`.
- Run `clang -c hello.c -o /tmp/hello.o -fintegrated-as` (and
  `-fintegrated-cc1` if the driver would otherwise exec a child).
- Verify the object header and, if possible, link a tiny executable with the
  same toolchain.

## Stage 5: verification

- QEMU boots with the larger memory layout.
- `execve` failure, malformed ELF, missing file and bad user pointer tests.
- fd/VFS leak and frame-accounting tests.
- A fixed-seed syscall fuzz extension for the file/exec paths.
- `make verify` remains the gate.

## Non-goals for the first Clang milestone

- Full Linux ABI compatibility.
- Dynamic loader and shared libraries.
- Signals as a user-visible feature.
- SMP load balancing and demand paging.
- Self-hosting Clang.
