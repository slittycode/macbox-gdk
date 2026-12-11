//! On-demand, dual-backend (Native Metal + host D3D12) single-frame pipeline
//! snapshot dumper, runtime opt-in via environment variables:
//!
//! - `MACBOX_SNAP_DIR=<path>` (or `MACBOX_SNAP=<path>`): enables the dumper
//!   (under Wine, use a `Z:\...` path). Zero overhead when unset.
//! - `MACBOX_SNAP_PIPES=<tok,...>`: comma-separated shader hash prefixes
//!   (hex) or case-insensitive stage-name substrings (e.g. `CS_Lighting`)
//!   whose post-pass UAV textures, UAV buffers, and RT0 are dumped.
//! - `MACBOX_SNAP_SHADOWS=0|1` (default `1`): include square/D16 depth-only
//!   shadow maps in the snapshot.
//! - `MACBOX_SNAP_TRACE=<tags>` (default off): optional comma-separated trace
//!   sections (`shadow`, `rg11`/`reflect`, `used`, or `all`).
//!
//! When enabled, creating `<MACBOX_SNAP_DIR>/go` drains one frame, captures
//! the next full frame into `<dir>/<backend>-snap-<NNN>-f<frame>/` (PNGs +
//! `.bin` + `summary.txt`), and writes `<dir>/done` once finished.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::host::HostList;
use crate::metal::texture::MetalTexture;
use crate::metal::{Handle, Stream, format};
use crate::object::This;

const MAX_INLINE_TEX_TOTAL: usize = 160;
const MAX_INLINE_TEX_PER_KEY: usize = 4;
const MAX_RT0_PER_PIPE: usize = 2;
const MAX_SHADOW_MAPS: usize = 32;
const MAX_SLICES: u32 = 16;
const MAX_BUF_BYTES: u64 = 4 << 20;
const MAX_BIN_WRITE: usize = 256 * 1024;
const MAX_SHADOW_TRACE: usize = 1024;
const MAX_PASS_TRACE: usize = 512;
const MAX_RF_DOWNLOADS: usize = 24;

const TRACE_SHADOW: u8 = 1;
const TRACE_RG11: u8 = 2;
const TRACE_USED: u8 = 4;

static TRACE_MASK: AtomicU8 = AtomicU8::new(0);
static SHADOWS_ON: AtomicBool = AtomicBool::new(true);

struct SnapConfig {
    dir: PathBuf,
    /// `(lowercase_token, is_hex_prefix)`.
    pipes: Vec<(String, bool)>,
    shadows: bool,
    trace: u8,
}

fn config() -> Option<&'static SnapConfig> {
    static CFG: OnceLock<Option<SnapConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let dir_raw = std::env::var_os("MACBOX_SNAP_DIR")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("MACBOX_SNAP").filter(|v| !v.is_empty()))?;
        let dir = PathBuf::from(dir_raw);
        if dir.to_string_lossy().starts_with('/') {
            tracing::warn!(
                dir = %dir.display(),
                "MACBOX_SNAP_DIR starts with '/' under Wine; use a Z:\\... path so the game can see <dir>/go"
            );
        }
        let pipes: Vec<(String, bool)> = std::env::var("MACBOX_SNAP_PIPES")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| {
                let raw = s.trim();
                if raw.is_empty() {
                    return None;
                }
                let no_0x = raw.trim_start_matches("0x").trim_start_matches("0X");
                if !no_0x.is_empty() && no_0x.chars().all(|c| c.is_ascii_hexdigit()) {
                    Some((no_0x.to_ascii_lowercase(), true))
                } else {
                    Some((raw.to_ascii_lowercase(), false))
                }
            })
            .collect();
        let shadows = !std::env::var("MACBOX_SNAP_SHADOWS")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"));
        let mut trace = 0u8;
        for tok in std::env::var("MACBOX_SNAP_TRACE").unwrap_or_default().split(',') {
            match tok.trim().to_ascii_lowercase().as_str() {
                "shadow" | "shadows" => trace |= TRACE_SHADOW,
                "rg11" | "reflect" | "reflections" => trace |= TRACE_RG11,
                "used" => trace |= TRACE_USED,
                "all" | "1" => trace |= TRACE_SHADOW | TRACE_RG11 | TRACE_USED,
                _ => {}
            }
        }
        SHADOWS_ON.store(shadows, Ordering::Relaxed);
        TRACE_MASK.store(trace, Ordering::Relaxed);
        tracing::info!(
            dir = %dir.display(),
            pipes = ?pipes.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            shadows,
            trace,
            "MACBOX_SNAP enabled (create <dir>/go to capture a frame)"
        );
        Some(SnapConfig { dir, pipes, shadows, trace })
    })
    .as_ref()
}

/// 0 = Idle, 1 = Warmup/Draining, 2 = Capturing, 3 = PendingDump (wait 1 frame
/// so pipelined lists recorded during Phase 2 submit and finish on the GPU).
static PHASE: AtomicU8 = AtomicU8::new(0);
static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);
static EMPTY_CAP_FRAMES: AtomicU8 = AtomicU8::new(0);

static DEFERRED_FREE: OnceLock<Mutex<Vec<(u64, Handle)>>> = OnceLock::new();
static DEFERRED_FREE_COUNT: AtomicUsize = AtomicUsize::new(0);

fn defer_metal_free(due_frame: u64, handle: Handle) {
    if handle == 0 {
        return;
    }
    let mut g = DEFERRED_FREE
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.push((due_frame, handle));
    DEFERRED_FREE_COUNT.store(g.len(), Ordering::Relaxed);
}

