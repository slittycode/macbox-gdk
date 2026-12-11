//! Native Metal upscaling for applications using the MIT FidelityFX upscaler
//! C ABI: drives Apple MetalFX temporal (`MTLFXTemporalScaler`, default) or
//! spatial (`MTLFXSpatialScaler`) scaling, with a bilinear fallback.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpscaleMode {
    Temporal = 0,
    Spatial = 1,
    Bilinear = 2,
}

fn mode_for(value: Option<&str>) -> UpscaleMode {
    match value.map(str::trim) {
        Some("spatial") => UpscaleMode::Spatial,
        Some("bilinear") => UpscaleMode::Bilinear,
        _ => UpscaleMode::Temporal,
    }
}

impl UpscaleMode {
    fn name(self) -> &'static str {
        match self {
            UpscaleMode::Temporal => "MetalFX temporal",
            UpscaleMode::Spatial => "MetalFX spatial",
            UpscaleMode::Bilinear => "bilinear",
        }
    }
}

/// The scaling `MACBOX_FIDELITYFX_METALFX` selects, for the log.
pub(super) fn mode_name() -> &'static str {
    mode().name()
}

fn mode() -> UpscaleMode {
    static MODE: OnceLock<UpscaleMode> = OnceLock::new();
    *MODE.get_or_init(|| mode_for(std::env::var("MACBOX_FIDELITYFX_METALFX").ok().as_deref()))
}

fn selected_for(gpu: Option<&str>, spatial: Option<&str>) -> bool {
    gpu == Some("metal") && spatial.map(str::trim) != Some("0")
}

pub(super) fn selected() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        selected_for(
            std::env::var("MACBOX_GPU").ok().as_deref(),
            std::env::var("MACBOX_FIDELITYFX_SPATIAL").ok().as_deref(),
        )
    })
}

struct Spatial {
    flags: u32,
    max_render: [u32; 2],
    max_output: [u32; 2],
}

#[repr(C)]
struct Ratio { header: Header, quality: u32, out: *mut f32 }
#[repr(C)]
struct Resolution { header: Header, width: u32, height: u32, quality: u32, w: *mut u32, h: *mut u32 }
#[repr(C)]
struct Phase { header: Header, render: u32, display: u32, out: *mut i32 }
#[repr(C)]
struct Jitter { header: Header, index: i32, phases: i32, x: *mut f32, y: *mut f32 }

const NAME: &CStr = c"MacBox MetalFX";
const PROVIDER: u64 = u64::from_le_bytes(*b"MBoxScal");

/// `MACBOX_FIDELITYFX_NATIVE=1`: every quality mode renders at the output
/// resolution (ratio 1.0), so the upscaler only antialiases.
fn native() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("MACBOX_FIDELITYFX_NATIVE").is_ok_and(|v| v.trim() == "1"))
}

/// Optional internal render-scale multiplier (`MACBOX_RENDER_SCALE=<0.35..=1.0>`,
/// default `1.0`). Scales the render resolution reported through the FidelityFX
/// query ABI (e.g. `0.75` renders at 75% of the queried width/height and lets
/// MetalFX Temporal reconstruct the full output resolution), clamped so the
/// final upscale ratio never exceeds MetalFX Temporal's `3.0x` limit.
fn render_scale() -> f32 {
    static SCALE: OnceLock<f32> = OnceLock::new();
    *SCALE.get_or_init(|| {
        let s = std::env::var("MACBOX_RENDER_SCALE")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.clamp(0.35, 1.0))
            .unwrap_or(1.0);
        if (s - 1.0).abs() > 1e-4 {
            tracing::info!(scale = s, "MACBOX_RENDER_SCALE: scaling FidelityFX internal render resolution for MetalFX");
        }
        s
    })
}

fn ratio(quality: u32) -> Option<f32> {
    ratio_for(quality, native(), render_scale())
}

fn ratio_for(quality: u32, native: bool, scale: f32) -> Option<f32> {
    let r = [1.0, 1.5, 1.7, 2.0, 3.0].get(quality as usize).copied()?;
    if native {
        return Some(1.0);
    }
    let s = scale.clamp(0.35, 1.0);
    Some((r / s).clamp(1.0, 3.0))
}

fn halton(mut index: i32, base: i32) -> f32 {
    let mut f = 1.0f32;
    let mut r = 0.0f32;
    let inv = 1.0f32 / base as f32;
    while index > 0 {
        f *= inv;
        r += f * (index % base) as f32;
        index /= base;
    }
    r
}

fn jitter_phases(render: u32, display: u32, m: UpscaleMode) -> i32 {
    if m != UpscaleMode::Temporal {
        return 1;
    }
    let scale = display as f32 / render.max(1) as f32;
    (8.0 * scale * scale).ceil().max(1.0) as i32
}

