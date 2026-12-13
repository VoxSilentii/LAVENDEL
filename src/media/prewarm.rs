//! One-time background warm-up of the Media Foundation pieces a hardware video needs.
//!
//! The cold start pays for loading `mfmediaengine.dll`, initialising the DXGI device manager
//! machinery, constructing a Media Engine (`CreateInstance`) and the engine's first audio call.
//! All are process-wide, one-time costs: after the warm-up the same calls take 0–8 ms. They are
//! also independent of any device, window or file, so they can run on a worker while the UI thread
//! creates D3D11, reads the frame cache and presents the first cached image.
//!
//! Threading: the worker joins the process MTA (`CoInitializeEx(COINIT_MULTITHREADED)`) and only
//! creates and releases its own COM objects there. No interface, manager or device is ever returned
//! from this thread: the UI thread still creates the real DXGI manager and Media Engine. The worker
//! therefore needs no COM marshaling, no `unsafe Send`/`Sync`, and cannot touch the Surface, the
//! player or the device.
//!
//! If the worker cannot be spawned, the warm-up is skipped and the normal creation runs unchanged.
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;
use windows::core::*;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

/// The throwaway engine needs a callback object. It has no source and is never played, so every
/// event is ignored. The object lives only on the worker thread.
#[implement(IMFMediaEngineNotify)]
struct NoopNotify;
impl IMFMediaEngineNotify_Impl for NoopNotify_Impl {
    fn EventNotify(&self, _event: u32, _p1: usize, _p2: u32) -> Result<()> { Ok(()) }
}

/// True once the worker has finished, whether its calls succeeded or not. Diagnostics only: this
/// says nothing about whether engine construction was actually warmed, so `prewarmed=true` is never
/// proof of success. Compare `MEDIA_PREWARM_ENGINE`/`MEDIA_PREWARM_AUDIO` with the UI-side
/// `CreateInstance`/`SetVolume` timings instead.
static DONE: AtomicBool = AtomicBool::new(false);

/// Whether the warm-up worker has finished. Not a success flag: see `DONE`.
pub fn is_done() -> bool { DONE.load(Ordering::Acquire) }

/// Owns the warm-up thread. Dropping it waits for the worker, so `MFShutdown` in `main` can never
/// race a warm-up call that still uses Media Foundation.
pub struct Prewarm(Option<JoinHandle<()>>);

/// Start the warm-up. Call once, after `MFStartup` and before the main loop.
pub fn start() -> Prewarm {
    crate::bootdiag::mark("MEDIA_PREWARM_BEGIN");
    let handle = std::thread::Builder::new().name("mf-prewarm".into()).spawn(warm).ok();
    if handle.is_none() {
        // No thread: the normal (cold) creation path is used, exactly as before.
        DONE.store(true, Ordering::Release);
        crate::bootdiag::mark("MEDIA_PREWARM_SKIPPED (thread spawn failed)");
    }
    Prewarm(handle)
}

impl Prewarm {
    /// Wait for the worker if it is still running.
    pub fn join(&mut self) {
        if let Some(h) = self.0.take() { let _ = h.join(); }
    }
}

impl Drop for Prewarm {
    fn drop(&mut self) { self.join(); }
}

fn warm() {
    let at = Instant::now();
    // Join the process MTA. Media Foundation work queues are MTA threads, so this is the same
    // apartment the UI thread already runs in. Failure is not fatal: Media Foundation does not
    // strictly require COM for these two calls.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

    // The DXGI manager object creation is the expensive part of video binding (hundreds of ms on
    // a cold boot). No device is bound here: `ResetDevice` needs the real D3D11 device, and that
    // call stays on the UI thread. The object is released immediately.
    let mut token = 0u32;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    let manager_ok = unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }.is_ok();
    drop(manager);
    crate::bootdiag::mark(&format!("MEDIA_PREWARM_MANAGER ok={manager_ok}"));

    // Load mfmediaengine.dll and its class-factory registration. The factory is created and
    // released here; the UI thread still creates the real factory and the real engine.
    let factory: windows::core::Result<IMFMediaEngineClassFactory> = unsafe {
        CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
    };
    crate::bootdiag::mark(&format!("MEDIA_PREWARM_FACTORY ok={}", factory.is_ok()));
    // A class factory alone does not exercise engine construction. Build one real engine in
    // frame-server/software mode (callback + output format, no DXGI manager, no render target)
    // and make its first audio call. The engine is released before the worker exits, so nothing
    // is handed to the UI thread; this only pays process-wide lazy initialisation in advance.
    if let Ok(factory) = &factory { warm_engine(factory); }
    drop(factory);

    let _ = unsafe { CoUninitialize() };
    DONE.store(true, Ordering::Release);
    crate::bootdiag::mark_span("MEDIA_PREWARM_END", at);
}

/// Create one throwaway engine and run the engine's first audio call. Diagnostics report the two
/// costs separately: `MEDIA_PREWARM_ENGINE` is the real `CreateInstance`, `MEDIA_PREWARM_AUDIO` is
/// the first `SetVolume`/`SetMuted` pair that otherwise blocks the UI thread after the real engine
/// is made.
fn warm_engine(factory: &IMFMediaEngineClassFactory) {
    let at = Instant::now();
    match create_throwaway(factory) {
        Ok(engine) => {
            crate::bootdiag::mark_span("MEDIA_PREWARM_ENGINE ok=true", at);
            let audio_at = Instant::now();
            // Volume 0 + muted: no source is attached and the engine is never played, so this is
            // inaudible. The point is to absorb the lazy audio-path initialisation once.
            let volume = unsafe { engine.SetVolume(0.0) };
            let muted = unsafe { engine.SetMuted(true) };
            crate::bootdiag::mark(&format!(
                "MEDIA_PREWARM_AUDIO volume_ok={} muted_ok={} took {} ms",
                volume.is_ok(), muted.is_ok(), audio_at.elapsed().as_millis()
            ));
            drop(engine);
        }
        Err(e) => crate::bootdiag::mark(&format!("MEDIA_PREWARM_ENGINE ok=false: {e}")),
    }
}

/// A frame-server Media Engine requires only a callback and a video output format. The DXGI device
/// manager is optional and no playback target is set, so the engine runs in software and cannot
/// touch the real device, surface or player.
fn create_throwaway(factory: &IMFMediaEngineClassFactory) -> Result<IMFMediaEngine> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.ok_or_else(|| Error::from(E_FAIL))?;
        let notify: IMFMediaEngineNotify = NoopNotify.into();
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        factory.CreateInstance(0, &attrs)
    }
}
