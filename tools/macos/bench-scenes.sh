#!/bin/sh
# Scripted scene benchmark: runs each saved scene a few times through profile-harness.sh, in a
# window, and prints one Markdown row per run.
#
# Usage:
#   tools/macos/bench-scenes.sh --scenes <dir> --data-dir <dir> [--runs N] [--duration S]
#       [--stats 1|2] [--label L] [--out <dir>] [--only <scene>] -- <macbox.sh args...>
#   tools/macos/bench-scenes.sh --rows <run dir>...     rows from finished runs
#   (tested by tools/macos/tests/bench-scenes.sh)
#
# A scene is a folder under --scenes, kept outside this repository (it holds a title's saves):
#   <scene>/data.clean/   copied over --data-dir before every run, so each run starts from the
#                         same save. Only the folders in data.clean are replaced; anything else in
#                         the data dir (caches) is kept.
#   <scene>/keys          optional, one MACBOX_KEYS spec (`<sec>:<Key>[:<hold>],...`) that drives
#                         the title from its menus into the world.
# Runs are windowed (the harness launches macbox.sh); stats level 2 by default, because level 3
# splits compute encoders per pipeline and roughly halves the frame rate.
# Output: <out>/<label>-<scene>-<n>/ (the harness's report.md and run.log) and <out>/<label>.md.
# Columns come from the harness's steady-state windows: FPS and frame times, the single worst frame
# and stalls over 100 ms (camera cuts and streaming show up there, not in the average), GPU
# command-buffer wall time, compute barriers and draws+mesh per frame (how much the scene drew).
# Repeat runs (--runs) show run-to-run spread; compare builds only on runs that agree with each other.
set -eu

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

