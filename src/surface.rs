//! One child window + swapchain per monitor, inside the desktop WorkerW.
use crate::gfx::Gfx;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Surface {
    pub hwnd: HWND,
    pub swap: IDXGISwapChain1,
    /// Backbuffer size in pixels (monitor size × quality scale).
    pub size: (i32, i32),
}

/// Owns a value until it is explicitly released. `Surface::new` uses it for the child HWND: if the
/// swap chain cannot be created, the early `?` drops the guard and destroys the window instead of
/// leaking it. On success `release` gives ownership to `Surface` exactly once.
struct Owned<T> {
    value: Option<T>,
    destroy: fn(T),
}

impl<T> Owned<T> {
    fn new(value: T, destroy: fn(T)) -> Self { Self { value: Some(value), destroy } }
    fn get(&self) -> &T { self.value.as_ref().expect("owner not released") }
    fn release(mut self) -> T { self.value.take().expect("owner not released") }
}

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        if let Some(v) = self.value.take() { (self.destroy)(v); }
    }
}

fn destroy_window(hwnd: HWND) { unsafe { let _ = DestroyWindow(hwnd); } }

/// P1g diagnostic-only: bounded per-message counters. WM_PAINT/WM_ERASEBKGND can repeat every
/// frame, so each gets its own small cap; every other visibility-relevant message shares one cap.
static MSG_LINES: AtomicU32 = AtomicU32::new(0);
static PAINT_LINES: AtomicU32 = AtomicU32::new(0);
static ERASE_LINES: AtomicU32 = AtomicU32::new(0);

/// P1g diagnostic-only: log a visibility-relevant message with the parameters that change the
/// window. Runs only during the first 5 s and is bounded, so it never becomes a steady-state trace.
fn trace_msg(h: HWND, m: u32, w: WPARAM, l: LPARAM) {
    if !crate::bootdiag::active() { return; }
    let kind = match m {
        WM_SHOWWINDOW => "WM_SHOWWINDOW",
        WM_WINDOWPOSCHANGING => "WM_WINDOWPOSCHANGING",
        WM_WINDOWPOSCHANGED => "WM_WINDOWPOSCHANGED",
        WM_SIZE => "WM_SIZE",
        WM_MOVE => "WM_MOVE",
        WM_STYLECHANGING => "WM_STYLECHANGING",
        WM_STYLECHANGED => "WM_STYLECHANGED",
        WM_PAINT => "WM_PAINT",
        WM_ERASEBKGND => "WM_ERASEBKGND",
        WM_PARENTNOTIFY => "WM_PARENTNOTIFY",
        WM_DISPLAYCHANGE => "WM_DISPLAYCHANGE",
        WM_DESTROY => "WM_DESTROY",
        WM_NCDESTROY => "WM_NCDESTROY",
        _ => return,
    };
    let cap = match m {
        WM_PAINT => Some(&PAINT_LINES),
        WM_ERASEBKGND => Some(&ERASE_LINES),
        _ => None,
    };
    if let Some(c) = cap {
        if c.fetch_add(1, Ordering::Relaxed) >= 4 { return; }
    } else if MSG_LINES.fetch_add(1, Ordering::Relaxed) >= 96 {
        return;
    }
    let extra = match m {
        WM_SHOWWINDOW => format!("show={} status={}", w.0, l.0),
        WM_WINDOWPOSCHANGING | WM_WINDOWPOSCHANGED => {
            if l.0 == 0 {
                "pos=?".to_string()
            } else {
                let wp = unsafe { &*(l.0 as *const WINDOWPOS) };
                format!(
                    "pos=({},{}) size={}x{} flags=0x{:08x} after={:?}",
                    wp.x, wp.y, wp.cx, wp.cy, wp.flags.0, wp.hwndInsertAfter.0
                )
            }
        }
        WM_SIZE => format!("w={} h={}", (l.0 as u32) & 0xffff, ((l.0 as u32) >> 16) & 0xffff),
        WM_MOVE => format!("x={} y={}", l.0 as i16 as i32, ((l.0 as u32) >> 16) as i16 as i32),
        WM_STYLECHANGING | WM_STYLECHANGED => {
            if l.0 == 0 {
                "styles=?".to_string()
            } else {
                let ss = unsafe { &*(l.0 as *const STYLESTRUCT) };
                format!("which={} old=0x{:08x} new=0x{:08x}", w.0, ss.styleOld, ss.styleNew)
            }
        }
        WM_PARENTNOTIFY => format!("event=0x{:x} data=0x{:x}", w.0 & 0xffff, l.0),
        _ => String::new(),
    };
    crate::bootdiag::mark(&format!("SURFACE_MSG hwnd={:?} {kind} {extra}", h.0));
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    trace_msg(h, m, w, l);
    if m == WM_ERASEBKGND { return LRESULT(1); }
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn register_class() -> Result<()> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let mut res = Ok(());
    ONCE.call_once(|| unsafe {
        let hinst = match GetModuleHandleW(None) { Ok(h) => h, Err(e) => { res = Err(e); return; } };
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: w!("NJWallpaperSurface"), ..Default::default() };
        RegisterClassW(&wc);
    });
    res
}

