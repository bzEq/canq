# Loom models

Host-only permutation models for Canq's lock-free protocols:

- `refcount.rs` — compiles the real `arch/riscv64/src/refcount.rs` with Loom atomics and
  checks last-release uniqueness and retain/release balance;
- `shootdown.rs` — compiles the real `common/src/shootdown.rs` slot implementation
  and checks publication, per-hart generation acknowledgements, duplicate
  acks and pending drain;
- `timer.rs` — protocol mirror for insert/block versus expiry, early ticks,
  duplicate expiry, callback-timer cancel/expire exclusivity and stale
  generation reuse;
- `turnstile.rs` — protocol mirror for direct ownership handoff,
  priority-ordered waiters, mutual exclusion and priority-ceiling holder
  elevation.

The refcount and shootdown tests therefore exercise the kernel's source, not
a copy.  Timer and turnstile remain protocol-level mirrors because their
kernel code is coupled to the intrusive heap, runqueues and scheduler; the
runtime timer trace checks the real insert/expire ordering.  All models are
host-only and are not linked into the kernel.

Run them from the repository root with:

```sh
make loom
```

or directly (the kernel's `.cargo/config.toml` selects a RISC-V target, so the
host target must be explicit, and `--cfg loom` selects Loom atomics):

```sh
cd loom_models
RUSTFLAGS="--cfg loom" cargo test --target x86_64-unknown-linux-gnu
```