# row <run dir>: one Markdown row from a harness report.md and run.log.
row() {
    awk -v dir="$1" '
        # val(key): the number after the regex `key` on the current line, e.g. val("p95") for "p95 `53.5`".
        function val(key,   t) {
            if (!match($0, key " `[0-9.]+( ms)?`")) return ""
            t = substr($0, RSTART, RLENGTH); sub(/^[^`]*`/, "", t); sub(/( ms)?`$/, "", t); return t
        }
        FNR == 1 { f++ }
        f == 1 && /^git_head=/ { head = substr($0, 10) }
        f == 1 && /FPS \(native present\)/ { avg = val("avg"); mn = val("min") }
        f == 1 && /\*\*Frame ms:\*\*/ { p95 = val("p95"); p99 = val("p99"); mx = val("max") }
        f == 1 && /\*\*Stalls >100ms:\*\*/ { stalls = val("total") }
        f == 1 && /\*\*Total CB wall:\*\*/ { cb = val("wall:[*][*]") }
        f == 1 && /\*\*Barriers\/frame:\*\*/ { bar = val("compute") }
        f == 1 && /\*\*Calls\/frame:\*\*/ { work = sprintf("%.0f", val("draws") + val("mesh")) }
        f == 2 && /command buffer [0-9]+ failed/ { err++ }
        END {
            n = split(dir, p, "/"); name = p[n]
            if (avg == "") { printf "| %s | %s | no frames |  |  |  |  |  |  |  |  | %d |\n", name, head, err; exit }
            printf "| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %d |\n", name, head, avg, mn, p95, p99, mx, stalls, cb, bar, work, err
        }' "$1/report.md" "$1/run.log"
}

header() {
    echo "| run | commit | FPS avg | FPS min | p95 ms | p99 ms | worst ms | stalls >100ms | CB wall ms | compute barriers | draws+mesh | GPU errors |"
    echo "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
}

case "${1:-}" in
    --rows)
        shift
        header
        for d in "$@"; do row "$d"; done
        exit 0 ;;
esac

SCENES=""; DATA_DIR="${MACBOX_DATA_DIR:-}"; RUNS=2; DURATION=240; STATS=2; LABEL=""; OUT=""; ONLY=""
while [ $# -gt 0 ]; do
    case "$1" in
        --scenes) SCENES="$2"; shift 2 ;;
        --data-dir) DATA_DIR="$2"; shift 2 ;;
        --runs) RUNS="$2"; shift 2 ;;
        --duration) DURATION="$2"; shift 2 ;;
        --stats) STATS="$2"; shift 2 ;;
        --label) LABEL="$2"; shift 2 ;;
        --out) OUT="$2"; shift 2 ;;
        --only) ONLY="$2"; shift 2 ;;
        --) shift; break ;;
        -h|--help) sed -n '2,23p' "$0"; exit 0 ;;
        *) echo "bench-scenes: unknown argument '$1' (macbox.sh arguments go after --)" >&2; exit 2 ;;
    esac
done
[ -n "$SCENES" ] && [ -d "$SCENES" ] || { echo "bench-scenes: --scenes <dir> is required" >&2; exit 2; }
[ -n "$DATA_DIR" ] || { echo "bench-scenes: --data-dir <dir> (or MACBOX_DATA_DIR) is required" >&2; exit 2; }
[ $# -gt 0 ] || { echo "bench-scenes: give the title after --, e.g. -- --preset high /path/to/title.exe" >&2; exit 2; }
case "$1" in run) echo "bench-scenes: leave 'run' out after --; the harness adds it" >&2; exit 2 ;; esac
for d in "$DATA_DIR" "$SCENES"; do
    case "$(cd "$d" 2>/dev/null && pwd)/" in
        "$ROOT"/*) echo "bench-scenes: $d must be outside the repository (it holds a title's saves)" >&2; exit 2 ;;
    esac
done
[ -n "$LABEL" ] || LABEL=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo run)
case "$LABEL" in */*|*" "*) echo "bench-scenes: --label takes no '/' or spaces" >&2; exit 2 ;; esac
[ -n "$OUT" ] || OUT="/tmp/macbox-bench-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT" "$DATA_DIR"

rows="$OUT/.$LABEL.rows"
: > "$rows"
for scene_dir in "$SCENES"/*/; do
    scene=$(basename "$scene_dir")
    [ -z "$ONLY" ] || [ "$scene" = "$ONLY" ] || continue
    [ -d "$scene_dir/data.clean" ] || { echo "bench-scenes: skipping $scene (no data.clean)" >&2; continue; }
    keys=""
    [ -f "$scene_dir/keys" ] && keys=$(tr -d '\n' < "$scene_dir/keys")
    n=1
    while [ "$n" -le "$RUNS" ]; do
        # Restore only what the scene holds, leaving the data dir's other folders (caches) alone.
        for entry in "$scene_dir"data.clean/* "$scene_dir"data.clean/.[!.]*; do
            [ -e "$entry" ] || continue
            name=$(basename "$entry")
            rm -rf "${DATA_DIR:?}/$name"
            cp -Rp "$entry" "$DATA_DIR/$name"
        done
        run="$OUT/$LABEL-$scene-$n"
        rm -rf "$run"
        echo "bench-scenes: $LABEL $scene run $n/$RUNS -> $run"
        MACBOX_DATA_DIR="$DATA_DIR" MACBOX_KEYS="$keys" \
            sh "$ROOT/tools/macos/profile-harness.sh" --stats "$STATS" --duration "$DURATION" --out "$run" -- "$@" \
            > "$run.console.log" 2>&1 || echo "bench-scenes: harness exited $? (see $run.console.log)" >&2
        if [ -f "$run/report.md" ]; then
            row "$run" | tee -a "$rows"
        fi
        n=$((n + 1))
    done
done

{ header; cat "$rows"; } > "$OUT/$LABEL.md"
rm -f "$rows"
echo
cat "$OUT/$LABEL.md"
echo
echo "bench-scenes: table in $OUT/$LABEL.md"
