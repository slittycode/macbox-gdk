#!/bin/sh
# Optional maintenance for old Metal archive caches. Other Wine/Metal processes
# can share these directories; their timestamps do not prove they are inactive.
set -eu
[ "${MACBOX_PRUNE_CACHE:-0}" = 1 ] && [ "${MACBOX_SKIP_CACHE_PRUNE:-0}" != 1 ] || exit 0

darwin_cache=$(getconf DARWIN_USER_CACHE_DIR 2>/dev/null || true)
if [ -n "$darwin_cache" ] && [ -d "$darwin_cache" ]; then
    for ga_dir in \
        "$darwin_cache/com.codeweavers.CrossOver.wineloader/com.apple.gpuarchiver" \
        "$darwin_cache/com.apple.gpuarchiver"; do
        [ -d "$ga_dir" ] && find "$ga_dir" -mindepth 1 -maxdepth 1 -name 'gpuarchiver-*' -mmin +1 -exec rm -rf {} + 2>/dev/null || true
    done
fi
mcache="${MACBOX_METAL_CACHE:-$HOME/Library/Caches/macbox-gdk/metal-cache}"
if [ -d "$mcache" ]; then
    find "$mcache" -maxdepth 2 -name '*.tmp.*' -mmin +10 -delete 2>/dev/null || true
    find "$mcache" -mindepth 1 -maxdepth 1 -type d -name 'metal-cache-v2-*' -mtime +7 -exec rm -rf {} + 2>/dev/null || true
fi
