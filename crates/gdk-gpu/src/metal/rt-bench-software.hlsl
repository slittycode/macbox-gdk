// Ray-tracing path benchmark: software traversal in a compute program, over
// a BVH4 in the RDNA2 node layout (`gdk-shader`'s `lower::bvh`): box32 nodes
// (type 5, four child pointers then four f32 boxes) and single-triangle
// nodes (type 0). A pointer's low three bits are its type; the node sits at
// `(pointer & ~7) * 8` bytes. This stands in for what the translated
// `image_bvh_intersect_ray` path costs: one node test per step, the four box
// hits sorted with the same network, a per-thread stack. It is an idealised
// form (hand-written traversal, Moller-Trumbore triangles rather than the
// watertight test, its own median-split builder), not a measurement of the
// translated path itself.
#include "rt-bench-common.hlsli"

#define BENCH_INF 1.0e30
#define BENCH_STACK 64

void bench_swap(inout float4 key, inout uint4 child, uint a, uint b) {
    if (key[b] < key[a]) {
        float tk = key[a];
        key[a] = key[b];
        key[b] = tk;
        uint tc = child[a];
        child[a] = child[b];
        child[b] = tc;
    }
}

[RootSignature("RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED)")]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    ByteAddressBuffer nodes = ResourceDescriptorHeap[0];
    RWByteAddressBuffer outb = ResourceDescriptorHeap[1];
    ByteAddressBuffer params = ResourceDescriptorHeap[2];
    BenchParams p = load_params(params);
    if (id.x >= p.count) {
        return;
    }
    BenchRay r = bench_ray(id.x, p);
    float3 inv = 1.0 / r.dir;

    float best = r.tmax;
    uint hit = 0u;
    uint stack[BENCH_STACK];
    uint sp = 0u;
    uint node = p.root;
    for (;;) {
        uint addr = (node & ~7u) * 8u;
        if ((node & 7u) == 5u) {
            uint4 child = nodes.Load4(addr);
            float4 key = float4(BENCH_INF, BENCH_INF, BENCH_INF, BENCH_INF);
            [unroll]
            for (uint k = 0u; k < 4u; ++k) {
                if (child[k] != 0xFFFFFFFFu) {
                    float3 lo = asfloat(nodes.Load3(addr + 16u + 24u * k));
                    float3 hi = asfloat(nodes.Load3(addr + 28u + 24u * k));
                    float3 t0 = (lo - r.origin) * inv;
                    float3 t1 = (hi - r.origin) * inv;
                    float3 tn = min(t0, t1);
                    float3 tf = max(t0, t1);
                    float near = max(max(tn.x, tn.y), max(tn.z, r.tmin));
                    float far = min(min(tf.x, tf.y), min(tf.z, best));
                    if (near <= far) {
                        key[k] = near;
                    }
                }
            }
            // GPURT's sorting network, misses last.
            bench_swap(key, child, 0u, 2u);
            bench_swap(key, child, 1u, 3u);
            bench_swap(key, child, 0u, 1u);
            bench_swap(key, child, 2u, 3u);
            bench_swap(key, child, 1u, 2u);
            // Push far to near so the nearest child is visited first.
            [unroll]
            for (int j = 3; j >= 0; --j) {
                if (key[j] < BENCH_INF && sp < BENCH_STACK) {
                    stack[sp] = child[j];
                    sp += 1u;
                }
            }
        } else {
            float3 v0 = asfloat(nodes.Load3(addr));
            float3 v1 = asfloat(nodes.Load3(addr + 12u));
            float3 v2 = asfloat(nodes.Load3(addr + 24u));
            float3 e1 = v1 - v0;
            float3 e2 = v2 - v0;
            float3 pv = cross(r.dir, e2);
            float det = dot(e1, pv);
            if (abs(det) > 1e-12) {
                float invd = 1.0 / det;
                float3 tv = r.origin - v0;
                float u = dot(tv, pv) * invd;
                float3 qv = cross(tv, e1);
                float v = dot(r.dir, qv) * invd;
                float t = dot(e2, qv) * invd;
                if (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && t > r.tmin && t < best) {
                    best = t;
                    hit = 1u;
                }
            }
        }
        if (sp == 0u) {
            break;
        }
        sp -= 1u;
        node = stack[sp];
    }
    float tout = (hit != 0u) ? best : -1.0;
    outb.Store2(id.x * 8u, uint2(hit, asuint(tout)));
}
