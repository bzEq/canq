# Syscall fuzzing

Canq has two layers of syscall fuzzing:

- the kernel self-test runs a fixed-seed fuzz as part of every normal boot;
- `make fuzz` boots only a fuzzer with host-selected seeds, so a campaign can
  run many independent inputs without repeating the rest of the test suite.

## Running a campaign

```sh
make fuzz
python3 scripts/fuzz.py --runs 100 --iters 50000 --jobs 4
```

Each run boots QEMU with `canq.fuzz=<seed> canq.fuzz_iters=<n>`.  The seed
and iteration count select the operation stream; QEMU is killed by the
per-run timeout if the kernel stops making progress.  A run passes only when
the kernel prints `FUZZ PASSED` and exits cleanly.  Kernel panics, user fatal
traps, `FUZZ FAILED`, timeouts and a non-zero QEMU exit are failures.

The script removes `CANQ_INITRD`, `CANQ_DISK`, `CANQ_INIT`, `CANQ_SHELL`,
`CANQ_GFX` and `CANQ_QMP` from the environment, so a fuzz boot never depends
on an external image or on the desktop configuration.

## Replay

The seed and iteration count are the complete input.  A failing run is
automatically rerun once with the same values; the log header records
`replay=reproduced` or `replay=not reproduced`.  The host script writes:

```text
fuzz-out/seed-<seed>-iters-<iters>.log
fuzz-out/seed-<seed>-iters-<iters>.sh
```

and prints both paths.  Replay manually with either form:

```sh
make fuzz-replay SEED=1234 ITERS=10000
# or
fuzz-out/seed-1234-iters-10000.sh
```

`scripts/fuzz.py --replay --seed 1234 --iters 10000` exits 0 when the failure
reproduces, 2 when the input passes (a race that did not recur), and 1 for
setup errors.  A replay is exact at the syscall-stream level: the fuzzer's
random choices and arguments are derived only from the seed and iteration
count.  Scheduling and interrupt timing are not replayed, so a race may be
reported as `not reproduced`; the log still contains the failing boot and
the replay script.

## What is exercised

The model phase checks mapping invariants while creating, splitting,
merging, partially unmapping and reusing VMAs.  It also runs `mprotect`,
page-content checks, invalid arguments, sleeps, yields and four `fork`/`wait`
rounds.  The raw phase picks from a safe allowlist and passes random values
for file descriptors, paths, pointers and lengths, including null, kernel
addresses, unaligned and near-`usize::MAX` pointers.  It covers:

- `openat`/`close`/`read`/`write`/`pread64`/`lseek`/`fstat`/`newfstatat`
  and `getdents64` on regular files, devices and directories;
- `getcwd`, `uname`, `gettimeofday`, `clock_gettime`, `getrusage`,
  `sched_getaffinity`, `getrandom`, `getpid`, `getppid` and `gettid`;
- `pipe2`, `eventfd2`, `timerfd_create`, `epoll_create1`, `memfd_create`,
  `socket`, `socketpair`, `fcntl`, `dup` and `dup3`;
- `readlinkat`, `faccessat2`, `openat` and `unlinkat` path handling;
- `mmap`/`mprotect`/`madvise`/`munmap` on a tracked range, plus nanosleep;
- unknown syscall numbers, which must return `ENOSYS`.

The allowlist deliberately excludes `exit`, `execve`, `clone`, `kill`,
`futex`, console reads and other operations that could terminate or block
the fuzzer outside the timeout mechanism.  The fuzzer does not require a
disk or a display.

After the user task and its fork children are reaped, the kernel checks that
the frame allocator is back to its pre-run baseline and that no TLB
shootdown slot is still busy.  Address-space or page-table leaks therefore
fail the run even if the kernel did not panic.

## Limits

This is a randomized syscall stream, not a coverage-guided fuzzer.  There is
no KCOV, no shared corpus and no mutation minimisation.  The seed is the
corpus entry; a failure report is reproducible only if the kernel bug is not
timing-dependent.  Host-side parser fuzzing of the initramfs, DTB and ELF
loaders is not wired up yet.

## Adding operations

Add safe syscalls to `raw_syscall_fuzz()` in `user/src/main.rs` and keep the
argument values within the existing pattern:

- valid buffers point into `FUZZ_BUF` or a local array;
- invalid pointers come from `fuzz_ptr()`;
- opened descriptors are closed before the operation returns;
- operations that can sleep take a bounded argument;
- operations that can destroy the current address space or process are not
  added to the allowlist.

Update the model phase only if an operation has a meaningful invariant that
can be checked immediately; otherwise leave it in the raw phase.
