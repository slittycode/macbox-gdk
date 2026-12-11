#!/bin/sh
# Exercise bench-scenes.sh: a synthetic run log goes through the real profile-harness.sh --analyze,
# and --rows must turn its report into the expected Markdown row (so a change to the report's
# format breaks this test instead of blanking the table). Also checks the argument guards.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-bench-scenes.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
fail() { echo "bench-scenes: $*" >&2; exit 1; }
bench="$root/tools/macos/bench-scenes.sh"

run="$tmp/lbl-scene-1"
mkdir -p "$run"
printf 'git_head=abc1234\n' > "$run/meta.txt"
i=0
while [ "$i" -lt 6 ]; do
    echo "INFO gdk_gpu::metal: metal frame summary frame=$((i * 100)) fps=22.00 frame_ms=45.0 p50_ms=44.0 p95_ms=53.0 p99_ms=61.0 max_ms=200.0 over_100ms=1 gpu_ms=44.0 upload_ms=2.0 present_ms=0.2 gpu_errors=0"
    echo "macbox_metal: gpu_ms/frame (n=99 5.0s): cb=42.00 mfx=0.45 comp(title=17.00 clamp=0.10 mix=10.00 aux=0.05) rend(vtx=6.00 frag=8.00 depth=3.00 color=12.00) blit(sdepth=0.20 other=0.30) enc_sum=43.00"
    echo "macbox_metal: stats/frame (n=99 5.0s): cbs=20.0 enc(c=90.0 r=170.0 b=50.0) disp=1500.0 draw=200.0 mesh=1200.0 ind(c=0.0/1400.0/u1=1400.0 r=49.0/9000.0) bar(c=600.0+0.0/n=100.0/r=480.0/s=20.0 r=3.0) sdepth=47.0"
    i=$((i + 1))
done > "$run/run.log"
echo "macbox_metal: command buffer 7 failed: code 3, Caused GPU Address Fault Error" >> "$run/run.log"

sh "$root/tools/macos/profile-harness.sh" --analyze "$run" > /dev/null
[ -f "$run/report.md" ] || fail "profile-harness.sh wrote no report.md"

got=$(sh "$bench" --rows "$run" | tail -n 1)
want='| lbl-scene-1 | abc1234 | 22.00 | 22.00 | 53.0 | 61.0 | 200.0 | 4 | 42.00 | 600.0 | 1400 | 1 |'
[ "$got" = "$want" ] || fail "row from the harness report: got '$got', want '$want'"

# A run without frames still gets a row, marked as such.
empty="$tmp/lbl-empty-1"
mkdir -p "$empty"
printf 'git_head=abc1234\n' > "$empty/report.md"
: > "$empty/run.log"
case "$(sh "$bench" --rows "$empty" | tail -n 1)" in
    "| lbl-empty-1 | abc1234 | no frames |"*) ;;
    *) fail "a run without frames is not marked 'no frames'" ;;
esac

# Guards: saves stay outside the repository, and 'run' must not follow -- (the harness adds it).
mkdir -p "$tmp/scenes" "$tmp/data"
if sh "$bench" --scenes "$root/tools" --data-dir "$tmp/data" -- t.exe 2> "$tmp/err"; then fail "accepted scenes inside the repository"; fi
grep -q 'outside the repository' "$tmp/err" || fail "scenes inside the repository: unexpected message: $(cat "$tmp/err")"
if sh "$bench" --scenes "$tmp/scenes" --data-dir "$root/target" -- t.exe 2> "$tmp/err"; then fail "accepted a data dir inside the repository"; fi
if sh "$bench" --scenes "$tmp/scenes" --data-dir "$tmp/data" -- run t.exe 2> "$tmp/err"; then fail "accepted 'run' after --"; fi
grep -q "leave 'run' out" "$tmp/err" || fail "'run' after --: unexpected message: $(cat "$tmp/err")"

echo "bench-scenes: ok"
