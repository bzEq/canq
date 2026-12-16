/* Verify SIGCHLD delivery to a parent blocked in poll: a child exits, the
 * handler writes to a pipe, and poll must wake with POLLIN instead of waiting
 * for the timeout.  This mirrors the D-Bus activation babysitter. */
static long sys3(long nr, long a, long b, long c) {
    long result;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return result;
}

static long sys4(long nr, long a, long b, long c, long d) {
    long result;
    register long r10 __asm__("r10") = d;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c), "r"(r10)
                     : "rcx", "r11", "memory");
    return result;
}

static void put_cstr(const char *text) {
    long len = 0;
    while (text[len] != '\0') {
        len++;
    }
    sys3(1, 1, (long) text, len);
}

static void put_hex(long value) {
    char buf[19];
    int pos = 0;
    buf[pos++] = '0';
    buf[pos++] = 'x';
    if (value == 0) {
        buf[pos++] = '0';
    } else {
        char digits[16];
        int count = 0;
        unsigned long v = (unsigned long) value;
        while (v != 0) {
            digits[count++] = "0123456789abcdef"[v & 0xf];
            v >>= 4;
        }
        while (count > 0) {
            buf[pos++] = digits[--count];
        }
    }
    buf[pos++] = '\n';
    sys3(1, 1, (long) buf, pos);
}

static int sigpipe = -1;
static volatile long handler_hits = 0;
static volatile long handler_write = -1;

static void on_sigchld(int sig) {
    char byte = 1;
    (void) sig;
    handler_hits++;
    handler_write = sys3(1, sigpipe, (long) &byte, 1);
}

__attribute__((naked)) static void sig_restorer(void) {
    __asm__ volatile("mov $15, %rax\n"
                     "syscall\n");
}

__attribute__((used, noinline)) static void check_main(void) {
    int fds[2];
    if (sys3(293, (long) fds, 0, 0) < 0) {
        put_cstr("sigchld-check: pipe-fail\n");
        sys3(60, 1, 0, 0);
    }
    sigpipe = fds[1];

    struct {
        unsigned long handler;
        unsigned long flags;
        unsigned long restorer;
        unsigned long mask;
    } action = {(unsigned long) on_sigchld, 0x04000000UL,
                (unsigned long) sig_restorer, 0};
    if (sys4(13, 17, (long) &action, 0, 8) < 0) {
        put_cstr("sigchld-check: sigaction-fail\n");
        sys3(60, 1, 0, 0);
    }

    long pid = sys3(57, 0, 0, 0);
    if (pid == 0) {
        sys3(60, 42, 0, 0);
    }

    struct {
        int fd;
        short events;
        short revents;
    } pfd = {fds[0], 1, 0};
    long rc;
    do {
        pfd.revents = 0;
        rc = sys3(7, (long) &pfd, 1, 5000);
    } while (rc == -4);

    char byte;
    long got = 0;
    if (rc == 1 && (pfd.revents & 1) != 0) {
        got = sys3(0, fds[0], (long) &byte, 1);
    }
    long status = 0;
    long waited = sys4(61, pid, (long) &status, 0, 0);

    put_cstr("sigchld-check: fd0=");
    put_hex(fds[0]);
    put_cstr("sigchld-check: fd1=");
    put_hex(fds[1]);
    put_cstr("sigchld-check: revents=");
    put_hex(pfd.revents);
    put_cstr("sigchld-check: poll=");
    put_hex(rc);
    put_cstr("sigchld-check: hits=");
    put_hex(handler_hits);
    put_cstr("sigchld-check: write=");
    put_hex(handler_write);
    put_cstr("sigchld-check: read=");
    put_hex(got);
    put_cstr("sigchld-check: wait=");
    put_hex(waited);
    put_cstr("sigchld-check: status=");
    put_hex(status);

    int ok = rc == 1 && handler_hits == 1 && handler_write == 1 && got == 1 &&
             waited == pid && ((status >> 8) & 0xff) == 42;
    if (ok) {
        put_cstr("sigchld-check: ok\n");
        sys3(60, 0, 0, 0);
    }
    put_cstr("sigchld-check: fail\n");
    sys3(60, 1, 0, 0);
    for (;;) {
    }
}

__attribute__((naked)) void _start(void) {
    __asm__ volatile("and $-16, %rsp\n"
                     "call check_main\n"
                     "ud2\n");
}
