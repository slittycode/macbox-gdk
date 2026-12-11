#!/bin/sh
# Exercise the actual bridge's pure-C barrier helpers without Metal or assets.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-barrier-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
{
    sh "$root/metal-barrier-batch.sh"
    cat <<'C'
#include <assert.h>

int main(void)
{
    struct metal_barrier_batch batch = {0};
    assert(!metal_barrier_add(&batch, 0));
    assert(metal_barrier_add(&batch, 110));
    assert(metal_barrier_add(&batch, 110));
    assert(batch.count == 1);
    assert(metal_barrier_add(&batch, 120));
    assert(batch.count == 2);
    assert(batch.resources[0] == 110 && batch.resources[1] == 120);

    size_t before = batch.count;
    for (uintptr_t r = 1; r <= METAL_BARRIER_BATCH_MAX - before; r++)
        assert(metal_barrier_add(&batch, r));
    assert(batch.count == METAL_BARRIER_BATCH_MAX);
    assert(metal_barrier_add(&batch, 120));
    assert(!metal_barrier_add(&batch, 130));
    batch.count = before;  // Rejected batch must not consume its partial append.
    assert(!metal_barrier_contains(&batch, 1));
    assert(metal_barrier_contains(&batch, 120));
    batch.count = 0;  // A dispatch/new encoder invalidates earlier entries.
    assert(!metal_barrier_contains(&batch, 120));
    assert(metal_barrier_add(&batch, 120));

    assert(metal_barrier_scope_covers(3, 1));
    assert(metal_barrier_scope_covers(3, 3));
    assert(metal_barrier_scope_covers(2, 2));
    assert(!metal_barrier_scope_covers(2, 3));
    assert(!metal_barrier_scope_covers(1, 2));
    assert(!metal_barrier_scope_covers(0, 3));
    assert(metal_inline_copy_fill_aligned(1048576, 8 | 16));
    assert(!metal_inline_copy_fill_aligned(1048580, 8 | 16));
    assert(!metal_inline_copy_fill_aligned(1048575, 8 | 16));
    assert(!metal_inline_copy_fill_aligned(1048576, 8 | 17));
    assert(!metal_inline_copy_fill_aligned(0, 0));
    return 0;
}
C
} | "${CC:-cc}" -std=c11 -Wall -Wextra -Werror -x c - -o "$tmp/check"
"$tmp/check"
echo "metal-barrier-batch: ok"