fn jitter_offset(index: i32, phases: i32, m: UpscaleMode) -> (f32, f32) {
    if m != UpscaleMode::Temporal {
        return (0.0, 0.0);
    }
    let count = phases.max(1);
    let sample = index.rem_euclid(count) + 1;
    (halton(sample, 2) - 0.5, halton(sample, 3) - 0.5)
}

extern "C" fn ffxCreateContext(context: *mut *mut c_void, desc: *mut Header, memory: *const c_void) -> u32 {
    if context.is_null() || desc.is_null() || !memory.is_null() { return PARAMETER; }
    // SAFETY: The caller supplies a writable context slot and a typed descriptor.
    unsafe {
        if (*desc).kind != CREATE_UPSCALE { return NO_PROVIDER; }
        let config = &*desc.cast::<CreateUpscale>();
        if config.max_render.contains(&0) || config.max_output.contains(&0) { return PARAMETER; }
        once!(
            info,
            mode = ?mode(),
            flags = format_args!("{:#x}", config.flags),
            max_render = ?config.max_render,
            max_output = ?config.max_output,
            "MetalFX upscaler context created"
        );
        *context = Box::into_raw(Box::new(Spatial {
            flags: config.flags,
            max_render: config.max_render,
            max_output: config.max_output,
        }))
        .cast();
    }
    OK
}

extern "C" fn ffxDestroyContext(context: *mut *mut c_void, memory: *const c_void) -> u32 {
    if context.is_null() || !memory.is_null() { return PARAMETER; }
    // SAFETY: The caller owns this context, created by ffxCreateContext.
    unsafe {
        let ptr = context.replace(null_mut());
        if ptr.is_null() { return PARAMETER; }
        drop(Box::from_raw(ptr.cast::<Spatial>()));
    }
    OK
}

extern "C" fn ffxConfigure(_: *mut *mut c_void, _: *mut Header) -> u32 { UNKNOWN_TYPE }

extern "C" fn ffxQuery(_: *mut *mut c_void, desc: *mut Header) -> u32 {
    if desc.is_null() { return PARAMETER; }
    // SAFETY: Each descriptor type defines its layout and writable output slots.
    unsafe {
        match (*desc).kind {
            GET_VERSIONS => {
                let q = &mut *desc.cast::<GetVersions>();
                if q.count.is_null() || q.create_kind != CREATE_UPSCALE { return NO_PROVIDER; }
                let capacity = *q.count;
                *q.count = 1;
                if capacity > 0 {
                    if !q.ids.is_null() { *q.ids = PROVIDER; }
                    if !q.names.is_null() { *q.names = NAME.as_ptr(); }
                }
            }
            GET_PROVIDER_VERSION => {
                let v = &mut *desc.cast::<ProviderVersion>();
                v.id = PROVIDER;
                v.name = NAME.as_ptr();
            }
            0x1_0002 => {
                let q = &*desc.cast::<Ratio>();
                let Some(r) = ratio(q.quality) else { return PARAMETER };
                if q.out.is_null() { return PARAMETER; }
                *q.out = r;
            }
            0x1_0003 => {
                let q = &*desc.cast::<Resolution>();
                let Some(r) = ratio(q.quality) else { return PARAMETER };
                if q.w.is_null() || q.h.is_null() || q.width == 0 || q.height == 0 { return PARAMETER; }
                *q.w = (((q.width as f32 / r).round() as u32) & !1).max(2);
                *q.h = (((q.height as f32 / r).round() as u32) & !1).max(2);
            }
            0x1_0004 => {
                let q = &*desc.cast::<Phase>();
                if q.out.is_null() || q.render == 0 || q.display == 0 { return PARAMETER; }
                *q.out = jitter_phases(q.render, q.display, mode());
            }
            0x1_0005 => {
                let q = &*desc.cast::<Jitter>();
                if q.x.is_null() || q.y.is_null() { return PARAMETER; }
                let (jx, jy) = jitter_offset(q.index, q.phases, mode());
                *q.x = jx;
                *q.y = jy;
            }
            _ => return UNKNOWN_TYPE,
        }
    }
    OK
}

