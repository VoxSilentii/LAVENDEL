//! One D3D11 device for every screen: the Iris Xe when present, WARP (software) otherwise.
//! The Media Foundation DXGI device manager is a separate, lazy step: a still wallpaper never
//! creates it, and the first hardware video binds it to this same device.
use std::time::Duration;
use windows::core::*;
use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY, HMODULE};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;

/// Which D3D11 driver created the device. Video binding never changes this: a hardware device
/// whose video manager failed is still hardware, not WARP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend { Hardware, Warp }

impl Backend {
    fn is_warp(self) -> bool { matches!(self, Backend::Warp) }
}

/// The step `bind_video` must take. Kept pure so it can be tested without D3D11 or Media
/// Foundation objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindStep { Unsupported, Reuse, Failed, Create }

fn bind_step(backend: Backend, has_manager: bool, error_blocks: bool) -> BindStep {
    if backend.is_warp() { BindStep::Unsupported }
    else if has_manager { BindStep::Reuse }
    else if error_blocks { BindStep::Failed }
    else { BindStep::Create }
}

/// How long a transient binding failure is remembered before a later video open may retry it.
/// The cooldown keeps one rebuild with several video monitors from repeating a failing MF call on
/// every monitor; it is short enough that a later, independent open tries again.
const TRANSIENT_BIND_COOLDOWN: Duration = Duration::from_secs(2);

/// `Some` only for failures that can clear on their own; a permanent failure stays cached.
fn binding_cooldown(hr: HRESULT) -> Option<Duration> {
    is_transient_create_error(hr).then_some(TRANSIENT_BIND_COOLDOWN)
}

/// A cached failure blocks a new attempt until its cooldown expires. A permanent failure has no
/// deadline (`retry_at == None`) and blocks for the lifetime of this `Gfx`.
fn binding_error_blocks(error: Option<HRESULT>, retry_at: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    error.is_some() && retry_at.map_or(true, |at| now < at)
}

pub struct Gfx {
    /// Hardware video decode. Created on the first video, never for a still or WARP. Declared
    /// before the device so it is released before the device it was reset on.
    dxgi_manager: Option<IMFDXGIDeviceManager>,
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub factory: IDXGIFactory2,
    backend: Backend,
    /// The first failed video binding, so every later monitor gets the same answer without paying
    /// for `MFCreateDXGIDeviceManager`/`ResetDevice` again. A permanent error blocks for the life
    /// of this `Gfx`; a transient one only until `video_retry_at`. Cleared by a successful bind or
    /// a new `Gfx`.
    video_error: Option<HRESULT>,
    /// When a transient binding error may be retried. `None` for a permanent error or no error.
    video_retry_at: Option<std::time::Instant>,
}

