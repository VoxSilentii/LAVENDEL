//! Smart Occlusion Pause.
//! Stage 1: exact geometry — does the union of rectangles fully cover a work area?
//! Stage 2: an autonomous scanner that collects the rectangles of opaque top-level windows.
//! The scanner is not wired into `Probe` yet: it does no hooks, timers or threads of its own.
use std::collections::HashMap;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, RGN_ERROR};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetLayeredWindowAttributes, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS,
    LWA_ALPHA, LWA_COLORKEY, WS_EX_LAYERED,
};

fn width(r: &RECT) -> i64 { r.right as i64 - r.left as i64 }

fn height(r: &RECT) -> i64 { r.bottom as i64 - r.top as i64 }

/// Overlap of two rectangles, or `None` when they do not share a positive area.
/// Zero-width/height and inverted rectangles cover nothing and must not count.
fn intersection(a: RECT, b: RECT) -> Option<RECT> {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    let right = a.right.min(b.right);
    let bottom = a.bottom.min(b.bottom);
    (right > left && bottom > top).then_some(RECT { left, top, right, bottom })
}

/// Exact area of the union of rectangles, in square pixels.
/// Sweep line over the unique x edges; within each slab the y spans are merged.
/// `i128` keeps the multiplication safe even for absurd coordinates.
fn union_area(rects: &[RECT]) -> i128 {
    let mut xs: Vec<i32> = Vec::with_capacity(rects.len() * 2);
    for r in rects {
        xs.push(r.left);
        xs.push(r.right);
    }
    xs.sort_unstable();
    xs.dedup();

    let mut total: i128 = 0;
    for pair in xs.windows(2) {
        let (x0, x1) = (pair[0], pair[1]);
        let dx = (x1 as i64 - x0 as i64) as i128;
        if dx <= 0 { continue; }
        let mut spans: Vec<(i32, i32)> = rects
            .iter()
            .filter(|r| r.left <= x0 && r.right >= x1)
            .map(|r| (r.top, r.bottom))
            .collect();
        if spans.is_empty() { continue; }
        spans.sort_unstable();
        let (mut start, mut end) = spans[0];
        let mut covered: i128 = 0;
        for &(next_start, next_end) in &spans[1..] {
            if next_start > end {
                covered += (end as i64 - start as i64) as i128;
                start = next_start;
                end = next_end;
            } else if next_end > end {
                end = next_end;
            }
        }
        covered += (end as i64 - start as i64) as i128;
        total += dx * covered;
    }
    total
}

/// True only when `rects` cover every pixel of `work`.
/// Rectangles are clipped to `work`; empty, inverted and off-screen ones contribute nothing.
/// The comparison is exact, so a gap of even one pixel returns `false`.
#[allow(dead_code)] // stage 1: wired into `Probe` in a later stage
pub fn union_covers(work: RECT, rects: &[RECT]) -> bool {
    let (w, h) = (width(&work), height(&work));
    if w <= 0 || h <= 0 { return false; }
    let clipped: Vec<RECT> = rects.iter().filter_map(|&r| intersection(work, r)).collect();
    if clipped.is_empty() { return false; }
    union_area(&clipped) == (w as i128) * (h as i128)
}

// ---------------------------------------------------------------------------------------------
// Stage 2: the window scanner.
// All decisions are made by the pure `is_occluder` below; the unsafe part only reads the facts.
// ---------------------------------------------------------------------------------------------

/// How a window paints: only `No` and `Opaque` are provably opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layered {
    /// Not a layered window.
    No,
    /// `WS_EX_LAYERED` with `LWA_ALPHA` and alpha 255, no colour key.
    Opaque,
    /// `WS_EX_LAYERED` with alpha below 255: the desktop shows through.
    Translucent,
    /// `WS_EX_LAYERED` with a colour key: some pixels are holes.
    ColorKey,
    /// Layered but per-pixel alpha or an API failure: transparency cannot be ruled out.
    Unknown,
}

/// Windows that belong to the shell rather than to an application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellWindow { Other, Desktop, Taskbar }

#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowFacts {
    pid: u32,
    visible: bool,
    iconic: bool,
    cloaked: bool,
    own_process: bool,
    /// A window of the Windows screenshot tool: its snip overlay must not pause playback.
    /// Filled in only for windows that already pass `cheap_occluder`, so most windows never
    /// trigger a process executable lookup.
    snipping_tool: bool,
    shell: ShellWindow,
    layered: Layered,
    has_region: bool,
    rect: RECT,
}

/// A rectangle that encloses at least one pixel. Inverted and empty ones cannot occlude.
fn valid_rect(r: RECT) -> bool { r.right > r.left && r.bottom > r.top }