fn normalize_camera(
    raw_near: f32,
    raw_far: f32,
    raw_fov_rad: f32,
    raw_frame_ms: f32,
    ctx_flags: u32,
) -> (f32, f32, f32, f32) {
    let inverted = (ctx_flags & 0x08) != 0;
    let infinite = (ctx_flags & 0x10) != 0;
    let (mut near, mut far) = if inverted { (raw_far, raw_near) } else { (raw_near, raw_far) };
    if near.is_finite() && far.is_finite() && near > 0.0 && far > 0.0 && near > far {
        std::mem::swap(&mut near, &mut far);
    }
    if !near.is_finite() || near <= 0.0 {
        near = 0.1;
    }
    if infinite || !far.is_finite() || far <= near || far > 1e6 {
        far = (near * 100_000.0).clamp(10_000.0, 1e6);
    }
    let fov_deg = if raw_fov_rad.is_finite() && raw_fov_rad > 0.0 {
        let deg = if raw_fov_rad <= std::f32::consts::PI {
            raw_fov_rad.to_degrees()
        } else {
            raw_fov_rad
        };
        deg.clamp(1.0, 179.0)
    } else {
        60.0
    };
    let dt_s = if raw_frame_ms.is_finite() && raw_frame_ms > 0.0 {
        (raw_frame_ms * 1e-3).clamp(0.001, 0.25)
    } else {
        0.0
    };
    (near, far, fov_deg, dt_s)
}

extern "C" fn ffxDispatch(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    if context.is_null() || desc.is_null() { return PARAMETER; }
    // SAFETY: The application passes an active context and a dispatch descriptor.
    unsafe {
        if (*desc).kind != DISPATCH_UPSCALE { return UNKNOWN_TYPE; }
        let Some(ctx) = (*context).cast::<Spatial>().as_ref() else { return PARAMETER };
        let d = &*desc.cast::<DispatchUpscale>();
        let input = [d.rest[4], d.rest[5]];
        let mut output = [d.rest[6], d.rest[7]];
        if output == [0; 2] { output = ctx.max_output; }
        if (0..2).any(|i| input[i] > ctx.max_render[i] || output[i] > ctx.max_output[i]) { return PARAMETER; }
        let m = mode();
        if m == UpscaleMode::Bilinear {
            if !gdk_gpu::external::spatial_upscale(d.list.cast(), d.resources[0].resource.cast(), d.resources[6].resource.cast(), input, output) {
                once!(warn, ?input, ?output, "Metal spatial upscaling rejected the resources");
                return PARAMETER;
            }
            once!(info, ?input, ?output, "Metal bilinear upscaling recorded");
            return OK;
        }
        let reset = (d.rest[12] & 0xff) != 0;
        let sharpen = (d.rest[8] & 0xff) != 0;
        let flags = u64::from(ctx.flags & 0xffff)
            | (u64::from(reset) << 16)
            | (u64::from(sharpen) << 17)
            | ((m as u64) << 18);
        let (near_plane, far_plane, fov_deg, delta_time) = normalize_camera(
            f32::from_bits(d.rest[13]),
            f32::from_bits(d.rest[14]),
            f32::from_bits(d.rest[15]),
            f32::from_bits(d.rest[10]),
            ctx.flags,
        );
        let udesc = gdk_gpu::external::TemporalUpscale {
            color: d.resources[0].resource.cast(),
            depth: d.resources[1].resource.cast(),
            motion: d.resources[2].resource.cast(),
            exposure: d.resources[3].resource.cast(),
            reactive: d.resources[4].resource.cast(),
            output: d.resources[6].resource.cast(),
            input_size: input,
            output_size: output,
            max_render: ctx.max_render,
            jitter: [f32::from_bits(d.rest[0]), f32::from_bits(d.rest[1])],
            mv_scale: [f32::from_bits(d.rest[2]), f32::from_bits(d.rest[3])],
            pre_exposure: f32::from_bits(d.rest[11]),
            sharpness: f32::from_bits(d.rest[9]),
            near_plane,
            far_plane,
            fov_deg,
            delta_time,
            flags,
        };
        if !gdk_gpu::external::temporal_upscale(d.list.cast(), &udesc) {
            once!(warn, ?input, ?output, "MetalFX upscaling rejected the resources");
            return PARAMETER;
        }
        once!(info, ?m, ?input, ?output, "MetalFX upscaling recorded");
    }
    OK
}

pub(super) fn module() -> HleModule {
    HleModule {
        name: "fidelityfx",
        dlls: &["amd_fidelityfx_loader_xbox.dll"],
        exports: vec![hle_export!(ffxConfigure), hle_export!(ffxCreateContext), hle_export!(ffxDestroyContext), hle_export!(ffxDispatch), hle_export!(ffxQuery)],
    }
}

#[cfg(test)]
mod tests {
    use super::{UpscaleMode, jitter_offset, jitter_phases, mode_for, normalize_camera, ratio_for, selected_for};

    #[test]
    fn native_renders_every_quality_at_output_size() {
        assert_eq!(ratio_for(3, false, 1.0), Some(2.0));
        assert_eq!(ratio_for(3, true, 1.0), Some(1.0));
        assert_eq!(ratio_for(4, true, 1.0), Some(1.0));
        assert_eq!(ratio_for(5, true, 1.0), None);
    }

