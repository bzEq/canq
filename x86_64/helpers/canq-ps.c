/* Dump kernel task and process tables.  Freestanding so it works with the
 * initramfs userland without a libc. */
static long sys3(long nr, long a, long b, long c) {
    long result;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return result;
}

void _start(void) {
    sys3(4098, 0, 0, 0);
    sys3(60, 0, 0, 0);
    for (;;) {
    }
}
