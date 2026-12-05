/* Boot entry for Raspberry Pi Pico 2 W (RP2350, Hazard3 RV32IMAC).
 *
 * The RP2350 bootrom scans flash for an image definition block (the
 * .picobin section below), sees a RISC-V executable for RP2350, switches
 * the boot socket to the Hazard3 core and jumps to _start in machine
 * mode. There is no SBI and no device tree: bare metal.
 *
 * Both sockets run Hazard3: for a RISC-V binary the bootrom resets both
 * cores and samples them into RISC-V mode (datasheet 3.9.1). Core 1 is
 * parked by the bootrom in its wait_for_vector sleep loop and is launched
 * by core 0 over the Secure SIO FIFO handshake (board::launch_core1);
 * core1_entry below is the launch target.
 *
 * The picobin layout mirrors pico-sdk's embedded_start_block.inc.S:
 *   marker | IMAGE_TYPE item (EXE, RISCV, RP2350) | ENTRY_POINT item
 *   (entry + initial SP) | LAST item (block word count) | next-block
 *   offset (0: no trailing block) | end marker.
 */

    /* ---- image definition block (must land at flash offset 0) ---- */
    .section .picobin, "a"
    .p2align 2
_picobin_start:
    .word 0xffffded3               /* PICOBIN_BLOCK_MARKER_START */
    .byte 0x42                     /* item: IMAGE_TYPE */
    .byte 0x01                     /* one word */
    .hword 0x1101                  /* EXE | CPU=RISCV | CHIP=RP2350 */
    .byte 0x44                     /* item: ENTRY_POINT */
    .byte 0x03                     /* three words until the next item */
    .byte 0x00                     /* pad */
    .byte 0x00                     /* pad */
    .word _start                   /* entry point */
    .word _estack                  /* initial stack pointer */
    .byte 0xff                     /* item: LAST */
    .hword (_picobin_end - _picobin_start - 16) / 4
    .byte 0x00                     /* pad */
    .word 0x00                     /* single block: loop offset 0 */
    .word 0xab123579               /* PICOBIN_BLOCK_MARKER_END */
_picobin_end:

    /* ---- reset code ---- */
    .section .text.entry
    .globl _start
_start:
    /* Park any unexpected trap instead of letting it escape into
     * whatever the bootrom left in mtvec. */
    la t0, .Ltrap_park
    csrw mtvec, t0

    /* Copy .data from its flash LMA to the SRAM VMA. */
    la t0, _sidata
    la t1, _sdata
    la t2, _edata
.Lcopy_data:
    bgeu t1, t2, .Ldata_done
    lw t3, 0(t0)
    sw t3, 0(t1)
    addi t0, t0, 4
    addi t1, t1, 4
    j .Lcopy_data
.Ldata_done:

    /* Zero .bss. */
    la t0, _sbss
    la t1, _ebss
.Lclear_bss:
    bgeu t0, t1, .Lbss_done
    sw zero, 0(t0)
    addi t0, t0, 4
    j .Lclear_bss
.Lbss_done:

    li a0, 0                       /* hartid: core 0 */
    li a1, 0                       /* no device tree */
    la sp, _estack
    tail rust_main

    .section .text
    /* ---- core 1 entry (launched by core 0 through the bootrom FIFO
     * handshake; see board::launch_core1) ----
     *
     * The bootrom's wait_for_vector path jumps here with sp already set
     * to the stack top core 0 sent and mtvec set to core 0's trap vector,
     * with interrupts disabled. gp is left at the bootrom's sentinel
     * value (-31); this kernel is built with -C relocation-model=static
     * and never forms gp-relative addresses, so that is harmless. Reload
     * sp from the linker symbol so the entry is self-contained (la is
     * PC-relative, so the bogus gp does not matter), then join the
     * kernel as hart 1. */
    .globl core1_entry
core1_entry:
    la sp, _estack1
    li a0, 1                       /* hartid: core 1 */
    li a1, 0                       /* no device tree */
    tail rust_secondary

.Ltrap_park:
    j .Ltrap_park
