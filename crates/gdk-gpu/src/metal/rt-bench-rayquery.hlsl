// Ray-tracing path benchmark: inline DXIL `RayQuery`, the form translated
// title shaders take when `MACBOX_METAL_HW_RT_SHADERS=1` swaps them in.
// metal-shaderconverter lowers it to Metal intersection queries.
#include "rt-bench-common.hlsli"

[RootSignature("RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED)")]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    RaytracingAccelerationStructure tlas = ResourceDescriptorHeap[0];
    RWByteAddressBuffer outb = ResourceDescriptorHeap[1];
    ByteAddressBuffer params = ResourceDescriptorHeap[2];
    BenchParams p = load_params(params);
    if (id.x >= p.count) {
        return;
    }
    BenchRay br = bench_ray(id.x, p);

    RayDesc ray;
    ray.Origin = br.origin;
    ray.Direction = br.dir;
    ray.TMin = br.tmin;
    ray.TMax = br.tmax;

    RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> q;
    q.TraceRayInline(tlas, 0u, 0xFFu, ray);
    while (q.Proceed()) {
    }

    uint hit = (q.CommittedStatus() == COMMITTED_TRIANGLE_HIT) ? 1u : 0u;
    float t = (hit != 0u) ? q.CommittedRayT() : -1.0;
    outb.Store2(id.x * 8u, uint2(hit, asuint(t)));
}
