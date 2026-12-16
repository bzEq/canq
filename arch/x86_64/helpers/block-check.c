/* Verify that poll/epoll/wait4 actually block and are woken by events, and
 * that a timed poll sleeps for the requested interval.  Uses raw syscalls so
 * it can be built without a libc into the initramfs. */
#define SYS_READ 0
#define SYS_WRITE 1
#define SYS_POLL 7
#define SYS_NANOSLEEP 35
#define SYS_FORK 57
#define SYS_EXIT 60
#define SYS_WAIT4 61
#define SYS_CLOCK_GETTIME 228
#define SYS_EPOLL_WAIT 232
#define SYS_EPOLL_CTL 233
#define SYS_EPOLL_CREATE1 291
#define SYS_PIPE2 293

#define POLLIN 1
#define EPOLL_CTL_ADD 1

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
    sys3(SYS_WRITE, 1, (long) text, len);
}

static void put_long(long value) {
    char buf[24];
    int pos = 0;
    unsigned long v;
    if (value < 0) {
        buf[pos++] = '-';
        v = (unsigned long) -value;
    } else {
        v = (unsigned long) value;
    }
    char digits[20];
    int count = 0;
    if (v == 0) {
        digits[count++] = '0';
    } else {
        while (v != 0) {
            digits[count++] = (char) ('0' + v % 10);
            v /= 10;
        }
    }
    while (count > 0) {
        buf[pos++] = digits[--count];
    }
    sys3(SYS_WRITE, 1, (long) buf, pos);
}

struct timespec {
    long sec;
    long nsec;
};

static long now_ms(void) {
    struct timespec ts;
    if (sys3(SYS_CLOCK_GETTIME, 1, (long) &ts, 0) < 0) {
        return -1;
    }
    return ts.sec * 1000 + ts.nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.sec = ms / 1000;
    ts.nsec = (ms % 1000) * 1000000;
    sys3(SYS_NANOSLEEP, (long) &ts, 0, 0);
}

struct pollfd {
    int fd;
    short events;
    short revents;
};

struct epoll_event {
    unsigned int events;
    unsigned long long data;
} __attribute__((packed));

static int failures;

static void report(const char *name, long value, long limit) {
    put_cstr("block-check: ");
    put_cstr(name);
    put_cstr("=");
    put_long(value);
    put_cstr("ms\n");
    if (value < limit || value > 1000) {
        failures++;
    }
}

static void check_poll_timeout(void) {
    long start = now_ms();
    long rc = sys3(SYS_POLL, 0, 0, 120);
    long dt = now_ms() - start;
    if (rc != 0) {
        put_cstr("block-check: poll-timeout-rc=");
        put_long(rc);
        put_cstr("\n");
        failures++;
        return;
    }
    report("poll-timeout", dt, 90);
}

static void check_poll_wake(void) {
    int fds[2];
    if (sys3(SYS_PIPE2, (long) fds, 0, 0) < 0) {
        put_cstr("block-check: pipe-fail\n");
        failures++;
        return;
    }
    long pid = sys3(SYS_FORK, 0, 0, 0);
    if (pid == 0) {
        sleep_ms(120);
        char byte = 'p';
        sys3(SYS_WRITE, fds[1], (long) &byte, 1);
        sys3(SYS_EXIT, 0, 0, 0);
        for (;;) {
        }
    }
    if (pid < 0) {
        put_cstr("block-check: poll-fork-fail\n");
        failures++;
        return;
    }

    struct pollfd pfd = {fds[0], POLLIN, 0};
    long start = now_ms();
    long rc;
    do {
        rc = sys3(SYS_POLL, (long) &pfd, 1, 1000);
    } while (rc == -4);
    long dt = now_ms() - start;
    char byte = 0;
    long got = rc == 1 ? sys3(SYS_READ, fds[0], (long) &byte, 1) : -1;
    long status = 0;
    long waited = sys4(SYS_WAIT4, pid, (long) &status, 0, 0);
    if (rc != 1 || (pfd.revents & POLLIN) == 0 || got != 1 || waited != pid) {
        put_cstr("block-check: poll-wake-fail rc=");
        put_long(rc);
        put_cstr(" revents=");
        put_long(pfd.revents);
        put_cstr(" read=");
        put_long(got);
        put_cstr(" wait=");
        put_long(waited);
        put_cstr("\n");
        failures++;
        return;
    }
    report("poll-wake", dt, 80);
}