pub(crate) fn tick_metal_deferred_free(frame: u64) {
    if DEFERRED_FREE_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let Some(m) = crate::metal::metal() else {
        return;
    };
    let mut g = DEFERRED_FREE
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut i = 0;
    while i < g.len() {
        if g[i].0 <= frame {
            let (_, h) = g.swap_remove(i);
            m.release(h);
        } else {
            i += 1;
        }
    }
    DEFERRED_FREE_COUNT.store(g.len(), Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    config().is_some()
}

pub(crate) fn needs_sync() -> bool {
    PHASE.load(Ordering::Relaxed) != 0
}

pub(crate) fn capturing() -> bool {
    PHASE.load(Ordering::Acquire) == 2
}

pub(crate) fn recording_or_pending() -> bool {
    matches!(PHASE.load(Ordering::Acquire), 2 | 3)
}

pub(crate) fn capture_shadows() -> bool {
    capturing() && SHADOWS_ON.load(Ordering::Relaxed)
}

pub(crate) fn trace_shadow_on() -> bool {
    capturing() && (TRACE_MASK.load(Ordering::Relaxed) & TRACE_SHADOW) != 0
}

pub(crate) fn trace_queue_twin_on() -> bool {
    recording_or_pending() && (TRACE_MASK.load(Ordering::Relaxed) & TRACE_SHADOW) != 0
}

pub(crate) fn trace_rg11_on() -> bool {
    capturing() && (TRACE_MASK.load(Ordering::Relaxed) & TRACE_RG11) != 0
}

pub(crate) fn trace_used_on() -> bool {
    capturing() && (TRACE_MASK.load(Ordering::Relaxed) & TRACE_USED) != 0
}

pub(crate) fn is_traced_shadow(t: &MetalTexture) -> bool {
    t.console_format == 53
        && matches!(
            (t.width, t.height),
            (2048, 2048) | (1024, 1024) | (512, 512) | (256, 256) | (128, 128)
        )
}

pub(crate) fn match_pipeline(pipeline: This) -> Option<(u64, String)> {
    let cfg = config()?;
    if cfg.pipes.is_empty() || pipeline.is_null() {
        return None;
    }
    let stages = crate::pipeline::all_stage_hashes(pipeline);
    for &(_, h) in &stages {
        let hex = format!("{h:016x}");
        if cfg.pipes.iter().any(|(p, is_hex)| *is_hex && hex.starts_with(p.as_str())) {
            return Some((h, crate::pipeline::stage_label(pipeline)));
        }
    }
    if cfg.pipes.iter().any(|(_, is_hex)| !*is_hex) {
        let label = crate::pipeline::stage_label(pipeline);
        let lower = label.to_ascii_lowercase();
        if cfg.pipes.iter().any(|(p, is_hex)| !*is_hex && lower.contains(p.as_str())) {
            let h = stages.first().map_or(0, |&(_, h)| h);
            return Some((h, label));
        }
    }
    None
}

/// Polls `<MACBOX_SNAP_DIR>/go` at the start of `present`.
pub(crate) fn poll_trigger(frame: u64) {
    let Some(cfg) = config() else {
        return;
    };
    if PHASE.load(Ordering::Relaxed) != 0 {
        return;
    }
    let go = cfg.dir.join("go");
    if go.exists() {
        let _ = std::fs::remove_file(&go);
        let _ = std::fs::remove_file(cfg.dir.join("done"));
        clear_state(frame);
        EMPTY_CAP_FRAMES.store(0, Ordering::Relaxed);
        PHASE.store(1, Ordering::Release);
        tracing::info!(frame, "MACBOX_SNAP: trigger detected, draining frame before capture");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixFmt {
    Rgba8,
    Bgra8,
    R8Uint,
    R8Unorm,
    R16Unorm,
    R16Uint,
    R16Float,
    R32Uint,
    R32Float,
    Rg16Float,
    Rg32Float,
    Rgba16Float,
    Rgba32Float,
    Rg11b10Float,
    Rgb10a2Unorm,
    Rgb9e5,
    D16Unorm,
    D32Float,
}

impl PixFmt {
    fn from_mtl(mtl_fmt: u64) -> Option<(Self, u64)> {
        use format::mtl::*;
        Some(match mtl_fmt {
            RGBA8_UNORM | RGBA8_UNORM_SRGB => (Self::Rgba8, 4),
            BGRA8_UNORM | BGRA8_UNORM_SRGB => (Self::Bgra8, 4),
            R8_UINT => (Self::R8Uint, 1),
            R8_UNORM | R8_SNORM | A8_UNORM => (Self::R8Unorm, 1),
            R16_UNORM | R16_SNORM => (Self::R16Unorm, 2),
            R16_UINT | R16_SINT => (Self::R16Uint, 2),
            R16_FLOAT => (Self::R16Float, 2),
            R32_UINT | R32_SINT => (Self::R32Uint, 4),
            R32_FLOAT => (Self::R32Float, 4),
            RG16_FLOAT => (Self::Rg16Float, 4),
            RG32_FLOAT => (Self::Rg32Float, 8),
            RGBA16_FLOAT => (Self::Rgba16Float, 8),
            RGBA32_FLOAT => (Self::Rgba32Float, 16),
            RG11B10_FLOAT => (Self::Rg11b10Float, 4),
            RGB10A2_UNORM | RGB10A2_UINT => (Self::Rgb10a2Unorm, 4),
            RGB9E5_FLOAT => (Self::Rgb9e5, 4),
            DEPTH16_UNORM => (Self::D16Unorm, 2),
            DEPTH32_FLOAT | DEPTH32_FLOAT_STENCIL8 => (Self::D32Float, 4),
            _ => return None,
        })
    }

    fn from_dxgi(dxgi_fmt: u32) -> Option<Self> {
        Some(match dxgi_fmt {
            27..=29 => Self::Rgba8,
            87 | 88 | 90 | 91 => Self::Bgra8,
            60 | 61 => Self::R8Unorm,
            62 => Self::R8Uint,
            53 | 55 | 56 => Self::D16Unorm,
            54 => Self::R16Float,
            57 | 59 => Self::R16Uint,
            42 | 43 => Self::R32Uint,
            39 | 40 | 41 | 19..=21 | 44..=46 => Self::D32Float,
            9 | 10 => Self::Rgba16Float,
            1 | 2 => Self::Rgba32Float,
            26 => Self::Rg11b10Float,
            23..=25 | 89 => Self::Rgb10a2Unorm,
            67 => Self::Rgb9e5,
            33 | 34 => Self::Rg16Float,
            15 | 16 => Self::Rg32Float,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Rgba8 => "rgba8",
            Self::Bgra8 => "bgra8",
            Self::R8Uint => "r8u",
            Self::R8Unorm => "r8",
            Self::R16Unorm => "r16",
            Self::R16Uint => "r16u",
            Self::R16Float => "r16f",
            Self::R32Uint => "r32u",
            Self::R32Float => "r32f",
            Self::Rg16Float => "rg16f",
            Self::Rg32Float => "rg32f",
            Self::Rgba16Float => "rgba16f",
            Self::Rgba32Float => "rgba32f",
            Self::Rg11b10Float => "rg11b10f",
            Self::Rgb10a2Unorm => "rgb10a2",
            Self::Rgb9e5 => "rgb9e5",
            Self::D16Unorm => "d16",
            Self::D32Float => "d32f",
        }
    }
}

struct SendPtr(*mut u8);
// SAFETY: Shared readback buffers are only read after GPU idle at Present.
unsafe impl Send for SendPtr {}
// SAFETY: as above.
unsafe impl Sync for SendPtr {}

struct SendRes(ID3D12Resource);
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for SendRes {}
// SAFETY: as above.
unsafe impl Sync for SendRes {}

struct CallEntry {
    ord: usize,
    pipe_hash: u64,
    pipe_label: String,
    kind_tag: &'static str,
    work: u64,
}

struct MetalTexSnap {
    ord: usize,
    pipe_hash: u64,
    pipe_label: String,
    tag: String,
    w: u32,
    h: u32,
    slices: u32,
    pix_fmt: PixFmt,
    console_fmt: u32,
    pitch: usize,
    slice_bytes: usize,
    buf_handle: Handle,
    buf_cpu: SendPtr,
    total_bytes: usize,
}

struct MetalBufRef {
    ord: usize,
    pipe_hash: u64,
    slot: u32,
    va: u64,
    len: u64,
}

struct MetalShadowRef {
    tex: Arc<MetalTexture>,
    pipe_hash: u64,
    pipe_label: String,
    calls: u32,
    work: u64,
}

struct D3D12TexSnap {
    ord: usize,
    pipe_hash: u64,
    pipe_label: String,
    tag: String,
    w: u32,
    h: u32,
    slices: u32,
    pix_fmt: PixFmt,
    dxgi_fmt: u32,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    buffer: SendRes,
}

struct D3D12BufSnap {
    ord: usize,
    pipe_hash: u64,
    slot: u32,
    va: u64,
    len: usize,
    buffer: SendRes,
}

struct D3D12ShadowRef {
    resource: usize,
    copy: Arc<crate::resource::HostTexture>,
    pipe_hash: u64,
    pipe_label: String,
    calls: u32,
    work: u64,
}

#[derive(Default)]
struct SnapState {
    seq: u64,
    next_ord: usize,
    calls: Vec<CallEntry>,
    tex_key_counts: std::collections::HashMap<(u64, u64), usize>,
    rt0_pipe_counts: std::collections::HashMap<u64, usize>,
    metal_tex: Vec<MetalTexSnap>,
    metal_bufs: Vec<MetalBufRef>,
    metal_shadows: Vec<MetalShadowRef>,
    d3d12_tex: Vec<D3D12TexSnap>,
    d3d12_bufs: Vec<D3D12BufSnap>,
    d3d12_shadows: Vec<D3D12ShadowRef>,
    shadow_trace: Vec<String>,
    pass_trace: Vec<String>,
    last_draw_dsv: Option<(u64, u64, u32, u32)>,
    seen_used_pipes: std::collections::HashSet<u64>,
    seen_rf_keys: std::collections::HashSet<(u64, u64)>,
    rf_downloads: usize,
}

pub(crate) fn trace_shadow(line: String) {
    if !trace_shadow_on() {
        return;
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if g.shadow_trace.len() < MAX_SHADOW_TRACE {
        g.shadow_trace.push(line);
    }
}

pub(crate) fn trace_shadow_draw(
    handle: u64,
    pipe_hash: u64,
    vp_w: u32,
    vp_h: u32,
    make: impl FnOnce() -> String,
) {
    if !trace_shadow_on() {
        return;
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    let key = (handle, pipe_hash, vp_w, vp_h);
    if g.last_draw_dsv == Some(key) {
        return;
    }
    g.last_draw_dsv = Some(key);
    if g.shadow_trace.len() < MAX_SHADOW_TRACE {
        g.shadow_trace.push(make());
    }
}

pub(crate) fn trace_queue_twin(line: String) {
    if !trace_queue_twin_on() {
        return;
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if g.shadow_trace.len() < MAX_SHADOW_TRACE {
        g.shadow_trace.push(line);
    }
}

pub(crate) fn trace_pass(line: String) {
    if !(trace_rg11_on() || trace_used_on()) {
        return;
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if g.pass_trace.len() < MAX_PASS_TRACE {
        g.pass_trace.push(line);
    }
}

pub(crate) fn claim_used_pipe_log(pipe_hash: u64) -> bool {
    if !trace_used_on() {
        return false;
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.seen_used_pipes.insert(pipe_hash)
}

pub(crate) fn claim_rf_download(pipe_hash: u64, tex_handle: u64) -> Option<usize> {
    if !trace_rg11_on() {
        return None;
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if g.rf_downloads >= MAX_RF_DOWNLOADS || !g.seen_rf_keys.insert((pipe_hash, tex_handle)) {
        return None;
    }
    g.rf_downloads += 1;
    let ord = g.next_ord;
    g.next_ord += 1;
    Some(ord)
}

static STATE: OnceLock<Mutex<SnapState>> = OnceLock::new();

fn state() -> &'static Mutex<SnapState> {
    STATE.get_or_init(|| Mutex::new(SnapState::default()))
}

fn clear_state(frame: u64) {
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    for t in g.metal_tex.drain(..) {
        defer_metal_free(frame.saturating_add(8), t.buf_handle);
    }
    *g = SnapState::default();
}

// ---------------------------------------------------------------------------
// Metal Recording Hooks
// ---------------------------------------------------------------------------

pub(crate) fn note_metal_shadow_dsv(tex: Arc<MetalTexture>, pipe_hash: u64, pipe_label: &str, work: u64) {
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = g.metal_shadows.iter_mut().find(|s| s.tex.handle == tex.handle) {
        existing.calls += 1;
        existing.work = existing.work.saturating_add(work);
        return;
    }
    if g.metal_shadows.len() >= MAX_SHADOW_MAPS {
        return;
    }
    g.metal_shadows.push(MetalShadowRef {
        tex,
        pipe_hash,
        pipe_label: pipe_label.to_owned(),
        calls: 1,
        work,
    });
}

/// Allocates a Metal download for `tex` (all `0..slices.min(MAX_SLICES)`) on
/// `stream` and registers it in `STATE`. Returns `true` if a download was
/// recorded (caller should keep `tex` alive in `current.keep`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn enqueue_metal_tex_download(
    stream: &mut Stream,
    tex: &Arc<MetalTexture>,
    ord: usize,
    pipe_hash: u64,
    pipe_label: &str,
    tag: String,
    is_rt0: bool,
) -> bool {
    let Some((pix_fmt, bpp)) = PixFmt::from_mtl(tex.format) else {
        return false;
    };
    if tex.samples > 1 || tex.width == 0 || tex.height == 0 {
        return false;
    }
    let Some(m) = crate::metal::metal() else {
        return false;
    };
    {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        if g.metal_tex.len() >= MAX_INLINE_TEX_TOTAL {
            return false;
        }
        if is_rt0 {
            let c = g.rt0_pipe_counts.entry(pipe_hash).or_insert(0);
            if *c >= MAX_RT0_PER_PIPE {
                return false;
            }
            *c += 1;
        } else {
            let c = g.tex_key_counts.entry((pipe_hash, tex.handle)).or_insert(0);
            if *c >= MAX_INLINE_TEX_PER_KEY {
                return false;
            }
            *c += 1;
        }
    }
    let is_3d = tex.kind == crate::metal::texture::kind::THREE;
    let slices = tex.depth_or_layers.clamp(1, MAX_SLICES);
    let pitch = (u64::from(tex.width) * bpp).next_multiple_of(256);
    let slice_bytes = pitch.saturating_mul(u64::from(tex.height));
    let total = slice_bytes.saturating_mul(u64::from(slices));
    let Ok(total_usize) = usize::try_from(total) else {
        return false;
    };
    if total_usize == 0 || total_usize > (128 << 20) {
        return false;
    }
    let alloc = total_usize.next_multiple_of(65536);
    let Some(buf) = m.new_buffer(alloc) else {
        return false;
    };
    stream.barrier_scoped(Stream::BARRIER_SCOPE_TEX_ONLY_BIT);
    for sl in 0..slices {
        let off = u64::from(sl) * slice_bytes;
        if is_3d {
            stream.download(
                tex.handle,
                0,
                0,
                [0, 0, sl],
                [tex.width, tex.height, 1],
                buf.handle,
                off,
                pitch,
                slice_bytes,
            );
        } else {
            stream.download(
                tex.handle,
                0,
                sl,
                [0, 0, 0],
                [tex.width, tex.height, 1],
                buf.handle,
                off,
                pitch,
                slice_bytes,
            );
        }
    }
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.metal_tex.push(MetalTexSnap {
        ord,
        pipe_hash,
        pipe_label: pipe_label.to_owned(),
        tag,
        w: tex.width,
        h: tex.height,
        slices,
        pix_fmt,
        console_fmt: tex.console_format,
        pitch: pitch as usize,
        slice_bytes: slice_bytes as usize,
        buf_handle: buf.handle,
        buf_cpu: SendPtr(buf.cpu as *mut u8),
        total_bytes: total_usize,
    });
    true
}

pub(crate) fn note_metal_call_and_bufs(
    pipe_hash: u64,
    pipe_label: &str,
    kind_tag: &'static str,
    work: u64,
    bufs: &[(u32, u64, u64)],
) -> usize {
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    let ord = g.next_ord;
    g.next_ord += 1;
    g.calls.push(CallEntry {
        ord,
        pipe_hash,
        pipe_label: pipe_label.to_owned(),
        kind_tag,
        work,
    });
    for &(slot, va, len) in bufs {
        if len == 0 || len > MAX_BUF_BYTES {
            continue;
        }
        if !g.metal_bufs.iter().any(|b| b.pipe_hash == pipe_hash && b.va == va && b.len == len) {
            g.metal_bufs.push(MetalBufRef {
                ord,
                pipe_hash,
                slot,
                va,
                len,
            });
        }
    }
    ord
}

pub(crate) fn on_metal_present(frame: u64, present_tex: Option<&Arc<MetalTexture>>) {
    let phase = PHASE.load(Ordering::Acquire);
    if phase == 1 {
        clear_state(frame);
        let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        state().lock().unwrap_or_else(|e| e.into_inner()).seq = seq;
        EMPTY_CAP_FRAMES.store(0, Ordering::Relaxed);
        PHASE.store(2, Ordering::Release);
        tracing::info!(snap = seq, frame, "MACBOX_SNAP: armed for next frame (metal)");
        return;
    }
    if phase == 2 {
        let has_work = {
            let g = state().lock().unwrap_or_else(|e| e.into_inner());
            !g.calls.is_empty() || !g.metal_shadows.is_empty()
        };
        if !has_work && EMPTY_CAP_FRAMES.fetch_add(1, Ordering::Relaxed) < 4 {
            return;
        }
        PHASE.store(3, Ordering::Release);
        tracing::info!(frame, "MACBOX_SNAP: captured commands (metal), waiting 1 frame for GPU execution");
        return;
    }
    if phase != 3 {
        return;
    }
    PHASE.store(0, Ordering::Release);
    let Some(cfg) = config() else {
        clear_state(frame);
        return;
    };
    let taken = {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    };
    let out_dir = cfg.dir.join(format!("metal-snap-{:03}-f{frame}", taken.seq));
    let _ = std::fs::create_dir_all(&out_dir);

    let mut summary = String::new();
    let _ = writeln!(summary, "backend=metal snap={} frame={frame}", taken.seq);
    let _ = writeln!(
        summary,
        "matched_calls={} inline_tex={} bufs={} shadows={} shadows_on={} trace={:#x}",
        taken.calls.len(),
        taken.metal_tex.len(),
        taken.metal_bufs.len(),
        taken.metal_shadows.len(),
        cfg.shadows,
        cfg.trace
    );
    let _ = writeln!(summary, "\n=== MATCHED CALLS ===");
    for c in &taken.calls {
        let _ = writeln!(
            summary,
            "#{:03} {:016x} ({}) kind={} work={}",
            c.ord, c.pipe_hash, c.pipe_label, c.kind_tag, c.work
        );
    }

    // 1. Download present texture + all recorded shadow maps on one sync stream.
    let mut late_downloads: Vec<(String, u32, u32, u32, PixFmt, usize, usize, Handle, *mut u8, bool)> = Vec::new();
    if let Some(m) = crate::metal::metal() {
        let mut s = Stream::default();
        let mut add_dl = |name: String, tex: &MetalTexture, is_present: bool| {
            let Some((pix_fmt, bpp)) = PixFmt::from_mtl(tex.format) else {
                return;
            };
            if tex.samples > 1 || tex.width == 0 || tex.height == 0 {
                return;
            }
            let slices = if is_present || tex.kind == crate::metal::texture::kind::THREE {
                1
            } else {
                tex.depth_or_layers.clamp(1, MAX_SLICES)
            };
            let pitch = (u64::from(tex.width) * bpp).next_multiple_of(256);
            let slice_bytes = pitch.saturating_mul(u64::from(tex.height));
            let total = slice_bytes.saturating_mul(u64::from(slices));
            let Ok(total_usize) = usize::try_from(total) else {
                return;
            };
            if total_usize == 0 || total_usize > (128 << 20) {
                return;
            }
            let alloc = total_usize.next_multiple_of(65536);
            let Some(buf) = m.new_buffer_unzeroed(alloc) else {
                return;
            };
            for sl in 0..slices {
                let off = u64::from(sl) * slice_bytes;
                s.download(
                    tex.handle,
                    0,
                    sl,
                    [0, 0, 0],
                    [tex.width, tex.height, 1],
                    buf.handle,
                    off,
                    pitch,
                    slice_bytes,
                );
            }
            late_downloads.push((
                name,
                tex.width,
                tex.height,
                slices,
                pix_fmt,
                pitch as usize,
                slice_bytes as usize,
                buf.handle,
                buf.cpu as *mut u8,
                is_present,
            ));
        };
        if let Some(pt) = present_tex {
            add_dl("present".to_owned(), pt, true);
        }
        for (idx, sh) in taken.metal_shadows.iter().enumerate() {
            let name = format!(
                "shadow-{idx:02}-{:016x}-{}x{}x{}-f{}",
                sh.pipe_hash, sh.tex.width, sh.tex.height, sh.tex.depth_or_layers.max(1), sh.tex.console_format
            );
            add_dl(name, &sh.tex, false);
        }
        if !late_downloads.is_empty() {
            if let Ok(ser) = m.submit(&mut s) {
                let _ = m.wait(ser, Duration::from_secs(10));
            }
        }
    }

    // 2. Write present.png + shadow maps.
    let _ = writeln!(summary, "\n=== PRESENT & SHADOW MAPS ===");
    for (idx, sh) in taken.metal_shadows.iter().enumerate() {
        let _ = writeln!(
            summary,
            "shadow[{idx:02}] h={:#x} {}x{}x{} console_f={} mtl_f={} calls={} work={} pipe={:016x} ({})",
            sh.tex.handle,
            sh.tex.width,
            sh.tex.height,
            sh.tex.depth_or_layers.max(1),
            sh.tex.console_format,
            sh.tex.format,
            sh.calls,
            sh.work,
            sh.pipe_hash,
            sh.pipe_label
        );
    }
    let m_opt = crate::metal::metal();
    for (name, w, h, slices, pix_fmt, pitch, slice_bytes, buf_h, cpu, is_present) in late_downloads {
        let total = slice_bytes * slices as usize;
        // SAFETY: GPU download completed; `cpu` spans at least `total` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(cpu.cast_const(), total) };
        let desc = save_texture_slices(&out_dir, &name, w, h, slices, pix_fmt, pitch, slice_bytes, bytes, is_present);
        let _ = writeln!(summary, "tex {name}: {desc}");
        if let Some(m) = m_opt {
            m.release(buf_h);
        }
    }

    // 3. Write inline post-pass textures.
    let _ = writeln!(summary, "\n=== INLINE PASS TEXTURES ===");
    for t in taken.metal_tex {
        let name = format!(
            "pass-{:02}-{:016x}-{}-{}x{}x{}-f{}",
            t.ord,
            t.pipe_hash,
            sanitize(&t.tag),
            t.w,
            t.h,
            t.slices,
            t.console_fmt
        );
        // SAFETY: GPU finished frame; `buf_cpu` spans `total_bytes`.
        let bytes = unsafe { std::slice::from_raw_parts(t.buf_cpu.0.cast_const(), t.total_bytes) };
        let desc = save_texture_slices(&out_dir, &name, t.w, t.h, t.slices, t.pix_fmt, t.pitch, t.slice_bytes, bytes, false);
        let _ = writeln!(summary, "tex {name} ({}): {desc}", t.pipe_label);
        defer_metal_free(frame.saturating_add(8), t.buf_handle);
    }

    // 4. Read & summarize UAV buffers.
    let _ = writeln!(summary, "\n=== UAV BUFFERS ===");
    let mut tmp = Vec::new();
    for b in &taken.metal_bufs {
        let read_len = (b.len.min(MAX_BUF_BYTES) & !3) as usize;
        if read_len < 4 {
            continue;
        }
        tmp.resize(read_len, 0u8);
        if !crate::host::read_into(b.va as *const u8, &mut tmp[..read_len]) {
            let _ = writeln!(
                summary,
                "buf #{:02} {:016x} slot={} va={:#x} len={} READ_FAILED",
                b.ord, b.pipe_hash, b.slot, b.va, b.len
            );
            continue;
        }
        let info = analyze_and_save_buffer(&out_dir, b.ord, b.pipe_hash, b.slot, b.va, &tmp[..read_len]);
        let _ = writeln!(summary, "{info}");
    }

    if !taken.shadow_trace.is_empty() {
        let _ = writeln!(summary, "\n=== SHADOW TRACE ({} events) ===", taken.shadow_trace.len());
        for line in &taken.shadow_trace {
            let _ = writeln!(summary, "{line}");
        }
    }
    if !taken.pass_trace.is_empty() {
        let _ = writeln!(summary, "\n=== PASS TRACE ({} events) ===", taken.pass_trace.len());
        for line in &taken.pass_trace {
            let _ = writeln!(summary, "{line}");
        }
    }

    let _ = std::fs::write(out_dir.join("summary.txt"), &summary);
    let _ = std::fs::write(cfg.dir.join("done"), format!("{}\n", out_dir.display()));
    tracing::info!(
        snap = taken.seq,
        frame,
        dir = %out_dir.display(),
        calls = taken.calls.len(),
        shadows = taken.metal_shadows.len(),
        bufs = taken.metal_bufs.len(),
        "MACBOX_SNAP: DONE"
    );
}

// ---------------------------------------------------------------------------
// D3D12 (D3DMetal) Recording Hooks
// ---------------------------------------------------------------------------

pub(crate) fn note_d3d12_shadow_dsv(resource: This, pipe_hash: u64, pipe_label: &str, work: u64) {
    if resource.is_null() {
        return;
    }
    let key = resource as usize;
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = g.d3d12_shadows.iter_mut().find(|s| s.resource == key) {
        existing.calls += 1;
        existing.work = existing.work.saturating_add(work);
        return;
    }
    if g.d3d12_shadows.len() >= MAX_SHADOW_MAPS {
        return;
    }
    let Some(copy) = crate::resource::host_copy(resource) else {
        return;
    };
    g.d3d12_shadows.push(D3D12ShadowRef {
        resource: key,
        copy,
        pipe_hash,
        pipe_label: pipe_label.to_owned(),
        calls: 1,
        work,
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_d3d12_pass(
    list: &HostList,
    pipeline: This,
    compute: bool,
    kind_tag: &'static str,
    work: u64,
    view_heap: usize,
    roots: &[crate::draw::Root],
    targets: &[usize],
    depth: usize,
) {
    if !capturing() {
        return;
    }
    if !compute && targets.is_empty() && depth != 0 && capture_shadows() {
        let dres = depth as This;
        if let Some((_, rd)) = crate::resource::texture_memory(dres) {
            if rd.format == 53 || (rd.width == u64::from(rd.height) && (64..=2048).contains(&rd.width)) {
                let h = crate::pipeline::all_stage_hashes(pipeline).first().map_or(0, |&(_, h)| h);
                let label = crate::pipeline::stage_label(pipeline);
                note_d3d12_shadow_dsv(dres, h, &label, work);
            }
        }
    }
    let Some((pipe_hash, pipe_label)) = match_pipeline(pipeline) else {
        return;
    };
    let Some(host) = crate::host::host() else {
        return;
    };
    let ord = {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        let o = g.next_ord;
        g.next_ord += 1;
        g.calls.push(CallEntry {
            ord: o,
            pipe_hash,
            pipe_label: pipe_label.clone(),
            kind_tag,
            work,
        });
        o
    };

    // Collect candidate descriptor handles from Root::Table and Root::Constants.
    let mut slot_handles: Vec<(u32, u64)> = Vec::new();
    if view_heap != 0 {
        let h = crate::descriptor::heap(view_heap as This);
        let start = h.start;
        let max_slots = h.count();
        let end = start.saturating_add(u64::from(max_slots) * 32);
        for root in roots {
            match root {
                crate::draw::Root::Table(handle) if *handle >= start && *handle < end => {
                    let base = ((*handle - start) / 32) as u32;
                    let end_i = base.saturating_add(32).min(max_slots);
                    for idx in base..end_i {
                        slot_handles.push((idx, start + u64::from(idx) * 32));
                    }
                }
                crate::draw::Root::Constants(vals) => {
                    for &w in vals {
                        if w >= 32 && (w & 31) == 0 {
                            let base = w >> 5;
                            if base < max_slots {
                                for idx in base..base.saturating_add(10).min(max_slots) {
                                    slot_handles.push((idx, start + u64::from(idx) * 32));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut seen_res = Vec::new();
    for (slot_idx, handle) in slot_handles {
        let Some(v) = crate::descriptor::view(handle) else {
            continue;
        };
        let placed = crate::descriptor::host::placed_texture(&v);
        match placed.as_ref().unwrap_or(&*v) {
            crate::descriptor::View::Unordered(res, _, desc) => {
                let res_ptr = *res as This;
                if let Some((at, len)) = crate::resource::buffer_bytes(res_ptr) {
                    let (off, sz) = desc.as_ref().map_or((0, len), |d| {
                        crate::descriptor::metal::buffer_range(d, true, len)
                    });
                    let va = (at as u64).saturating_add(off);
                    enqueue_d3d12_buf_copy(list, host, ord, pipe_hash, slot_idx, va, sz);
                } else if !seen_res.contains(res) {
                    seen_res.push(*res);
                    enqueue_d3d12_tex_copy(
                        list,
                        host,
                        res_ptr,
                        ord,
                        pipe_hash,
                        &pipe_label,
                        format!("uav-s{slot_idx}"),
                        false,
                    );
                }
            }
            crate::descriptor::View::Placed(true, res, desc) if res[0] == 1 => {
                let at = u64::from(desc[10]) | (u64::from(desc[11]) << 32);
                let len = u64::from(res[4]) | (u64::from(res[5]) << 32);
                let d10: Option<[u32; 10]> = desc[..10].try_into().ok();
                let (off, sz) = d10.as_ref().map_or((0, len), |d| {
                    crate::descriptor::metal::buffer_range(d, true, len)
                });
                let va = at.saturating_add(off);
                enqueue_d3d12_buf_copy(list, host, ord, pipe_hash, slot_idx, va, sz);
            }
            _ => {}
        }
    }
    if !compute && let Some(&rt0) = targets.first() && rt0 != 0 {
        enqueue_d3d12_tex_copy(
            list,
            host,
            rt0 as This,
            ord,
            pipe_hash,
            &pipe_label,
            "rt0".to_owned(),
            true,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn enqueue_d3d12_buf_copy(
    list: &HostList,
    host: &crate::host::Host,
    ord: usize,
    pipe_hash: u64,
    slot: u32,
    va: u64,
    len: u64,
) {
    if len < 4 || len > MAX_BUF_BYTES {
        return;
    }
    {
        let g = state().lock().unwrap_or_else(|e| e.into_inner());
        if g.d3d12_bufs.iter().any(|b| b.pipe_hash == pipe_hash && b.va == va && b.len == len as usize) {
            return;
        }
    }
    let Some(shadow) = crate::shadow::find(va, 4) else {
        return;
    };
    let copy_len = (len.min(shadow.left(va)).min(MAX_BUF_BYTES)) & !3;
    if copy_len < 4 {
        return;
    }
    let Some(rb) = create_d3d12_readback(&host.device, copy_len) else {
        return;
    };
    // SAFETY: open list, live buffers.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::uav_barrier()]);
        list.list.CopyBufferRegion(&rb, 0, &shadow.buffer, shadow.offset(va), copy_len);
    }
    list.keep(&rb);
    list.keep(&shadow.buffer);
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.d3d12_bufs.push(D3D12BufSnap {
        ord,
        pipe_hash,
        slot,
        va,
        len: copy_len as usize,
        buffer: SendRes(rb),
    });
}

#[allow(clippy::too_many_arguments)]
fn enqueue_d3d12_tex_copy(
    list: &HostList,
    host: &crate::host::Host,
    res: This,
    ord: usize,
    pipe_hash: u64,
    pipe_label: &str,
    tag: String,
    is_rt0: bool,
) {
    let Some(t) = crate::resource::host_resource(res) else {
        return;
    };
    // SAFETY: live D3D12 resource.
    let d = unsafe { t.GetDesc() };
    let is_3d = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    if (d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D && !is_3d) || d.SampleDesc.Count > 1 {
        return;
    }
    // Skip depth-format UAVs inline to avoid interfering with depth-twin state tracking.
    if !is_rt0 && matches!(d.Format.0, 19..=22 | 39..=41 | 44..=47 | 53..=55) {
        return;
    }
    let Some(pix_fmt) = PixFmt::from_dxgi(d.Format.0 as u32) else {
        return;
    };
    {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        if g.d3d12_tex.len() >= MAX_INLINE_TEX_TOTAL {
            return;
        }
        if is_rt0 {
            let c = g.rt0_pipe_counts.entry(pipe_hash).or_insert(0);
            if *c >= MAX_RT0_PER_PIPE {
                return;
            }
            *c += 1;
        } else {
            let c = g.tex_key_counts.entry((pipe_hash, res as u64)).or_insert(0);
            if *c >= MAX_INLINE_TEX_PER_KEY {
                return;
            }
            *c += 1;
        }
    }
    const COPY_SOURCE: u32 = 0x800;
    const UNORDERED: u32 = 0x8;
    const RENDER_TARGET: u32 = 0x4;
    let restore = if is_rt0 { RENDER_TARGET } else { UNORDERED };
    let slices = u32::from(d.DepthOrArraySize).clamp(1, MAX_SLICES);
    let mips = u32::from(d.MipLevels).max(1);
    // SAFETY: open list, live texture.
    unsafe {
        if !is_rt0 {
            list.list.ResourceBarrier(&[crate::host::uav_barrier()]);
        }
    }
    crate::list::ensure_state(list, res, COPY_SOURCE);
    let read = record_d3d12_slices_copy(&host.device, &list.list, &t, &d, slices, mips, is_3d);
    crate::list::ensure_state(list, res, restore);
    let Some((rb, footprints)) = read else {
        return;
    };
    list.keep(&rb);
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.d3d12_tex.push(D3D12TexSnap {
        ord,
        pipe_hash,
        pipe_label: pipe_label.to_owned(),
        tag,
        w: d.Width as u32,
        h: d.Height,
        slices,
        pix_fmt,
        dxgi_fmt: d.Format.0 as u32,
        footprints,
        buffer: SendRes(rb),
    });
}

fn create_d3d12_readback(device: &ID3D12Device, bytes: u64) -> Option<ID3D12Resource> {
    if bytes == 0 || bytes > (128 << 20) {
        return None;
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: standard committed readback buffer creation.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
    }
    buffer
}

fn record_d3d12_slices_copy(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
    slices: u32,
    mips: u32,
    is_3d: bool,
) -> Option<(ID3D12Resource, Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>)> {
    if is_3d {
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0u64;
        // SAFETY: valid subresource 0 for live 3D texture desc.
        unsafe {
            device.GetCopyableFootprints(desc, 0, 1, 0, Some(&mut fp), None, None, Some(&mut total));
        }
        let rb = create_d3d12_readback(device, total)?;
        // SAFETY: open list, live resources, valid placed footprint.
        unsafe {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&rb),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        }
        return Some((rb, vec![fp]));
    }
    let mut footprints = Vec::with_capacity(slices as usize);
    let mut total = 0u64;
    for slice in 0..slices {
        let sub = slice * mips;
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut sub_total = 0u64;
        // SAFETY: valid subresource index for live texture desc.
        unsafe {
            device.GetCopyableFootprints(desc, sub, 1, total, Some(&mut fp), None, None, Some(&mut sub_total));
        }
        if sub_total == 0 {
            return None;
        }
        footprints.push(fp);
        total = total.saturating_add(sub_total).next_multiple_of(512);
    }
    let rb = create_d3d12_readback(device, total)?;
    for (slice, fp) in footprints.iter().enumerate() {
        let sub = (slice as u32) * mips;
        // SAFETY: open list, live resources, valid placed footprint.
        unsafe {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&rb),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *fp },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        }
    }
    Some((rb, footprints))
}

pub(crate) fn on_d3d12_present(
    frame: u64,
    host: &crate::host::Host,
    present_tex: &ID3D12Resource,
    present_state: u32,
) {
    let phase = PHASE.load(Ordering::Acquire);
    if phase == 1 {
        clear_state(frame);
        let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        state().lock().unwrap_or_else(|e| e.into_inner()).seq = seq;
        EMPTY_CAP_FRAMES.store(0, Ordering::Relaxed);
        PHASE.store(2, Ordering::Release);
        tracing::info!(snap = seq, frame, "MACBOX_SNAP: armed for next frame (d3d12)");
        return;
    }
    if phase == 2 {
        let has_work = {
            let g = state().lock().unwrap_or_else(|e| e.into_inner());
            !g.calls.is_empty() || !g.d3d12_shadows.is_empty()
        };
        if !has_work && EMPTY_CAP_FRAMES.fetch_add(1, Ordering::Relaxed) < 4 {
            return;
        }
        PHASE.store(3, Ordering::Release);
        tracing::info!(frame, "MACBOX_SNAP: captured commands (d3d12), waiting 1 frame for GPU execution");
        return;
    }
    if phase != 3 {
        return;
    }
    PHASE.store(0, Ordering::Release);
    let Some(cfg) = config() else {
        clear_state(frame);
        return;
    };
    let taken = {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    };
    let out_dir = cfg.dir.join(format!("d3d12-snap-{:03}-f{frame}", taken.seq));
    let _ = std::fs::create_dir_all(&out_dir);

    let mut summary = String::new();
    let _ = writeln!(summary, "backend=d3d12 snap={} frame={frame}", taken.seq);
    let _ = writeln!(
        summary,
        "matched_calls={} inline_tex={} bufs={} shadows={}",
        taken.calls.len(),
        taken.d3d12_tex.len(),
        taken.d3d12_bufs.len(),
        taken.d3d12_shadows.len()
    );
    let _ = writeln!(summary, "\n=== MATCHED CALLS ===");
    for c in &taken.calls {
        let _ = writeln!(
            summary,
            "#{:03} {:016x} ({}) kind={} work={}",
            c.ord, c.pipe_hash, c.pipe_label, c.kind_tag, c.work
        );
    }

    // 1. Read back present_tex and all shadow DSVs synchronously.
    let _ = writeln!(summary, "\n=== PRESENT & SHADOW MAPS ===");
    if let Some(desc) = dump_d3d12_sync_tex(host, present_tex, present_state, &out_dir, "present", true) {
        let _ = writeln!(summary, "tex present: {desc}");
    }
    for (idx, sh) in taken.d3d12_shadows.iter().enumerate() {
        // SAFETY: live texture.
        let d = unsafe { sh.copy.texture.GetDesc() };
        let st = sh.copy.state.load(Ordering::Relaxed);
        let name = format!(
            "shadow-{idx:02}-{:016x}-{}x{}x{}-f{}",
            sh.pipe_hash, d.Width, d.Height, d.DepthOrArraySize, d.Format.0
        );
        let _ = writeln!(
            summary,
            "shadow[{idx:02}] res={:#x} {}x{}x{} dxgi_f={} calls={} work={} pipe={:016x} ({})",
            sh.resource, d.Width, d.Height, d.DepthOrArraySize, d.Format.0, sh.calls, sh.work, sh.pipe_hash, sh.pipe_label
        );
        if let Some(desc) = dump_d3d12_sync_tex(host, &sh.copy.texture, st, &out_dir, &name, false) {
            let _ = writeln!(summary, "tex {name}: {desc}");
        }
    }

    // 2. Decode inline textures.
    let _ = writeln!(summary, "\n=== INLINE PASS TEXTURES ===");
    for t in &taken.d3d12_tex {
        let name = format!(
            "pass-{:02}-{:016x}-{}-{}x{}x{}-f{}",
            t.ord,
            t.pipe_hash,
            sanitize(&t.tag),
            t.w,
            t.h,
            t.slices,
            t.dxgi_fmt
        );
        let desc = save_d3d12_readback_slices(&out_dir, &name, t.w, t.h, t.pix_fmt, &t.buffer.0, &t.footprints, false);
        let _ = writeln!(summary, "tex {name} ({}): {desc}", t.pipe_label);
    }

    // 3. Decode inline buffers.
    let _ = writeln!(summary, "\n=== UAV BUFFERS ===");
    for b in &taken.d3d12_bufs {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: GPU finished frame; readback buffer maps `b.len` bytes.
        unsafe {
            if b.buffer.0.Map(0, None, Some(&mut ptr)).is_err() {
                let _ = writeln!(
                    summary,
                    "buf #{:02} {:016x} slot={} va={:#x} len={} MAP_FAILED",
                    b.ord, b.pipe_hash, b.slot, b.va, b.len
                );
                continue;
            }
            let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), b.len);
            let info = analyze_and_save_buffer(&out_dir, b.ord, b.pipe_hash, b.slot, b.va, bytes);
            let _ = writeln!(summary, "{info}");
            b.buffer.0.Unmap(0, None);
        }
    }

    let _ = std::fs::write(out_dir.join("summary.txt"), &summary);
    let _ = std::fs::write(cfg.dir.join("done"), format!("{}\n", out_dir.display()));
    tracing::info!(
        snap = taken.seq,
        frame,
        dir = %out_dir.display(),
        calls = taken.calls.len(),
        shadows = taken.d3d12_shadows.len(),
        bufs = taken.d3d12_bufs.len(),
        "MACBOX_SNAP: DONE"
    );
}

fn dump_d3d12_sync_tex(
    host: &crate::host::Host,
    texture: &ID3D12Resource,
    raw_state: u32,
    out_dir: &Path,
    name: &str,
    is_present: bool,
) -> Option<String> {
    // SAFETY: live resource.
    let d = unsafe { texture.GetDesc() };
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || d.SampleDesc.Count > 1 {
        return None;
    }
    let pix_fmt = PixFmt::from_dxgi(d.Format.0 as u32)?;
    let slices = if is_present { 1 } else { u32::from(d.DepthOrArraySize).clamp(1, MAX_SLICES) };
    let mips = u32::from(d.MipLevels).max(1);
    let list = host.new_list().ok()?;
    let st = D3D12_RESOURCE_STATES(crate::host::legal_state(texture, raw_state) as i32);
    let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
    // SAFETY: open list, live texture.
    let read = unsafe {
        if st != copy {
            list.list.ResourceBarrier(&[crate::host::transition(texture, st, copy)]);
        }
        let r = record_d3d12_slices_copy(&host.device, &list.list, texture, &d, slices, mips, false);
        if st != copy {
            list.list.ResourceBarrier(&[crate::host::transition(texture, copy, st)]);
        }
        r
    };
    list.close();
    host.execute(&[&list]);
    let (rb, footprints) = read?;
    Some(save_d3d12_readback_slices(
        out_dir,
        name,
        d.Width as u32,
        d.Height,
        pix_fmt,
        &rb,
        &footprints,
        is_present,
    ))
}

#[allow(clippy::too_many_arguments)]
fn save_d3d12_readback_slices(
    out_dir: &Path,
    name: &str,
    w: u32,
    h: u32,
    pix_fmt: PixFmt,
    rb: &ID3D12Resource,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    is_present: bool,
) -> String {
    if footprints.is_empty() {
        return "empty".to_owned();
    }
    let mut ptr = std::ptr::null_mut();
    // SAFETY: GPU completed copy into `rb`.
    unsafe {
        if rb.Map(0, None, Some(&mut ptr)).is_err() {
            return "map_failed".to_owned();
        }
    }
    let is_3d = footprints.len() == 1 && footprints[0].Footprint.Depth > 1;
    let slices = if is_3d {
        footprints[0].Footprint.Depth.min(MAX_SLICES)
    } else {
        footprints.len() as u32
    };
    let mut slice_rgbs: Vec<Vec<u8>> = Vec::with_capacity(slices as usize);
    let mut slice_stats: Vec<SliceStats> = Vec::with_capacity(slices as usize);
    let mut r32_counts: Vec<u32> = if pix_fmt == PixFmt::R32Uint && slices > 1 {
        vec![0u32; (w as usize) * (h as usize)]
    } else {
        Vec::new()
    };
    let mut bit_tile_counts = [0u32; 512];
    let mut extra_rgb9e5: Option<String> = None;
    if is_3d {
        let fp = &footprints[0];
        let pitch = fp.Footprint.RowPitch as usize;
        let slice_len = pitch * (h as usize);
        for z in 0..slices as usize {
            // SAFETY: 3D footprint spans `Depth * RowPitch * Height` bytes from `fp.Offset`.
            let rows = unsafe {
                std::slice::from_raw_parts(ptr.cast::<u8>().add(fp.Offset as usize + z * slice_len), slice_len)
            };
            let (rgb, st) =
                decode_slice(pix_fmt, w as usize, h as usize, pitch, rows, z, &mut r32_counts, &mut bit_tile_counts);
            slice_rgbs.push(rgb);
            slice_stats.push(st);
        }
    } else {
        for (si, fp) in footprints.iter().enumerate() {
            let pitch = fp.Footprint.RowPitch as usize;
            let len = pitch * (h as usize);
            // SAFETY: `fp.Offset + len` fits within the readback buffer allocated from `GetCopyableFootprints`.
            let rows = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>().add(fp.Offset as usize), len) };
            let (rgb, st) = decode_slice(pix_fmt, w as usize, h as usize, pitch, rows, si, &mut r32_counts, &mut bit_tile_counts);
            slice_rgbs.push(rgb);
            slice_stats.push(st);
            if pix_fmt == PixFmt::R32Uint && slices == 1 && si == 0 {
                extra_rgb9e5 = maybe_save_r32u_rgb9e5(out_dir, name, w, h, pitch, rows);
            }
        }
    }
    // SAFETY: matched with `Map` above.
    unsafe { rb.Unmap(0, None) };
    let mut out = write_decoded_outputs(out_dir, name, w, h, slices, pix_fmt, &slice_rgbs, &slice_stats, &r32_counts, &bit_tile_counts, is_present);
    if let Some(extra) = extra_rgb9e5 {
        out.push_str(&extra);
    }
    out
}

// ---------------------------------------------------------------------------
// Pixel Decoding, Stitching, PNG Encoding & Buffer Analysis
// ---------------------------------------------------------------------------

struct SliceStats {
    min: f64,
    max: f64,
    mean: f64,
    nonzero_pct: f64,
    full_pct: f64,
    union_bits: u32,
    hash_hex: String,
}

#[allow(clippy::too_many_arguments)]
fn save_texture_slices(
    out_dir: &Path,
    name: &str,
    w: u32,
    h: u32,
    slices: u32,
    pix_fmt: PixFmt,
    pitch: usize,
    slice_bytes: usize,
    all_bytes: &[u8],
    is_present: bool,
) -> String {
    let mut slice_rgbs: Vec<Vec<u8>> = Vec::with_capacity(slices as usize);
    let mut slice_stats: Vec<SliceStats> = Vec::with_capacity(slices as usize);
    let mut r32_counts: Vec<u32> = if pix_fmt == PixFmt::R32Uint && slices > 1 {
        vec![0u32; (w as usize) * (h as usize)]
    } else {
        Vec::new()
    };
    let mut bit_tile_counts = [0u32; 512];
    let mut extra_rgb9e5: Option<String> = None;
    for sl in 0..slices as usize {
        let start = sl * slice_bytes;
        let end = (start + slice_bytes).min(all_bytes.len());
        if start >= end {
            break;
        }
        let slice_rows = &all_bytes[start..end];
        let (rgb, st) = decode_slice(
            pix_fmt,
            w as usize,
            h as usize,
            pitch,
            slice_rows,
            sl,
            &mut r32_counts,
            &mut bit_tile_counts,
        );
        slice_rgbs.push(rgb);
        slice_stats.push(st);
        if pix_fmt == PixFmt::R32Uint && slices == 1 && sl == 0 {
            extra_rgb9e5 = maybe_save_r32u_rgb9e5(out_dir, name, w, h, pitch, slice_rows);
        }
    }
    let mut out = write_decoded_outputs(out_dir, name, w, h, slices, pix_fmt, &slice_rgbs, &slice_stats, &r32_counts, &bit_tile_counts, is_present);
    if let Some(extra) = extra_rgb9e5 {
        out.push_str(&extra);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn write_decoded_outputs(
    out_dir: &Path,
    name: &str,
    w: u32,
    h: u32,
    slices: u32,
    pix_fmt: PixFmt,
    slice_rgbs: &[Vec<u8>],
    slice_stats: &[SliceStats],
    r32_counts: &[u32],
    bit_tile_counts: &[u32; 512],
    is_present: bool,
) -> String {
    if slice_rgbs.is_empty() {
        return "empty".to_owned();
    }
    if slices == 1 {
        let downsample = is_present && w > 1920;
        if downsample {
            let (dw, dh) = ((w / 2).max(1), (h / 2).max(1));
            let mut small = Vec::with_capacity((dw as usize) * (dh as usize) * 3);
            for y in 0..dh as usize {
                let sy = (y * 2).min(h as usize - 1);
                for x in 0..dw as usize {
                    let sx = (x * 2).min(w as usize - 1);
                    let off = (sy * w as usize + sx) * 3;
                    small.extend_from_slice(&slice_rgbs[0][off..off + 3]);
                }
            }
            write_png_rgb(&out_dir.join(format!("{name}.png")), dw, dh, &small);
        } else {
            write_png_rgb(&out_dir.join(format!("{name}.png")), w, h, &slice_rgbs[0]);
        }
    } else {
        let cols = if slices <= 3 {
            slices
        } else if slices <= 6 {
            3
        } else {
            4
        };
        let rows = slices.div_ceil(cols);
        let pad = 2u32;
        let gw = cols * w + (cols - 1) * pad;
        let gh = rows * h + (rows - 1) * pad;
        let mut grid = vec![32u8; (gw as usize) * (gh as usize) * 3];
        for (si, rgb) in slice_rgbs.iter().enumerate() {
            let cx = (si as u32) % cols;
            let cy = (si as u32) / cols;
            let ox = (cx * (w + pad)) as usize;
            let oy = (cy * (h + pad)) as usize;
            for y in 0..h as usize {
                let dst = ((oy + y) * gw as usize + ox) * 3;
                let src = y * w as usize * 3;
                grid[dst..dst + w as usize * 3].copy_from_slice(&rgb[src..src + w as usize * 3]);
            }
        }
        write_png_rgb(&out_dir.join(format!("{name}.png")), gw, gh, &grid);
        if !r32_counts.is_empty() {
            let mut comb = Vec::with_capacity(r32_counts.len() * 3);
            for &c in r32_counts {
                let v = if c == 0 { 0u8 } else { (c * 24).clamp(40, 255) as u8 };
                comb.extend_from_slice(&[v, v, v]);
            }
            write_png_rgb(&out_dir.join(format!("{name}-combined.png")), w, h, &comb);
        }
    }
    let mut out = format!("{}x{}x{} fmt={}", w, h, slices, pix_fmt.name());
    for (si, st) in slice_stats.iter().enumerate() {
        let _ = write!(
            out,
            " | s{si}:min={:.4},max={:.4},mean={:.4},nz={:.1}%,full={:.1}%,h={}",
            st.min, st.max, st.mean, st.nonzero_pct, st.full_pct, st.hash_hex
        );
        if pix_fmt == PixFmt::R32Uint && st.union_bits != 0 {
            let _ = write!(out, ",u={:#x}", st.union_bits);
        }
    }
    if pix_fmt == PixFmt::R32Uint && slices > 1 {
        let mut active: Vec<String> = Vec::new();
        for (bit, &cnt) in bit_tile_counts.iter().enumerate() {
            if cnt > 0 {
                active.push(format!("{bit}:{cnt}"));
            }
        }
        let _ = write!(out, " | active_bits({})=[{}]", active.len(), active.join(","));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn decode_slice(
    pix_fmt: PixFmt,
    w: usize,
    h: usize,
    pitch: usize,
    rows: &[u8],
    slice_idx: usize,
    r32_counts: &mut [u32],
    bit_tile_counts: &mut [u32; 512],
) -> (Vec<u8>, SliceStats) {
    let mut hasher = blake3::Hasher::new();
    let texels = w * h;
    let mut rgb = Vec::with_capacity(texels * 3);
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut sum_v = 0.0f64;
    let mut nz = 0usize;
    let mut full = 0usize;
    let mut union_bits = 0u32;

    let mut note = |v: f64, is_nz: bool, is_full: bool| {
        if v.is_finite() {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
            sum_v += v;
        }
        if is_nz {
            nz += 1;
        }
        if is_full {
            full += 1;
        }
    };

    match pix_fmt {
        PixFmt::R8Uint | PixFmt::R8Unorm => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w];
                hasher.update(row);
                for &v in row {
                    note(f64::from(v), v != 0, v == 255);
                    rgb.extend_from_slice(&[v, v, v]);
                }
            }
        }
        PixFmt::R32Uint => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let word = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap_or([0; 4]));
                    union_bits |= word;
                    let pc = word.count_ones();
                    note(f64::from(pc), word != 0, word == u32::MAX);
                    if !r32_counts.is_empty() {
                        r32_counts[y * w + x] += pc;
                    }
                    if word != 0 && slice_idx < 16 {
                        let mut m = word;
                        while m != 0 {
                            let b = m.trailing_zeros() as usize;
                            let idx = slice_idx * 32 + b;
                            if idx < bit_tile_counts.len() {
                                bit_tile_counts[idx] += 1;
                            }
                            m &= m - 1;
                        }
                    }
                    let v = if word == 0 { 0u8 } else { (pc * 32).clamp(40, 255) as u8 };
                    rgb.extend_from_slice(&[v, v, v]);
                }
            }
        }
        PixFmt::D16Unorm | PixFmt::R16Unorm | PixFmt::R16Uint => {
            let mut vals = Vec::with_capacity(texels);
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 2];
                hasher.update(row);
                for x in 0..w {
                    let v = u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]);
                    note(f64::from(v), v != 0, v == u16::MAX);
                    vals.push(v);
                }
            }
            let lo = if min_v.is_finite() { min_v } else { 0.0 };
            let hi = if max_v.is_finite() { max_v } else { 65535.0 };
            let span = (hi - lo).max(1.0);
            for v in vals {
                let g = (((f64::from(v) - lo) / span).clamp(0.0, 1.0) * 255.0) as u8;
                rgb.extend_from_slice(&[g, g, g]);
            }
        }
        PixFmt::D32Float | PixFmt::R32Float => {
            let mut vals = Vec::with_capacity(texels);
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let v = f32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap_or([0; 4]));
                    note(f64::from(v), v != 0.0, v >= 1.0);
                    vals.push(v);
                }
            }
            let lo = if min_v.is_finite() { min_v } else { 0.0 };
            let hi = if max_v.is_finite() { max_v } else { 1.0 };
            let span = (hi - lo).max(1e-20);
            for v in vals {
                let g = if v.is_finite() {
                    (((f64::from(v) - lo) / span).clamp(0.0, 1.0) * 255.0) as u8
                } else {
                    0
                };
                rgb.extend_from_slice(&[g, g, g]);
            }
        }
        PixFmt::R16Float => {
            let mut vals = Vec::with_capacity(texels);
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 2];
                hasher.update(row);
                for x in 0..w {
                    let v = f16_to_f32(u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]));
                    note(f64::from(v), v != 0.0, v >= 1.0);
                    vals.push(v);
                }
            }
            for v in vals {
                let g = tonemap_u8(v);
                rgb.extend_from_slice(&[g, g, g]);
            }
        }
        PixFmt::Rgba8 | PixFmt::Bgra8 => {
            let bgra = pix_fmt == PixFmt::Bgra8;
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let p = &row[x * 4..x * 4 + 4];
                    let (r, g, b) = if bgra { (p[2], p[1], p[0]) } else { (p[0], p[1], p[2]) };
                    let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
                    note(lum, (r | g | b) != 0, r == 255 && g == 255 && b == 255);
                    rgb.extend_from_slice(&[r, g, b]);
                }
            }
        }
        PixFmt::Rgba16Float => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 8];
                hasher.update(row);
                for x in 0..w {
                    let p = &row[x * 8..x * 8 + 8];
                    let r = f16_to_f32(u16::from_le_bytes([p[0], p[1]]));
                    let g = f16_to_f32(u16::from_le_bytes([p[2], p[3]]));
                    let b = f16_to_f32(u16::from_le_bytes([p[4], p[5]]));
                    let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
                    note(lum, r != 0.0 || g != 0.0 || b != 0.0, lum >= 1.0);
                    rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), tonemap_u8(b)]);
                }
            }
        }
        PixFmt::Rgba32Float => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 16];
                hasher.update(row);
                for x in 0..w {
                    let p = &row[x * 16..x * 16 + 16];
                    let r = f32::from_le_bytes(p[0..4].try_into().unwrap_or([0; 4]));
                    let g = f32::from_le_bytes(p[4..8].try_into().unwrap_or([0; 4]));
                    let b = f32::from_le_bytes(p[8..12].try_into().unwrap_or([0; 4]));
                    let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
                    note(lum, r != 0.0 || g != 0.0 || b != 0.0, lum >= 1.0);
                    rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), tonemap_u8(b)]);
                }
            }
        }
        PixFmt::Rg11b10Float => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let v = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap_or([0; 4]));
                    let r = small_float(v & 0x7ff, 6);
                    let g = small_float((v >> 11) & 0x7ff, 6);
                    let b = small_float(v >> 22, 5);
                    let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
                    note(lum, r != 0.0 || g != 0.0 || b != 0.0, lum >= 1.0);
                    rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), tonemap_u8(b)]);
                }
            }
        }
        PixFmt::Rgb10a2Unorm => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let v = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap_or([0; 4]));
                    let r = ((v & 0x3ff) * 255 / 1023) as u8;
                    let g = (((v >> 10) & 0x3ff) * 255 / 1023) as u8;
                    let b = (((v >> 20) & 0x3ff) * 255 / 1023) as u8;
                    let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
                    note(lum, (r | g | b) != 0, r == 255 && g == 255 && b == 255);
                    rgb.extend_from_slice(&[r, g, b]);
                }
            }
        }
        PixFmt::Rgb9e5 => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let v = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap_or([0; 4]));
                    let [r, g, b] = unpack_rgb9e5(v);
                    let lum = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
                    note(lum, r != 0.0 || g != 0.0 || b != 0.0, lum >= 1.0);
                    rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), tonemap_u8(b)]);
                }
            }
        }
        PixFmt::Rg16Float => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 4];
                hasher.update(row);
                for x in 0..w {
                    let p = &row[x * 4..x * 4 + 4];
                    let r = f16_to_f32(u16::from_le_bytes([p[0], p[1]]));
                    let g = f16_to_f32(u16::from_le_bytes([p[2], p[3]]));
                    note(f64::from(r), r != 0.0 || g != 0.0, false);
                    rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), 0]);
                }
            }
        }
        PixFmt::Rg32Float => {
            for y in 0..h {
                let row = &rows[y * pitch..y * pitch + w * 8];
                hasher.update(row);
                for x in 0..w {
                    let p = &row[x * 8..x * 8 + 8];
                    let r = f32::from_le_bytes(p[0..4].try_into().unwrap_or([0; 4]));
                    let g = f32::from_le_bytes(p[4..8].try_into().unwrap_or([0; 4]));
                    note(f64::from(r), r != 0.0 || g != 0.0, false);
                    rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), 0]);
                }
            }
        }
    }

    let hash = hasher.finalize();
    let hash_hex = format!("{:016x}", u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap_or([0; 8])));
    let denom = texels.max(1) as f64;
    let stats = SliceStats {
        min: if min_v.is_finite() { min_v } else { 0.0 },
        max: if max_v.is_finite() { max_v } else { 0.0 },
        mean: sum_v / denom,
        nonzero_pct: nz as f64 * 100.0 / denom,
        full_pct: full as f64 * 100.0 / denom,
        union_bits,
        hash_hex,
    };
    (rgb, stats)
}

