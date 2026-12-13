#include <pthread.h>
#include <stdio.h>

#define ROUNDS 10

static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static int turn;

static void *ping(void *arg) {
    (void)arg;
    for (int i = 0; i < ROUNDS; i++) {
        pthread_mutex_lock(&mutex);
        while (turn != 0) pthread_cond_wait(&cond, &mutex);
        printf("ping %d\n", i + 1);
        turn = 1;
        pthread_cond_signal(&cond);
        pthread_mutex_unlock(&mutex);
    }
    return NULL;
}

static void *pong(void *arg) {
    (void)arg;
    for (int i = 0; i < ROUNDS; i++) {
        pthread_mutex_lock(&mutex);
        while (turn != 1) pthread_cond_wait(&cond, &mutex);
        printf("pong %d\n", i + 1);
        turn = 0;
        pthread_cond_signal(&cond);
        pthread_mutex_unlock(&mutex);
    }
    return NULL;
}

int main(void) {
    pthread_t a, b;
    if (pthread_create(&a, NULL, ping, NULL) != 0) return 1;
    if (pthread_create(&b, NULL, pong, NULL) != 0) return 1;
    pthread_join(a, NULL);
    pthread_join(b, NULL);
    puts("ping-pong done");
    return 0;
}
