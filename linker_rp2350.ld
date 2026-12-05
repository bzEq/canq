OUTPUT_ARCH(riscv)
ENTRY(_start)

/* Raspberry Pi Pico 2 W (RP2350, Hazard3 RV32IMAC core 0).
 *
 * Code and rodata execute in place from QSPI flash (XIP window at
 * 0x1000_0000, served through the flash cache). Initialized data is
 * stored in flash and copied to SRAM by the boot code; .bss, the boot
 * stack and the heaps live in SRAM.
 *
 * SRAM layout (512 KiB usable, 0x2000_0000 .. 0x2008_0000):
 *   .data/.bss, then a 64 KiB boot stack, then a 64 KiB bump heap.
 *   The frame pool for task stacks starts at the fixed address
 *   FRAME_POOL_START below, which frames.rs mirrors as MEMORY_START;
 *   the ASSERT keeps the two in sync. The top 8 KiB (0x2008_0000 ..
 *   0x2008_2000) is ROM scratch SRAM (SRAM8/9) and is deliberately
 *   not used.
 */

FLASH_BASE = 0x10000000;
SRAM_BASE  = 0x20000000;
SRAM_END   = 0x20080000;
FRAME_POOL_START = 0x20030000; /* keep in sync with frames.rs MEMORY_START */

MEMORY
{
    FLASH (rx)  : ORIGIN = FLASH_BASE, LENGTH = 4M
    SRAM  (rwx) : ORIGIN = SRAM_BASE,  LENGTH = 512K
}

SECTIONS
{
    _skernel = FLASH_BASE;

    /* RP2350 bootrom image definition block; must be the first bytes in
     * flash so the ROM boots the Hazard3 core at _start (see boot asm). */
    .picobin : ALIGN(4)
    {
        KEEP(*(.picobin))
    } >FLASH

    .text : ALIGN(16)
    {
        _stext = .;
        *(.text.entry)
        *(.text .text.*)
        . = ALIGN(4);
        _etext = .;
    } >FLASH

    .rodata : ALIGN(16)
    {
        _srodata = .;
        *(.srodata .srodata.*)
        *(.rodata .rodata.*)
        . = ALIGN(4);
        _erodata = .;
    } >FLASH

    /* Initialized data: VMA in SRAM, LMA in flash right after .rodata. */
    .data : ALIGN(16)
    {
        _sdata = .;
        *(.data .data.*)
        *(.sdata .sdata.*)
        . = ALIGN(4);
        _edata = .;
    } >SRAM AT>FLASH
    _sidata = LOADADDR(.data);

    .bss (NOLOAD) : ALIGN(16)
    {
        _sbss = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        . = ALIGN(4);
        _ebss = .;
    } >SRAM

    /* Boot stack (grows down from _estack). Not part of the image. */
    .stack (NOLOAD) : ALIGN(16)
    {
        PROVIDE(_stack_bottom = .);
        . += 64K;
        PROVIDE(_estack = .);
    } >SRAM

    /* Bump heap for small kernel objects (alloc.rs). */
    . = ALIGN(4096);
    _heap_start = .;
    . += 64K;
    _heap_end = .;

    ASSERT(_heap_end <= FRAME_POOL_START,
           "SRAM layout overflowed into the frame pool; adjust linker_rp2350.ld")

    _ekernel = _heap_end;
}
