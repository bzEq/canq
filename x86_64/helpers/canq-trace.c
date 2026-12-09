/* Arm kernel syscall tracing for one pid: canq-trace <pid>. */
static long sys3(long nr, long a, long b, long c) {
    long result;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return result;
}

void _start(void) {
    long *sp;
    __asm__ volatile("mov %%rsp, %0" : "=r"(sp));
    long argc = sp[0];
    char **argv = (char **)&sp[1];
    if (argc > 1) {
        long pid = 0;
        const char *text = argv[1];
        while (*text >= '0' && *text <= '9') {
            pid = pid * 10 + (*text - '0');
            text++;
        }
        long mask = 0;
        if (argc > 2) {
            text = argv[2];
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
        long tid = 0;
        if (argc > 3) {
            text = argv[3];
            while (*text >= '0' && *text <= '9') {
                tid = tid * 10 + (*text - '0');
                text++;
            }
        }
        sys3(4099, pid, mask, tid);
    }
    sys3(60, 0, 0, 0);
    for (;;) {
    }
}
