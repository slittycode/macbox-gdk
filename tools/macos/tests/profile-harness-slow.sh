#!/bin/sh
# A near-stall must remain visible in a synthetic profiling report.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-profile-slow.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/run.log" <<'EOF'
INFO gdk_gpu::metal: metal frame summary frame=100 fps=30.00 frame_ms=33.3 max_ms=40.0
INFO gdk_gpu::metal: metal frame summary frame=101 fps=0.20 frame_ms=5000.0 max_ms=5000.0
INFO gdk_gpu::metal: metal frame summary frame=102 fps=0.00 frame_ms=300000.0 max_ms=300000.0
EOF
sh "$root/tools/macos/profile-harness.sh" --analyze "$tmp" > /dev/null
grep -q 'steady-state 3/3 reporting windows' "$tmp/report.md" || { echo 'missing slow windows' >&2; exit 1; }
grep -q 'window mean).*avg `10.07` | min `0.00` | max `30.00`' "$tmp/report.md" || { echo 'incorrect FPS summary' >&2; exit 1; }
grep -q 'max `300000.0`' "$tmp/report.md" || { echo 'missing slow frame time' >&2; exit 1; }
echo 'profile-harness-slow: ok'
