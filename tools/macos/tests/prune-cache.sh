#!/bin/sh
# Verify the cache cleanup gate against disposable, synthetic directories.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-prune-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin" "$tmp/global/com.apple.gpuarchiver/gpuarchiver-old" "$tmp/global/com.apple.gpuarchiver/gpuarchiver-new" "$tmp/cache/metal-cache-v2-f9-c0" "$tmp/cache/metal-cache-v2-f10-c0"
cat > "$tmp/bin/getconf" <<'EOF'
#!/bin/sh
printf '%s\n' "$MACBOX_TEST_DARWIN_CACHE"
EOF
chmod +x "$tmp/bin/getconf"
export PATH="$tmp/bin:$PATH" MACBOX_TEST_DARWIN_CACHE="$tmp/global" MACBOX_METAL_CACHE="$tmp/cache"
archive="$tmp/global/com.apple.gpuarchiver/gpuarchiver-old"
variant="$tmp/cache/metal-cache-v2-f9-c0"
touch "$tmp/cache/archive.tmp.123"
touch -t 202001010000 "$archive" "$variant" "$tmp/cache/archive.tmp.123"
check_present() {
    [ -d "$archive" ] && [ -d "$variant" ] && [ -f "$tmp/cache/archive.tmp.123" ] || {
        echo "$1: cleanup removed a cache unexpectedly" >&2; exit 1;
    }
}
(unset MACBOX_PRUNE_CACHE MACBOX_SKIP_CACHE_PRUNE; sh "$root/tools/macos/prune-cache.sh")
check_present 'default'
MACBOX_PRUNE_CACHE=1 MACBOX_SKIP_CACHE_PRUNE=1 sh "$root/tools/macos/prune-cache.sh"
check_present 'explicit skip'
MACBOX_PRUNE_CACHE=1 MACBOX_SKIP_CACHE_PRUNE=0 sh "$root/tools/macos/prune-cache.sh"
[ ! -e "$archive" ] && [ ! -e "$variant" ] && [ ! -e "$tmp/cache/archive.tmp.123" ] || {
    echo 'opt-in: expected stale fixtures to be cleaned' >&2; exit 1;
}
[ -d "$tmp/global/com.apple.gpuarchiver/gpuarchiver-new" ] && [ -d "$tmp/cache/metal-cache-v2-f10-c0" ] || {
    echo 'opt-in: fresh fixtures were removed' >&2; exit 1;
}
echo 'prune-cache: ok'