fn analyze_and_save_buffer(
    out_dir: &Path,
    ord: usize,
    pipe_hash: u64,
    slot: u32,
    va: u64,
    bytes: &[u8],
) -> String {
    let hash = blake3::hash(bytes);
    let hash_hex = format!("{:016x}", u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap_or([0; 8])));
    if bytes.len() <= MAX_BIN_WRITE {
        let bin_name = format!("buf-{ord:02}-{pipe_hash:016x}-s{slot}-{}B.bin", bytes.len());
        let _ = std::fs::write(out_dir.join(bin_name), bytes);
    }
    let dwords: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let nz = dwords.iter().filter(|&&w| w != 0).count();
    let first12: Vec<String> = dwords.iter().take(12).map(|w| format!("{w:#x}")).collect();
    let mut out = format!(
        "buf #{ord:02} {:016x} slot={slot} va={va:#x} len={}B nz={nz}/{} h={hash_hex} head=[{}]",
        pipe_hash,
        bytes.len(),
        dwords.len(),
        first12.join(",")
    );
    if bytes.len() == 3072 {
        let mut pairs = Vec::new();
        for (i, c) in dwords.chunks_exact(2).enumerate() {
            if (c[0] != 0 || c[1] != 0) && !(c[0] == u32::MAX && c[1] == 0) {
                pairs.push(format!("{i}:({:#x},{:#x})", c[0], c[1]));
            }
        }
        let _ = write!(out, " | pairs({})=[{}]", pairs.len(), pairs.join(","));
    } else if bytes.len() == 106_080 {
        let mut active_tiles = 0usize;
        let mut bit_counts = [0u32; 416];
        for tile in dwords.chunks_exact(13) {
            let mut any = false;
            for (wi, &word) in tile.iter().enumerate() {
                if word != 0 {
                    any = true;
                    let mut m = word;
                    while m != 0 {
                        let b = m.trailing_zeros() as usize;
                        bit_counts[wi * 32 + b] += 1;
                        m &= m - 1;
                    }
                }
            }
            if any {
                active_tiles += 1;
            }
        }
        let bits: Vec<String> = bit_counts
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0)
            .map(|(b, &c)| format!("{b}:{c}"))
            .collect();
        let _ = write!(out, " | grid2d active_tiles={active_tiles}/2040 bits({})=[{}]", bits.len(), bits.join(","));
    } else if bytes.len() == 3_394_560 {
        let mut bit_counts = [0u32; 416];
        for cell in dwords.chunks_exact(13) {
            for (wi, &word) in cell.iter().enumerate() {
                if word != 0 {
                    let mut m = word;
                    while m != 0 {
                        let b = m.trailing_zeros() as usize;
                        bit_counts[wi * 32 + b] += 1;
                        m &= m - 1;
                    }
                }
            }
        }
        let bits: Vec<String> = bit_counts
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0)
            .map(|(b, &c)| format!("{b}:{c}"))
            .collect();
        let _ = write!(out, " | grid3d bits({})=[{}]", bits.len(), bits.join(","));
    }
    out
}

