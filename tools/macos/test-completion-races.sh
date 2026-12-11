#!/bin/sh
# Exercise the bridge's real shared-counter reads; use ThreadSanitizer to check races.
set -eu
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-counter-race.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
{
    cat <<'C'
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint64_t u64;
typedef pthread_mutex_t os_unfair_lock;
#define OS_UNFAIR_LOCK_INIT PTHREAD_MUTEX_INITIALIZER
static void os_unfair_lock_lock(os_unfair_lock *lock) { pthread_mutex_lock(lock); }
static void os_unfair_lock_unlock(os_unfair_lock *lock) { pthread_mutex_unlock(lock); }
static os_unfair_lock done_lock = OS_UNFAIR_LOCK_INIT;
static pthread_mutex_t submit_lock = PTHREAD_MUTEX_INITIALIZER;
static u64 done_contiguous, last_direct_serial = 100000, last_compute_serial;
struct wait_args { u64 serial, done; };
C
    # The helper is present once the completion-counter read is synchronized.
    awk '/^static u64 completed_serial\(void\)$/{p=1} p{print} p && /^}$/{exit}' tools/macos/metal-bridge.sh
    cat <<'C'
static int needs_upload_wait(void) {
    int use_compute = 1;
    u64 last_upload_serial = 50000;
C
    awk '/if \(use_compute && last_upload_serial > / {sub(/\{$/, "return 1;"); print; exit}' tools/macos/metal-bridge-submit.sh
    cat <<'C'
    return 0;
}
static u64 wait_result(void) {
    struct wait_args args = { 100000, 0 }, *a = &args;
C
    awk '/^static NTSTATUS wait_serial\(void \*p\)/{f=1} f && /pthread_mutex_lock\(&submit_lock\)/{p=1} p{print} p && /pthread_mutex_unlock\(&submit_lock\)/{p=0} f && /a->done = \(.*\) \? cur/ {exit}' tools/macos/metal-bridge-submit.sh
    cat <<'C'
    u64 cur = 5, ev_val = 8;
C
    awk '/^static NTSTATUS wait_serial\(void \*p\)/{f=1} f && /a->done = \(.*\) \? cur/ {print; exit}' tools/macos/metal-bridge-submit.sh
    cat <<'C'
    (void)d_target; (void)c_target;
    return a->done;
}
static _Atomic int go;
static _Atomic u64 sink;
static int which;
static void *writer(void *unused) {
    (void)unused;
    while (!atomic_load(&go)) {}
    for (u64 i = 1; i <= 100000; i++) {
        if (which == 0) {
            os_unfair_lock_lock(&done_lock); done_contiguous = i; os_unfair_lock_unlock(&done_lock);
        } else {
            pthread_mutex_lock(&submit_lock); last_compute_serial = i; pthread_mutex_unlock(&submit_lock);
        }
    }
    return NULL;
}
int main(int argc, char **argv) {
    if (argc != 2) return 2;
    which = strcmp(argv[1], "compute") == 0;
    if (which) {
        last_compute_serial = 0;
        if (wait_result() != 8) return 5;
        last_compute_serial = 1;
        if (wait_result() != 5) return 6;
        last_compute_serial = 0;
    }
    pthread_t thread;
    if (pthread_create(&thread, NULL, writer, NULL) != 0) return 3;
    atomic_store(&go, 1);
    for (int i = 0; i < 100000; i++) {
        u64 v = which ? wait_result() : (u64)needs_upload_wait();
        atomic_fetch_add(&sink, v);
    }
    if (pthread_join(thread, NULL) != 0) return 4;
    puts("shared-counter test: ok");
    return 0;
}
C
} > "$tmp/test.c"
${CC:-clang} -std=c11 -O1 -g -pthread -Wall -Wextra -Werror "$tmp/test.c" -o "$tmp/test"
"$tmp/test" done
"$tmp/test" compute
