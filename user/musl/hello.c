#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static _Thread_local int tls_value = 41;

int main(void) {
    tls_value++;
    const char *msg = "hello from static musl\n";
    write(1, msg, strlen(msg));
    if (tls_value != 42) {
        const char *bad = "bad tls\n";
        write(2, bad, strlen(bad));
        return 3;
    }
    const char *ok = "tls ok\n";
    write(1, ok, strlen(ok));

    char *heap = malloc(4096);
    if (!heap) {
        write(2, "malloc failed\n", 14);
        return 4;
    }
    memset(heap, 0x5a, 4096);
    for (int i = 0; i < 4096; i++) {
        if ((unsigned char)heap[i] != 0x5a) {
            write(2, "malloc contents\n", 16);
            return 5;
        }
    }
    free(heap);
    write(1, "malloc ok\n", 10);

    char *reserved = mmap(0, 8192, PROT_NONE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (reserved == MAP_FAILED) {
        write(2, "mmap PROT_NONE failed\n", 22);
        return 6;
    }
    if (mprotect(reserved + 4096, 4096, PROT_READ | PROT_WRITE) != 0) {
        write(2, "mprotect RW failed\n", 19);
        return 7;
    }
    reserved[4096] = 0x5a;
    if (reserved[4096] != 0x5a) {
        write(2, "mprotect contents\n", 18);
        return 8;
    }
    if (munmap(reserved, 8192) != 0) {
        write(2, "munmap lazy failed\n", 19);
        return 9;
    }
    write(1, "lazy mmap ok\n", 13);

    dprintf(1, "musl dprintf: %d\n", 42);
    printf("musl printf: %d\n", 42);
    fflush(stdout);
    return 0;
}
