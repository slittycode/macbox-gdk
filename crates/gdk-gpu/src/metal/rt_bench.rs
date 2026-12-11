//! Ray-tracing path benchmark on the host GPU, with synthetic scenes only.
//!
//! The same rays (`rt-bench-common.hlsli`) are traced four ways over the
//! same triangles:
//!
//! * `rayquery-msc`: inline DXIL `RayQuery` through metal-shaderconverter, the
//!   hardware path translated shaders take (`MACBOX_METAL_HW_RT_SHADERS=1`);
//! * `msl-query`: a hand-written MSL `intersection_query` loop over the same
//!   acceleration structure, without the converter;
//! * `msl-intersector`: MSL `intersector::intersect`, the one-call form;
//! * `software`: a compute traversal of an RDNA2-layout BVH4
//!   (`rt-bench-software.hlsl`), standing in for the translated
//!   `image_bvh_intersect_ray` path. Single-level scenes only.
//!
//! `rt_paths_agree_with_the_cpu_reference` always runs: every path must match
//! a brute-force CPU trace on small scenes. Those scenes are large enough that
//! the hardware paths need their instanced BLAS resident through the TLAS, so
//! the test also guards the bridge's RT residency (with detached residency the
//! BLAS was never read and every ray missed). With `MACBOX_RT_BENCH=1` it then
//! times each path on larger scenes and prints GPU milliseconds (command
//! buffer `GPUStartTime`..`GPUEndTime`, median of the timed runs) and rays per
//! second. Run it in release:
//!
//! ```text
//! MACBOX_RT_BENCH=1 tools/macos/test-wine.sh --release -p gdk-gpu --lib \
//!     metal::rt_bench -- --nocapture --test-threads=1
//! ```
//!
//! These are synthetic kernels: `rayquery-msc` against `msl-query` shows what
//! the converter adds to a traversal, `msl-query` against `software` how the
//! hardware compares with one hand-written compute traversal (its own
//! median-split BVH4, single-level scenes only). Acceleration-structure builds
//! and refits are not timed.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::bridge::RtGeomDesc;
use super::rt::{Blas, MetalInstanceDesc, Tlas};
use super::{GPU_NS, Handle, Metal, SharedBuffer, Stream};

const RAYQUERY_DXIL: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/metal-rt-bench-rayquery.dxil"));
const SOFTWARE_DXIL: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/metal-rt-bench-software.dxil"));

/// MSL twin of `rt-bench-common.hlsli`, followed by one of the two kernels.
const MSL_COMMON: &str = r#"
#include <metal_stdlib>
using namespace metal;
using namespace raytracing;

struct HeapEntry { ulong gpu; ulong view; ulong metadata; };
// IRRaytracingAccelerationStructureGPUHeader starts with the structure's
// resource id, which is what an argument-buffer acceleration structure holds.
struct AsHeader { instance_acceleration_structure as; };

static uint bench_pcg(uint v) {
    uint s = v * 747796405u + 2891336453u;
    uint w = ((s >> ((s >> 28u) + 4u)) ^ s) * 277803737u;
    return (w >> 22u) ^ w;
}
static float bench_unit(uint h) { return float(h >> 8u) * (1.0f / 16777216.0f); }

struct BenchRay { float3 origin; float3 dir; float tmin; float tmax; };

