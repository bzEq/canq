#include <unistd.h>
#include <string.h>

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
    return 0;
}