fn unpack_rgb9e5(v: u32) -> [f32; 3] {
    let exp = (v >> 27) as i32 - 24;
    let s = 2f32.powi(exp);
    [
        (v & 511) as f32 * s,
        ((v >> 9) & 511) as f32 * s,
        ((v >> 18) & 511) as f32 * s,
    ]
}

fn maybe_save_r32u_rgb9e5(out_dir: &Path, name: &str, w: u32, h: u32, pitch: usize, rows: &[u8]) -> Option<String> {
    if w < 640 || h < 360 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    let mut rgb = Vec::with_capacity(wu * hu * 3);
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut sum_v = 0.0f64;
    for y in 0..hu {
        let row = &rows[y * pitch..y * pitch + wu * 4];
        for x in 0..wu {
            let v = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap_or([0; 4]));
            let [r, g, b] = unpack_rgb9e5(v);
            let lum = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
            if lum.is_finite() {
                min_v = min_v.min(lum);
                max_v = max_v.max(lum);
                sum_v += lum;
            }
            rgb.extend_from_slice(&[tonemap_u8(r), tonemap_u8(g), tonemap_u8(b)]);
        }
    }
    write_png_rgb(&out_dir.join(format!("{name}-rgb9e5.png")), w, h, &rgb);
    let min_out = if min_v.is_finite() { min_v } else { 0.0 };
    let max_out = if max_v.is_finite() { max_v } else { 0.0 };
    let mean_out = sum_v / (wu * hu).max(1) as f64;
    Some(format!(" | rgb9e5:min={min_out:.4},max={max_out:.4},mean={mean_out:.4}"))
}

