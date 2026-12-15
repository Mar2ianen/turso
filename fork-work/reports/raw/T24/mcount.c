/* malloc-count shim: counts allocation calls + bytes requested.
   LD_PRELOAD into tursodb/sqlite3; prints summary at exit to stderr. */
#define _GNU_SOURCE
#include <stddef.h>
#include <stdint.h>
#include <dlfcn.h>
#include <stdio.h>
#include <pthread.h>
#include <stdatomic.h>

static void *(*real_malloc)(size_t);
static void *(*real_calloc)(size_t, size_t);
static void *(*real_realloc)(void *, size_t);
static void (*real_free)(void *);
static atomic_uint_fast64_t n_malloc, n_calloc, n_realloc, n_free;
static atomic_uint_fast64_t bytes_req;
static pthread_once_t once = PTHREAD_ONCE_INIT;

static void init(void) {
    real_malloc = dlsym(RTLD_NEXT, "malloc");
    real_calloc = dlsym(RTLD_NEXT, "calloc");
    real_realloc = dlsym(RTLD_NEXT, "realloc");
    real_free = dlsym(RTLD_NEXT, "free");
}

__attribute__((destructor)) static void report(void) {
    fprintf(stderr,
            "MCOUNT malloc=%llu calloc=%llu realloc=%llu free=%llu bytes_req=%llu\n",
            (unsigned long long)atomic_load(&n_malloc),
            (unsigned long long)atomic_load(&n_calloc),
            (unsigned long long)atomic_load(&n_realloc),
            (unsigned long long)atomic_load(&n_free),
            (unsigned long long)atomic_load(&bytes_req));
}

void *malloc(size_t sz) {
    pthread_once(&once, init);
    atomic_fetch_add(&n_malloc, 1);
    atomic_fetch_add(&bytes_req, sz);
    return real_malloc(sz);
}

void *calloc(size_t n, size_t sz) {
    pthread_once(&once, init);
    atomic_fetch_add(&n_calloc, 1);
    atomic_fetch_add(&bytes_req, n * sz);
    return real_calloc(n, sz);
}

void *realloc(void *p, size_t sz) {
    pthread_once(&once, init);
    atomic_fetch_add(&n_realloc, 1);
    atomic_fetch_add(&bytes_req, sz);
    return real_realloc(p, sz);
}

void free(void *p) {
    pthread_once(&once, init);
    if (p) atomic_fetch_add(&n_free, 1);
    real_free(p);
}