impl Gfx {
    /// Create the D3D11 device, context and DXGI factory. The Media Foundation device manager is
    /// deliberately not created here: a still wallpaper never needs it.
    pub fn new() -> Result<Gfx> {
        // TEMPORARY startup diagnostics
        let diag_at = std::time::Instant::now();
        crate::bootdiag::mark("Gfx::new begin");
        let force_warp = std::env::var_os("NJW_FORCE_WARP").is_some();
        let hw = if force_warp { None } else {
            let t = std::time::Instant::now();
            let r = create(D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT).ok();
            crate::bootdiag::mark(&format!("Gfx::new: hardware device ok={} ({} ms)", r.is_some(), t.elapsed().as_millis()));
            r
        };
        let (device, ctx, backend) = match hw {
            Some((d, c)) => (d, c, Backend::Hardware),
            // WARP has no video support (spike: 0x887A0004 with VIDEO_SUPPORT).
            None => {
                let t = std::time::Instant::now();
                let r = create(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT);
                // TEMPORARY startup diagnostics: the software fallback is a distinct stage.
                crate::bootdiag::mark(&format!("Gfx::new: WARP fallback ok={} ({} ms)", r.is_ok(), t.elapsed().as_millis()));
                let (d, c) = r?;
                (d, c, Backend::Warp)
            }
        };
        unsafe {
            // TEMPORARY startup diagnostics
            let diag_mt = std::time::Instant::now();
            let mt: ID3D11Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);
            // one queued frame: Present(n) then waits for the screen's refresh, which paces animation evenly
            let _ = device.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1);
            crate::bootdiag::mark_span("gfx: multithread+latency", diag_mt);
            // TEMPORARY startup diagnostics
            let diag_factory = std::time::Instant::now();
            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            crate::bootdiag::mark_span("gfx: adapter+factory", diag_factory);
            let g = Gfx { dxgi_manager: None, device, ctx, factory, backend, video_error: None, video_retry_at: None };
            // TEMPORARY startup diagnostics
            crate::bootdiag::mark_span(&format!("Gfx::new done (warp={}, video binding lazy)", g.is_warp()), diag_at);
            Ok(g)
        }
    }

    pub fn is_warp(&self) -> bool { self.backend.is_warp() }

    /// Create and attach the Media Foundation DXGI device manager on first use. Idempotent:
    /// every later hardware video gets a clone of the same manager. `MFCreateDXGIDeviceManager`
    /// and `ResetDevice` are the expensive part (hundreds of ms on a cold boot), so a permanent
    /// failure is cached instead of retried per monitor. A transient failure is cached only for
    /// `TRANSIENT_BIND_COOLDOWN`, so a later independent video open can try again. A device-loss
    /// failure is still returned to the caller, which uses `is_lost` to choose between the normal
    /// graphics recovery and the software fallback.
    pub fn bind_video(&mut self) -> Result<IMFDXGIDeviceManager> {
        let now = std::time::Instant::now();
        let blocked = binding_error_blocks(self.video_error, self.video_retry_at, now);
        match bind_step(self.backend, self.dxgi_manager.is_some(), blocked) {
            BindStep::Unsupported => {
                return Err(Error::new(E_FAIL, "video binding is not available on WARP"));
            }
            BindStep::Reuse => {
                crate::bootdiag::mark("video binding: reusing existing manager");
                return Ok(self.dxgi_manager.as_ref().expect("manager present in reuse step").clone());
            }
            BindStep::Failed => {
                let message = if self.video_retry_at.is_some() {
                    "video binding failed recently; retrying after a short cooldown"
                } else {
                    "video binding previously failed"
                };
                return Err(Error::new(self.video_error.expect("video error present in failed step"), message));
            }
            BindStep::Create => {}
        }

        crate::bootdiag::mark("video binding begin");
        let diag_at = std::time::Instant::now();
        match create_video_manager(&self.device) {
            Ok(m) => {
                self.dxgi_manager = Some(m.clone());
                self.video_error = None;
                self.video_retry_at = None;
                crate::bootdiag::mark_span("video binding total", diag_at);
                Ok(m)
            }
            Err(e) => {
                self.video_error = Some(e.code());
                self.video_retry_at = binding_cooldown(e.code())
                    .map(|cooldown| std::time::Instant::now() + cooldown);
                crate::bootdiag::mark_span(&format!("video binding failed: {e}"), diag_at);
                Err(e)
            }
        }
    }

    /// Why the device is gone (removed, reset, hung or a driver error), or `None` while it is
    /// healthy. This is the only place that asks D3D; callers must still treat an ordinary
    /// render error as an ordinary error when the reason is `S_OK`.
    pub fn lost_reason(&self) -> Option<HRESULT> {
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => None,
            Err(e) if is_device_loss(e.code()) => Some(e.code()),
            Err(_) => None,
        }
    }

    pub fn is_lost(&self) -> bool { self.lost_reason().is_some() }
}

/// True only for the HRESULTs that mean the whole device and every object made from it are
/// unusable. `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`, `DXGI_STATUS_OCCLUDED`, decode/file errors
/// and a failed `Surface::new` on a healthy device must not trigger a device rebuild.
pub fn is_device_loss(hr: HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED
        || hr == DXGI_ERROR_DEVICE_RESET
        || hr == DXGI_ERROR_DEVICE_HUNG
        || hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR
}

/// True only for creation failures that can clear on their own during an early boot: the adapter
/// is temporarily unavailable or memory is exhausted. Permanent configuration problems (`E_FAIL`,
/// `E_NOINTERFACE`, `DXGI_ERROR_UNSUPPORTED`, ...) must fail at once instead of delaying startup.
pub fn is_transient_create_error(hr: HRESULT) -> bool {
    is_device_loss(hr)
        || hr == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        || hr == E_OUTOFMEMORY
}

/// The expensive half of video binding. On `ResetDevice` failure the local manager is dropped
/// here, so a partially initialised manager can never be stored in `Gfx`.
fn create_video_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0u32;
    let mut m: Option<IMFDXGIDeviceManager> = None;
    // TEMPORARY startup diagnostics
    let diag_mgr = std::time::Instant::now();
    match unsafe { MFCreateDXGIDeviceManager(&mut token, &mut m) } {
        Ok(()) => crate::bootdiag::mark_span("video binding: MFCreateDXGIDeviceManager", diag_mgr),
        Err(e) => {
            crate::bootdiag::mark_span(&format!("video binding: MFCreateDXGIDeviceManager failed ({e})"), diag_mgr);
            return Err(e);
        }
    }
    let Some(m) = m else {
        crate::bootdiag::mark_span("video binding: MFCreateDXGIDeviceManager returned no manager", diag_mgr);
        return Err(Error::new(E_FAIL, "MFCreateDXGIDeviceManager returned no manager"));
    };
    // TEMPORARY startup diagnostics
    let diag_reset = std::time::Instant::now();
    match unsafe { m.ResetDevice(device, token) } {
        Ok(()) => crate::bootdiag::mark_span("video binding: ResetDevice", diag_reset),
        Err(e) => {
            crate::bootdiag::mark_span(&format!("video binding: ResetDevice failed ({e})"), diag_reset);
            return Err(e);
        }
    }
    Ok(m)
}