fn tonemap_u8(v: f32) -> u8 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    let mapped = (v / (1.0 + v)).powf(1.0 / 2.2);
    (mapped.clamp(0.0, 1.0) * 255.0) as u8
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = (h >> 15) as u32;
    let exp = ((h >> 10) & 0x1f) as i32;
    let man = (h & 0x3ff) as f32;
    let v = match exp {
        0 => man * 2f32.powi(-24),
        31 if man != 0.0 => f32::NAN,
        31 => f32::INFINITY,
        e => (1.0 + man / 1024.0) * 2f32.powi(e - 15),
    };
    if sign == 1 { -v } else { v }
}

fn small_float(bits: u32, man: u32) -> f32 {
    let exp = (bits >> man) & 0x1f;
    let m = (bits & ((1 << man) - 1)) as f32;
    match exp {
        0 => m / (1 << man) as f32 * 2f32.powi(-14),
        31 if m != 0.0 => f32::NAN,
        31 => f32::INFINITY,
        e => (1.0 + m / (1 << man) as f32) * 2f32.powi(e as i32 - 15),
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn write_png_rgb(path: &Path, w: u32, h: u32, rgb: &[u8]) {
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        let row = &rgb[y * w as usize * 3..(y + 1) * w as usize * 3];
        raw.extend_from_slice(row);
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 1));
    png_chunk(&mut png, b"IEND", &[]);
    if let Err(e) = std::fs::write(path, png) {
        tracing::warn!(error = %e, path = %path.display(), "MACBOX_SNAP: failed to write PNG");
    }
}

