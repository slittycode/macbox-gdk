#!/bin/sh
# Exercise the bridge's real clock initialization with concurrent callers.
set -eu
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-clock.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
{
    cat <<'C'
#include <dispatch/dispatch.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
typedef uint64_t u64;
typedef struct { uint32_t numer, denom; } mach_timebase_info_data_t;
static _Atomic unsigned calls;
static int mach_timebase_info(mach_timebase_info_data_t *base) {
    atomic_fetch_add(&calls, 1);
    base->numer = 125;
    for (int i = 0; i < 100; i++) sched_yield();
    base->denom = 3;
    return 0;
}
static u64 mach_absolute_time(void) { return 1000; }
C
    awk '/^static u64 now_ns\(void\)$/{p=1} p{print} p && /^}$/{exit}' tools/macos/metal-bridge.sh
    cat <<'C'
static _Atomic int go, bad;
static void *run(void *arg) {
    (void)arg;
    while (!atomic_load(&go)) {}
    for (int i = 0; i < 1000; i++) if (now_ns() != 41666) atomic_store(&bad, 1);
    return NULL;
}
int main(void) {
    pthread_t threads[8];
    for (int i = 0; i < 8; i++) if (pthread_create(&threads[i], NULL, run, NULL) != 0) return 2;
    atomic_store(&go, 1);
    for (int i = 0; i < 8; i++) if (pthread_join(threads[i], NULL) != 0) return 3;
    if (atomic_load(&calls) != 1 || atomic_load(&bad)) return 4;
    puts("clock initialization: ok");
    return 0;
}
C
} > "$tmp/test.c"
${CC:-clang} -std=c11 -O1 -g -fblocks -pthread -Wall -Wextra -Werror "$tmp/test.c" -o "$tmp/test"
"$tmp/test"
