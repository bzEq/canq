# x86_64 virtual address-space layout

Status: accepted design for the x86_64 port.  The boot-time part is
implemented in `arch/x86_64/`: the final kernel PML4, HHDM, kernel-image
permissions, pre-created VMALLOC PDPTs, the no-identity CR3 switch,
NX/WP/PGE/SMEP/SMAP, IDT/TSS with `#DF` on IST1, LAPIC and PIT timers, IOAPIC
access, SMP AP bring-up on the shared kernel PML4 with IPIs, per-CPU `GS`
state, per-CPU TSS/TR with IST stacks, VMALLOC `ioremap` and guard-page
kernel stacks, a bitmap physical frame allocator with per-frame COW
reference counts, a minimal VMA/COW address-space core with fork-copy and
write-fault resolution, a per-CPU task scheduler with BSP/AP timer
preemption, per-CPU tick counts, AP idle tasks and targeted reschedule IPIs,
cross-CPU TLB shootdown with IPI acknowledgements, ring-3 tasks pinned to the
BSP and APs that trigger COW concurrently, same-address-space threads sharing
one PML4 and writable data page, ready- and running-task migration between
per-CPU run queues with a context-save handshake, a user remap syscall that
exercises cross-CPU TLB shootdown, a fixed-size process table with
`fork`/`wait4`/`execve`/`exit`, a Linux x86_64 syscall ABI, a Limine
initramfs with an ELF64 `/init`, a read-only initramfs VFS, anonymous
`mmap`/`brk` with demand paging, and a minimal user PML4 with
`SYSCALL`/`SYSRET`.  Full user address-space management (`fork` from
multi-threaded processes, signals, ASIDs), ELF loading and the Linux syscall
ABI, shootdown in the user unmap/mprotect paths, a VMALLOC free path,
PERCPU-region mappings and generic IRQ routing remain future work.
RISC-V QEMU and VisionFive 2 keep the identity-mapped Sv39 layout until the
architecture split is complete.  This document describes only the x86_64
layout.

## Goals

- No identity map.  Kernel code and data live at a fixed higher-half address;
  physical memory is reached through a direct map (HHDM).
- A shared kernel half and a private user half in every process, with
  supervisor/user separation enforced by the page tables.
- 4-level paging only, 48-bit canonical addresses, LA57 disabled.
- Compact, deterministic layout: fixed bases, no KASLR, no vmemmap.
- 1 GiB/2 MiB pages for the direct map; 4 KiB pages for the kernel image,
  MMIO and user memory.
- W^X for ordinary mappings (the existing explicit JIT window is the only
  exception), NX, SMEP and SMAP.  KPTI is not used initially.
- Low-latency direction: global kernel mappings, PCID/INVPCID, targeted TLB
  shootdowns, and no full TLB flush on every context switch.

Non-goals:

- IA32 compatibility mode, x32 ABI, 16/32-bit userland or real mode.
- 5-level paging.
- KASLR and KPTI in the first implementation.
- A `struct page` array/vmemmap.  Frame metadata stays bitmap + refcounts.

## Rationale

Canq targets interactive terminal hardware, not a high-throughput server.
The compact layout keeps the map fixed, small and easy to verify; 8 TiB of
HHDM and 16 TiB of VMALLOC cover the target hardware, with room to grow.
Linux's 64 TiB direct map, vmemmap array, KASLR windows and 5-level variants
are not needed here and would add virtual-address and metadata complexity
without a runtime benefit for this workload.  The low-latency work lives in
TLB handling, locks, timers and scheduling, not in the size of the virtual
regions.

## Address-space map

All addresses are 4-level canonical.  The user half is
`0x0000_0000_0000_0000`..`0x0000_7fff_ffff_ffff`; the kernel half starts at
`0xffff_8000_0000_0000`.

