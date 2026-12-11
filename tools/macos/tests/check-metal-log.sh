#!/bin/sh
# Exercise the Metal test-log gate without Wine, Metal, or proprietary inputs.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-metal-log.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
check() { sh "$root/tools/macos/check-metal-log.sh" "$tmp/log" >/dev/null 2>&1; }
pass() { check || { echo "expected success: $1" >&2; exit 1; }; }
fail() { if check; then echo "expected rejection: $1" >&2; exit 1; fi; }
summary() {
    printf 'running %s tests\ntest result: ok. %s passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 1.00s\nMetalFX temporal scaler created\n' "$1" "$2" > "$tmp/log"
}
summary 136 136; pass 'current test count'
summary 137 137; pass 'new test added'
summary 1 1; sed 's/running 1 tests/running 1 test/' "$tmp/log" > "$tmp/singular"; mv "$tmp/singular" "$tmp/log"; pass 'nonempty suite'
summary 0 0; fail 'no tests'
summary 137 136; fail 'incomplete run'
summary 136 136; printf 'SKIPPED: hardware unavailable\n' >> "$tmp/log"; fail 'skipped hardware test'
summary 136 136; sed 's/0 ignored/1 ignored/' "$tmp/log" > "$tmp/ignored"; mv "$tmp/ignored" "$tmp/log"; fail 'ignored test'
summary 136 136; sed '/temporal scaler created/d' "$tmp/log" > "$tmp/no-temporal"; mv "$tmp/no-temporal" "$tmp/log"; fail 'missing temporal scaler'
summary 136 136; printf 'MetalFX temporal upscaling is off\n' >> "$tmp/log"; fail 'temporal disabled'
summary 136 136; printf 'com.apple.appleneuralengine refused\n' >> "$tmp/log"; fail 'Neural Engine refused'
summary 136 136; printf 'running 1 tests\n' >> "$tmp/log"; fail 'multiple runs'
echo 'check-metal-log: ok'
