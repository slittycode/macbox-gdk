#!/bin/sh
# Exercise the bridge's real completion tracker without submitting GPU work.
set -eu
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-completion.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
{
    cat <<'C'
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>
#include <pthread.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
typedef uint64_t u64;
typedef pthread_mutex_t os_unfair_lock;
#define OS_UNFAIR_LOCK_INIT PTHREAD_MUTEX_INITIALIZER
static void os_unfair_lock_lock(os_unfair_lock *lock) { pthread_mutex_lock(lock); }
static void os_unfair_lock_unlock(os_unfair_lock *lock) { pthread_mutex_unlock(lock); }
static int stopped, fail_alloc;
static int gpu_dead(void) { return stopped; }
static void *test_calloc(size_t count, size_t size) {
    return fail_alloc ? NULL : calloc(count, size);
}
#define calloc test_calloc
C
    awk '/^static os_unfair_lock done_lock =/{p=1} /^\/\/ Every resource is untracked/{p=0} p' tools/macos/metal-bridge.sh
    cat <<'C'
static _Atomic u64 observed;
static _Atomic u64 *completion_word = &observed;
C
    awk '/^static void mark_serial_done\(u64 serial\)$/{p=1} p{print} p && /^}$/{exit}' tools/macos/metal-bridge.sh
    cat <<'C'
static void reset(void) {
    if (done_bits != done_bits_inline) free(done_bits);
    done_bits = done_bits_inline;
    done_words = 16;
    memset(done_bits_inline, 0, sizeof(done_bits_inline));
    done_contiguous = 0;
    done_pending = 0;
    atomic_store(&observed, 0);
    stopped = fail_alloc = 0;
}
static void expect(u64 value, const char *what) {
    if (done_contiguous != value || atomic_load(&observed) != value) {
        fprintf(stderr, "%s: got %llu, published %llu, expected %llu\n", what,
                (unsigned long long)done_contiguous, (unsigned long long)atomic_load(&observed),
                (unsigned long long)value);
        exit(1);
    }
}
struct worker { u64 first, last; };
static void *complete_range(void *arg) {
    struct worker *w = arg;
    for (u64 i = w->last; i >= w->first; i--) mark_serial_done(i);
    return NULL;
}
int main(void) {
    for (u64 i = 1; i <= 2048; i++) { mark_serial_done(i); expect(i, "in order"); }
    reset();
    for (u64 i = 4096; i > 1; i--) { mark_serial_done(i); expect(0, "reverse gap"); }
    mark_serial_done(1); expect(4096, "reverse drain");
    if (done_words != 16) return 2;
    reset();
    mark_serial_done(2050); mark_serial_done(2050); mark_serial_done(3); mark_serial_done(1);
    expect(1, "mixed gap"); mark_serial_done(2); expect(3, "mixed contiguous");
    for (u64 i = 4; i < 2050; i++) mark_serial_done(i);
    expect(2050, "mixed drain");
    reset();
    for (u64 i = 1; i <= 1013; i++) mark_serial_done(i);
    mark_serial_done(2100); mark_serial_done(4100);
    expect(1013, "growth across ring boundary");
    for (u64 i = 1014; i < 4100; i++) mark_serial_done(i);
    expect(4100, "ring growth drain");
    if (done_words != 16) return 5;
    reset();
    u64 shuffled[6000];
    unsigned char seen[6001] = {0};
    for (size_t i = 0; i < 6000; i++) shuffled[i] = i + 1;
    uint32_t rng = 0x12345678u;
    for (size_t i = 6000; i > 1; i--) {
        rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5;
        size_t j = rng % i;
        u64 swap = shuffled[i - 1]; shuffled[i - 1] = shuffled[j]; shuffled[j] = swap;
    }
    u64 contiguous = 0;
    for (size_t i = 0; i < 6000; i++) {
        seen[shuffled[i]] = 1;
        while (contiguous < 6000 && seen[contiguous + 1]) contiguous++;
        mark_serial_done(shuffled[i]);
        expect(contiguous, "shuffled reference");
    }
    reset();
    pthread_t threads[4];
    struct worker workers[4];
    for (u64 i = 0; i < 4; i++) {
        workers[i] = (struct worker){i * 2000 + 1, (i + 1) * 2000};
        if (pthread_create(&threads[i], NULL, complete_range, &workers[i]) != 0) return 3;
    }
    for (size_t i = 0; i < 4; i++) if (pthread_join(threads[i], NULL) != 0) return 4;
    expect(8000, "concurrent completions");
    reset(); mark_serial_done(50); fail_alloc = 1;
    mark_serial_done(1026); expect(0, "allocation failure");
    fail_alloc = 0; mark_serial_done(1026);
    for (u64 i = 1; i < 1026; i++) mark_serial_done(i);
    expect(1026, "allocation retry");
    reset(); stopped = 1; mark_serial_done(5000); expect(5000, "teardown");
    reset(); mark_serial_done(5000); stopped = 1; mark_serial_done(2000);
    expect(2000, "teardown after growth");
    reset(); puts("completion ordering: ok"); return 0;
}
C
} > "$tmp/test.c"
${CC:-clang} -std=c11 -O2 -pthread -Wall -Wextra -Werror "$tmp/test.c" -o "$tmp/test"
"$tmp/test"
