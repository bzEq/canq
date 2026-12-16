# VisionFive 2 (VF2)

**Status: UART shell bring-up.**  The RISC-V kernel builds for the StarFive
VisionFive 2 with `CANQ_BOARD=vf2`.  The board-specific path was verified on
hardware with a U-Boot loaded flat kernel and external BusyBox/clang initramfs;
QEMU `virt` remains the default build and the regression target.

## Board differences

- Kernel link/load address is `0x4020_0000` (`linker-vf2.ld`), with managed
  DRAM starting at `0x4000_0000` and the low `0x8_0000` reserved for U-Boot.
  The kernel heap is a 16 MiB bump region after `.bss`.
- UART0 is a DesignWare UART at `0x1000_0000` with 32-bit register spacing,
  PLIC source 32, and S-mode PLIC context 2 for the boot hart.
- OpenSBI on VF2 has no HSM, and the boot hart is hardware hart 1.  It is
  mapped to kernel CPU 0 and the kernel runs single-hart.
- The JH7110 U74 reports `ASIDLEN=0`.  VF2 forces ASID 0 and performs full
  TLB flushes on address-space switches and range shootdowns.
- QEMU-only virtio/ramfb devices are not probed.  The serial console and the
  built-in initramfs work as on QEMU.

## Building

```sh
CANQ_BOARD=vf2 cargo build --release --target-dir target/vf2
llvm-objcopy -O binary \
  target/vf2/riscv64gc-unknown-none-elf/release/canq canq-vf2.bin
```

`rust-objcopy -O binary` or a RISC-V `objcopy` works the same way.  The build
script also builds the embedded `user/` program and its small initramfs; no
board-specific build flags are needed for `user/`.

## Booting over U-Boot

Copy `canq-vf2.bin` to the FAT partition used by U-Boot.  For the built-in
shell, booting the kernel alone is enough:

```text
StarFive # fatload mmc 1:1 0x40200000 canq-vf2.bin
StarFive # go 0x40200000
```

The VF2 boot task starts an interactive shell on UART0 by default.  It runs
`/bin/sh` when the initramfs provides one and otherwise runs the small
built-in shell described below.  If the shell exits or is killed, the kernel
resets the terminal state and restarts it.

To use an external BusyBox/clang initramfs, load it at `0x48000000`, place a
device tree copy at the VF2 fallback address `0x4600_0000`, and add
`/chosen` properties before `go`.  The tested sequence is:

```text
StarFive # fatload mmc 1:1 0x40200000 canq-vf2.bin
StarFive # fatload mmc 1:1 0x48000000 initramfs.cpio
StarFive # fdt addr $fdtcontroladdr
StarFive # fdt move $fdtcontroladdr 0x46000000 0x100000
StarFive # fdt set /chosen linux,initrd-start <0x48000000>
StarFive # fdt set /chosen linux,initrd-end <0x48000000 + byte count from fatload>
StarFive # fdt set /chosen bootargs "canq.shell"
StarFive # go 0x40200000
```

Use the byte count printed by `fatload` to compute the initrd end in hex
(for a 274 MiB archive, `0x48000000 + 0x11199da4 = 0x59199da4`).
The initrd must stay inside the managed 2 GiB region
(`0x4000_0000`..`0xC000_0000`).  Loading it at `0x4800_0000` leaves room for
the 78 MiB flat kernel at `0x4020_0000` and the device tree at `0x4600_0000`.
With an external initramfs present, `canq.shell` is optional; the VF2 path
starts the shell by default.  Use `canq.init` in `bootargs` to boot
`/sbin/init` instead; it is restarted if it exits.

## Built-in shell

When `/bin/sh` is absent, the embedded user program provides a small command
loop over the same terminal line discipline:

```text
canq> help
built-in shell commands:
  help                 show this help
  echo [-n] [args...]  print arguments
  pwd                  print working directory
  cd [dir]             change directory
  ls [dir]             list a directory
  cat <file...>        print files
  uname                print kernel release and machine
  ps                   list processes
  <command> [args...]  run /bin/<command> or an executable path
  exit [status]        exit the shell
```

Arguments may be separated by spaces and quoted with `'...'`, `"..."` or
`\`.  External commands are fork/exec'd from `/bin/<command>` (or the given
path when it contains `/`) and waited for.  The embedded shell is intentionally
single-command only: it has no pipelines, redirection, variable expansion,
scripts, or job control.  Boot the external initramfs above for the full
BusyBox shell, Clang and the rest of the desktop tooling.

## Verification

QEMU still exercises the complete default path via `./check.sh`.  The VF2
image is cross-built with `CANQ_BOARD=vf2`; runtime checks on the board cover
UART0 RX interrupts, the shell prompt, listed built-in commands, external
`/bin/sh` or `/sbin/init`, and (with the external initramfs) Clang compile and
run.
