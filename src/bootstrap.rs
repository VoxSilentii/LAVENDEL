//! GDI/DIB bootstrap still for the first cached video frame.
//!
//! The D3D surface is intentionally created hidden and is only shown after a real frame has been
//! submitted. On a cold boot the first `Present` of a hidden swapchain can stay
//! `DXGI_STATUS_OCCLUDED` until an unrelated display notification arrives, which is the black
//! desktop at logon. This module gives that interval a cheap, always-available owner: a static
//! child of WorkerW that paints the cached frame through GDI, below the D3D surface and below the
//! desktop icon view. Media Foundation can then start while the user already sees the still; the
//! D3D surface is activated only for the first real frame.
//!
//! The window is `WS_CHILD | WS_DISABLED` and `WS_EX_NOACTIVATE`: it cannot take focus and does
//! not intercept clicks. It owns exactly one HWND and one DIB section; both are released in
//! `Drop`, so a failed rebuild cannot leak either.
//!
//! Windows 11 24H2+ builds the desktop from DirectComposition (`Progman` is
//! `WS_EX_NOREDIRECTIONBITMAP`) and no longer composites another process' GDI redirection surface
//! under the icon view, even though it still composites DXGI swapchains there. `gdi_still_supported`
//! detects that shell and lets the caller use the existing D3D cached frame instead; see `app.rs`.

use std::ffi::c_void;
use std::sync::{Once, OnceLock};
use windows::core::{w, Error, Result, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateDIBSection, DeleteObject, EndPaint, InvalidateRect, SetStretchBltMode,
    StretchDIBits, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, HDC, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetAncestor, GetClientRect, GetWindowLongPtrW,
    IsWindowVisible, RegisterClassW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GA_ROOT,
    GWLP_USERDATA, GWL_EXSTYLE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, WNDCLASSW, WM_ERASEBKGND, WM_PAINT, WS_CHILD, WS_DISABLED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP,
};

/// Everything WM_PAINT needs. The pointer is stored in the window's user data, so it must remain
/// alive until the window has been destroyed. `BootstrapStill` owns it in a box for exactly that
/// interval.
struct PaintState {
    info: BITMAPINFO,
    bits: *mut c_void,
    width: i32,
    height: i32,
}

pub struct BootstrapStill {
    hwnd: HWND,
    dib: windows::Win32::Graphics::Gdi::HBITMAP,
    // Owned only so the pointer stored in GWLP_USERDATA stays valid for the window's lifetime.
    _paint: Box<PaintState>,
    visible: bool,
}

static REGISTER: Once = Once::new();
static REGISTER_ERROR: OnceLock<Option<String>> = OnceLock::new();

/// Windows 11 24H2+ marks the desktop root (`Progman`) `WS_EX_NOREDIRECTIONBITMAP`: the shell
/// composites the wallpaper and the icon view through DirectComposition and never composites a
/// foreign process' GDI redirection surface, even though the same window tree still displays DXGI
/// swapchains. Probe that capability before creating a still that could only stay invisible; the
/// caller then falls back to the D3D cached frame, which is composited on every build.
pub fn gdi_still_supported(parent: HWND) -> bool {
    unsafe {
        let root = GetAncestor(parent, GA_ROOT);
        if root.is_invalid() {
            return false;
        }
        let ex = GetWindowLongPtrW(root, GWL_EXSTYLE) as u32;
        ex & WS_EX_NOREDIRECTIONBITMAP.0 == 0
    }
}

fn register_class() -> Result<()> {
    REGISTER.call_once(|| {
        let result = unsafe {
            GetModuleHandleW(None).map(|hinst| {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: hinst.into(),
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                // A duplicate class is harmless: the first registration is the one that matters.
                let _ = RegisterClassW(&wc);
            })
        };
        let _ = REGISTER_ERROR.set(result.err().map(|e| e.to_string()));
    });
    match REGISTER_ERROR.get().and_then(|e| e.as_deref()) {
        Some(e) => Err(Error::new(windows::Win32::Foundation::E_FAIL, e.to_string())),
        None => Ok(()),
    }
}