    #[test]
    fn metal_spatial_upscaler_defaults_on_for_metal() {
        assert!(selected_for(Some("metal"), None));
        assert!(selected_for(Some("metal"), Some("")));
        assert!(selected_for(Some("metal"), Some("1")));
        assert!(!selected_for(Some("metal"), Some("0")));
        assert!(!selected_for(None, Some("1")));
    }

    #[test]
    fn metalfx_mode_and_halton_jitter_sequence() {
        assert_eq!(mode_for(None), UpscaleMode::Temporal);
        assert_eq!(mode_for(Some("temporal")), UpscaleMode::Temporal);
        assert_eq!(mode_for(Some("spatial")), UpscaleMode::Spatial);
        assert_eq!(mode_for(Some("bilinear")), UpscaleMode::Bilinear);
        assert_eq!(mode_for(None).name(), "MetalFX temporal");
        assert_eq!(mode_for(Some("spatial")).name(), "MetalFX spatial");
        assert_eq!(mode_for(Some("bilinear")).name(), "bilinear");
        assert_eq!(jitter_phases(1280, 1920, UpscaleMode::Temporal), 18);
        assert_eq!(jitter_phases(1280, 1920, UpscaleMode::Spatial), 1);
        assert_eq!(jitter_offset(0, 18, UpscaleMode::Spatial), (0.0, 0.0));
        for i in 0..18 {
            let (jx, jy) = jitter_offset(i, 18, UpscaleMode::Temporal);
            assert!((-0.5..=0.5).contains(&jx), "jx out of bounds: {jx}");
            assert!((-0.5..=0.5).contains(&jy), "jy out of bounds: {jy}");
        }
        // Index 0 -> sample 1: Halton(1,2)-0.5 = 0.0, Halton(1,3)-0.5 = -1/6.
        let (jx0, jy0) = jitter_offset(0, 18, UpscaleMode::Temporal);
        assert!((jx0 - 0.0).abs() < 1e-6);
        assert!((jy0 - (1.0 / 3.0 - 0.5)).abs() < 1e-6);
    }

    #[test]
    fn camera_frustum_normalizes_inverted_infinite_and_radians() {
        // Standard forward-Z, FOV in radians (60 deg), 33.3 ms frame delta.
        let (n, f, fov, dt) = normalize_camera(0.1, 1000.0, std::f32::consts::FRAC_PI_3, 33.3, 0);
        assert!((n - 0.1).abs() < 1e-6);
        assert!((f - 1000.0).abs() < 1e-4);
        assert!((fov - 60.0).abs() < 1e-3);
        assert!((dt - 0.0333).abs() < 1e-5);

        // Inverted-Z swaps near/far in FidelityFX (0x08).
        let (n, f, fov, dt) = normalize_camera(1000.0, 0.15, 1.0, 83.3, 0x29);
        assert!((n - 0.15).abs() < 1e-6);
        assert!((f - 1000.0).abs() < 1e-4);
        assert!((fov - 1.0_f32.to_degrees()).abs() < 1e-3);
        assert!((dt - 0.0833).abs() < 1e-5);

        // Infinite inverted-Z (0x08 | 0x10) with FLT_MAX or 0 far sentinel.
        let (n, f, _, _) = normalize_camera(f32::MAX, 0.15, 1.0, 16.6, 0x39);
        assert!((n - 0.15).abs() < 1e-6);
        assert!(f > n && f.is_finite() && f <= 1e6);
        let (n2, f2, _, _) = normalize_camera(0.0, 0.15, 1.0, 16.6, 0x39);
        assert!((n2 - 0.15).abs() < 1e-6);
        assert!(f2 > n2 && f2.is_finite() && f2 <= 1e6);

        // Invalid / zero / NaN inputs fall back safely.
        let (n, f, fov, dt) = normalize_camera(f32::NAN, 0.0, 0.0, 0.0, 0x29);
        assert_eq!((n, f, fov, dt), (0.1, 10_000.0, 60.0, 0.0));
    }

    #[test]
    fn render_scale_adjusts_ratio_within_metalfx_bounds() {
        assert_eq!(ratio_for(1, false, 1.0), Some(1.5));
        assert_eq!(ratio_for(1, false, 0.75), Some(2.0));
        assert_eq!(ratio_for(0, false, 0.75).map(|r| (r * 3.0).round()), Some(4.0));
        // Clamped to MetalFX Temporal's 3.0x maximum ratio.
        assert_eq!(ratio_for(4, false, 0.75), Some(3.0));
        assert_eq!(ratio_for(1, true, 0.75), Some(1.0));
    }
}
