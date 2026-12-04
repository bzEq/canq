# Loom models

Host-only permutation models for Canq's lock-free protocols:

- `refcount.rs` — last-release uniqueness and retain/release balance;
- `shootdown.rs` — slot publication, per-hart generation acknowledgements,
  duplicate acks and pending drain;
- `timer.rs` — insert/block versus expiry, early ticks and duplicate expiry;
- `turnstile.rs` — direct ownership handoff, priority-ordered waiters and
  mutual exclusion.

These models mirror the kernel protocols; they do not compile or link the
kernel's atomics.  Run them from the repository root with:

```sh
make loom
```

or directly (the kernel's `.cargo/config.toml` selects a RISC-V target, so the
host target must be explicit):

```sh
cd loom_models
cargo test --target x86_64-unknown-linux-gnu
```
