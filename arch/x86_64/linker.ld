OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

KERNEL_BASE = 0xffffffff80000000;

SECTIONS
{
    . = KERNEL_BASE;
    _kernel_start = .;

    .text : ALIGN(4096) {
        _stext = .;
        KEEP(*(.text.entry))
        *(.text .text.*)
        . = ALIGN(4096);
        _etext = .;
    }

    .rodata : ALIGN(4096) {
        _srodata = .;
        *(.rodata .rodata.*)
        . = ALIGN(4096);
        _erodata = .;
    }

    .limine_requests : ALIGN(4096) {
        KEEP(*(.limine_requests_start))
        KEEP(*(.limine_requests))
        KEEP(*(.limine_requests_end))
    }

    .data : ALIGN(4096) {
        _sdata = .;
        *(.got .got.*)
        *(.data .data.*)
        . = ALIGN(4096);
        _edata = .;
    }

    .bss : ALIGN(4096) {
        _sbss = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(4096);
        _ebss = .;
    }

    _kernel_end = .;
}
