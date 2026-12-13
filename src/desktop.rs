//! Finds the window behind the desktop icons, and gives the normal wallpaper back on exit.
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Diagnostic-only: report the selected WorkerW plus two read-only properties. These queries
/// never influence the selection, the search call order, or the `0x052C` timeout.
fn mark_workerw(source: &str, hwnd: HWND) {
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let mut rect = RECT::default();
    let rect = unsafe { GetWindowRect(hwnd, &mut rect) }
        .map(|()| format!("{},{},{},{}", rect.left, rect.top, rect.right, rect.bottom))
        .unwrap_or_else(|_| "unavailable".to_string());
    crate::bootdiag::mark(&format!(
        "WORKERW_FOUND source={source} hwnd={:?} visible={visible} rect=({rect})",
        hwnd.0
    ));
}

/// Window our per-monitor surfaces are parented to.
/// 24H2+/26H2: `0x052C` makes a WorkerW *inside* Progman (spike 2026-11-29).
/// Older builds: a top-level WorkerW right after the one hosting SHELLDLL_DefView.
pub fn wallpaper_parent() -> Result<HWND> {
    // TEMPORARY startup diagnostics
    let diag_at = std::time::Instant::now();
    let attempt = crate::bootdiag::wallpaper_attempt();
    crate::bootdiag::mark(&format!("wallpaper_parent #{attempt} begin"));
    let result: Result<HWND> = (|| unsafe {
        let progman = FindWindowW(w!("Progman"), None);
        match &progman {
            Ok(h) => crate::bootdiag::mark(&format!("PROGMAN_FOUND hwnd={:?}", h.0)),
            Err(e) => crate::bootdiag::mark(&format!("PROGMAN_MISSING error={e}")),
        }
        let progman = progman?;
        let mut r = 0usize;
        let diag_send = std::time::Instant::now();
        let sent = SendMessageTimeoutW(progman, 0x052C, WPARAM(0xD), LPARAM(1), SMTO_NORMAL, 1000, Some(&mut r));
        crate::bootdiag::mark(&format!(
            "PROGMAN_0x052C result={} elapsed_ms={}",
            sent.0,
            diag_send.elapsed().as_millis()
        ));
        if let Ok(w) = FindWindowExW(progman, None, w!("WorkerW"), None) {
            mark_workerw("progman-child", w);
            return Ok(w);
        }
        let mut found = HWND::default();
        unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
            if FindWindowExW(h, None, w!("SHELLDLL_DefView"), None).is_ok() {
                if let Ok(w) = FindWindowExW(None, h, w!("WorkerW"), None) {
                    *(l.0 as *mut HWND) = w;
                }
            }
            TRUE
        }
        let _ = EnumWindows(Some(cb), LPARAM(&mut found as *mut _ as isize));
        if found.0.is_null() {
            crate::bootdiag::mark("WORKERW_MISSING");
            Err(Error::new(E_FAIL, "no desktop WorkerW found"))
        } else {
            mark_workerw("top-level-after-defview", found);
            Ok(found)
        }
    })();
    // TEMPORARY startup diagnostics
    match &result {
        Ok(h) => crate::bootdiag::mark(&format!("wallpaper_parent #{attempt}: ok hwnd={:?} ({} ms)", h.0, diag_at.elapsed().as_millis())),
        Err(e) => crate::bootdiag::mark(&format!("wallpaper_parent #{attempt}: failed: {e} ({} ms)", diag_at.elapsed().as_millis())),
    }
    result
}

/// True when explorer restarted and our parent is gone.
pub fn needs_reattach(parent: HWND) -> bool {
    unsafe { !IsWindow(parent).as_bool() }
}

fn rect_str(r: RECT) -> String {
    format!("{},{},{},{}", r.left, r.top, r.right, r.bottom)
}

/// Diagnostic-only: short identity (hwnd/pid/class/title) used for parent chains and z-order
/// neighbours. Reads state only; it never changes the window, its parent or its styles.
pub fn window_tag(h: HWND) -> String {
    if h.0.is_null() { return "none".into(); }
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut cls = [0u16; 64];
        let n = GetClassNameW(h, &mut cls).max(0) as usize;
        let class = String::from_utf16_lossy(&cls[..n]);
        let mut title = [0u16; 72];
        let tn = GetWindowTextW(h, &mut title).max(0) as usize;
        let title = String::from_utf16_lossy(&title[..tn]);
        format!("{:?}/pid{pid}/{class:?}/{title:?}", h.0)
    }
}