| Region | Start | End | Size | PML4 | Purpose |
| --- | --- | --- | --- | --- | --- |
| User | `0x0000_0000_0000_0000` | `0x0000_7fff_ffff_ffff` | 128 TiB | 0-255 | Per-process code, heap, mmap, stack |
| HHDM | `0xffff_8000_0000_0000` | `0xffff_87ff_ffff_ffff` | 8 TiB | 256-271 | Direct map of RAM |
| HHDM extension | `0xffff_8800_0000_0000` | `0xffff_8fff_ffff_ffff` | 8 TiB | 272-287 | Reserved; extends HHDM to 16 TiB |
| VMALLOC | `0xffff_9000_0000_0000` | `0xffff_9fff_ffff_ffff` | 16 TiB | 288-319 | `ioremap`, vmalloc, kernel stacks |
| Unused | `0xffff_a000_0000_0000` | `0xffff_fdff_ffff_ffff` | 94 TiB | 320-507 | Future fixmap/modules/EFI |
| PERCPU | `0xffff_fe00_0000_0000` | `0xffff_fe7f_ffff_ffff` | 512 GiB | 508 | Reserved for per-CPU/IST |
| Unused | `0xffff_fe80_0000_0000` | `0xffff_ffff_7fff_ffff` | ~1.5 TiB | 509-510 | Guard/reserved |
| Kernel image | `0xffff_ffff_8000_0000` | `0xffff_ffff_ffff_ffff` | 2 GiB | 511 | Text, rodata, data, bss |

The non-canonical hole
`0x0000_8000_0000_0000`..`0xffff_7fff_ffff_ffff` is never mapped.  A pointer
in the hole faults instead of aliasing user or kernel memory.

## Region rules

### User

The user half is private to each address space.  The first implementation
uses this sub-layout:

| Range | Use |
| --- | --- |
| `0x0000_0000_0040_0000` | ELF image / fixed PIE bias |
| after the image .. `0x0000_0000_4000_0000` | `brk` heap, 1 GiB limit |
| `0x0000_7f00_0000_0000` .. stack guard | `mmap`, 1 TiB window, grows up |
| `0x0000_7fff_ffff_0000` | Stack top; 8 MiB stack plus guard below |
| `0x0000_7fff_ffff_ffff` | `USER_TOP` |

- `ET_EXEC` images use their `p_vaddr`; `ET_DYN` images and the interpreter
  are placed with a fixed bias in the mmap window.  The layout is not
  randomized.
- The user stack has a `PROT_NONE` guard page below it.
- `copy_to_user`/`copy_from_user` accept only `UserVa < USER_TOP` and reject
  overflowed ranges.
- User PTEs have `U/S = 1`; no kernel mapping appears in PML4 0-255.

### HHDM

- Maps RAM regions from the boot memory map, not MMIO.  MMIO is mapped with
  `ioremap` in VMALLOC.
- `phys_to_virt(pa) = HHDM_BASE + pa` for a physical address covered by the
  direct map.  The result is a `KernelVa`, never a `UserVa`.
- Uses 1 GiB pages where possible, then 2 MiB, then 4 KiB.  All HHDM leaves
  are supervisor-only, global, RW and NX.
- The physical range occupied by the kernel image is split and re-protected
  so the direct-map alias does not create a writable/executable alias of
  kernel text or rodata: text is read-only NX, rodata is read-only NX, and
  data/bss is RW NX through the alias.
- The 8 TiB range is enough for the target hardware.  The following 8 TiB
  (PML4 272-287) is reserved so HHDM can grow to 16 TiB without moving
  VMALLOC.
- If RAM exceeds the reserved HHDM range, the layout must be revised; the
  kernel must not silently wrap `phys_to_virt`.

### VMALLOC

- Backs `ioremap`, `vmalloc` and kernel stacks.  16 TiB is reserved, split
  over PML4 288-319.
- The kernel PML4 pre-creates the 32 empty PDPTs for this range at boot and
  shares them with every user PML4.  Later mappings fill the shared PDPTs,
  so they are visible in every address space without synchronizing PML4
  copies.
- `ioremap` maps device pages with UC or WC attributes (`PCD`/`PWT`/PAT as
  appropriate), NX, global and supervisor-only.
- `vmalloc` mappings are RW NX, global and supervisor-only.  Kernel stacks
  are allocated here with a guard page below the stack; the stack pointer
  stays in the kernel half.  The kernel slab also maps fallback chunks and
  virtual segments that do not fit physical 2 MiB segments here, with a
  metadata page directly below the chunk data.  Freed virtual ranges are
  quarantined until a scheduler/idle TLB flush and then returned to the
  coalescing VA free list; empty VMALLOC page tables are pruned.
- VMALLOC addresses are not linearly convertible to physical addresses.
  `virt_to_phys` returns `None` for them; callers that need the physical
  address of a vmalloc page must walk the page table.
- No user mapping may point into VMALLOC.

### PERCPU

- Reserved for future per-CPU data, IST stacks and entry trampolines.
- The first x86_64 implementation may keep its per-CPU `Cpu` structures and
  IST stacks in `.bss`; the region stays unmapped until it is used.
