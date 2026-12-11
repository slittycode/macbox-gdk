#!/bin/sh
# Validate the output of the single Metal libtest invocation in test-metal.sh.
set -eu
log=$1

# Compare libtest's own counts instead of pinning a number that changes whenever
# a Metal test is added. Requiring one nonempty run and its matching summary also
# rejects truncated logs, ignored tests, failures, and extra test invocations.
if grep -q 'SKIPPED' "$log" || ! awk '
    /^running [0-9]+ tests?$/ { runs++; count = $2 }
    /^test result:/ {
        summaries++
        if ($3 == "ok." && $5 == "passed;" && $6 == 0 && $7 == "failed;" &&
            $8 == 0 && $9 == "ignored;" && $10 == 0 && $11 == "measured;") passed = $4
    }
    END { exit !(runs == 1 && summaries == 1 && count > 0 && passed == count) }
' "$log"; then
    echo "The complete Metal test run must pass without skips or ignored tests." >&2
    exit 1
fi

# The temporal tests can pass on spatial too. Require evidence that the actual
# temporal scaler was created and neither disabled nor refused by the system.
if ! grep -q 'MetalFX temporal scaler created' "$log" || grep -q -e 'com.apple.appleneuralengine' -e 'MetalFX temporal upscaling is off' "$log"; then
    echo "MetalFX temporal upscaling did not run cleanly: the temporal scaler was not made, the bridge turned temporal off, or the Neural Engine refused this process." >&2
    exit 1
fi
