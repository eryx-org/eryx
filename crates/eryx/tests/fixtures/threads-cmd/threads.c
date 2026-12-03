// A test command built with cooperative threads (wasi-libc's coop-threads
// sysroot, as eryx-build's `[build] threads` builds Rust commands), for
// tests/commands.rs. `threads sum N` starts N threads, each of which yields
// once and returns its number, joins them and prints the total. `threads
// spin N` starts N threads that each yield forever, and yields forever
// itself. Rebuild threads.wasm with ./regen.sh.
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void *value(void *arg) {
    sched_yield();
    return arg;
}

static void *spin(void *arg) {
    (void)arg;
    for (;;) {
        sched_yield();
    }
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: threads sum|spin N\n");
        return 2;
    }
    int spinning = strcmp(argv[1], "spin") == 0;
    long n = strtol(argv[2], NULL, 10);
    pthread_t *threads = calloc((size_t)n, sizeof *threads);
    for (long i = 0; i < n; i++) {
        int err = pthread_create(&threads[i], NULL, spinning ? spin : value, (void *)(intptr_t)(i + 1));
        if (err) {
            printf("error: pthread_create: %s\n", strerror(err));
            return 1;
        }
    }
    if (spinning) {
        for (;;) {
            sched_yield();
        }
    }
    long sum = 0;
    for (long i = 0; i < n; i++) {
        void *ret;
        pthread_join(threads[i], &ret);
        sum += (long)(intptr_t)ret;
    }
    printf("%ld\n", sum);
    return 0;
}