static BenchRay bench_ray(uint i, const device uint *p) {
    BenchRay r;
    uint mode = p[0], width = p[1], count = p[2], seed = p[3];
    float3 bmin = float3(as_type<float>(p[4]), as_type<float>(p[5]), as_type<float>(p[6]));
    float3 bmax = float3(as_type<float>(p[7]), as_type<float>(p[8]), as_type<float>(p[9]));
    float3 ext = bmax - bmin;
    if (mode == 0u) {
        uint height = count / width;
        float u = (float(i % width) + 0.5f) / float(width);
        float v = (float(i / width) + 0.5f) / float(height);
        r.origin = float3(bmin.x + u * ext.x, bmin.y + v * ext.y, bmax.z + 1.0f);
        r.dir = normalize(float3(0.2f, 0.1f, -1.0f));
        r.tmin = 0.0f;
    } else {
        uint h0 = bench_pcg(i * 4u + seed);
        uint h1 = bench_pcg(h0);
        uint h2 = bench_pcg(h1);
        uint h3 = bench_pcg(h2);
        uint h4 = bench_pcg(h3);
        uint h5 = bench_pcg(h4);
        r.origin = bmin + float3(bench_unit(h0), bench_unit(h1), bench_unit(h2)) * ext;
        float3 d = float3(bench_unit(h3), bench_unit(h4), bench_unit(h5)) * 2.0f - 1.0f;
        if (dot(d, d) < 1e-6f) { d = float3(0.0f, 0.0f, 1.0f); }
        r.dir = normalize(d);
        r.tmin = 0.001f;
    }
    r.tmax = 1.0e4f;
    return r;
}
"#;

const MSL_QUERY: &str = r#"
kernel void main_cs(
    const device HeapEntry *heap [[buffer(0)]],
    const device HeapEntry *samplers [[buffer(1)]],
    constant uchar *root_args [[buffer(2)]],
    uint3 tid [[thread_position_in_grid]]
) {
    const device uint *p = reinterpret_cast<const device uint *>(heap[2].gpu);
    uint i = tid.x;
    if (i >= p[2]) { return; }
    BenchRay br = bench_ray(i, p);
    const device AsHeader *h = reinterpret_cast<const device AsHeader *>(heap[0].gpu);
    ray r(br.origin, br.dir, br.tmin, br.tmax);
    intersection_params ip;
    ip.force_opacity(forced_opacity::opaque);
    ip.assume_geometry_type(geometry_type::triangle);
    ip.accept_any_intersection(false);
    intersection_query<triangle_data, instancing> q(r, h->as, 0xFFu, ip);
    while (q.next()) {}
    bool hit = q.get_committed_intersection_type() == intersection_type::triangle;
    float t = hit ? q.get_committed_distance() : -1.0f;
    device uint2 *out = reinterpret_cast<device uint2 *>(heap[1].gpu);
    out[i] = uint2(hit ? 1u : 0u, as_type<uint>(t));
}
"#;

const MSL_INTERSECTOR: &str = r#"
kernel void main_cs(
    const device HeapEntry *heap [[buffer(0)]],
    const device HeapEntry *samplers [[buffer(1)]],
    constant uchar *root_args [[buffer(2)]],
    uint3 tid [[thread_position_in_grid]]
) {
    const device uint *p = reinterpret_cast<const device uint *>(heap[2].gpu);
    uint i = tid.x;
    if (i >= p[2]) { return; }
    BenchRay br = bench_ray(i, p);
    const device AsHeader *h = reinterpret_cast<const device AsHeader *>(heap[0].gpu);
    ray r(br.origin, br.dir, br.tmin, br.tmax);
    intersector<triangle_data, instancing> isect;
    isect.force_opacity(forced_opacity::opaque);
    isect.assume_geometry_type(geometry_type::triangle);
    isect.accept_any_intersection(false);
    auto res = isect.intersect(r, h->as, 0xFFu);
    bool hit = res.type == intersection_type::triangle;
    float t = hit ? res.distance : -1.0f;
    device uint2 *out = reinterpret_cast<device uint2 *>(heap[1].gpu);
    out[i] = uint2(hit ? 1u : 0u, as_type<uint>(t));
}
"#;

const THREADS: u64 = 64;
const PARAMS_BYTES: usize = 48;
const INVALID: u32 = u32::MAX;

type Tri = [[f32; 3]; 3];

// ---- rays, the Rust twin of rt-bench-common.hlsli ----

#[derive(Clone, Copy)]
struct Params {
    mode: u32,
    width: u32,
    count: u32,
    seed: u32,
    bmin: [f32; 3],
    bmax: [f32; 3],
    root: u32,
}