static void check_epoll_wake(void) {
    int fds[2];
    if (sys3(SYS_PIPE2, (long) fds, 0, 0) < 0) {
        put_cstr("block-check: epoll-pipe-fail\n");
        failures++;
        return;
    }
    long ep = sys3(SYS_EPOLL_CREATE1, 0, 0, 0);
    if (ep < 0) {
        put_cstr("block-check: epoll-create-fail\n");
        failures++;
        return;
    }
    struct epoll_event add = {POLLIN, 0x1234};
    if (sys4(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, fds[0], (long) &add) < 0) {
        put_cstr("block-check: epoll-ctl-fail\n");
        failures++;
        return;
    }

    long pid = sys3(SYS_FORK, 0, 0, 0);
    if (pid == 0) {
        sleep_ms(120);
        char byte = 'e';
        sys3(SYS_WRITE, fds[1], (long) &byte, 1);
        sys3(SYS_EXIT, 0, 0, 0);
        for (;;) {
        }
    }
    if (pid < 0) {
        put_cstr("block-check: epoll-fork-fail\n");
        failures++;
        return;
    }

    struct epoll_event event;
    long start = now_ms();
    long rc;
    do {
        rc = sys4(SYS_EPOLL_WAIT, ep, (long) &event, 1, 1000);
    } while (rc == -4);
    long dt = now_ms() - start;
    char byte = 0;
    long got = rc == 1 ? sys3(SYS_READ, fds[0], (long) &byte, 1) : -1;
    long status = 0;
    long waited = sys4(SYS_WAIT4, pid, (long) &status, 0, 0);
    if (rc != 1 || (event.events & POLLIN) == 0 || event.data != 0x1234 ||
        got != 1 || waited != pid) {
        put_cstr("block-check: epoll-wake-fail rc=");
        put_long(rc);
        put_cstr(" events=");
        put_long(event.events);
        put_cstr(" data=");
        put_long((long) event.data);
        put_cstr(" wait=");
        put_long(waited);
        put_cstr("\n");
        failures++;
        return;
    }
    report("epoll-wake", dt, 80);
}

static void check_wait4(void) {
    long pid = sys3(SYS_FORK, 0, 0, 0);
    if (pid == 0) {
        sleep_ms(100);
        sys3(SYS_EXIT, 7, 0, 0);
        for (;;) {
        }
    }
    if (pid < 0) {
        put_cstr("block-check: wait4-fork-fail\n");
        failures++;
        return;
    }
    long status = 0;
    long start = now_ms();
    long waited = sys4(SYS_WAIT4, pid, (long) &status, 0, 0);
    long dt = now_ms() - start;
    if (waited != pid || ((status >> 8) & 0xff) != 7) {
        put_cstr("block-check: wait4-fail pid=");
        put_long(waited);
        put_cstr(" status=");
        put_long(status);
        put_cstr("\n");
        failures++;
        return;
    }
    report("wait4-wake", dt, 60);
}

__attribute__((used, noinline)) static void check_main(void) {
    check_poll_timeout();
    check_poll_wake();
    check_epoll_wake();
    check_wait4();
    if (failures == 0) {
        put_cstr("block-check: ok\n");
        sys3(SYS_EXIT, 0, 0, 0);
    }
    put_cstr("block-check: fail\n");
    sys3(SYS_EXIT, 1, 0, 0);
    for (;;) {
    }
}

__attribute__((naked)) void _start(void) {
    __asm__ volatile("and $-16, %rsp\n"
                     "call check_main\n"
                     "ud2\n");
}