- When used, it is RW NX, global and supervisor-only.

### Kernel image

- The kernel is linked at `KERNEL_BASE = 0xffff_ffff_8000_0000` with
  `mcmodel=kernel`.  The image must fit in the top 2 GiB.
- Limine reports the physical load base through
  `limine_executable_address_request.response.physical_base`; the virtual
  base must equal `KERNEL_BASE`.
- The image mapping covers `_skernel.._ebss` with 4 KiB pages:
  `.text` RX, `.rodata` R NX, `.data`/`.bss` RW NX.
- The boot stack and the copied `BootInfo` live in `.bss`; the page-table
  frames are allocated from RAM and are covered by the new HHDM mapping
  before the first CR3 switch.
- Kernel mappings are supervisor-only and global.  They are present in every
  user PML4.

### Non-canonical hole

Addresses between the user top and the HHDM base are not canonical for
4-level paging.  The kernel must reject them in `copy_to_user`,
`copy_from_user` and syscall pointer validation; the CPU raises `#GP` or
`#PF` if one is dereferenced.

## Page-table model

### Format

- 4 levels: PML4, PDPT, PD, PT.  `CR4.LA57 = 0`; `EFER.NXE = 1`;
  `CR0.WP = 1`.
- Leaf sizes: 1 GiB (PDPT `PS=1`), 2 MiB (PD `PS=1`), 4 KiB (PT).
- PTE bits used: `P`, `RW`, `US`, `PWT`, `PCD`, `A`, `D`, `PS`, `G`, `NX`.
- Software COW bit: available bit 9.  A COW leaf has `RW = 0` and bit 9 set.
- Cache attributes: `PCD` for UC, `PWT`/PAT for WC; the direct map and normal
  RAM use WB.
- No global user pages.  Kernel leaves are global; user leaves are not.

### Kernel PML4

The kernel PML4 is the address space used by the boot hart and by kernel
threads.  At boot it contains:

| PML4 | Content |
| --- | --- |
| 0-255 | Empty |
| 256-271 | HHDM leaves/tables for RAM |
| 272-287 | Reserved for HHDM growth |
| 288-319 | Shared VMALLOC PDPTs, initially empty |
| 320-507 | Empty |
| 508 | PERCPU (unmapped initially) |
| 509-510 | Empty |
| 511 | Kernel image |

### User PML4

- A new address space allocates one PML4 frame and copies entries 256-511
  from the kernel PML4.  These entries point to shared kernel PDPTs.
- Entries 0-255 are private.  `fork` copies the user half and applies COW;
  `exec` replaces the user half; `destroy` frees only the user half.
- The kernel PML4 itself is never modified by user address-space operations.
- Kernel threads run with the kernel PML4.  User tasks run with their own
  PML4.  System calls and interrupts do not switch CR3 because the kernel
  half is already present.

### TLB and CR3

- The first implementation may switch CR3 without PCID and accept a full
  non-global TLB flush.  The target design uses one PCID per address space,
  PCID 0 for the kernel PML4, and `INVPCID` for targeted shootdowns.
- Kernel mappings are global, so a user CR3 switch does not evict kernel
  translations.
- COW/fork write-protection and `munmap` shoot down only the affected
  address space.  A full-system `shootdown_all` is a fallback, not the
  normal path.
- KPTI is off, so the kernel half is present in user CR3s.  The half is
  supervisor-only, and SMEP/SMAP prevent user/kernel execution or access
  confusion.

### Protection

- `EFER.NXE`, `CR0.WP`, `CR4.SMEP`, `CR4.SMAP`, `CR4.PGE` are enabled.
- Ordinary leaves are never both writable and executable.  The existing
  explicit `map_jit` window is the only W+X exception; its HHDM alias is
  still NX, so the direct map cannot execute JIT pages.
- `copy_to_user`/`copy_from_user` bracket user accesses with `STAC`/`CLAC`.
  A store to a COW user page faults in supervisor mode and is resolved by
  the COW path before the instruction is retried.
- `sysretq` validates that the return `RCX` is canonical and inside the user
  window; a bad value becomes a signal, not a ring-0 fault.

## Boot protocol

### Limine

The x86_64 kernel is loaded by Limine as an ELF executable.  The relevant
requests are:

- `limine_memmap_request`
- `limine_hhdm_request`
- `limine_paging_mode_request` (request 4-level; verify the response)
- `limine_executable_address_request`
- `limine_executable_file_request` (path and cmdline)
- `limine_module_request` (initramfs)
- `limine_framebuffer_request`
- `limine_rsdp_request`
- `limine_mp_request`
- `limine_bootloader_info_request`

Limine enters the kernel in 64-bit long mode with paging enabled, WP and NX
enabled, interrupts disabled, and a bootloader-provided page table.  The
kernel requests `LIMINE_PAGING_MODE_X86_64_4LVL`, verifies the response, and
asserts `CR4.LA57 == 0`.  It never requests the 5-level mode.

### Early boot and BootInfo

The kernel cannot use Limine's page tables as its final address space, and
it cannot assume Limine's HHDM offset equals the final `HHDM_BASE`.  The boot
path therefore:

1. Sets up the boot stack in `.bss` and saves the Limine HHDM offset and
   `physical_base`.
2. Copies the memory map, module descriptors, framebuffer info, RSDP,
   cmdline and CPU list into static `BootInfo` storage in `.bss`.
3. Initializes the frame allocator from the copied memory map.  Until the
   CR3 switch, all physical access uses
   `boot_phys_to_virt(pa) = limine_hhdm_offset + pa`.
4. Builds the final kernel PML4 described above.  Page-table frames are
   allocated from RAM and accessed through the boot HHDM.
5. Loads the kernel GDT from `.bss`; interrupts stay disabled.
6. Writes the new PML4 physical address to CR3.  The next instruction, the
   stack, the GDT and `BootInfo` are all mapped by the new page tables, so no
   identity map or trampoline is needed.
7. Switches `phys_to_virt` to the fixed `HHDM_BASE`.  Limine-owned pointers
   are no longer used.

The old Limine page tables and bootloader-reclaimable memory stay reserved
until after the switch, then may be reclaimed once the layout is verified.

### BootInfo

The x86_64 `BootInfo` is the platform-neutral structure consumed by core
code:

- memory regions (`base`, `length`, `kind`)
- initrd module (`PhysAddr`, length)
- framebuffer (`PhysAddr`, width, height, pitch, format)
- RSDP physical address
- command line
- CPU list / boot CPU
- Limine HHDM offset (early boot only)

RISC-V builds the same structure from the device tree.

## Physical memory

- `frames` uses the Limine memory map: only usable RAM is managed; reserved,
  ACPI, framebuffer, module, kernel and bootloader regions are excluded.
- `PhysFrame` is identified by physical address/PFN.  All frame memory is
  accessed through `phys_to_virt`.
- The first implementation caps managed RAM at 64 GiB: the bitmap is 2 MiB
  and the refcount table is 32 MiB.  RAM above the cap is left unused and
  logged.  The HHDM address range is independent of this cap.  Dynamic frame
  metadata is required before larger machines are supported.
- There is no `vmemmap` and no `struct page`.  COW references are counted in
  the frame metadata table; only the last reference frees the frame.
- Page-table frames are ordinary frames, allocated from the same pool and
  zeroed through the HHDM.

## Address types and APIs

```rust
pub struct PhysAddr(usize);
pub struct KernelVa(usize);
pub struct UserVa(usize);

pub const HHDM_BASE: usize = 0xffff_8000_0000_0000;
pub const KERNEL_BASE: usize = 0xffff_ffff_8000_0000;
pub const USER_TOP: usize = 0x0000_7fff_ffff_ffff;

pub fn phys_to_virt(pa: PhysAddr) -> KernelVa;       // HHDM
pub fn virt_to_phys(va: KernelVa) -> Option<PhysAddr>; // HHDM or kernel image
```

- `phys_to_virt` is valid only for RAM covered by the HHDM.  Device MMIO must
  use `ioremap`.
- `virt_to_phys` accepts HHDM addresses and kernel-image addresses.  It
  returns `None` for VMALLOC, user addresses and unmapped holes.  A caller
  that needs the physical backing of a vmalloc page must walk the page table.
- `ioremap(PhysAddr, len, cache) -> KernelVa` allocates VMALLOC space,
  maps device pages and returns the kernel virtual address.
- `vmalloc(len) -> KernelVa` allocates RW NX pages in VMALLOC.  Kernel stacks
  are a specialized `vmalloc` with a guard page.
- `copy_to_user(UserVa, &[u8])` and `copy_from_user(&mut [u8], UserVa)` are
  the only APIs that dereference user addresses.

## Invariants

1. The five regions are disjoint and canonical; the non-canonical hole is
   unmapped.