impl Params {
    fn words(&self) -> [u32; 12] {
        let f = f32::to_bits;
        [
            self.mode,
            self.width,
            self.count,
            self.seed,
            f(self.bmin[0]),
            f(self.bmin[1]),
            f(self.bmin[2]),
            f(self.bmax[0]),
            f(self.bmax[1]),
            f(self.bmax[2]),
            self.root,
            0,
        ]
    }
}

fn pcg(v: u32) -> u32 {
    let s = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let w = ((s >> ((s >> 28) + 4)) ^ s).wrapping_mul(277_803_737);
    (w >> 22) ^ w
}

fn unit(h: u32) -> f32 {
    (h >> 8) as f32 * (1.0 / 16_777_216.0)
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn normalize(a: [f32; 3]) -> [f32; 3] {
    let l = dot(a, a).sqrt();
    [a[0] / l, a[1] / l, a[2] / l]
}

struct Ray {
    origin: [f32; 3],
    dir: [f32; 3],
    tmin: f32,
}

fn ray(i: u32, p: &Params) -> Ray {
    let ext = sub(p.bmax, p.bmin);
    if p.mode == 0 {
        let height = p.count / p.width;
        let u = ((i % p.width) as f32 + 0.5) / p.width as f32;
        let v = ((i / p.width) as f32 + 0.5) / height as f32;
        Ray {
            origin: [
                p.bmin[0] + u * ext[0],
                p.bmin[1] + v * ext[1],
                p.bmax[2] + 1.0,
            ],
            dir: normalize([0.2, 0.1, -1.0]),
            tmin: 0.0,
        }
    } else {
        let h0 = pcg(i.wrapping_mul(4).wrapping_add(p.seed));
        let h1 = pcg(h0);
        let h2 = pcg(h1);
        let h3 = pcg(h2);
        let h4 = pcg(h3);
        let h5 = pcg(h4);
        let origin = [
            p.bmin[0] + unit(h0) * ext[0],
            p.bmin[1] + unit(h1) * ext[1],
            p.bmin[2] + unit(h2) * ext[2],
        ];
        let mut d = [
            unit(h3) * 2.0 - 1.0,
            unit(h4) * 2.0 - 1.0,
            unit(h5) * 2.0 - 1.0,
        ];
        if dot(d, d) < 1e-6 {
            d = [0.0, 0.0, 1.0];
        }
        Ray {
            origin,
            dir: normalize(d),
            tmin: 0.001,
        }
    }
}

/// Moller-Trumbore, in f64 so the reference is not the weakest link.
fn hit_triangle(r: &Ray, t: &Tri) -> Option<f32> {
    let f = |a: [f32; 3]| a.map(f64::from);
    let (o, d) = (f(r.origin), f(r.dir));
    let (v0, v1, v2) = (f(t[0]), f(t[1]), f(t[2]));
    let s = |a: [f64; 3], b: [f64; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let dt = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cr = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let (e1, e2) = (s(v1, v0), s(v2, v0));
    let pv = cr(d, e2);
    let det = dt(e1, pv);
    if det.abs() < 1e-14 {
        return None;
    }
    let tv = s(o, v0);
    let u = dt(tv, pv) / det;
    let qv = cr(tv, e1);
    let v = dt(d, qv) / det;
    let t = dt(e2, qv) / det;
    (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && t > f64::from(r.tmin)).then_some(t as f32)
}

fn reference(tris: &[Tri], p: &Params) -> Vec<Option<f32>> {
    (0..p.count)
        .map(|i| {
            let r = ray(i, p);
            tris.iter()
                .filter_map(|t| hit_triangle(&r, t))
                .reduce(f32::min)
        })
        .collect()
}

// ---- scenes ----

struct Scene {
    name: &'static str,
    /// World-space triangles (instances applied).
    world: Vec<Tri>,
    /// The BLAS triangles and one translation per instance; a single-level
    /// scene has one instance at the origin.
    blas: Vec<Tri>,
    instances: Vec<[f32; 3]>,
}

impl Scene {
    fn single(name: &'static str, tris: Vec<Tri>) -> Self {
        Scene {
            name,
            world: tris.clone(),
            blas: tris,
            instances: vec![[0.0; 3]],
        }
    }

    fn instanced(name: &'static str, tile: Vec<Tri>, offsets: Vec<[f32; 3]>) -> Self {
        let world = offsets
            .iter()
            .flat_map(|o| {
                tile.iter()
                    .map(move |t| t.map(|v| [v[0] + o[0], v[1] + o[1], v[2] + o[2]]))
            })
            .collect();
        Scene {
            name,
            world,
            blas: tile,
            instances: offsets,
        }
    }

    fn bounds(&self) -> ([f32; 3], [f32; 3]) {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for v in self.world.iter().flatten() {
            for a in 0..3 {
                lo[a] = lo[a].min(v[a]);
                hi[a] = hi[a].max(v[a]);
            }
        }
        (lo, hi)
    }
}

/// A height field over `[x0, x0 + size]^2`, two triangles per cell.
fn terrain(cells: u32, x0: f32, size: f32) -> Vec<Tri> {
    let h =
        |x: f32, y: f32| 0.6 * (1.7 * x).sin() * (1.3 * y).cos() + 0.25 * (4.1 * x + 2.3 * y).sin();
    let step = size / cells as f32;
    let at = |i: u32, j: u32| {
        let (x, y) = (x0 + i as f32 * step, x0 + j as f32 * step);
        [x, y, h(x, y)]
    };
    let mut out = Vec::with_capacity((cells * cells * 2) as usize);
    for j in 0..cells {
        for i in 0..cells {
            let (a, b, c, d) = (at(i, j), at(i + 1, j), at(i, j + 1), at(i + 1, j + 1));
            out.push([a, b, d]);
            out.push([a, d, c]);
        }
    }
    out
}

/// Small random triangles scattered through a box.
fn soup(count: u32, seed: u32) -> Vec<Tri> {
    let mut h = seed;
    let mut next = || {
        h = pcg(h);
        unit(h)
    };
    (0..count)
        .map(|_| {
            let c = [next() * 16.0 - 8.0, next() * 16.0 - 8.0, next() * 4.0 - 2.0];
            std::array::from_fn(|_| std::array::from_fn(|a| c[a] + next() * 0.3 - 0.15))
        })
        .collect()
}

fn grid_offsets(side: u32, spacing: f32) -> Vec<[f32; 3]> {
    (0..side * side)
        .map(|k| {
            [
                (k % side) as f32 * spacing,
                (k / side) as f32 * spacing,
                ((k * 7) % 5) as f32 * 0.1,
            ]
        })
        .collect()
}

// ---- the software path's BVH4, RDNA2 node layout ----

/// Triangle nodes first (64 bytes each, type 0), box32 nodes after (128
/// bytes each, type 5). Returns the node words and the root pointer.
fn build_bvh4(tris: &[Tri]) -> (Vec<u32>, u32) {
    struct Builder<'a> {
        tris: &'a [Tri],
        centroids: Vec<[f32; 3]>,
        words: Vec<u32>,
    }
    impl Builder<'_> {
        fn bounds(&self, idx: &[u32]) -> ([f32; 3], [f32; 3]) {
            let mut lo = [f32::INFINITY; 3];
            let mut hi = [f32::NEG_INFINITY; 3];
            for &i in idx {
                for v in &self.tris[i as usize] {
                    for a in 0..3 {
                        lo[a] = lo[a].min(v[a]);
                        hi[a] = hi[a].max(v[a]);
                    }
                }
            }
            (lo, hi)
        }

        /// Splits `idx` at the centroid median of its widest axis.
        fn split(&self, idx: &mut [u32]) -> usize {
            let mut lo = [f32::INFINITY; 3];
            let mut hi = [f32::NEG_INFINITY; 3];
            for &i in idx.iter() {
                let c = self.centroids[i as usize];
                for a in 0..3 {
                    lo[a] = lo[a].min(c[a]);
                    hi[a] = hi[a].max(c[a]);
                }
            }
            let ext = sub(hi, lo);
            let axis = if ext[0] >= ext[1] && ext[0] >= ext[2] {
                0
            } else if ext[1] >= ext[2] {
                1
            } else {
                2
            };
            let mid = idx.len() / 2;
            let c = &self.centroids;
            idx.select_nth_unstable_by(mid, |a, b| {
                c[*a as usize][axis].total_cmp(&c[*b as usize][axis])
            });
            mid
        }

        fn node(&mut self, idx: &mut [u32]) -> u32 {
            if idx.len() == 1 {
                return (64 * idx[0]) >> 3;
            }
            let mid = self.split(idx);
            let (a, b) = idx.split_at_mut(mid);
            let mut groups: Vec<&mut [u32]> = Vec::with_capacity(4);
            for half in [a, b] {
                if half.len() >= 2 {
                    let m = self.split(half);
                    let (c, d) = half.split_at_mut(m);
                    groups.push(c);
                    groups.push(d);
                } else {
                    groups.push(half);
                }
            }
            let mut child = [INVALID; 4];
            let mut boxes = [[0f32; 6]; 4];
            for (k, g) in groups.into_iter().enumerate() {
                let (lo, hi) = self.bounds(g);
                boxes[k] = [lo[0], lo[1], lo[2], hi[0], hi[1], hi[2]];
                child[k] = self.node(g);
            }
            let offset = (self.words.len() * 4) as u32;
            self.words.extend_from_slice(&child);
            for b in boxes {
                self.words.extend(b.map(f32::to_bits));
            }
            self.words.extend([0u32; 4]);
            (offset >> 3) | 5
        }
    }

    let mut words = Vec::with_capacity(tris.len() * 16 * 2);
    for (i, t) in tris.iter().enumerate() {
        for v in t {
            words.extend(v.map(f32::to_bits));
        }
        words.extend([0u32; 6]);
        words.push(i as u32);
    }
    let centroids = tris
        .iter()
        .map(|t| std::array::from_fn(|a| (t[0][a] + t[1][a] + t[2][a]) / 3.0))
        .collect();
    let mut b = Builder {
        tris,
        centroids,
        words,
    };
    let mut idx: Vec<u32> = (0..tris.len() as u32).collect();
    let root = b.node(&mut idx);
    (b.words, root)
}

