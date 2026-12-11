#!/bin/sh
# Emit shared C helpers for the bridge and its synthetic test.
cat <<'C'
/* Private helpers for batching adjacent resource barriers in a compute encoder. */
#include <stddef.h>
#include <stdint.h>

enum { METAL_BARRIER_BATCH_MAX = 64, METAL_INLINE_COPY_FILL_MAX = 1024 * 1024 };
static inline int metal_inline_copy_fill_aligned(uint64_t size, uint64_t offsets)
{
    return size && size <= METAL_INLINE_COPY_FILL_MAX && ((size | offsets) & 3) == 0;
}

struct metal_barrier_batch {
    uintptr_t resources[METAL_BARRIER_BATCH_MAX];
    size_t count;
};

static inline int metal_barrier_contains(const struct metal_barrier_batch *batch, uintptr_t resource)
{
    for (size_t i = 0; i < batch->count; i++)
        if (batch->resources[i] == resource) return 1;
    return 0;
}

/* The caller may roll count back to reject an entire input barrier. */
static inline int metal_barrier_add(struct metal_barrier_batch *batch, uintptr_t resource)
{
    if (!resource) return 0;
    if (metal_barrier_contains(batch, resource)) return 1;
    if (batch->count == METAL_BARRIER_BATCH_MAX) return 0;
    batch->resources[batch->count++] = resource;
    return 1;
}

static inline int metal_barrier_scope_covers(unsigned scope, unsigned resources_scope)
{
    return (scope & resources_scope) == resources_scope;
}
C
