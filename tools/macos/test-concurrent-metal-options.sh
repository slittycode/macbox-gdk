#!/bin/sh
# Check the bridge's real option helpers for races on their first call.
set -eu
case "${1:-all}" in all|heaps|1|2|overlay|stretch) ;; *) echo "usage: $0 [all|heaps|1|2|overlay|stretch]" >&2; exit 2 ;; esac
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-options-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/probe.m" <<'EOF'
#import <Foundation/Foundation.h>
#include <dispatch/dispatch.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
static id archive_save_queue;
enum { ARCHIVE_KINDS = 4 };
static NSArray *read_archives_by_kind[ARCHIVE_KINDS];
static _Atomic int fps_overlay_state = -1;
EOF
extract() {
    awk -v name="$1" '
        $0 ~ "^static int " name "\\((void|int kind)\\)$" { copy = 1 }
        copy { print }
        copy && /^}/ { found = 1; exit }
        END { if (!found) exit 1 }
    ' "$2" >> "$tmp/probe.m"
}
if grep -q '^static int binary_archives_enabled(void)' tools/macos/metal-bridge.sh; then
    extract binary_archives_enabled tools/macos/metal-bridge.sh
fi
extract archive_write_enabled tools/macos/metal-bridge.sh
extract use_binary_archive tools/macos/metal-bridge.sh
extract tight_heaps tools/macos/metal-bridge-submit.sh
extract fps_overlay_enabled tools/macos/metal-bridge.sh
extract present_stretch_enabled tools/macos/metal-bridge.sh
cat >> "$tmp/probe.m" <<'EOF'
static _Atomic int ready, start, failed;
static int expected, which;
static void *worker(void *unused) {
    (void)unused;
    atomic_fetch_add(&ready, 1);
    while (!atomic_load(&start)) { }
    int value = which == 0 ? tight_heaps() : which == 1 ? archive_write_enabled() :
                which == 2 ? use_binary_archive(0) : which == 3 ? fps_overlay_enabled() : present_stretch_enabled();
    if (value != expected) atomic_store(&failed, 1);
    return NULL;
}
int main(int argc, char **argv) {
    if (argc != 3) return 2;
    @autoreleasepool {
        which = atoi(argv[1]); expected = atoi(argv[2]);
        archive_save_queue = [NSObject new]; read_archives_by_kind[0] = @[@1];
        pthread_t threads[32];
        for (int i = 0; i < 32; ++i)
            if (pthread_create(&threads[i], NULL, worker, NULL)) return 2;
        while (atomic_load(&ready) != 32) { }
        atomic_store(&start, 1);
        for (int i = 0; i < 32; ++i) pthread_join(threads[i], NULL);
        return atomic_load(&failed);
    }
}
EOF
xcrun clang -O1 -g -fobjc-arc -fblocks -fsanitize=thread -framework Foundation "$tmp/probe.m" -o "$tmp/probe"
export TSAN_OPTIONS=halt_on_error=1
if [ "${1:-all}" = all ] || [ "$1" = heaps ]; then
    env -u MACBOX_TIGHT_HEAPS "$tmp/probe" 0 0
    MACBOX_TIGHT_HEAPS=1 "$tmp/probe" 0 1
fi
for which in 1 2; do
    if [ "${1:-all}" != all ] && [ "${1:-all}" != "$which" ]; then continue; fi
    env -u MTL_SHADER_VALIDATION "$tmp/probe" "$which" 1
    MTL_SHADER_VALIDATION=1 "$tmp/probe" "$which" 0
    MTL_SHADER_VALIDATION=0 "$tmp/probe" "$which" 0
done
if [ "${1:-all}" = all ] || [ "${1:-all}" = overlay ]; then
    env -u MACBOX_METAL_FPS_OVERLAY -u MACBOX_FPS_HUD "$tmp/probe" 3 1
    env -u MACBOX_METAL_FPS_OVERLAY MACBOX_FPS_HUD=0 "$tmp/probe" 3 0
    MACBOX_METAL_FPS_OVERLAY=0 "$tmp/probe" 3 0
    MACBOX_METAL_FPS_OVERLAY=1 MACBOX_FPS_HUD=0 "$tmp/probe" 3 1
    MACBOX_METAL_FPS_OVERLAY=off "$tmp/probe" 3 1
fi
if [ "${1:-all}" = all ] || [ "${1:-all}" = stretch ]; then
    env -u MACBOX_METAL_STRETCH "$tmp/probe" 4 0
    MACBOX_METAL_STRETCH=0 "$tmp/probe" 4 0
    MACBOX_METAL_STRETCH=1 "$tmp/probe" 4 1
    MACBOX_METAL_STRETCH=true "$tmp/probe" 4 0
fi
echo 'Metal option helpers: concurrent initialization passed'