2. HHDM maps RAM only.  MMIO is mapped only by `ioremap` in VMALLOC.
3. `phys_to_virt`/`virt_to_phys` round-trip for every managed frame and for
   the kernel image.
4. In every user PML4, entries 256-511 equal the kernel PML4 entries and
   point to shared kernel tables.  Entries 0-255 contain only user mappings.
5. Every user leaf has `U/S = 1`; every kernel leaf has `U/S = 0`.
6. Ordinary leaves are never W+X.  The explicit `map_jit` window is the only
   exception; kernel text is RX, rodata is R NX, and data, stacks, HHDM,
   VMALLOC and MMIO are NX.
7. The kernel image mapping covers `_skernel.._ebss`; the boot stack and
   `BootInfo` are mapped before the first CR3 switch.
8. `USER_TOP` is the highest valid user address; `sysretq` and user-copy
   paths reject non-canonical or out-of-range returns.
9. Kernel stacks have a guard page and are not reachable from user PTEs.
10. COW leaves have `RW = 0` and the software COW bit set; the last frame
    reference is the only one that frees the frame.

## Validation

The x86_64 port must add self-tests for:

- layout constants: regions disjoint, PML4 indices correct, all bases
  canonical;
- kernel image permissions: text RX, rodata R NX, data/bss RW NX;
- HHDM: `phys_to_virt`/`virt_to_phys` round-trip, large-page mapping,
  unmapped non-RAM holes;
- VMALLOC: `ioremap` map/read/unmap, cache attributes, `virt_to_phys`
  returns `None`;
- user isolation: a user task cannot read/write/execute the kernel half, and
  a kernel task cannot access user pointers without `copy_*_user`/SMAP;
- W^X: a writable/executable alias of kernel text does not exist through
  HHDM, and JIT pages are NX through HHDM;
- COW: fork/write isolation and targeted TLB shootdown;
- boot: the CR3 switch happens without an identity map, and `BootInfo` is
  copied before Limine pointers become invalid.

RISC-V keeps its existing Sv39 self-tests.  The arch-neutral tests should be
shared where possible.

## Low-latency notes

The layout is chosen for deterministic behavior, not throughput:

- Kernel mappings are global, so context switches do not flush them.
- PCID/INVPCID and targeted shootdowns are the target; a full CR3/TLB flush
  is a bring-up fallback only.
- KPTI is disabled; the kernel half is supervisor-only, with SMEP/SMAP.
- No KASLR: fixed addresses simplify tracing, crash logs and latency
  analysis.  This is an explicit security trade-off for a terminal-user
  system.
- The layout itself has no runtime cost.  IRQ-off time, per-mm locks,
  one-shot timers and shared-mm `vfork` are separate low-latency work items.

## Relationship to Linux

Linux's x86_64 direct map is the same concept: `page_offset_base + pa`,
`__va`/`__pa`, separate vmalloc and kernel-image mappings, and MMIO through
`ioremap`.  Linux's 4-level defaults are larger and randomized:

| Region | Linux 4-level default (before KASLR) | Canq compact |
| --- | --- | --- |
| Direct map | `0xffff_8880_0000_0000`, 64 TiB | `0xffff_8000_0000_0000`, 8 TiB |
| vmalloc | `0xffff_c900_0000_0000`, 32 TiB | `0xffff_9000_0000_0000`, 16 TiB |
| vmemmap | `0xffff_ea00_0000_0000` | Not used |
| per-CPU/entry | `0xffff_fe00_0000_0000` | `0xffff_fe00_0000_0000` |
| Kernel image | `0xffff_ffff_8000_0000` | Same |

The compact layout deliberately trades Linux's larger direct-map window and
established side regions for a smaller, fixed map with no vmemmap.  The
trade-off is documented above: RAM beyond the HHDM range requires a layout
revision, and there is no KASLR.

## Future extensions

- Grow HHDM from 8 TiB to 16 TiB using PML4 272-287.
- Grow VMALLOC into the unused 94 TiB if ioremap/vmalloc demand grows.
- Add fixmap/modules/EFI runtime in the unused range without moving the
  existing regions.
- Replace the 64 GiB frame metadata cap with dynamically allocated metadata.
- Add PCID/INVPCID, then consider KASLR within the fixed windows and KPTI as
  an optional hardening mode.
- 5-level paging requires a new layout document; it is not an in-place
  change.
- IA32 compatibility mode and x32 are permanently out of scope.
