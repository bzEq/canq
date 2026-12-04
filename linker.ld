OUTPUT_ARCH(riscv)
ENTRY(_start)

/* QEMU virt + OpenSBI: OpenSBI lives at 0x8000_0000, we are loaded at 0x8020_0000. */
BASE_ADDRESS = 0x80200000;

SECTIONS
{
    . = BASE_ADDRESS;
    _skernel = .;

    .text : ALIGN(4) {
        *(.text.entry)
        *(.text .text.*)
    }

    .rodata : ALIGN(16) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    }

    .data : ALIGN(16) {
        *(.data .data.*)
        *(.sdata .sdata.*)
    }

    .bss : ALIGN(16) {
        _sbss = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        _ebss = .;
    }

    /* per-hart boot stacks; not zeroed, not part of the image */
    . = ALIGN(4096);
    .stack (NOLOAD) : ALIGN(16) {
        *(.stack .stack.*)
    }

    . = ALIGN(4096);
    _heap_start = .;
    . += 16M;
    _heap_end = .;
    _ekernel = .;
}