/// Backbuffer size in pixels for a monitor `rect` at quality `scale`: both dimensions are rounded
/// and clamped to at least one pixel. Shared with the frame-cache preload so the planned key and
/// the created swapchain can never disagree about the size.
pub fn size_for(rect: RECT, scale: f32) -> (i32, i32) {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    (((w as f32) * scale).round().max(1.0) as i32, ((h as f32) * scale).round().max(1.0) as i32)
}

impl Surface {
    /// `rect` is in the parent's client coordinates; `scale` is the quality render scale.
    pub fn new(gfx: &Gfx, parent: HWND, rect: RECT, scale: f32) -> Result<Surface> {
        register_class()?;
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let size = size_for(rect, scale);
        unsafe {
            // Hidden on purpose: a surface must never expose its window before a real frame has
            // been submitted. The caller shows it with `show_no_activate` once that is true.
            let hwnd = Owned::new(CreateWindowExW(WS_EX_NOACTIVATE, w!("NJWallpaperSurface"), w!("LAVENDEL"),
                WS_CHILD | WS_DISABLED, rect.left, rect.top, w, h, parent, None,
                GetModuleHandleW(None)?, None)?, destroy_window);
            if crate::bootdiag::active() {
                let child = *hwnd.get();
                let (conf, why) = crate::desktop::visible_confirmed(child);
                crate::bootdiag::mark(&format!(
                    "SURFACE_CREATE hwnd={:?} parent={:?} rect=({},{},{},{}) size={w}x{h} style=0x{:08x} ex=0x{:08x} visible_confirmed={conf} ({why})",
                    child.0,
                    parent.0,
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    GetWindowLongPtrW(child, GWL_STYLE) as u32,
                    GetWindowLongPtrW(child, GWL_EXSTYLE) as u32,
                ));
            }
            let sd = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0 as u32, Height: size.1 as u32, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2, Scaling: DXGI_SCALING_STRETCH, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swap = gfx.factory.CreateSwapChainForHwnd(&gfx.device, *hwnd.get(), &sd, None, None)?;
            Ok(Surface { hwnd: hwnd.release(), swap, size })
        }
    }

    pub fn backbuffer(&self) -> Result<ID3D11Texture2D> { unsafe { self.swap.GetBuffer(0) } }

    /// Submit the current back buffer and return the **raw** `HRESULT`. Only `S_OK` proves the
    /// frame was accepted; `HRESULT::is_ok()` also accepts positive statuses such as
    /// `DXGI_STATUS_OCCLUDED`, which means the frame was *not* submitted. Callers must classify
    /// the raw result before showing the window.
    pub fn present(&self, vsync: u32) -> HRESULT { unsafe { self.swap.Present(vsync, DXGI_PRESENT(0)) } }

