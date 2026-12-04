OUTPUT_ARCH(riscv)
ENTRY(_start)

/* QEMU virt + OpenSBI: OpenSBI lives at 0x8000_0000, we are loaded at 0x8020_0000. */
BASE_ADDRESS = 0x80200000;

SECTIONS
{
    . = BASE_ADDRESS;
    _skernel = .;

    .text : ALIGN(4096) {
        _stext = .;
        *(.text.entry)
        *(.text .text.*)
        . = ALIGN(4096);
        _etext = .;
    }

    .rodata : ALIGN(4096) {
        _srodata = .;
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
        . = ALIGN(4096);
        _erodata = .;
    }

    .data : ALIGN(4096) {
        _sdata = .;
        *(.data .data.*)
        *(.sdata .sdata.*)
        . = ALIGN(4096);
        _edata = .;
    }

    .bss : ALIGN(4096) {
        _sbss = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        . = ALIGN(4096);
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
