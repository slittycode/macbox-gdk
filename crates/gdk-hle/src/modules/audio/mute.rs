//! `MACBOX_MUTE=1`: the title plays silence, for automated runs.
//!
//! Titles and their middleware play through the host's WASAPI (directly or
//! through the host's XAudio2), and every buffer they write is handed back
//! with `IAudioRenderClient::ReleaseBuffer`. With the switch on, that call
//! carries `AUDCLNT_BUFFERFLAGS_SILENT` for every render client in this
//! process, so the audio engine plays silence in place of the data.
//! Streams, clocks and buffer pacing stay exactly as without it.
//!
//! The session volume (`ISimpleAudioVolume::SetMute`) is not used: Wine's
//! Core Audio driver applies a session's volume to the output device's own
//! volume, so muting a session would silence the whole Mac and leave it so
//! after the run.
//!
//! The render client class's method table is shared by every instance, but
//! there is none to reach until a stream is initialized, and starting a
//! stream of our own would touch the device. So [`start`] activates an
//! audio client without a stream, wraps its class's `GetService`, and the
//! first render client the title asks for gets its class's `ReleaseBuffer`
//! wrapped. Both happen before the title runs; the modules holding the
//! tables are pinned so they cannot be unloaded and come back unwrapped.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Original methods by method table, for wrappers shared by every table
/// they are put in. Lock-free to read; written under the patch lock.
#[cfg_attr(not(windows), allow(dead_code))]
struct Originals {
    slots: [(AtomicUsize, AtomicUsize); 4],
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Originals {
    const fn new() -> Self {
        Self {
            slots: [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; 4],
        }
    }

    /// The original method of `table`, if it was wrapped.
    fn get(&self, table: usize) -> Option<usize> {
        self.slots
            .iter()
            .find(|(t, _)| t.load(Ordering::Acquire) == table)
            .map(|(_, original)| original.load(Ordering::Acquire))
    }

    /// Records `original` for `table`; false when the table is full.
    fn insert(&self, table: usize, original: usize) -> bool {
        for (t, o) in &self.slots {
            if t.load(Ordering::Acquire) == 0 {
                o.store(original, Ordering::Release);
                t.store(table, Ordering::Release);
                return true;
            }
        }
        false
    }
}

/// True when `MACBOX_MUTE` asks for silence (`1`, `true`, `on`, `yes`).
#[cfg_attr(not(windows), allow(dead_code))]
fn wanted(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    })
}

#[cfg(not(windows))]
pub fn start() {}

#[cfg(windows)]
pub use host::start;