    /// Make the window visible without activating it or changing its Z-order. Idempotent: showing
    /// an already visible window leaves it where it is. The WorkerW parent, `WS_CHILD`,
    /// `WS_DISABLED` and `WS_EX_NOACTIVATE` are unchanged, so the surface never takes focus,
    /// draws a border or reorders itself.
    pub fn show_no_activate(&self) {
        unsafe { let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE); }
        if crate::bootdiag::active() {
            let (conf, why) = crate::desktop::visible_confirmed(self.hwnd);
            crate::bootdiag::mark(&format!("SURFACE_SHOW hwnd={:?} confirmed={conf} ({why})", self.hwnd.0));
            if conf {
                // Window-state proof only: no pixel capture is attempted on a flip-model swapchain.
                crate::bootdiag::mark(&format!(
                    "SURFACE_VISIBLE_CONFIRMED hwnd={:?} (visible+WS_VISIBLE+uncloaked+ancestors visible; not a pixel capture)",
                    self.hwnd.0
                ));
            }
        }
    }

    /// Hide the window again. Used when a content change must not keep showing the old frame.
    /// Idempotent and safe on a window that was never shown.
    pub fn hide(&self) {
        unsafe { let _ = ShowWindow(self.hwnd, SW_HIDE); }
        if crate::bootdiag::active() {
            let (conf, why) = crate::desktop::visible_confirmed(self.hwnd);
            crate::bootdiag::mark(&format!("SURFACE_HIDE hwnd={:?} visible_confirmed={conf} ({why})", self.hwnd.0));
        }
    }

    pub fn clear(&self, gfx: &Gfx) -> Result<()> { self.clear_rgb(gfx, [0; 3]) }

    /// Fill the backbuffer with one colour (the letterbox colour).
    pub fn clear_rgb(&self, gfx: &Gfx, rgb: [u8; 3]) -> Result<()> {
        unsafe {
            let bb = self.backbuffer()?;
            let mut rtv = None;
            gfx.device.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
            let c = |v: u8| v as f32 / 255.0;
            gfx.ctx.ClearRenderTargetView(&rtv.unwrap(), &[c(rgb[0]), c(rgb[1]), c(rgb[2]), 1.0]);
        }
        Ok(())
    }

    /// Copy BGRA rows into the backbuffer at `dst` (already clipped to the buffer).
    pub fn blit(&self, gfx: &Gfx, dst: RECT, pixels: &[u8], stride: u32) -> Result<()> {
        unsafe {
            let bb = self.backbuffer()?;
            let bx = D3D11_BOX { left: dst.left as u32, top: dst.top as u32, front: 0, right: dst.right as u32, bottom: dst.bottom as u32, back: 1 };
            gfx.ctx.UpdateSubresource(&bb, 0, Some(&bx), pixels.as_ptr() as _, stride, 0);
        }
        Ok(())
    }

    /// Read the current back buffer into tightly packed BGRA rows. Used once per screen to save a
    /// startup frame for the next run; never in the steady-state frame loop. A flip-model back
    /// buffer is only defined *before* Present, so the caller reads first and presents after.
    pub fn read_bgra(&self, gfx: &Gfx, max_bytes: u64) -> Result<Vec<u8>> {
        let (w, h) = (self.size.0.max(1) as u32, self.size.1.max(1) as u32);
        let bytes = w as u64 * h as u64 * 4;
        if bytes > max_bytes {
            return Err(Error::new(E_INVALIDARG, "frame is too large to cache"));
        }
        unsafe {
            let bb = self.backbuffer()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            bb.GetDesc(&mut desc);
            let staging = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut st = None;
            gfx.device.CreateTexture2D(&staging, None, Some(&mut st))?;
            let st = st.unwrap();
            gfx.ctx.CopyResource(&st, &bb);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gfx.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let row = (w * 4) as usize;
            let mut out = vec![0u8; row * h as usize];
            for y in 0..h as usize {
                let src = std::slice::from_raw_parts((map.pData as *const u8).add(y * map.RowPitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
            gfx.ctx.Unmap(&st, 0);
            Ok(out)
        }
    }

}

impl Drop for Surface {
    fn drop(&mut self) { unsafe { let _ = DestroyWindow(self.hwnd); } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn an_owned_value_is_destroyed_exactly_once_unless_released() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        fn count(_: u32) { DESTROYED.fetch_add(1, Ordering::Relaxed); }

        let before = DESTROYED.load(Ordering::Relaxed);
        drop(Owned::new(1u32, count));
        assert_eq!(DESTROYED.load(Ordering::Relaxed), before + 1, "an early exit destroys the value");

        let owner = Owned::new(2u32, count);
        assert_eq!(*owner.get(), 2);
        assert_eq!(owner.release(), 2);
        assert_eq!(DESTROYED.load(Ordering::Relaxed), before + 1, "a released value is not destroyed again");
    }

    #[test]
    fn the_shared_size_formula_keeps_the_old_rounding_and_minimum() {
        let hd = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(size_for(hd, 1.0), (1920, 1080));
        // Low quality scales by 2/3 and rounds to the nearest pixel.
        assert_eq!(size_for(hd, 2.0 / 3.0), (1280, 720));
        let odd = RECT { left: 0, top: 0, right: 1366, bottom: 768 };
        assert_eq!(size_for(odd, 2.0 / 3.0), (911, 512), "rounded, not truncated");
        // A negative virtual origin shifts the rectangle but not its size.
        let left = RECT { left: -2560, top: -100, right: 0, bottom: 1340 };
        assert_eq!(size_for(left, 1.0), (2560, 1440));
        // Degenerate rectangles still get at least one pixel per axis.
        let tiny = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        assert_eq!(size_for(tiny, 1.0), (1, 1));
        assert_eq!(size_for(tiny, 0.0), (1, 1));
    }
}