// ---- GPU plumbing ----

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    gpu: u64,
    view: u64,
    metadata: u64,
}

fn upload(m: &Metal, bytes: &[u8]) -> SharedBuffer {
    let buf = m.new_buffer(bytes.len().max(64)).expect("buffer");
    // SAFETY: a fresh shared buffer at least `bytes.len()` long.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cpu as *mut u8, bytes.len()) };
    buf
}

fn as_bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: plain-old-data slices of f32/u32 arrays and repr(C) structs.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

struct Hardware {
    vbuf: SharedBuffer,
    ibuf: SharedBuffer,
    blas: Blas,
    tlas: Tlas,
}

fn build_hardware(m: &Metal, scene: &Scene) -> Hardware {
    let vbuf = upload(m, as_bytes(&scene.blas));
    let geom = RtGeomDesc {
        vertex_buf: vbuf.handle,
        vertex_stride: 12,
        vertex_count: (scene.blas.len() * 3) as u64,
        opaque: 1,
        ..Default::default()
    };
    let blas = m.rt_build_blas(&[geom], true, false).expect("blas");
    let descs: Vec<MetalInstanceDesc> = scene
        .instances
        .iter()
        .map(|o| {
            let xf = [
                [1.0, 0.0, 0.0, o[0]],
                [0.0, 1.0, 0.0, o[1]],
                [0.0, 0.0, 1.0, o[2]],
            ];
            MetalInstanceDesc::from_d3d12_row_major(xf, 0xFF, 0, 4, 0)
        })
        .collect();
    let ibuf = upload(m, as_bytes(&descs));
    let contribs = vec![0u32; descs.len()];
    let tlas = m
        .rt_build_tlas(
            ibuf.handle,
            0,
            descs.len() as u64,
            &[blas.handle],
            &contribs,
            true,
            false,
        )
        .expect("tlas");
    Hardware {
        vbuf,
        ibuf,
        blas,
        tlas,
    }
}

