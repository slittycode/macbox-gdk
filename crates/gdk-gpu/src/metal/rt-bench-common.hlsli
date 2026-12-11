// Shared ray generation for the ray-tracing path benchmark (`rt_bench.rs`).
// The MSL kernels and the Rust reference in `rt_bench.rs` repeat this code
// operation for operation, so every path traces the same rays.

struct BenchParams {
    uint mode;   // 0: coherent (parallel, slightly oblique), 1: incoherent (random)
    uint width;  // rays per row in coherent mode
    uint count;  // total rays
    uint seed;
    float3 bmin;
    float3 bmax;
    uint root;   // software path: root node pointer
};

BenchParams load_params(ByteAddressBuffer b) {
    BenchParams p;
    uint4 head = b.Load4(0);
    p.mode = head.x;
    p.width = head.y;
    p.count = head.z;
    p.seed = head.w;
    p.bmin = asfloat(b.Load3(16));
    p.bmax = asfloat(b.Load3(28));
    p.root = b.Load(40);
    return p;
}

uint bench_pcg(uint v) {
    uint s = v * 747796405u + 2891336453u;
    uint w = ((s >> ((s >> 28u) + 4u)) ^ s) * 277803737u;
    return (w >> 22u) ^ w;
}

float bench_unit(uint h) {
    return float(h >> 8u) * (1.0 / 16777216.0);
}

struct BenchRay {
    float3 origin;
    float3 dir;
    float tmin;
    float tmax;
};

BenchRay bench_ray(uint i, BenchParams p) {
    BenchRay r;
    float3 ext = p.bmax - p.bmin;
    if (p.mode == 0u) {
        uint height = p.count / p.width;
        float u = (float(i % p.width) + 0.5) / float(p.width);
        float v = (float(i / p.width) + 0.5) / float(height);
        r.origin = float3(p.bmin.x + u * ext.x, p.bmin.y + v * ext.y, p.bmax.z + 1.0);
        r.dir = normalize(float3(0.2, 0.1, -1.0));
        r.tmin = 0.0;
    } else {
        uint h0 = bench_pcg(i * 4u + p.seed);
        uint h1 = bench_pcg(h0);
        uint h2 = bench_pcg(h1);
        uint h3 = bench_pcg(h2);
        uint h4 = bench_pcg(h3);
        uint h5 = bench_pcg(h4);
        r.origin = p.bmin + float3(bench_unit(h0), bench_unit(h1), bench_unit(h2)) * ext;
        float3 d = float3(bench_unit(h3), bench_unit(h4), bench_unit(h5)) * 2.0 - 1.0;
        if (dot(d, d) < 1e-6) {
            d = float3(0.0, 0.0, 1.0);
        }
        r.dir = normalize(d);
        r.tmin = 0.001;
    }
    r.tmax = 1.0e4;
    return r;
}
