/* Run a client with one extra command-line argument.  Used during bring-up
 * to disable session management and window-manager checks. */
#ifndef REAL_PATH
#define REAL_PATH "/usr/bin/true"
#endif
#ifndef EXTRA_ARG
#define EXTRA_ARG "--help"
#endif

static long sys3(long nr, long a, long b, long c) {
    long result;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return result;
}

static char *new_argv[64];

void wrapper_main(long *sp) {
    long argc = sp[0];
    char **argv = (char **)&sp[1];
    char **envp = argv + argc + 1;
    int i;
    for (i = 0; i < argc && i < 62; i++) {
        new_argv[i] = argv[i];
    }
    new_argv[i++] = EXTRA_ARG;
    new_argv[i] = 0;
    sys3(59, (long)REAL_PATH, (long)new_argv, (long)envp);
    sys3(60, 127, 0, 0);
    for (;;) {
    }
}

__attribute__((naked)) void _start(void) {
    /* Pass the original stack pointer before the compiler can push any
     * callee-saved registers over it. */
    __asm__ volatile("mov %rsp, %rdi\n"
                     "and $-16, %rsp\n"
                     "call wrapper_main\n");
}
