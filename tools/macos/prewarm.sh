#!/bin/sh
# Pre-translate and pre-compile all created pipelines for a title into the
# on-disk DXIL and Metal binary archive caches before playing.
#
# Usage:
#   tools/macos/prewarm.sh /path/to/your/title/executable.exe [extra run.sh args...]
#
# Optional environment overrides:
#   MACBOX_PREWARM_TIMEOUT=600   max seconds to wait (default: 600)
#   MACBOX_KEYS='30:Enter:0.6'   auto-advance past a title screen during prewarm
#   MACBOX_CACHE_DIR=...         custom DXIL shader cache path
#   MACBOX_METAL_CACHE=...       custom Metal binary archive cache path
set -eu
cd "$(dirname "$0")/../.."
[ $# -ge 1 ] || {
    echo "Usage: $0 /path/to/your/title/executable.exe [extra run.sh args...]" >&2
    exit 1
}
EXE="$1"
shift
TIMEOUT="${MACBOX_PREWARM_TIMEOUT:-600}"
case "$TIMEOUT" in
    *[!0-9]*) echo "macbox prewarm: MACBOX_PREWARM_TIMEOUT must be a positive number of seconds" >&2; exit 1 ;;
esac
[ "$TIMEOUT" -gt 0 ] 2>/dev/null || { echo "macbox prewarm: MACBOX_PREWARM_TIMEOUT must be a positive number of seconds" >&2; exit 1; }
LOG="$(mktemp -t macbox-prewarm.XXXXXX.log)"
PID=""
cleanup() {
    if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
        kill -TERM "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
    fi
    rm -f "$LOG"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

echo "macbox prewarm: launching with MACBOX_PREWARM_ALL=1 (timeout=${TIMEOUT}s)..."
echo "macbox prewarm: waiting for title to create and compile all pipelines..."

MACBOX_GPU="${MACBOX_GPU:-metal}" \
MACBOX_PREWARM_ALL=1 \
MACBOX_LOG=info \
MACBOX_METAL_RETINA=0 \
MACBOX_WINDOW_MAX="${MACBOX_WINDOW_MAX:-1280x720}" \
  tools/macos/run.sh run --execute "$EXE" "$@" >"$LOG" 2>&1 &
PID=$!

# The log is styled with ANSI escapes even when redirected (the title's
# stderr is no terminal it can test under Wine), and they split field names
# from their values (`pipelines` ESC[0m`=`...), so match on the plain text.
ESC="$(printf '\033')"
plain_log() { sed "s/${ESC}\[[0-9;]*m//g" "$LOG" 2>/dev/null; }

ELAPSED=0
IDLE=0
LAST_PIPES=""
COMPLETE=0
while kill -0 "$PID" 2>/dev/null && [ "$ELAPSED" -lt "$TIMEOUT" ]; do
    sleep 5
    ELAPSED=$((ELAPSED + 5))
    PIPES=$(plain_log | grep -o 'pipelines=\[[^]]*\]' | tail -n 1 || true)
    if [ -n "$PIPES" ] && [ "$PIPES" != "$LAST_PIPES" ]; then
        echo "  [${ELAPSED}s] $PIPES"
        LAST_PIPES="$PIPES"
        IDLE=0
    elif [ -n "$PIPES" ]; then
        IDLE=$((IDLE + 5))
    fi
    # Stop cleanly once `host pipelines all made` has fired and no new pipelines
    # have appeared for 20 seconds (ensures binary archive shards finish flushing).
    if [ "$IDLE" -ge 20 ] && plain_log | grep -q 'host pipelines all made'; then
        echo "macbox prewarm: all created pipelines compiled ($LAST_PIPES) in ${ELAPSED}s!"
        COMPLETE=1
        break
    fi
done

if [ "$COMPLETE" -eq 1 ]; then
    kill -TERM "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
    echo "macbox prewarm: done. Your shader and Metal caches are now warm."
    exit 0
fi

if kill -0 "$PID" 2>/dev/null; then
    kill -TERM "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
    echo "macbox prewarm: timed out after ${TIMEOUT}s before completion was confirmed." >&2
else
    status=0
    wait "$PID" || status=$?
    echo "macbox prewarm: process exited (status $status) before completion was confirmed." >&2
fi
echo "macbox prewarm: the caches may be incomplete; recent output follows:" >&2
plain_log | tail -n 30 >&2
exit 1
