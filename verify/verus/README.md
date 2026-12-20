# Verus syscall IRQ proof

`syscall_irq.rs` verifies the RISC-V unified syscall interrupt contract as a
standalone state-machine model:

- trap entry saves the frame and clears `SIE`;
- the `handle_ecall` wrapper enables `SIE` once for the syscall body;
- polling wait loops preserve the enabled mask across yields;
- the wrapper masks `SIE` again before trap exit;
- `sys_execve`/`AddressSpace::switch_to` mask around the mm/satp install;
- the legacy body policy leaves `SIE` clear, so timer ticks cannot occur.

The bare-metal kernel crate uses inline assembly, raw user pointers and
`no_std` dependencies that Verus does not compile directly, so the proof
isolates the policy contract instead of annotating the full kernel crate.
Temporal liveness is checked separately by `specs/SyscallIrq.tla`.

Run with a Verus binary on `PATH` or an explicit path:

```sh
VERUS=/path/to/verus make verus
```