fn shell_kind(class: &str) -> ShellWindow {
    match class {
        "Progman" | "WorkerW" => ShellWindow::Desktop,
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => ShellWindow::Taskbar,
        _ => ShellWindow::Other,
    }
}

/// The cheap part of the filter: only window state, no process executable lookup.
fn cheap_occluder(f: &WindowFacts) -> bool {
    f.visible
        && !f.iconic
        && !f.cloaked
        && !f.own_process
        && f.shell == ShellWindow::Other
        && !f.has_region
        && matches!(f.layered, Layered::No | Layered::Opaque)
        && valid_rect(f.rect)
}

/// The whole filter, pure and testable: an occluder is visible, not minimized, not cloaked,
/// not ours, not the shell, has no non-rectangular region, is provably opaque and has area.
fn is_occluder(f: &WindowFacts) -> bool {
    cheap_occluder(f) && !f.snipping_tool
}

/// `DWMWA_CLOAKED` covers suspended UWP windows and windows on other virtual desktops.
/// When DWM cannot answer, the window is treated as cloaked: skipping it is safer than pausing
/// behind a window that may not be on screen.
unsafe fn is_cloaked(h: HWND) -> bool {
    let mut cloaked = 0u32;
    let ok = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok();
    !ok || cloaked != 0
}

/// Only a layered window that proves it is fully opaque may count.
/// `WS_EX_TRANSPARENT` is deliberately ignored: it is about hit-testing, not about pixels.
unsafe fn layered_state(h: HWND) -> Layered {
    let ex = GetWindowLongW(h, GWL_EXSTYLE);
    if ex & WS_EX_LAYERED.0 as i32 == 0 { return Layered::No; }
    let mut alpha = 0u8;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    if GetLayeredWindowAttributes(h, None, Some(&mut alpha), Some(&mut flags)).is_err() {
        // Per-pixel alpha (UpdateLayeredWindow) or an API failure: not provably opaque.
        return Layered::Unknown;
    }
    if flags.0 & LWA_COLORKEY.0 != 0 { return Layered::ColorKey; }
    if flags.0 & LWA_ALPHA.0 == 0 { return Layered::Unknown; }
    if alpha < 255 { Layered::Translucent } else { Layered::Opaque }
}

/// A window region makes the rectangle a bounding box, not the painted area.
/// `GetWindowRgnBox` returns `RGN_ERROR` (0) when there is no region or the query fails.
unsafe fn has_region(h: HWND) -> bool {
    let mut box_ = RECT::default();
    GetWindowRgnBox(h, &mut box_) != RGN_ERROR
}