impl Hardware {
    fn release(self, m: &Metal) {
        m.release(self.tlas.header_handle);
        m.release(self.tlas.handle);
        m.release(self.blas.handle);
        m.release(self.ibuf.handle);
        m.release(self.vbuf.handle);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Path {
    RayQueryMsc,
    MslQuery,
    MslIntersector,
    Software,
}

impl Path {
    const ALL: [Path; 4] = [
        Path::RayQueryMsc,
        Path::MslQuery,
        Path::MslIntersector,
        Path::Software,
    ];

    fn name(self) -> &'static str {
        match self {
            Path::RayQueryMsc => "rayquery-msc",
            Path::MslQuery => "msl-query",
            Path::MslIntersector => "msl-intersector",
            Path::Software => "software",
        }
    }
}

struct Pipelines {
    handles: [(Handle, [u64; 3]); 4],
}

impl Pipelines {
    fn new(m: &Metal) -> Self {
        let dxil = |code| {
            let p = m
                .compute_pipeline(code, false)
                .expect("metal-shaderconverter must compile the benchmark");
            (p.handle, p.threads)
        };
        let msl = |kernel: &str| {
            let p = m
                .compute_pipeline_msl(&format!("{MSL_COMMON}{kernel}"), [THREADS, 1, 1])
                .expect("the benchmark MSL must compile");
            (p.handle, p.threads)
        };
        Pipelines {
            handles: [
                dxil(RAYQUERY_DXIL),
                msl(MSL_QUERY),
                msl(MSL_INTERSECTOR),
                dxil(SOFTWARE_DXIL),
            ],
        }
    }