/// The class name is only used by this module; it must not be "NJWallpaperSurface" because the
/// surface WndProc has different paint behaviour.
const CLASS: PCWSTR = w!("LAVENDELBootstrapStill");

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: windows::Win32::Foundation::WPARAM, lparam: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    if msg == WM_PAINT {
        unsafe {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PaintState;
            if !raw.is_null() {
                let st = &*raw;
                let mut client = RECT::default();
                if GetClientRect(hwnd, &mut client).is_ok() {
                    let cw = (client.right - client.left).max(1);
                    let ch = (client.bottom - client.top).max(1);
                    let _ = SetStretchBltMode(hdc, HALFTONE);
                    // The DIB is top-down BGRA at the swapchain size. Stretching it to the child
                    // window is the same geometry DXGI_SCALING_STRETCH uses for the D3D surface,
                    // so a lower quality scale cannot shift or distort the still.
                    let _ = StretchDIBits(
                        hdc,
                        0, 0, cw, ch,
                        0, 0, st.width, st.height,
                        Some(st.bits),
                        &st.info,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
            }
            let _ = EndPaint(hwnd, &ps);
        }
        return windows::Win32::Foundation::LRESULT(0);
    }
    if msg == WM_ERASEBKGND {
        // Never let the default background erase the still to black between paints.
        return windows::Win32::Foundation::LRESULT(1);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

impl BootstrapStill {
    /// Create and show a still for `pixels` (top-down tightly packed BGRA, already composed at
    /// the swapchain size). `rect` is in the parent's client coordinates, exactly as for
    /// `Surface::new`. Returns an error without leaking the DIB or the HWND when any step fails.
    pub fn new(parent: HWND, rect: RECT, width: u32, height: u32, pixels: &[u8]) -> Result<BootstrapStill> {
        let started = std::time::Instant::now();
        crate::bootdiag::mark(&format!(
            "BOOTSTRAP_GDI_CREATE_BEGIN parent={:?} rect=({},{},{},{}) size={}x{}",
            parent.0, rect.left, rect.top, rect.right, rect.bottom, width, height
        ));
        if width == 0 || height == 0 {
            crate::bootdiag::mark("BOOTSTRAP_GDI_CREATE_END failed: empty image");
            return Err(Error::new(windows::Win32::Foundation::E_INVALIDARG, "empty bootstrap image"));
        }
        let expected = width as usize * height as usize * 4;
        if pixels.len() != expected {
            crate::bootdiag::mark(&format!(
                "BOOTSTRAP_GDI_CREATE_END failed: pixel length {} != {expected}",
                pixels.len()
            ));
            return Err(Error::new(windows::Win32::Foundation::E_INVALIDARG, "bootstrap image has the wrong length"));
        }
        register_class()?;
        let hinst = unsafe { GetModuleHandleW(None)? };

        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative height = top-down rows, matching the cache's tightly packed BGRA.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: expected as u32,
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = unsafe {
            CreateDIBSection(HDC::default(), &info, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
        };
        let dib = match dib {
            Ok(d) => d,
            Err(e) => {
                crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_CREATE_END failed: DIB: {e}"));
                return Err(e);
            }
        };
        if bits.is_null() {
            unsafe { let _ = DeleteObject(dib); }
            crate::bootdiag::mark("BOOTSTRAP_GDI_CREATE_END failed: DIB returned no pixels");
            return Err(Error::new(windows::Win32::Foundation::E_FAIL, "DIB has no pixel storage"));
        }
        // SAFETY: `CreateDIBSection` returned a buffer of exactly width*height*4 bytes; both
        // pointers are valid for that length and do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), expected); }

        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                CLASS,
                w!("LAVENDEL"),
                WS_CHILD | WS_DISABLED,
                rect.left,
                rect.top,
                w,
                h,
                parent,
                None,
                hinst,
                None,
            )
        };
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                unsafe { let _ = DeleteObject(dib); }
                crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_CREATE_END failed: window: {e}"));
                return Err(e);
            }
        };

        let paint = Box::new(PaintState { info, bits, width: width as i32, height: height as i32 });
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*paint as *const PaintState) as isize);
        }
        let mut still = BootstrapStill { hwnd, dib, _paint: paint, visible: false };
        // Show only after the DIB is installed in the window's user data. `ShowWindow` can send
        // WM_PAINT before it returns; a null user data would paint a black client.
        still.show();
        if !still.is_visible() {
            crate::bootdiag::mark("BOOTSTRAP_GDI_CREATE_END failed: window not visible after show");
            return Err(Error::new(windows::Win32::Foundation::E_FAIL, "bootstrap window is not visible"));
        }
        crate::bootdiag::mark(&format!(
            "BOOTSTRAP_GDI_CREATE_END ok {}x{} hwnd={:?} ({} ms)",
            width,
            height,
            still.hwnd.0,
            started.elapsed().as_millis()
        ));
        Ok(still)
    }

    pub fn hwnd(&self) -> HWND { self.hwnd }

    pub fn is_visible(&self) -> bool {
        self.visible && unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    /// Show without activation, repaint synchronously and report the resulting visibility. The
    /// first paint is synchronous on purpose: the still must be on screen before media starts.
    pub fn show(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(self.hwnd, None, false);
            let _ = UpdateWindow(self.hwnd);
        }
        self.visible = true;
        crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_SHOW hwnd={:?} visible={}", self.hwnd.0, self.is_visible()));
    }

    pub fn hide(&mut self) {
        if !self.visible { return; }
        unsafe { let _ = ShowWindow(self.hwnd, SW_HIDE); }
        self.visible = false;
        crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_HIDE hwnd={:?}", self.hwnd.0));
    }

    /// Put the still directly below `above` in WorkerW's child z-order, keeping the desktop icon
    /// view above both. Failure is diagnostic-only: the still remains usable, and the surface's
    /// own placement is unchanged.
    pub fn place_below(&self, above: HWND) {
        unsafe {
            if let Err(e) = SetWindowPos(
                self.hwnd,
                above,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            ) {
                crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_ZORDER failed: {e}"));
            }
        }
    }
}

impl Drop for BootstrapStill {
    fn drop(&mut self) {
        crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_DESTROY hwnd={:?}", self.hwnd.0));
        unsafe {
            // The window may still receive WM_PAINT while being destroyed; detach the paint state
            // first so no callback can read the box after it is gone.
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            let _ = DeleteObject(self.dib);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HWND;

    #[test]
    fn a_wrong_pixel_buffer_is_rejected_without_creating_a_window() {
        let rect = RECT { left: 0, top: 0, right: 32, bottom: 32 };
        let result = BootstrapStill::new(HWND::default(), rect, 32, 32, &[0u8; 16]);
        assert!(result.is_err());
    }

    #[test]
    fn the_window_class_name_is_not_the_surface_class() {
        assert_eq!(unsafe { CLASS.to_string().unwrap() }, "LAVENDELBootstrapStill");
    }
}
