#include <stdio.h>

extern int foo_value(void);

int main(void) {
    printf("shared lib value: %d\n", foo_value());
    return foo_value() == 42 ? 0 : 1;
}