    fn get(&self, path: Path) -> (Handle, [u64; 3]) {
        self.handles[Path::ALL.iter().position(|p| *p == path).unwrap()]
    }

    fn release(self, m: &Metal) {
        for (h, _) in self.handles {
            m.release(h);
        }
    }
}

/// One scene's GPU resources, ready to trace with any path.
struct Bound {
    hw: Hardware,
    sw: Option<SharedBuffer>,
    out: SharedBuffer,
    params: SharedBuffer,
    heap_hw: SharedBuffer,
    heap_sw: Option<SharedBuffer>,
    count: u32,
}

fn heap(
    m: &Metal,
    first: u64,
    first_size: u64,
    out: &SharedBuffer,
    out_size: u64,
    params: &SharedBuffer,
) -> SharedBuffer {
    let entries = [
        Entry {
            gpu: first,
            view: 0,
            metadata: first_size,
        },
        Entry {
            gpu: out.gpu,
            view: 0,
            metadata: out_size,
        },
        Entry {
            gpu: params.gpu,
            view: 0,
            metadata: PARAMS_BYTES as u64,
        },
    ];
    upload(m, as_bytes(&entries))
}

fn bind(m: &Metal, scene: &Scene, mode: u32, width: u32, count: u32) -> Bound {
    let hw = build_hardware(m, scene);
    let sw = (scene.instances.len() == 1).then(|| {
        let (words, root) = build_bvh4(&scene.blas);
        (upload(m, as_bytes(&words)), root, (words.len() * 4) as u64)
    });
    let (bmin, bmax) = scene.bounds();
    let p = Params {
        mode,
        width,
        count,
        seed: 0x5EED,
        bmin,
        bmax,
        root: sw.as_ref().map_or(0, |s| s.1),
    };
    let params = upload(m, as_bytes(&p.words()));
    let out_size = u64::from(count) * 8;
    let out = m.new_buffer(out_size as usize).expect("output buffer");
    let heap_hw = heap(m, hw.tlas.header_gpu_va, 0, &out, out_size, &params);
    let heap_sw = sw
        .as_ref()
        .map(|(nodes, _, len)| heap(m, nodes.gpu, *len, &out, out_size, &params));
    let sw = sw.map(|(nodes, _, _)| nodes);
    Bound {
        hw,
        sw,
        out,
        params,
        heap_hw,
        heap_sw,
        count,
    }
}

impl Bound {
    fn params(&self) -> Params {
        // SAFETY: the params buffer holds 12 words.
        let w = unsafe { std::slice::from_raw_parts(self.params.cpu as *const u32, 12) };
        let f = f32::from_bits;
        Params {
            mode: w[0],
            width: w[1],
            count: w[2],
            seed: w[3],
            bmin: [f(w[4]), f(w[5]), f(w[6])],
            bmax: [f(w[7]), f(w[8]), f(w[9])],
            root: w[10],
        }
    }

