    .section .text
    .global _start
_start:
    // Linux x86_64: write(1, msg, len), then exit(7).
    mov $1, %eax
    mov $1, %edi
    lea msg(%rip), %rsi
    mov $msg_end - msg, %edx
    syscall

    mov $60, %eax
    mov $7, %edi
    syscall

1:
    jmp 1b

    .section .rodata
msg:
    .ascii "canq-x86: ELF /init running from the initramfs\n"
msg_end:
