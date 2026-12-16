/* Arm kernel syscall tracing for one pid: canq-trace <pid> [mask] [tid]. */
static long sys3(long nr, long a, long b, long c) {
    long result;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return result;
}

__attribute__((used, noinline)) static void trace_main(long argc, char **argv) {
    long pid = 0;
    long mask = 0;
    long tid = 0;
    if (argc > 1) {
        const char *text = argv[1];
        while (*text >= '0' && *text <= '9') {
            pid = pid * 10 + (*text - '0');
            text++;
        }
    }
    if (argc > 2) {
        const char *text = argv[2];
        int base = 10;
        if (text[0] == '0' && (text[1] == 'x' || text[1] == 'X')) {
            base = 16;
            text += 2;
        }
        for (;;) {
            int digit;
            if (*text >= '0' && *text <= '9') {
                digit = *text - '0';
            } else if (base == 16 && *text >= 'a' && *text <= 'f') {
                digit = *text - 'a' + 10;
            } else if (base == 16 && *text >= 'A' && *text <= 'F') {
                digit = *text - 'A' + 10;
            } else {
                break;
            }
            mask = mask * base + digit;
            text++;
        }
    }
    if (argc > 3) {
        const char *text = argv[3];
        while (*text >= '0' && *text <= '9') {
            tid = tid * 10 + (*text - '0');
            text++;
        }
    }
    sys3(4099, pid, mask, tid);
    sys3(60, 0, 0, 0);
    for (;;) {
    }
}

/* The C prologue saves registers before the inline stack pointer read, so
 * pick argc/argv up in a naked entry stub before calling the C part. */
__attribute__((naked)) void _start(void) {
    __asm__ volatile("mov (%rsp), %rdi\n"
                     "lea 8(%rsp), %rsi\n"
                     "and $-16, %rsp\n"
                     "call trace_main\n"
                     "ud2\n");
}