    /// Traces once with `path`; returns the GPU time in milliseconds (`0.0`
    /// when no timestamp arrived), or `None` when the path does not apply to
    /// this scene. Only one command buffer is in flight, so the bridge's
    /// process-wide GPU time counter holds this dispatch alone.
    fn trace(&self, m: &Metal, pipes: &Pipelines, path: Path) -> Option<f64> {
        let heap = if path == Path::Software {
            self.heap_sw.as_ref()?
        } else {
            &self.heap_hw
        };
        let (pipe, threads) = pipes.get(path);
        let groups = self.count.div_ceil(threads[0] as u32);
        // SAFETY: the output buffer is `count * 8` bytes.
        unsafe { std::ptr::write_bytes(self.out.cpu as *mut u8, 0xAB, self.count as usize * 8) };
        let errors = m.errors();
        GPU_NS.swap(0, Ordering::Relaxed);
        let mut s = Stream::default();
        s.dispatch(pipe, threads, (heap.handle, 0), &[], [groups, 1, 1]);
        let serial = m.submit(&mut s).expect("submit");
        assert!(
            m.wait(serial, Duration::from_secs(60)) >= serial,
            "{}: the GPU did not finish",
            path.name()
        );
        assert_eq!(m.errors(), errors, "{}: GPU errors", path.name());
        // The completed handler adds the command buffer's GPU span just after
        // the serial is signalled.
        let start = Instant::now();
        let mut ns = GPU_NS.load(Ordering::Relaxed);
        while ns == 0 && start.elapsed() < Duration::from_millis(500) {
            std::thread::yield_now();
            ns = GPU_NS.load(Ordering::Relaxed);
        }
        Some(ns as f64 / 1e6)
    }

    fn results(&self) -> Vec<Option<f32>> {
        // SAFETY: the output buffer holds `count` pairs of words.
        let w = unsafe {
            std::slice::from_raw_parts(self.out.cpu as *const u32, self.count as usize * 2)
        };
        w.as_chunks::<2>()
            .0
            .iter()
            .map(|&[hit, t]| {
                assert!(hit <= 1, "a ray's result was never written");
                let t = f32::from_bits(t);
                assert!(
                    hit == 0 || t.is_finite(),
                    "a hit with a non-finite distance"
                );
                (hit == 1).then_some(t)
            })
            .collect()
    }

