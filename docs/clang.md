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

Still missing for Clang: TLS and a file-backed VFS.

## Stage 1: user ABI foundation

**FPU status: implemented.**  `sstatus.FS` is enabled at boot, and
`fpu_save`/`fpu_restore` preserve `f0..f31`/`fcsr` across task switches.
Two user FPU tasks alternate on one CPU in the self-test.

**argv/envp status: implemented.**  The initial process and `execve` build
the standard `[argc, argv..., NULL, envp..., NULL]` layout on the new user
stack; user-provided argv/envp are copied from the old address space.

Still to do:

- Set up the static musl thread pointer (`tp`) and TLS block.
- Add a small static musl smoke-test program before attempting Clang.

Acceptance: a static musl `hello` runs from `execve` and exits cleanly.

## Stage 2: VFS and file descriptors

**Read-only status: implemented.**  `build.rs` creates a newc cpio archive
containing `/bin/canq-user` and `/hello.txt`; `src/fs.rs` parses it.  Each mm
has a 32-entry fd table with `0/1/2` on the UART and `openat`/`read`/`close`/
`lseek` for initramfs files.  The self-test opens, reads, seeks and closes
`/hello.txt` and checks missing paths/bad fds.

Still to do:

- `write`, `fstat`, `stat`, `getdents` and directory traversal.
- A writable in-memory filesystem for `/tmp` and compiler output.
- Preserve/close-on-exec fd semantics; the current `execve` resets the mm's
  fd table.

Acceptance: a user program can open, read and write a file; Clang can read its
input and write an object file under `/tmp`.

## Stage 3: memory and syscall surface

**Memory status: partially implemented.**  QEMU now boots with 1 GiB of RAM,
the frame bitmap covers 262144 frames, the per-process user stack is 1 MiB,
and one anonymous `mmap` may request up to 64 MiB.

Still to do:

- Add `brk` and a larger/growable user stack if Clang needs it.
- Add file-backed mappings if the static Clang build requires them.
- Add musl startup stubs: `clock_gettime`, `getrandom`, `uname`,
  `set_tid_address`, `set_robust_list`, `prlimit64`, `rt_sigaction`,
  `ioctl(TIOCGWINSZ)`.
- Add `futex`/threads only if the chosen Clang build needs them.

Acceptance: static Clang starts its runtime and reaches `--version`.

## Stage 4: Clang smoke test

- Put a statically linked `riscv64` Clang and a minimal `hello.c` in the
  initramfs.
- Run `clang --version`.
- Run `clang -c hello.c -o /tmp/hello.o -fintegrated-as`.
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
