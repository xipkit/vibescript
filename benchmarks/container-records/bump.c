// Diagnostic malloc interposer for the macOS compare executable.
#include <malloc/malloc.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static size_t array_extra, hash_extra;
static int audit;
static _Atomic unsigned long arrays, hashes;

__attribute__((constructor)) static void setup(void) {
    const char *mode = getenv("BUMP");
    if (mode && strlen(mode) == 2) {
        array_extra = mode[0] == '1' ? 24 : 0;
        hash_extra = mode[1] == '1' ? 32 : 0;
    }
    audit = getenv("AUDIT") != NULL;
}

static void *bumped_malloc(size_t size) {
    if (size == 80) {
        if (audit) atomic_fetch_add_explicit(&arrays, 1, memory_order_relaxed);
        size += array_extra;
    } else if (size == 88) {
        if (audit) atomic_fetch_add_explicit(&hashes, 1, memory_order_relaxed);
        size += hash_extra;
    }
    return malloc(size);
}

__attribute__((destructor)) static void report(void) {
    if (audit) {
        fprintf(stderr, "requests %lu %lu; slots %zu %zu\n",
                atomic_load(&arrays), atomic_load(&hashes),
                malloc_good_size(80 + array_extra), malloc_good_size(88 + hash_extra));
    }
}

__attribute__((used, section("__DATA,__interpose")))
static const struct { void *replacement, *original; } hook = { bumped_malloc, malloc };