/// Diagnostic-only: identity plus visibility, style, cloak and geometry. No state is modified.
pub fn window_brief(h: HWND) -> String {
    if h.0.is_null() { return "none".into(); }
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let mut wr = RECT::default();
        let wr = GetWindowRect(h, &mut wr).map(|()| rect_str(wr)).unwrap_or_else(|_| "?".into());
        let mut client = RECT::default();
        let client = GetClientRect(h, &mut client).map(|()| {
            let mut origin = POINT { x: 0, y: 0 };
            if ClientToScreen(h, &mut origin).as_bool() {
                rect_str(RECT {
                    left: origin.x,
                    top: origin.y,
                    right: origin.x + client.right,
                    bottom: origin.y + client.bottom,
                })
            } else {
                rect_str(client)
            }
        }).unwrap_or_else(|_| "?".into());
        let mut cloaked = 0u32;
        let cloak_ok = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok();
        let cloaked = if cloak_ok { cloaked.to_string() } else { "?".into() };
        format!(
            "{} vis={} iconic={} cloaked={cloaked} style=0x{:08x} ex=0x{:08x} rect=({wr}) client_screen=({client})",
            window_tag(h),
            IsWindowVisible(h).as_bool(),
            IsIconic(h).as_bool(),
            style as u32,
            ex as u32,
        )
    }
}

/// Diagnostic-only: parent chain from `h` up to its real parent, plus the root owner.
pub fn window_chain(h: HWND) -> String {
    if h.0.is_null() { return "none".into(); }
    let mut parts = Vec::new();
    let mut cur = h;
    for _ in 0..8 {
        if cur.0.is_null() { break; }
        parts.push(window_tag(cur));
        let parent = unsafe { GetParent(cur) }.unwrap_or_default();
        if parent.0.is_null() || parent == cur { break; }
        cur = parent;
    }
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    format!("{} root={}", parts.join(" <- "), window_tag(root))
}

/// Diagnostic-only: direct z-order neighbours of a window.
pub fn window_z(h: HWND) -> String {
    if h.0.is_null() { return "none".into(); }
    let (prev, next) = unsafe {
        (
            GetWindow(h, GW_HWNDPREV).unwrap_or_default(),
            GetWindow(h, GW_HWNDNEXT).unwrap_or_default(),
        )
    };
    format!("prev={} next={}", window_tag(prev), window_tag(next))
}

/// Diagnostic-only: the window that hit-tests at a virtual-screen point.
pub fn window_at_point(x: i32, y: i32) -> String {
    window_tag(unsafe { WindowFromPoint(POINT { x, y }) })
}

/// Diagnostic-only: the strongest visibility proof available without a pixel capture.
/// Confirms `IsWindowVisible`, `WS_VISIBLE`, `DWMWA_CLOAKED == 0` and that every ancestor is
/// visible. Returns the reason when any check fails. This does **not** prove which pixels DWM
/// composited; it only rules out a hidden, styled-out or cloaked window.
pub fn visible_confirmed(h: HWND) -> (bool, String) {
    unsafe {
        if !IsWindow(h).as_bool() { return (false, "not a window".into()); }
        if !IsWindowVisible(h).as_bool() { return (false, "IsWindowVisible=false".into()); }
        if (GetWindowLongPtrW(h, GWL_STYLE) & WS_VISIBLE.0 as isize) == 0 {
            return (false, "WS_VISIBLE cleared".into());
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok() && cloaked != 0 {
            return (false, format!("cloaked={cloaked}"));
        }
        let mut cur = h;
        for _ in 0..8 {
            let parent = GetParent(cur).unwrap_or_default();
            if parent.0.is_null() { break; }
            if !IsWindowVisible(parent).as_bool() {
                return (false, format!("ancestor hidden {:?}", parent.0));
            }
            cur = parent;
        }
        (true, "IsWindowVisible+WS_VISIBLE+uncloaked+ancestors visible".into())
    }
}

/// Re-apply the current Windows wallpaper so the desktop repaints without us.
pub fn restore() {
    unsafe {
        let mut buf = [0u16; 520];
        let _ = SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, Some(buf.as_mut_ptr() as _), SPIF_SENDCHANGE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn null_parent_needs_reattach() {
        assert!(needs_reattach(HWND(std::ptr::null_mut())));
    }
}