#[cfg(windows)]
mod host {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, DEVICE_STATE_ACTIVE, IAudioClient, IAudioClient_Vtbl,
        IAudioRenderClient, IAudioRenderClient_Vtbl, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::core::{GUID, HRESULT, Interface};
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};

    use super::{Originals, wanted};

    const E_UNEXPECTED: HRESULT = HRESULT(0x8000_FFFF_u32 as i32);

    type GetService =
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    type ReleaseBuffer = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;

    static GET_SERVICE: Originals = Originals::new();
    static RELEASE_BUFFER: Originals = Originals::new();
    /// Held while a method table is patched.
    static PATCH: Mutex<()> = Mutex::new(());

    /// The method table of the COM object at `this`.
    ///
    /// # Safety
    /// `this` is a live COM interface pointer.
    unsafe fn table(this: *mut c_void) -> usize {
        // SAFETY: a COM object starts with its method table pointer.
        unsafe { *this.cast::<usize>() }
    }

    /// Puts `wrapper` in the method `slot` of `table`, keeping the original
    /// in `originals`; false if it could not. Once per table.
    ///
    /// # Safety
    /// `slot` is a method slot of the live method table `table`.
    unsafe fn patch(originals: &Originals, table: usize, slot: *mut usize, wrapper: usize) -> bool {
        let _held = crate::modules::lock(&PATCH);
        if originals.get(table).is_some() {
            return true;
        }
        // SAFETY: `slot` is a valid, aligned pointer-sized method entry.
        let original = unsafe { slot.read() };
        if original == wrapper {
            return false;
        }
        let mut module = std::ptr::null_mut();
        let mut old = 0;
        // SAFETY: keeps the module holding the table loaded for the rest of
        // the process, makes the slot writable (executable too, in case the
        // table shares a page with code), swaps the method in one aligned
        // store once the original is recorded, and restores the protection.
        unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                table as *const u16,
                &mut module,
            );
            if VirtualProtect(
                slot.cast(),
                size_of::<usize>(),
                PAGE_EXECUTE_READWRITE,
                &mut old,
            ) == 0
            {
                return false;
            }
            let recorded = originals.insert(table, original);
            if recorded {
                (*slot.cast::<AtomicUsize>()).store(wrapper, Ordering::Release);
            }
            VirtualProtect(slot.cast(), size_of::<usize>(), old, &mut old);
            recorded
        }
    }

    /// `IAudioRenderClient::ReleaseBuffer`, always with silence.
    unsafe extern "system" fn release_buffer(
        this: *mut c_void,
        frames: u32,
        flags: u32,
    ) -> HRESULT {
        // SAFETY: called through the wrapped table of a live render client.
        let Some(original) = RELEASE_BUFFER.get(unsafe { table(this) }) else {
            return E_UNEXPECTED;
        };
        // SAFETY: the method this wrapper replaced, with its own arguments.
        unsafe {
            let original: ReleaseBuffer = std::mem::transmute(original);
            original(this, frames, flags | AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        }
    }

    /// `IAudioClient::GetService`: a render client handed out has its
    /// class's `ReleaseBuffer` wrapped first.
    unsafe extern "system" fn get_service(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: called through the wrapped table of a live audio client.
        let Some(original) = GET_SERVICE.get(unsafe { table(this) }) else {
            return E_UNEXPECTED;
        };
        // SAFETY: the method this wrapper replaced, with its own arguments;
        // on success `out` holds a live interface of the kind `iid` names.
        unsafe {
            let original: GetService = std::mem::transmute(original);
            let hr = original(this, iid, out);
            if hr.is_ok()
                && !iid.is_null()
                && *iid == IAudioRenderClient::IID
                && !out.is_null()
                && !(*out).is_null()
            {
                let render = *out;
                let table = table(render);
                let slot = &raw mut (*(table as *mut IAudioRenderClient_Vtbl)).ReleaseBuffer;
                if RELEASE_BUFFER.get(table).is_none() {
                    let done = patch(
                        &RELEASE_BUFFER,
                        table,
                        slot.cast(),
                        release_buffer as *const () as usize,
                    );
                    tracing::debug!(done, "MACBOX_MUTE: render client output silenced");
                }
            }
            hr
        }
    }

    /// Wraps `GetService` of the audio client class of `device`.
    fn wrap(device: &IMMDevice) -> windows::core::Result<bool> {
        // SAFETY: activation only creates the object; no stream is started.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let raw = client.as_raw();
        // SAFETY: `client` is live; its table holds `GetService`.
        unsafe {
            let table = table(raw);
            let slot = &raw mut (*(table as *mut IAudioClient_Vtbl)).GetService;
            Ok(patch(
                &GET_SERVICE,
                table,
                slot.cast(),
                get_service as *const () as usize,
            ))
        }
    }

    fn install() -> windows::core::Result<bool> {
        // SAFETY: COM on this short-lived thread of ours; objects are
        // released before it ends.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let mut wrapped = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .and_then(|device| wrap(&device))
                .unwrap_or(false);
            // Every output, in case the title picks one that is not the
            // default (one class for all of them in practice).
            if let Ok(all) = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
                for i in 0..all.GetCount().unwrap_or(0) {
                    if let Ok(device) = all.Item(i) {
                        wrapped |= wrap(&device).unwrap_or(false);
                    }
                }
            }
            Ok(wrapped)
        }
    }

    /// Silences the title's audio output if `MACBOX_MUTE=1`. Waits up to a
    /// few seconds for it, so it is in place before the title starts; a
    /// failure is logged and never stops the run.
    pub fn start() {
        if !wanted(std::env::var("MACBOX_MUTE").ok().as_deref()) {
            return;
        }
        let (done, result) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("macbox mute".into())
            .spawn(move || {
                let _ = done.send(install());
            });
        if let Err(e) = spawned {
            tracing::debug!("MACBOX_MUTE: not set up: {e}");
            return;
        }
        match result.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(true)) => {
                tracing::info!("MACBOX_MUTE=1: the title's audio output is silenced");
            }
            Ok(Ok(false)) => tracing::debug!("MACBOX_MUTE: no audio output to silence"),
            Ok(Err(e)) => tracing::debug!("MACBOX_MUTE: not set up: {e}"),
            Err(_) => tracing::debug!("MACBOX_MUTE: audio setup did not answer in time"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_yes_mutes() {
        for on in ["1", "true", "ON", " yes "] {
            assert!(wanted(Some(on)), "{on}");
        }
        for off in ["0", "", "false", "off", "2"] {
            assert!(!wanted(Some(off)), "{off}");
        }
        assert!(!wanted(None));
    }

    #[test]
    fn originals_are_found_by_their_table() {
        let originals = Originals::new();
        assert_eq!(originals.get(0x1000), None);
        assert!(originals.insert(0x1000, 0xaa));
        assert!(originals.insert(0x2000, 0xbb));
        assert_eq!(originals.get(0x1000), Some(0xaa));
        assert_eq!(originals.get(0x2000), Some(0xbb));
        assert!(originals.insert(0x3000, 0xcc));
        assert!(originals.insert(0x4000, 0xdd));
        assert!(!originals.insert(0x5000, 0xee));
        assert_eq!(originals.get(0x5000), None);
    }
}