fn create(kind: D3D_DRIVER_TYPE, flags: D3D11_CREATE_DEVICE_FLAG) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut d = None;
    let mut c = None;
    unsafe {
        D3D11CreateDevice(None, kind, HMODULE::default(), flags, Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c))?;
    }
    Ok((d.unwrap(), c.unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_device_loss_codes_trigger_recovery() {
        for hr in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DRIVER_INTERNAL_ERROR] {
            assert!(is_device_loss(hr), "0x{:08x} is a lost device", hr.0);
        }
        // S_OK, a status code and ordinary render errors are not device loss.
        for hr in [HRESULT(0), windows::Win32::Foundation::DXGI_STATUS_OCCLUDED, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_WAS_STILL_DRAWING, windows::Win32::Foundation::E_FAIL] {
            assert!(!is_device_loss(hr), "0x{:08x} must not rebuild the device", hr.0);
        }
    }

    #[test]
    fn video_binding_is_lazy_and_independent_of_the_device_backend() {
        // A still on hardware: no manager yet, so the first video is the one that binds it.
        assert_eq!(bind_step(Backend::Hardware, false, false), BindStep::Create);
        // Every later video reuses the same manager.
        assert_eq!(bind_step(Backend::Hardware, true, false), BindStep::Reuse);
        // A cached failure blocks another expensive attempt but stays hardware.
        assert_eq!(bind_step(Backend::Hardware, false, true), BindStep::Failed);
        // A manager always wins over a cached error flag.
        assert_eq!(bind_step(Backend::Hardware, true, true), BindStep::Reuse);
        assert!(!Backend::Hardware.is_warp());
        // WARP never creates the manager or a hardware player.
        assert_eq!(bind_step(Backend::Warp, false, false), BindStep::Unsupported);
        assert_eq!(bind_step(Backend::Warp, true, false), BindStep::Unsupported);
        assert!(Backend::Warp.is_warp());
    }

    #[test]
    fn transient_binding_failures_get_a_bounded_cooldown() {
        let t = std::time::Instant::now();
        // A permanent failure is cached without a retry deadline.
        assert_eq!(binding_cooldown(E_FAIL), None);
        assert!(binding_error_blocks(Some(E_FAIL), None, t));
        assert!(binding_error_blocks(Some(E_FAIL), None, t + Duration::from_secs(3600)));
        // A transient failure blocks only inside its cooldown.
        assert_eq!(binding_cooldown(E_OUTOFMEMORY), Some(TRANSIENT_BIND_COOLDOWN));
        assert_eq!(binding_cooldown(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE), Some(TRANSIENT_BIND_COOLDOWN));
        assert_eq!(binding_cooldown(DXGI_ERROR_DEVICE_REMOVED), Some(TRANSIENT_BIND_COOLDOWN));
        let retry_at = t + TRANSIENT_BIND_COOLDOWN;
        assert!(binding_error_blocks(Some(E_OUTOFMEMORY), Some(retry_at), t));
        assert!(!binding_error_blocks(Some(E_OUTOFMEMORY), Some(retry_at), retry_at));
        assert!(!binding_error_blocks(None, None, t));
    }

    #[test]
    fn a_transient_failure_can_bind_again_after_the_cooldown() {
        let t = std::time::Instant::now();
        let retry_at = t + TRANSIENT_BIND_COOLDOWN;
        let error = Some(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE);
        let before = binding_error_blocks(error, Some(retry_at), t);
        let after = binding_error_blocks(error, Some(retry_at), retry_at);
        assert_eq!(bind_step(Backend::Hardware, false, before), BindStep::Failed);
        assert_eq!(bind_step(Backend::Hardware, false, after), BindStep::Create);
    }

    #[test]
    fn only_temporary_creation_errors_are_retried() {
        for hr in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DRIVER_INTERNAL_ERROR, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, windows::Win32::Foundation::E_OUTOFMEMORY] {
            assert!(is_transient_create_error(hr), "0x{:08x} is worth a retry", hr.0);
        }
        // Permanent problems and ordinary results must end startup immediately.
        for hr in [HRESULT(0), windows::Win32::Foundation::E_FAIL, windows::Win32::Foundation::E_NOINTERFACE, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAS_STILL_DRAWING] {
            assert!(!is_transient_create_error(hr), "0x{:08x} must not be retried", hr.0);
        }
    }
}