fn png_chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let crc = crc32(&png[start..]);
    png.extend(crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Extracts a `<ident>_Wrapped` debug marker embedded in a DXBC shader container.
fn extract_wrapped_shader_name(container: &[u8]) -> Option<String> {
    let suffix = b"_Wrapped";
    let pos = container.windows(suffix.len()).position(|w| w == suffix)?;
    let mut start = pos;
    while start > 0 && pos - start < 128 {
        let b = container[start - 1];
        if b.is_ascii_alphanumeric() || b == b'_' {
            start -= 1;
        } else {
            break;
        }
    }
    if start == pos {
        return None;
    }
    std::str::from_utf8(&container[start..pos]).ok().map(str::to_owned)
}

pub(crate) fn extract_shader_name(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    // 1. `<module>:<entry>` printable ASCII string where `<entry>` starts with
    //    a stage prefix or ends with `_Wrapped`.
    for (i, &b) in bytes.iter().enumerate() {
        if b != b':' || i == 0 || i + 4 >= bytes.len() {
            continue;
        }
        let mut s = i;
        while s > 0 && i - s < 64 && is_ident(bytes[s - 1]) {
            s -= 1;
        }
        let mut e = i + 1;
        while e < bytes.len() && e - (i + 1) < 128 && is_ident(bytes[e]) {
            e += 1;
        }
        if s < i && e > i + 4 {
            let entry = &bytes[i + 1..e];
            if has_stage_prefix(entry) || entry.ends_with(b"_Wrapped") {
                if let Ok(full) = std::str::from_utf8(&bytes[s..e]) {
                    return Some(full.trim_end_matches("_Wrapped").to_owned());
                }
            }
        }
    }
    // 2. Existing `*_Wrapped` identifier extractor.
    if let Some(name) = extract_wrapped_shader_name(bytes) {
        return Some(name);
    }
    // 3. DXBC `ILDN` (PDB / debug filename) chunk if present.
    if let Ok(c) = gdk_shader::dxbc::Container::parse(bytes) {
        if let Some(part) = c.part(gdk_shader::dxbc::FourCC(*b"ILDN")) {
            if part.data.len() >= 4 {
                let len = u16::from_le_bytes([part.data[2], part.data[3]]) as usize;
                let end = (4 + len).min(part.data.len());
                if let Ok(raw) = std::str::from_utf8(&part.data[4..end]) {
                    let clean = raw
                        .trim_end_matches('\0')
                        .rsplit(|c| c == '\\' || c == '/')
                        .next()
                        .unwrap_or("")
                        .trim_end_matches(".pdb");
                    if !clean.is_empty() {
                        return Some(clean.to_owned());
                    }
                }
            }
        }
    }
    // 4. First ASCII identifier starting with a stage prefix (`CS_`/`PS_`/etc.), len >= 6.
    let mut i = 0;
    while i + 6 <= bytes.len() {
        if has_stage_prefix(&bytes[i..]) && (i == 0 || !is_ident(bytes[i - 1])) {
            let mut e = i + 3;
            while e < bytes.len() && e - i < 128 && is_ident(bytes[e]) {
                e += 1;
            }
            if e - i >= 6 {
                if let Ok(name) = std::str::from_utf8(&bytes[i..e]) {
                    return Some(name.trim_end_matches("_Wrapped").to_owned());
                }
            }
            i = e;
        } else {
            i += 1;
        }
    }
    None
}

#[inline]
fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn has_stage_prefix(s: &[u8]) -> bool {
    if s.len() < 3 || s[2] != b'_' {
        return false;
    }
    matches!(
        [s[0].to_ascii_uppercase(), s[1].to_ascii_uppercase()],
        [b'C', b'S'] | [b'P', b'S'] | [b'V', b'S'] | [b'M', b'S'] | [b'A', b'S'] | [b'G', b'S']
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_shader_name_handles_wrapped_and_stage_prefix() {
        let wrapped = b"\0\0PSV0...CS_LightingPass_01_Wrapped\0rest";
        assert_eq!(extract_shader_name(wrapped).as_deref(), Some("CS_LightingPass_01"));
        let prefixed = b"\0\0PS_TonemapMain\0more";
        assert_eq!(extract_shader_name(prefixed).as_deref(), Some("PS_TonemapMain"));
        assert_eq!(extract_shader_name(b"no markers here"), None);
    }

    #[test]
    fn write_png_rgb_emits_valid_png_signature_and_ihdr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.png");
        let rgb = vec![
            255, 0, 0, 0, 255, 0,
            0, 0, 255, 255, 255, 255,
        ];
        write_png_rgb(&path, 2, 2, &rgb);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&bytes[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 2);
    }
}
