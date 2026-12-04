OUTPUT_ARCH(riscv)
ENTRY(_start)

/* User virtual addresses live in root entry 4 (4 GiB .. 5 GiB), which the
 * kernel page table leaves empty.  Keep the image and the stack inside that
 * 1 GiB window. */
BASE_ADDRESS = 0x100000000;

SECTIONS
{
    . = BASE_ADDRESS;
    _suser = .;

    .text : ALIGN(4096) {
        *(.text.entry)
        *(.text .text.*)
        . = ALIGN(4096);
    }

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
        . = ALIGN(4096);
    }

    .data : ALIGN(4096) {
        *(.data .data.*)
        *(.sdata .sdata.*)
        . = ALIGN(4096);
    }

    .bss : ALIGN(4096) {
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        . = ALIGN(4096);
    }

    _euser = .;
    /DISCARD/ : {
        *(.eh_frame)
        *(.note .note.*)
    }
}
