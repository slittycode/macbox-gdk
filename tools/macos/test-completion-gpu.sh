#!/bin/sh
# Exercise the bridge's real completion tracker using two Metal queues.
set -eu
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-completion-gpu.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
{
    cat <<'OBJC'
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
typedef uint64_t u64;
static int gpu_dead(void) { return 0; }
static _Atomic u64 observed;
static _Atomic u64 *completion_word = &observed;
static _Atomic int gate_state, errors;
OBJC
    awk '/^static os_unfair_lock done_lock =/{p=1} /^\/\/ Every resource is untracked/{p=0} p' tools/macos/metal-bridge.sh
    awk '/^static void mark_serial_done\(u64 serial\)$/{p=1} p{print} p && /^}$/{exit}' tools/macos/metal-bridge.sh
    cat <<'OBJC'
int main(void) {
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device) { fprintf(stderr, "No Metal device\n"); return 2; }
        id<MTLCommandQueue> slow = [device newCommandQueueWithMaxCommandBufferCount:16];
        id<MTLCommandQueue> fast = [device newCommandQueueWithMaxCommandBufferCount:256];
        id<MTLSharedEvent> gate = [device newSharedEvent];
        if (!slow || !fast || !gate) { fprintf(stderr, "Cannot create queues or event\n"); return 2; }
        dispatch_group_t delayed = dispatch_group_create(), later = dispatch_group_create();
        id<MTLCommandBuffer> first = [slow commandBuffer];
        if (!first) return 2;
        dispatch_group_enter(delayed);
        [first encodeWaitForEvent:gate value:1];
        [first addCompletedHandler:^(id<MTLCommandBuffer> cb) {
            if (cb.status != MTLCommandBufferStatusCompleted) atomic_fetch_add(&errors, 1);
            mark_serial_done(1);
            dispatch_group_leave(delayed);
        }];
        [first commit];
        // Always release the GPU wait even if queue creation/submission stalls.
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 8LL * NSEC_PER_SEC),
                       dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            int expected = 0;
            if (atomic_compare_exchange_strong(&gate_state, &expected, 1)) gate.signaledValue = 1;
        });
        int setup_failed = 0;
        for (u64 serial = 2; serial <= 1100; serial++) {
            id<MTLCommandBuffer> cb = [fast commandBuffer];
            if (!cb) { setup_failed = 1; break; }
            dispatch_group_enter(later);
            [cb addCompletedHandler:^(id<MTLCommandBuffer> done) {
                if (done.status != MTLCommandBufferStatusCompleted) atomic_fetch_add(&errors, 1);
                mark_serial_done(serial);
                dispatch_group_leave(later);
            }];
            [cb commit];
        }
        long fast_timeout = dispatch_group_wait(later, dispatch_time(DISPATCH_TIME_NOW, 5LL * NSEC_PER_SEC));
        int expected = 0;
        int independent = atomic_compare_exchange_strong(&gate_state, &expected, 2);
        u64 before = atomic_load(&observed);
        if (independent) gate.signaledValue = 1;
        long first_timeout = dispatch_group_wait(delayed, dispatch_time(DISPATCH_TIME_NOW, 5LL * NSEC_PER_SEC));
        long rest_timeout = dispatch_group_wait(later, dispatch_time(DISPATCH_TIME_NOW, 5LL * NSEC_PER_SEC));
        u64 after = atomic_load(&observed);
        if (setup_failed || fast_timeout || !independent || first_timeout || rest_timeout || atomic_load(&errors)) {
            fprintf(stderr, "The two-queue test could not complete cleanly\n");
            return 2;
        }
        if (before != 0 || after != 1100) {
            fprintf(stderr, "Completion before gate: %llu (expected 0); after: %llu (expected 1100)\n",
                    (unsigned long long)before, (unsigned long long)after);
            return 1;
        }
        puts("two-queue completion ordering: ok");
        return 0;
    }
}
OBJC
} > "$tmp/test.m"
xcrun clang -O2 -fobjc-arc -fblocks -Wall -Wextra -Werror -framework Foundation -framework Metal "$tmp/test.m" -o "$tmp/test"
"$tmp/test"