    fn release(self, m: &Metal) {
        for h in [self.heap_hw.handle, self.params.handle, self.out.handle] {
            m.release(h);
        }
        if let Some(h) = self.heap_sw {
            m.release(h.handle);
        }
        if let Some(nodes) = self.sw {
            m.release(nodes.handle);
        }
        self.hw.release(m);
    }
}

/// Rays whose hit status or distance differs from the reference.
fn mismatches(got: &[Option<f32>], want: &[Option<f32>]) -> usize {
    got.iter()
        .zip(want)
        .filter(|(g, w)| match (g, w) {
            (Some(g), Some(w)) => (g - w).abs() > 1e-3 * (1.0 + w.abs()),
            (None, None) => false,
            _ => true,
        })
        .count()
}

fn small_scenes() -> Vec<Scene> {
    vec![
        Scene::single("terrain", terrain(24, -8.0, 16.0)),
        Scene::single("soup", soup(1500, 7)),
        Scene::instanced("instanced", terrain(8, 0.0, 2.0), grid_offsets(3, 2.0)),
    ]
}

fn bench_scenes() -> Vec<Scene> {
    vec![
        Scene::single("terrain-524k", terrain(512, -8.0, 16.0)),
        Scene::single("soup-262k", soup(262_144, 7)),
        Scene::instanced(
            "instanced-64x8k",
            terrain(64, 0.0, 2.0),
            grid_offsets(8, 2.0),
        ),
    ]
}

const MODES: [(u32, &str); 2] = [(0, "coherent"), (1, "incoherent")];

#[test]
fn rt_paths_agree_with_the_cpu_reference() {
    let m = crate::metal::metal().expect("Metal backend must be initialized");
    assert!(
        m.supports_raytracing(),
        "the host GPU must support ray tracing"
    );
    let pipes = Pipelines::new(m);

    for scene in small_scenes() {
        for (mode, mode_name) in MODES {
            let bound = bind(m, &scene, mode, 64, 64 * 64);
            let want = reference(&scene.world, &bound.params());
            let hits = want.iter().filter(|w| w.is_some()).count();
            assert!(
                hits > 100 && hits < want.len(),
                "{} {mode_name}: a degenerate case ({hits} hits)",
                scene.name
            );
            for path in Path::ALL {
                if bound.trace(m, &pipes, path).is_none() {
                    continue;
                }
                let bad = mismatches(&bound.results(), &want);
                // Edges and vertices may count differently per triangle test.
                assert!(
                    bad * 1000 <= want.len(),
                    "{} {mode_name} {}: {bad} of {} rays differ from the reference",
                    scene.name,
                    path.name(),
                    want.len()
                );
            }
            bound.release(m);
        }
    }

    if std::env::var("MACBOX_RT_BENCH").is_ok_and(|v| v == "1") {
        bench(m, &pipes);
    }
    pipes.release(m);
}

fn bench(m: &Metal, pipes: &Pipelines) {
    const WIDTH: u32 = 1024;
    const RAYS: u32 = WIDTH * WIDTH;
    const WARMUP: usize = 2;
    const RUNS: usize = 7;
    println!(
        "\nrt_bench: {RAYS} rays per run, median and minimum GPU ms of {RUNS} runs after {WARMUP} warm-up runs"
    );
    println!(
        "{:<18} {:<11} {:<16} {:>9} {:>9} {:>9}",
        "scene", "rays", "path", "median", "min", "Mrays/s"
    );
    for scene in bench_scenes() {
        let started = Instant::now();
        for (mode, mode_name) in MODES {
            let bound = bind(m, &scene, mode, WIDTH, RAYS);
            if mode == 0 {
                println!(
                    "{:<18} ({} triangles, {} instances, built in {:.1} s)",
                    scene.name,
                    scene.world.len(),
                    scene.instances.len(),
                    started.elapsed().as_secs_f64()
                );
            }
            let mut first: Option<Vec<Option<f32>>> = None;
            for path in Path::ALL {
                if bound.trace(m, pipes, path).is_none() {
                    continue;
                }
                let results = bound.results();
                let differ = first.as_ref().map_or(0, |f| mismatches(&results, f));
                first.get_or_insert(results);
                for _ in 0..WARMUP {
                    bound.trace(m, pipes, path);
                }
                let mut ms: Vec<f64> = (0..RUNS)
                    .filter_map(|_| bound.trace(m, pipes, path))
                    .collect();
                // A sample that timed out would let its late completion land in
                // the next one, so every run must report its own GPU time.
                assert!(
                    ms.iter().all(|t| *t > 0.0),
                    "{}: a run reported no GPU timestamps",
                    path.name()
                );
                ms.sort_by(f64::total_cmp);
                let median = ms[ms.len() / 2];
                let note = if differ * 1000 > RAYS as usize {
                    format!("  ({differ} rays differ)")
                } else {
                    String::new()
                };
                println!(
                    "{:<18} {:<11} {:<16} {:>9.2} {:>9.2} {:>9.1}{note}",
                    scene.name,
                    mode_name,
                    path.name(),
                    median,
                    ms[0],
                    f64::from(RAYS) / median / 1000.0
                );
            }
            bound.release(m);
        }
    }
}