/// Visible bounds, preferring DWM's extended frame (which excludes the invisible resize border),
/// falling back to `GetWindowRect` when DWM cannot answer.
unsafe fn window_bounds(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    let ok = DwmGetWindowAttribute(
        h,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut r as *mut RECT as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .is_ok();
    if ok { return Some(r); }
    let mut r = RECT::default();
    GetWindowRect(h, &mut r).ok().map(|_| r)
}

unsafe fn window_facts(h: HWND) -> WindowFacts {
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    let mut buf = [0u16; 64];
    let n = GetClassNameW(h, &mut buf).max(0) as usize;
    let class = String::from_utf16_lossy(&buf[..n]);
    WindowFacts {
        pid,
        visible: IsWindowVisible(h).as_bool(),
        iconic: IsIconic(h).as_bool(),
        cloaked: is_cloaked(h),
        own_process: pid == GetCurrentProcessId(),
        // Resolved lazily in the callback, after the cheap filters passed.
        snipping_tool: false,
        shell: shell_kind(&class),
        layered: layered_state(h),
        has_region: has_region(h),
        rect: window_bounds(h).unwrap_or_default(),
    }
}

/// State for the `EnumWindows` callback: the one window to leave out, the rectangles found, and
/// the screenshot-tool verdict per process (at most one executable lookup per PID per scan).
struct ScanState { skip: Option<HWND>, out: Vec<RECT>, snipping: HashMap<u32, bool> }

unsafe extern "system" fn enum_occluders(h: HWND, l: LPARAM) -> BOOL {
    // State travels through LPARAM, like `desktop::wallpaper_parent`; nothing here can panic.
    let state = &mut *(l.0 as *mut ScanState);
    // The existing foreground probe already classified this exact window as fullscreen, so the
    // Fullscreen rule owns it; it must not also feed the geometric Covered rule.
    if state.skip == Some(h) { return TRUE; }
    let mut facts = window_facts(h);
    // Only a window that can already occlude is worth resolving to an executable; this keeps the
    // per-window cost down for hidden, minimized, shell and non-opaque windows.
    if cheap_occluder(&facts) {
        let pid = facts.pid;
        facts.snipping_tool = *state.snipping.entry(pid).or_insert_with(|| {
            crate::pause::is_snipping_exe(&crate::pause::exe_of(pid).unwrap_or_default())
        });
        if is_occluder(&facts) { state.out.push(facts.rect); }
    }
    TRUE
}

/// Rectangles of all opaque top-level windows, in virtual-screen pixels, except `skip`.
/// The caller decides per monitor with `union_covers(monitor.work, &rects)`.
/// `skip` is the window the foreground probe already classified as fullscreen (`None` when there
/// is no such window). Skipping the whole window keeps its rectangle out of every monitor.
#[allow(dead_code)] // wired into `Probe`; kept callable without an exclusion
pub fn scan_occluders(skip: Option<HWND>) -> Vec<RECT> {
    let mut state = ScanState { skip, out: Vec::new(), snipping: HashMap::new() };
    unsafe { let _ = EnumWindows(Some(enum_occluders), LPARAM(&mut state as *mut _ as isize)); }
    state.out
}

/// P1g diagnostic-only: identities of exactly the windows that feed the Covered rule right now.
/// Uses the same filter as `scan_occluders`; called only on a raw Covered change during the first
/// 5 s, so it never becomes a steady-state scan or log source.
pub fn describe_occluders(skip: Option<HWND>) -> Vec<String> {
    struct DescState { skip: Option<HWND>, out: Vec<String>, snipping: HashMap<u32, bool> }
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let state = &mut *(l.0 as *mut DescState);
        if state.skip == Some(h) { return TRUE; }
        let mut facts = window_facts(h);
        if cheap_occluder(&facts) {
            let pid = facts.pid;
            facts.snipping_tool = *state.snipping.entry(pid).or_insert_with(|| {
                crate::pause::is_snipping_exe(&crate::pause::exe_of(pid).unwrap_or_default())
            });
            if is_occluder(&facts) {
                let r = facts.rect;
                state.out.push(format!(
                    "{} rect=({},{},{},{})",
                    crate::desktop::window_tag(h),
                    r.left, r.top, r.right, r.bottom
                ));
            }
        }
        TRUE
    }
    let mut state = DescState { skip, out: Vec::new(), snipping: HashMap::new() };
    unsafe { let _ = EnumWindows(Some(cb), LPARAM(&mut state as *mut _ as isize)); }
    state.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    fn work() -> RECT { r(0, 0, 1920, 1080) }

    #[test]
    fn one_rectangle_covers_the_work_area() {
        assert!(union_covers(work(), &[work()]));
        assert!(union_covers(work(), &[r(-10, -10, 1930, 1090)]), "a larger rectangle is clipped to the work area");
    }

    #[test]
    fn two_halves_cover_the_work_area() {
        assert!(union_covers(work(), &[r(0, 0, 960, 1080), r(960, 0, 1920, 1080)]));
    }

    #[test]
    fn a_four_cell_grid_covers_the_work_area() {
        let cells = [r(0, 0, 960, 540), r(960, 0, 1920, 540), r(0, 540, 960, 1080), r(960, 540, 1920, 1080)];
        assert!(union_covers(work(), &cells));
    }

    #[test]
    fn overlaps_do_not_leave_holes() {
        let rects = [r(0, 0, 1000, 1080), r(900, 0, 1920, 1080)];
        assert!(union_covers(work(), &rects));
        // A duplicate adds no area and must not change the answer.
        assert!(union_covers(work(), &[rects[0], rects[1], rects[0]]));
    }

    #[test]
    fn a_one_pixel_gap_is_not_coverage() {
        // Column x = 960 and row y = 540 stay uncovered.
        assert!(!union_covers(work(), &[r(0, 0, 960, 1080), r(961, 0, 1920, 1080)]));
        assert!(!union_covers(work(), &[r(0, 0, 1920, 540), r(0, 541, 1920, 1080)]));
    }

    #[test]
    fn partial_rectangles_do_not_cover() {
        assert!(!union_covers(work(), &[r(0, 0, 1919, 1080)]));
        assert!(!union_covers(work(), &[r(0, 0, 1920, 1079)]));
        assert!(!union_covers(work(), &[r(10, 10, 1910, 1070)]));
    }

    #[test]
    fn no_rectangles_do_not_cover() {
        assert!(!union_covers(work(), &[]));
    }

    #[test]
    fn rectangles_outside_the_work_area_do_not_cover() {
        assert!(!union_covers(work(), &[r(-200, -200, -1, -1)]));
        assert!(!union_covers(work(), &[r(1921, 0, 3000, 1080)]));
        // An outside rectangle must not hide a real gap.
        assert!(!union_covers(work(), &[r(0, 0, 960, 1080), r(961, 0, 1920, 1080), r(-500, 0, -1, 1080)]));
    }

    #[test]
    fn negative_coordinates_are_handled() {
        let w = r(-1920, -200, 0, 880);
        assert!(union_covers(w, &[r(-1920, -200, -960, 880), r(-960, -200, 0, 880)]));
        assert!(!union_covers(w, &[r(-1920, -200, -960, 880), r(-959, -200, 0, 880)]), "a one-pixel gap is still a gap");
    }

    #[test]
    fn empty_or_inverted_rectangles_do_not_cover() {
        assert!(!union_covers(work(), &[r(0, 0, 0, 1080)]));
        assert!(!union_covers(work(), &[r(0, 0, 1920, 0)]));
        assert!(!union_covers(work(), &[r(1920, 1080, 0, 0)]));
        // A zero-area rectangle cannot fill the one-pixel gap between two halves.
        assert!(!union_covers(work(), &[r(0, 0, 960, 1080), r(961, 0, 1920, 1080), r(960, 0, 960, 1080)]));
        let mut empty = work();
        empty.right = 0;
        assert!(!union_covers(empty, &[work()]), "an empty work area is never covered");
    }

    // ---- the scanner filter, tested without calling Win32 -------------------------------------

    fn facts() -> WindowFacts {
        WindowFacts {
            pid: 0,
            visible: true,
            iconic: false,
            cloaked: false,
            own_process: false,
            snipping_tool: false,
            shell: ShellWindow::Other,
            layered: Layered::No,
            has_region: false,
            rect: r(0, 0, 1920, 1080),
        }
    }

    #[test]
    fn a_normal_visible_opaque_window_is_an_occluder() {
        assert!(is_occluder(&facts()));
        // A window larger than the screen or partly off-screen is still a valid occluder;
        // `union_covers` clips it per monitor.
        assert!(is_occluder(&WindowFacts { rect: r(-100, -100, 2000, 1200), ..facts() }));
    }

    #[test]
    fn hidden_minimized_and_cloaked_windows_are_skipped() {
        assert!(!is_occluder(&WindowFacts { visible: false, ..facts() }), "hidden");
        assert!(!is_occluder(&WindowFacts { iconic: true, ..facts() }), "minimized");
        assert!(!is_occluder(&WindowFacts { cloaked: true, ..facts() }), "cloaked");
    }

    #[test]
    fn own_process_and_shell_windows_are_skipped() {
        assert!(!is_occluder(&WindowFacts { own_process: true, ..facts() }), "our own window");
        assert!(!is_occluder(&WindowFacts { shell: ShellWindow::Desktop, ..facts() }), "Progman/WorkerW");
        assert!(!is_occluder(&WindowFacts { shell: ShellWindow::Taskbar, ..facts() }), "taskbar");
    }

    #[test]
    fn the_screenshot_overlay_is_skipped() {
        assert!(!is_occluder(&WindowFacts { snipping_tool: true, ..facts() }), "snipping overlay");
    }

    #[test]
    fn shell_classes_are_recognised() {
        assert_eq!(shell_kind("Progman"), ShellWindow::Desktop);
        assert_eq!(shell_kind("WorkerW"), ShellWindow::Desktop);
        assert_eq!(shell_kind("Shell_TrayWnd"), ShellWindow::Taskbar);
        assert_eq!(shell_kind("Shell_SecondaryTrayWnd"), ShellWindow::Taskbar);
        assert_eq!(shell_kind("Chrome_WidgetWin_1"), ShellWindow::Other);
        assert_eq!(shell_kind(""), ShellWindow::Other);
    }

    #[test]
    fn only_confirmed_opaque_layered_windows_count() {
        assert!(!is_occluder(&WindowFacts { layered: Layered::Translucent, ..facts() }), "alpha < 255");
        assert!(!is_occluder(&WindowFacts { layered: Layered::ColorKey, ..facts() }), "colour key");
        assert!(!is_occluder(&WindowFacts { layered: Layered::Unknown, ..facts() }), "per-pixel alpha or API failure");
        assert!(is_occluder(&WindowFacts { layered: Layered::Opaque, ..facts() }), "alpha = 255, no colour key");
    }

    #[test]
    fn invalid_rectangles_are_skipped() {
        assert!(!is_occluder(&WindowFacts { rect: r(0, 0, 0, 1080), ..facts() }), "zero width");
        assert!(!is_occluder(&WindowFacts { rect: r(0, 0, 1920, 0), ..facts() }), "zero height");
        assert!(!is_occluder(&WindowFacts { rect: r(1920, 1080, 0, 0), ..facts() }), "inverted");
        assert!(!is_occluder(&WindowFacts { rect: RECT::default(), ..facts() }), "no bounds at all");
    }

    #[test]
    fn a_window_region_disqualifies_an_occluder() {
        assert!(!is_occluder(&WindowFacts { has_region: true, ..facts() }), "a region makes the rectangle a bounding box");
    }
}
