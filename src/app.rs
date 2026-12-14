//! The wallpaper process: one surface per monitor, frame pacing, auto-pause, config watch, tray.
use crate::bootstrap::BootstrapStill;
use crate::config::{self, Act, Config};
use crate::media::{self, Content};
use crate::monitors::{self, Monitor};
use crate::surface::Surface;
use crate::{desktop, frame_cache, gfx, gfx::Gfx, pause, tray};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::*;
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
    TIMER_ALL_ACCESS,
};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::*;

/// How long a freshly created video may wait for its first frame before a requested pause is
/// applied anyway. Local files normally present a frame within a few milliseconds.
const PRIME_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a hidden surface waits before retrying a Present that did not submit a frame. The
/// retry is driven by the existing frame loop; this only keeps a persistent failure (occluded
/// window, transient error) from spinning.
const SHOW_RETRY: Duration = Duration::from_millis(500);

/// Backoff for re-presenting a cache frame whose first `Present` did not submit it (normally
/// `DXGI_STATUS_OCCLUDED`). The pixels are still in the back buffer, so a retry is only another
/// `Present`: the JPEG is never decoded again. The first steps are one or two display frames, so a
/// short occlusion at logon is retried before the user notices a black desktop; the last step
/// backs off to 1 s so a persistent failure never becomes a busy Present loop.
const CACHE_RETRY: [Duration; 5] = [
    Duration::from_millis(16),
    Duration::from_millis(33),
    Duration::from_millis(66),
    Duration::from_millis(150),
    Duration::from_millis(1000),
];

/// Delay before the next retry of a cache frame. `failed` counts the attempts that did not submit.
fn cache_retry_delay(failed: u32) -> Duration {
    CACHE_RETRY[(failed as usize).min(CACHE_RETRY.len() - 1)]
}

/// A cache frame that stays occluded through this many Present retries (about 0.3 s with the
/// backoff above) is treated as a possible swapchain problem: the Surface is rebuilt a bounded
/// number of times. Present retries continue throughout, so the UI never waits on this.
const CACHE_RECOVERY_AFTER: u32 = 5;

/// How many times one screen may rebuild its swapchain while its cache frame stays occluded.
/// After this, only rate-limited Present retries remain: no endless surface recreation loop.
const CACHE_RECOVERY_LIMIT: u32 = 2;

/// Delay after the 1st and 2nd failed swapchain recovery. A third is never attempted.
const CACHE_RECOVERY_DELAY: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// Delay before retrying after `done` failed swapchain recoveries.
fn cache_recovery_delay(done: u32) -> Duration {
    CACHE_RECOVERY_DELAY[(done.saturating_sub(1) as usize).min(CACHE_RECOVERY_DELAY.len() - 1)]
}

/// Whether a pending cache frame should try a swapchain rebuild now. It needs enough failed
/// Present attempts to rule out a transient occlusion, a free recovery slot, and the backoff
/// deadline. Pure so the bound is tested without D3D.
fn cache_recovery_due(failed_presents: u32, recoveries_done: u32, now: Instant, next_at: Instant) -> bool {
    recoveries_done < CACHE_RECOVERY_LIMIT
        && failed_presents >= CACHE_RECOVERY_AFTER
        && now >= next_at
}

/// A burst of display/DPI notifications must settle before the monitor set is re-read. Without
/// this, a transient notification at logon can destroy a player that has not shown a frame yet.
const DISPLAY_DEBOUNCE: Duration = Duration::from_millis(200);

/// A continuous stream of display/DPI notifications must not postpone the check for ever: the
/// first event starts this hard deadline, and later events may move the check but never past it.
const DISPLAY_MAX_WAIT: Duration = Duration::from_millis(1000);

/// No-frame polling backoff. A screen with no ready frame starts at 4 ms and doubles to 33 ms;
/// a new frame, an MF readiness signal, a pause change or an urgent Present resets it. This is
/// only used while waiting, never added to an active video's own pacing.
const IDLE_BACKOFF: [Duration; 4] = [
    Duration::from_millis(4),
    Duration::from_millis(8),
    Duration::from_millis(16),
    Duration::from_millis(33),
];

/// A video saves one startup frame for the next run after it has played this long. The readback
/// is one-time and the disk write runs on a `frame-cache` thread.
const CACHE_SAVE_DELAY: Duration = Duration::from_secs(2);

/// The first decoded frame is accepted as the dedicated first-frame entry only when its
/// presentation timestamp is this close to the start of the source. Media Engine reports the
/// timestamp in 100 ns units; 2_500_000 is 250 ms, enough to absorb container start offsets and
/// B-frame reordering while rejecting any frame pulled later in normal playback.
const FIRST_FRAME_PTS_TOLERANCE_100NS: i64 = 2_500_000;

/// A matching sanity bound on the engine clock when the frame is pulled: a verified first frame is
/// still at the very beginning of playback, never seconds in (which would be a resume or a seek).
const FIRST_FRAME_POSITION_TOLERANCE_S: f64 = 2.0;

/// PTS check for the one first-frame candidate. A missing timestamp is `0`, which is inside the
/// window; anything later in the source is rejected rather than stored as the first frame.
fn first_frame_timestamp_ok(pts: i64) -> bool {
    pts.unsigned_abs() <= FIRST_FRAME_PTS_TOLERANCE_100NS as u64
}

/// Engine-clock check for the same candidate. Non-finite positions are rejected.
fn first_frame_position_ok(pos: f64) -> bool {
    pos.is_finite() && pos.abs() <= FIRST_FRAME_POSITION_TOLERANCE_S
}

/// `GUID_CONSOLE_DISPLAY_STATE`: 0 = off, 1 = on, 2 = dimmed.
const CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

/// Version-4 tray notifications for an icon activated with Enter. `NIN_SELECT` comes from the
/// `windows` crate; `NIN_KEYSELECT` is the next value and is not exported by that crate.
const NIN_KEYSELECT: u32 = 0x0401;

/// The notification payload is a DWORD. Only 0 means the display is off; 1 (on) and 2 (dimmed)
/// keep it on. A short payload is ignored rather than guessed.
fn display_off_from(data: &[u8]) -> Option<bool> {
    (data.len() >= 4).then(|| u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) == 0)
}

#[derive(Default)]
struct Events {
    display: bool,
    locked: Option<bool>,
    display_off: Option<bool>,
    tray_left: bool,
    tray_right: bool,
    tray_cmd: Option<tray::Cmd>,
    taskbar: bool,
}

thread_local! { static EV: RefCell<Events> = RefCell::new(Events::default()); }
static mut TASKBAR_CREATED: u32 = 0;
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

/// Keeps only one menu thread alive at a time and resets the flag on every exit path,
/// including a panic in the menu thread.
struct MenuGuard;
impl MenuGuard {
    fn acquire() -> Option<Self> {
        MENU_OPEN.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| MenuGuard)
    }
}
impl Drop for MenuGuard {
    fn drop(&mut self) { MENU_OPEN.store(false, Ordering::Release); }
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let set = |f: fn(&mut Events)| EV.with(|e| f(&mut e.borrow_mut()));
    match m {
        WM_CLOSE | WM_ENDSESSION => unsafe { PostQuitMessage(0) },
        WM_DISPLAYCHANGE => { set(|e| e.display = true); crate::bootdiag::display_event("WM_DISPLAYCHANGE"); }
        WM_DPICHANGED => { set(|e| e.display = true); crate::bootdiag::display_event("WM_DPICHANGED"); }
        WM_WTSSESSION_CHANGE if w.0 == WTS_SESSION_LOCK as usize => set(|e| e.locked = Some(true)),
        WM_WTSSESSION_CHANGE if w.0 == WTS_SESSION_UNLOCK as usize => set(|e| e.locked = Some(false)),
        WM_POWERBROADCAST if w.0 as u32 == PBT_POWERSETTINGCHANGE => {
            let p = l.0 as *const POWERBROADCAST_SETTING;
            if !p.is_null() {
                unsafe {
                    if (*p).PowerSetting == CONSOLE_DISPLAY_STATE && (*p).DataLength >= 4 {
                        let data = std::slice::from_raw_parts((*p).Data.as_ptr(), (*p).DataLength as usize);
                        if let Some(off) = display_off_from(data) {
                            EV.with(|e| e.borrow_mut().display_off = Some(off));
                        }
                    }
                }
            }
        }
        tray::WM_TRAY => match (l.0 as u32) & 0xFFFF {
            WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT => set(|e| e.tray_left = true),
            WM_RBUTTONUP | WM_CONTEXTMENU => set(|e| e.tray_right = true),
            _ => {}
        },
        tray::WM_TRAY_CMD => {
            if let Some(cmd) = tray::decode_cmd(w.0, l.0 as usize) {
                EV.with(|e| e.borrow_mut().tray_cmd = Some(cmd));
            }
        }
        // explorer restarted: tray icon and desktop parent must be re-made
        _ if m == unsafe { TASKBAR_CREATED } && m != 0 => set(|e| e.taskbar = true),
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    LRESULT(0)
}

/// One pending D3D11 recovery. `next` is `Some` while the first attempt or a retry is scheduled;
/// `attempts` counts consecutive failed attempts so the delay grows. `recreate_device` separates
/// a real device loss (which must build a new `Gfx`) from a partial surface set (which is repaired
/// on the current, healthy device).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Recovery {
    next: Option<Instant>,
    attempts: u32,
    recreate_device: bool,
}

impl Recovery {
    fn is_pending(&self) -> bool { self.next.is_some() }
    fn due(&self, now: Instant) -> bool { self.next.is_some_and(|t| now >= t) }

    /// Record a device loss. Only the first report schedules a recovery; a broken Present/tick
    /// path that keeps failing must not queue another one every frame. A pending surface-only
    /// retry is promoted to a device recovery and moved to the front of the queue; its surface
    /// attempt count is dropped so the device backoff starts from its own first failure.
    fn note_fault(&mut self, now: Instant) -> bool {
        if self.next.is_none() {
            self.recreate_device = true;
            self.next = Some(now + recovery_delay(0));
            return true;
        }
        if !self.recreate_device {
            self.promote_to_device(now);
            return true;
        }
        false
    }

    /// The device attempt did not end with a healthy device and usable surfaces.
    fn failed(&mut self, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        self.recreate_device = true;
        self.next = Some(now + recovery_delay(self.attempts));
    }

    /// A device loss discovered while only surfaces were being retried. The surface attempt
    /// count is a different failure mode and must not delay the device rebuild, so it is reset
    /// and the device attempt becomes due immediately.
    fn promote_to_device(&mut self, now: Instant) {
        self.attempts = 0;
        self.recreate_device = true;
        self.next = Some(now);
    }

    /// Some surfaces are missing on a healthy device: retry only the repair, never `Gfx::new`.
    fn retry_surfaces(&mut self, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        self.recreate_device = false;
        self.next = Some(now + recovery_delay(self.attempts));
    }

    /// A normal rebuild produced the full set: drop a pending surface retry (and its backoff),
    /// but leave a pending device recovery alone. A no-op when nothing surface-only is queued.
    fn clear_surface_retry(&mut self) {
        if self.next.is_some() && !self.recreate_device {
            self.next = None;
            self.attempts = 0;
        }
    }

    /// A new device and the full set of surfaces are confirmed healthy.
    fn succeeded(&mut self) { self.next = None; self.attempts = 0; self.recreate_device = true; }

    /// No monitors are connected, so there is nothing to draw on. Stop rebuilding the device;
    /// a display change or re-attach will call `rebuild` when the desktop comes back.
    fn idle(&mut self) { self.next = None; self.attempts = 0; self.recreate_device = true; }
}

/// Recovery delays in seconds: the first attempt is immediate, failures then back off, capped.
fn recovery_delay(attempt: u32) -> Duration {
    const DELAYS: [u64; 6] = [0, 1, 2, 5, 15, 30];
    Duration::from_secs(DELAYS[(attempt as usize).min(DELAYS.len() - 1)])
}

/// Delays between the initial `Gfx` attempts: 200, 400 and 800 ms. The whole budget is 1.4 s, so
/// a transient failure at logon is ridden out without delaying a normal start or retrying for ever.
fn initial_gfx_delay(attempt: u32) -> Option<Duration> {
    const DELAYS: [u64; 3] = [200, 400, 800];
    DELAYS.get(attempt as usize).map(|ms| Duration::from_millis(*ms))
}

/// Startup `Gfx` creation with a short, bounded retry. Only errors that can clear on their own
/// (see `gfx::is_transient_create_error`) are retried; a permanent one ends startup at once, and
/// the last error is returned once the delays are exhausted.
fn initial_gfx() -> Result<Gfx> {
    let mut attempt = 0u32;
    loop {
        match Gfx::new() {
            Ok(g) => return Ok(g),
            Err(e) if gfx::is_transient_create_error(e.code()) => {
                let Some(delay) = initial_gfx_delay(attempt) else { return Err(e); };
                log(&format!(
                    "gfx: transient startup error (attempt {}): {e}; retrying in {} ms",
                    attempt + 1,
                    delay.as_millis()
                ));
                std::thread::sleep(delay);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Drawing is paused only while a device recovery is pending. A surface-only retry must not
/// freeze the screens that are already healthy (or wake the loop on a stale `next_frame`).
fn should_draw(animating: bool, recovery: &Recovery) -> bool {
    animating && !(recovery.is_pending() && recovery.recreate_device)
}

/// Whether one batch of shell events needs a surface rebuild. `TaskbarCreated` only needs one if
/// our desktop parent is gone: the 2 s watchdog may already have re-attached, and a second full
/// rebuild would destroy the fresh surfaces and briefly show the desktop. Display/DPI events take
/// a separate, debounced path and rebuild only when the live monitor set really changed.
fn rebuild_due_to_events(taskbar: bool, parent_gone: bool) -> bool {
    taskbar && parent_gone
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryOutcome { Recovered, DeviceLost, Incomplete, NoSurfaces }

/// What one recovery attempt achieved. `expected` comes from the live monitor set; a healthy
/// device with only some of its surfaces is `Incomplete`, not a success. `NoSurfaces` means there
/// are no monitors at all; a live monitor set with zero surfaces is repairable and must not
/// recreate the device in a loop.
fn recovery_outcome(device_lost: bool, expected: usize, created: usize) -> RecoveryOutcome {
    if device_lost { RecoveryOutcome::DeviceLost }
    else if expected == 0 { RecoveryOutcome::NoSurfaces }
    else if created < expected { RecoveryOutcome::Incomplete }
    else { RecoveryOutcome::Recovered }
}

/// Record a device loss seen by a recovery attempt. A failed device attempt keeps the normal
/// device backoff; a loss found by a surface-only repair is promoted to an immediate device
/// retry without inheriting the surface attempt count.
fn note_device_lost(recovery: &mut Recovery, now: Instant, rebuilt_device: bool) {
    if rebuilt_device { recovery.failed(now); } else { recovery.promote_to_device(now); }
}

/// How much of the live monitor set a rebuild produced. `created < expected` means at least one
/// monitor has no complete screen: its `Surface` or its configured content failed, and the
/// missing monitor needs a repair pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rebuilt { expected: usize, created: usize }

/// After any ordinary rebuild (startup, display/config change, re-attach), queue a surface-only
/// repair when the monitor set is incomplete. This shares the D3D11 recovery queue, never
/// recreates `Gfx`, and leaves a pending device recovery untouched: that attempt will rebuild the
/// device and every surface by itself.
fn plan_surface_repair(recovery: &mut Recovery, now: Instant, rebuilt: Rebuilt) {
    if recovery.is_pending() && recovery.recreate_device { return; }
    if rebuilt.expected == 0 || rebuilt.created >= rebuilt.expected {
        recovery.clear_surface_retry();
    } else {
        recovery.retry_surfaces(now);
    }
}

/// A configured screen is complete only when its file produced content. A screen with no
/// configured file is an intentional blank and stays complete. An incomplete screen is left out
/// of `screens`, so `missing_monitors` and the existing surface-repair backoff retry it instead of
/// leaving a permanent blank.
fn screen_is_complete(configured: bool, has_content: bool) -> bool {
    !configured || has_content
}

/// The content a file change leaves on the screen: the replacement when it opened, the previous
/// player when the open failed, and nothing when the file was removed.
fn content_after_change<T>(old: Option<T>, file_present: bool, opened: Option<T>) -> Option<T> {
    if !file_present { None } else { opened.or(old) }
}

/// Indices into `live` for monitors that have no screen yet. `present` may contain duplicates;
/// a monitor is missing only when no entry matches its id.
fn missing_monitors(live: &[Monitor], present: &[String]) -> Vec<usize> {
    live.iter().enumerate()
        .filter(|(_, m)| !present.iter().any(|id| id == &m.id))
        .map(|(i, _)| i)
        .collect()
}

/// True when every existing screen still belongs to a live monitor at the same geometry, with no
/// duplicates. A missing monitor is fine — that is exactly what the incremental repair fills in.
fn screens_match(live: &[Monitor], screens: &[(String, RECT)]) -> bool {
    screens.iter().enumerate().all(|(i, (id, rect))| {
        !screens[..i].iter().any(|(other, _)| other == id)
            && live.iter().any(|m| m.id == *id && m.rect == *rect)
    })
}

/// True when the live monitor set is exactly the current screens: same count, and a one-to-one
/// match by id and rect. Order is irrelevant because screens are keyed by id. Unlike
/// `screens_match`, a missing, added or duplicated monitor is a change. A display notification
/// must use this before deciding to rebuild.
fn display_state_matches(live: &[Monitor], screens: &[(String, RECT)]) -> bool {
    if live.len() != screens.len() { return false; }
    live.iter().enumerate().all(|(i, m)| {
        !live[..i].iter().any(|other| other.id == m.id)
            && screens.iter().filter(|(id, _)| id == &m.id).count() == 1
            && screens.iter().any(|(id, rect)| id == &m.id && *rect == m.rect)
    })
}

/// A video whose player creation was deferred until its cache frame had a chance to be shown.
/// The `Opening` state machine lives here too, so the cold Media Foundation work can run one
/// stage per frame-loop pass: between stages the UI thread returns to its message pump. It is
/// still the UI/MTA thread that owns every COM object; nothing crosses a thread. There is
/// deliberately no timer: the task starts only when the cache frame is presented (or when there
/// was no cache frame to wait for).
struct MediaTask {
    /// The configured source path, kept for the last stale-task guard without touching the
    /// opening state.
    path: std::path::PathBuf,
    /// The staged player creation. Plain data plus the COM objects it currently owns, all used
    /// only on the UI thread.
    opening: media::Opening,
}

impl MediaTask {
    fn new(id: &str, path: &std::path::Path) -> MediaTask {
        let opening = media::Opening::new(id, path);
        MediaTask { path: opening.path().to_path_buf(), opening }
    }
}

struct Screen {
    mon: Monitor,
    /// Content first: the player (and its DXGI manager clone) must be released before the Surface
    /// whose swapchain belongs to the same device.
    content: Option<Content>,
    /// A video player that is not created yet, or is being created stage by stage. Populated at
    /// startup and in a repair so the Surface can show the cache frame first; the main loop then
    /// creates the Media Engine, advancing one stage per pass on the UI thread. It can own the
    /// DXGI manager clone and a partially built engine, so like `content` it must be released
    /// before the Surface whose swapchain belongs to the same device.
    pending_media: Option<MediaTask>,
    /// The GDI still that shows the cached frame while the D3D surface stays hidden. `Some` only
    /// until the first real video frame has been submitted; destroyed immediately after a
    /// successful handoff, and kept across failed/occluded handoff attempts.
    bootstrap: Option<BootstrapStill>,
    /// A real video frame is in the D3D back buffer but the handoff was not submitted yet. The
    /// frame loop retries Present without ticking the player, so the retained pixels are not
    /// overwritten by a newer frame while the surface is hidden.
    handoff_pending: bool,
    /// Number of handoff Present attempts that did not submit (diagnostic and backoff index).
    handoff_attempt: u32,
    surface: Surface,
    file: Option<String>,
    fit: media::fit::FitOpts,
    paused: bool,
    act: Act,
    /// Set for a newly created video until its first frame has been presented (or the wait
    /// expires). A pause requested meanwhile is held back so the player can draw that frame.
    priming: Option<Instant>,
    /// Whether the child window has been shown. New surfaces start hidden and become visible only
    /// after a real frame was submitted (`Present == S_OK`). Kept separate from `priming` so a
    /// screen that timed out while hidden can still appear when a later real frame arrives.
    visible: bool,
    /// A still whose `Present` did not submit the image. The frame loop retries it, but never
    /// shows the window before a submitted Present.
    still_retry: bool,
    /// Earliest time this screen may retry a failed/occluded Present. Videos also use it as a
    /// Present backoff; stills use it for the rate-limited retry. Never a busy loop.
    next_show_retry: Instant,
    /// A cache frame was blitted into the back buffer but its `Present` did not submit it (usually
    /// `DXGI_STATUS_OCCLUDED`). The pixels stay there; the frame loop re-presents them without
    /// decoding the JPEG again. Cleared only by a submitted Present, a new cache key, or a device
    /// loss, so a temporary occlusion never loses the frame.
    cache_pending: bool,
    /// Earliest time to retry the pending cache frame, and how many attempts have not submitted.
    cache_retry_at: Instant,
    cache_retry_attempt: u32,
    /// The decoded cache frame while it is still pending, so a bounded swapchain recovery can
    /// re-blit it without reading or decoding the cache file again. Dropped as soon as the frame
    /// is presented, invalidated, or the screen is replaced.
    cache_frame: Option<frame_cache::Frame>,
    /// Swapchain recovery for a cache frame that stays occluded. `attempt` is bounded by
    /// `CACHE_RECOVERY_LIMIT`; `at` is the backoff deadline for the next attempt; the flag makes
    /// the "limit reached" line appear exactly once per screen.
    cache_recovery_attempt: u32,
    cache_recovery_at: Instant,
    cache_recovery_limit_logged: bool,
    /// HW pacing: a vsync divisor when the refresh divides the target FPS, otherwise a timer
    /// deadline. SW screens never use these fields.
    hw_sync: u32,
    hw_timer: bool,
    frame_interval: Duration,
    next_present: Instant,
    /// False until the first HW frame after creation/resume has set the pacing clock.
    hw_started: bool,
    /// A cached previous-run video frame is currently shown; the first real frame replaces it.
    cache_active: bool,
    /// A cache write is due at this instant (one readback after the video has played a while).
    cache_save_at: Option<Instant>,
    /// The cache was written (or the one attempt failed); never retried for this screen.
    cache_saved: bool,
    /// Cache key of the current video + geometry, or `None` for a still / blank screen.
    cache_key: Option<u64>,
    /// Dedicated first-frame cache key for the same video + geometry. `Some` captures exactly one
    /// verified first frame per player; `None` for a still, blank screen, or unreadable source.
    first_key: Option<u64>,
    /// The one first-frame capture decision for this player has been made (stored or rejected).
    /// A later frame is never labelled first.
    first_saved: bool,
    /// No-frame retry level for this screen (see `idle_backoff`).
    idle_retry: u32,
    /// Bounded steady-state pacing sample for a hardware video, from its first real frame to
    /// 60 s (or an interrupting pause). Drops with the player; never a permanent per-frame trace.
    pace: Option<PaceWindow>,
    /// When the sample may start, once the startup-only probes and cache readback are done.
    pace_at: Option<Instant>,
}

/// The frame-cache lookup for one screen: the key plus the exact frame size the cache file must
/// contain. The size comes from `surface::size_for`, the same function `Surface::new` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachePlan { key: u64, first: u64, width: u32, height: u32 }

/// Everything needed to create one screen, computed before the WorkerW lookup. Building it does
/// no GPU, HWND or COM work, so its cache read can run in the background while the desktop parent
/// and the swapchain are set up.
struct ScreenPlan {
    mon: Monitor,
    sc: config::ScreenCfg,
    rect: RECT,
    size: (i32, i32),
    fit: media::fit::FitOpts,
    /// `Some` only for a video whose source metadata could be read; a still or blank screen has
    /// no startup frame.
    cache: Option<CachePlan>,
}

impl ScreenPlan {
    /// `origin` is the virtual-screen origin and `virt` its size, both read once per rebuild so
    /// the planned key and the created Surface cannot disagree about the desktop geometry.
    fn new(mon: Monitor, sc: config::ScreenCfg, origin: POINT, virt: (i32, i32), scale: f32) -> ScreenPlan {
        let rect = monitors::to_parent(mon.rect, origin);
        let size = crate::surface::size_for(rect, scale);
        let span = media::fit::span_for(mon.rect, (origin.x, origin.y), virt, scale);
        let fit = media::fit::FitOpts::from_cfg(&sc, scale, Some(span));
        let cache = sc.file.as_ref()
            .filter(|f| media::kind(f.as_path()) == Some("video"))
            .and_then(|f| cache_plan_now(f, &mon, size, &fit));
        ScreenPlan { mon, sc, rect, size, fit, cache }
    }
}

/// Build every screen's plan from one monitor snapshot and the current config. Bootstrap and the
/// first rebuild share this so the cache keys computed before `Gfx::new` are the same keys the
/// rebuild uses; no source file is read twice for a reusable preload.
fn screen_plans(cfg: &Config, mons: &[Monitor]) -> Vec<ScreenPlan> {
    let scale = cfg.quality.scale();
    let origin = monitors::virtual_origin();
    let virt = monitors::virtual_size();
    monitors::assign(mons, cfg)
        .into_iter()
        .map(|(mon, sc)| ScreenPlan::new(mon, sc, origin, virt, scale))
        .collect()
}

/// The ordinary rolling and dedicated first-frame keys for a video at `size` and `fit`. The source
/// metadata is read once here; every later key update goes through the same function.
fn planned_keys(
    f: &std::path::Path,
    mon: &Monitor,
    size: (i32, i32),
    fit: &media::fit::FitOpts,
) -> Option<(u64, u64)> {
    let meta = frame_cache::source_meta(f)?;
    let (width, height) = (size.0.max(1) as u32, size.1.max(1) as u32);
    Some((
        frame_cache::key(f, &meta, width, height, &mon.id, fit),
        frame_cache::first_key(f, &meta, width, height, &mon.id, fit),
    ))
}

/// The current cache lookup for a video at `size` and `fit`. Re-run just before the frame is used
/// so a source file that changed after planning is never represented by a stale frame.
fn cache_plan_now(
    f: &std::path::Path,
    mon: &Monitor,
    size: (i32, i32),
    fit: &media::fit::FitOpts,
) -> Option<CachePlan> {
    let (key, first) = planned_keys(f, mon, size, fit)?;
    let (width, height) = (size.0.max(1) as u32, size.1.max(1) as u32);
    Some(CachePlan { key, first, width, height })
}

/// What `ensure_preload` must do for one monitor. Pure so reuse and invalidation are testable
/// without threads or a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreloadAction {
    /// No file and nothing held: nothing to do.
    Idle,
    /// Start a background read.
    Start,
    /// The held read has the same key and size: keep it, never read again.
    Reuse,
    /// The held read no longer describes this monitor: drop it (and start over if a file remains).
    Invalidate,
}

fn preload_action(current: Option<CachePlan>, planned: Option<CachePlan>) -> PreloadAction {
    match (current, planned) {
        (None, None) => PreloadAction::Idle,
        (None, Some(_)) => PreloadAction::Start,
        (Some(a), Some(b)) if a == b => PreloadAction::Reuse,
        (Some(_), _) => PreloadAction::Invalidate,
    }
}

/// A background cache read: either still running or already finished and validated. The boolean is
/// the startup selection result: `true` means the dedicated first-frame entry was used.
enum PreloadState {
    Running(std::thread::JoinHandle<(frame_cache::Load, bool)>),
    Ready((frame_cache::Load, bool)),
}

struct Preloaded {
    plan: CachePlan,
    state: PreloadState,
}

impl Preloaded {
    /// Wait for the worker only when it is still running, then return its fully validated result
    /// and whether it came from the dedicated first-frame entry. A panicked worker is a silent
    /// cache miss, never a crash.
    fn take(self, id: &str) -> (frame_cache::Load, bool) {
        let plan = self.plan;
        let (load, first) = match self.state {
            PreloadState::Ready(result) => {
                crate::bootdiag::mark(&format!("CACHE_PRELOAD_TAKE_READY {id} {:016x} ready", plan.key));
                result
            }
            PreloadState::Running(handle) => {
                if handle.is_finished() {
                    crate::bootdiag::mark(&format!("CACHE_PRELOAD_TAKE_READY {id} {:016x} finished", plan.key));
                } else {
                    crate::bootdiag::mark(&format!("CACHE_PRELOAD_WAIT {id} {:016x}", plan.key));
                }
                handle.join().unwrap_or((frame_cache::Load::Miss, false))
            }
        };
        match &load {
            frame_cache::Load::Hit(f) => crate::bootdiag::mark(&format!(
                "CACHE_PRELOAD_READY {id} {:016x} {}x{} {}",
                plan.key, f.width, f.height, if first { "first" } else { "rolling" }
            )),
            frame_cache::Load::Miss => crate::bootdiag::mark(&format!("CACHE_PRELOAD_FAILED {id} {:016x} miss", plan.key)),
            frame_cache::Load::Invalid(why) => crate::bootdiag::mark(&format!("CACHE_PRELOAD_FAILED {id} {:016x} invalid ({why})", plan.key)),
        }
        (load, first)
    }
}

/// Start one background read. Only the filesystem, header parsing, checksum and (for a compact
/// frame) WIC decode run on the worker: no GPU, HWND or COM object leaves the main thread. There
/// is at most one worker per monitor with a video, so the thread count is bounded by the physical
/// monitor count.
fn start_preload_into(preload: &mut BTreeMap<String, Preloaded>, id: &str, plan: CachePlan) {
    crate::bootdiag::mark(&format!("CACHE_PRELOAD_START {id} {:016x} {}x{}", plan.key, plan.width, plan.height));
    let tag = format!("{id} {:016x}", plan.key);
    let handle = std::thread::spawn(move || {
        // Prefer the dedicated first frame; fall back to the ordinary rolling frame so startup
        // never regresses to a black screen.
        let (load, first) = frame_cache::load_startup(plan.first, plan.key, plan.width, plan.height);
        let what = match &load {
            frame_cache::Load::Hit(f) => format!(
                "hit {}x{} {}",
                f.width, f.height, if first { "first" } else { "rolling" }
            ),
            frame_cache::Load::Miss => "miss".into(),
            frame_cache::Load::Invalid(why) => format!("invalid ({why})"),
        };
        crate::bootdiag::mark(&format!("CACHE_PRELOAD_END {tag} {what}"));
        (load, first)
    });
    preload.insert(id.to_string(), Preloaded { plan, state: PreloadState::Running(handle) });
}

/// Start, keep or replace one monitor's preload according to its live plan.
fn ensure_preload_into(preload: &mut BTreeMap<String, Preloaded>, p: &ScreenPlan) {
    match preload_action(preload.get(&p.mon.id).map(|x| x.plan), p.cache) {
        PreloadAction::Idle => {}
        PreloadAction::Reuse => {
            let c = p.cache.expect("reuse needs a planned cache");
            crate::bootdiag::mark(&format!("CACHE_PRELOAD_REUSE {} {:016x}", p.mon.id, c.key));
        }
        PreloadAction::Start => {
            let c = p.cache.expect("start needs a planned cache");
            start_preload_into(preload, &p.mon.id, c);
        }
        PreloadAction::Invalidate => {
            if let Some(old) = preload.remove(&p.mon.id) {
                crate::bootdiag::mark(&format!("CACHE_PRELOAD_INVALIDATED {} {:016x}", p.mon.id, old.plan.key));
            }
            if let Some(c) = p.cache { start_preload_into(preload, &p.mon.id, c); }
        }
    }
}

/// Plan every screen's preload before the WorkerW lookup. Preloads for monitors that are gone
/// are dropped; matching ones are reused without touching the disk.
fn start_preloads_into(preload: &mut BTreeMap<String, Preloaded>, plans: &[ScreenPlan]) {
    for p in plans { ensure_preload_into(preload, p); }
    let mut gone = Vec::new();
    for id in preload.keys() {
        if !plans.iter().any(|p| &p.mon.id == id) { gone.push(id.clone()); }
    }
    for id in gone {
        if let Some(old) = preload.remove(&id) {
            crate::bootdiag::mark(&format!("CACHE_PRELOAD_INVALIDATED {id} {:016x}", old.plan.key));
        }
    }
}

/// Everything the startup bootstrap prepares before D3D11: the config, its mtime, and the cache
/// reads already running or finished. It contains no GPU, HWND or COM object.
struct Bootstrap {
    cfg: Config,
    cfg_mtime: Option<SystemTime>,
    preload: BTreeMap<String, Preloaded>,
}

/// Run config, monitor discovery, plan construction and cache preloads on one background thread
/// while the main thread creates the D3D11 device and the hidden host window. This is the whole
/// independent part of startup; the WorkerW lookup and every Surface still happen afterwards on
/// the UI thread.
fn bootstrap_preloads() -> Bootstrap {
    crate::bootdiag::mark("bootstrap begin");
    let diag_cfg = Instant::now();
    let cfg = config::load_or_keep(None);
    // Captured together with the config: a file changed while Gfx starts is still noticed by the
    // config watch instead of being hidden by a later mtime.
    let cfg_mtime = mtime();
    crate::bootdiag::mark_span("config load", diag_cfg);

    let diag_mons = Instant::now();
    let mons = monitors::list();
    crate::bootdiag::mark_span("bootstrap monitors::list", diag_mons);

    let diag_plans = Instant::now();
    let plans = screen_plans(&cfg, &mons);
    crate::bootdiag::mark_span("bootstrap plan", diag_plans);
    crate::bootdiag::mark(&format!("bootstrap plan ready: {} monitor(s)", plans.len()));

    let diag_preload = Instant::now();
    let mut preload = BTreeMap::new();
    start_preloads_into(&mut preload, &plans);
    crate::bootdiag::mark_span("bootstrap preload start", diag_preload);
    crate::bootdiag::mark(&format!("bootstrap end: {} preload(s) prepared", preload.len()));
    Bootstrap { cfg, cfg_mtime, preload }
}

/// P1g diagnostic-only: bounded window-visibility sample times (ms since `bootdiag::start`).
/// Spaced out so the first 5 s produce a handful of lines instead of a poll.
const VIS_PROBE_MS: [u128; 11] = [0, 200, 400, 600, 800, 1000, 1500, 2000, 3000, 4000, 5000];

/// P1g diagnostic-only: schedules the next sample relative to `bootdiag::start`, skips samples
/// already in the past (a slow startup must not cause a catch-up burst) and remembers the last
/// full description so an unchanged sample can be logged compactly.
struct VisTrace { next: Option<Instant>, step: usize, last: String }

impl VisTrace {
    fn new() -> Self { VisTrace { next: Some(Instant::now()), step: 0, last: String::new() } }

    fn deadline(&self) -> Option<Instant> { self.next }

    fn due(&self, now: Instant) -> bool { self.next.is_some_and(|t| now >= t) }

    fn advance(&mut self, now: Instant) {
        let now_ms = crate::bootdiag::ms();
        loop {
            self.step += 1;
            match VIS_PROBE_MS.get(self.step) {
                Some(&ms) if ms <= now_ms => continue,
                Some(&ms) => {
                    self.next = Some(now + Duration::from_millis((ms - now_ms) as u64));
                    return;
                }
                None => { self.next = None; return; }
            }
        }
    }
}

struct App {
    gfx: Gfx,
    hwnd: HWND,
    parent: HWND,
    cfg: Config,
    cfg_mtime: Option<SystemTime>,
    screens: Vec<Screen>,
    /// Reads in flight or finished for the next screen creation, keyed by monitor id. Lives in
    /// `App` so `screens.clear()` and a failed WorkerW lookup keep it for reuse.
    preload: BTreeMap<String, Preloaded>,
    locked: bool,
    /// The console display is off (power notification), separate from lock/sleep/monitor unplug.
    display_off: bool,
    probe: pause::Probe,
    ru: bool,
    /// Pending D3D11 device recovery and its backoff.
    recovery: Recovery,
    /// `draw_frame` saw a device-loss error; the main loop schedules the recovery.
    gfx_fault: bool,
    /// The last `tray::add` found or created a live icon; tip updates are sent only then.
    tray_shown: bool,
    /// A pause/unpause was applied; the main loop should draw immediately instead of waiting out
    /// a no-frame backoff.
    wake_now: bool,
    /// P1g diagnostic-only: bounded window-visibility samples for the first 5 s.
    vis: VisTrace,
}

/// Log lines are queued to one writer thread. The old implementation opened, appended and closed
/// the file on the calling thread; on a cold boot an antivirus filter could hold that close for
/// more than a second, freezing the first frame and the media start. The queue keeps the UI path
/// free of disk I/O and is bounded, so a stuck writer can never grow memory without limit.
enum LogMsg {
    Line(String),
    Shutdown,
}

struct LogWriter {
    tx: mpsc::SyncSender<LogMsg>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
    thread_id: std::thread::ThreadId,
}

static LOG_WRITER: OnceLock<Option<LogWriter>> = OnceLock::new();
static LOG_DROPPED: AtomicU64 = AtomicU64::new(0);

fn log_path() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_default().join("NJ-Wallpaper").join("log.txt")
}

/// The writer thread keeps the file open and flushes every line. Flushing here, not on the
/// caller, preserves the old on-disk durability while the caller only pays for a queue push.
fn log_writer_body(rx: mpsc::Receiver<LogMsg>) {
    use std::io::Write;
    let dir = log_path().parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let _ = std::fs::create_dir_all(&dir);
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(log_path()).ok();
    while let Ok(msg) = rx.recv() {
        match msg {
            LogMsg::Line(line) => {
                if let Some(f) = file.as_mut() {
                    let _ = writeln!(f, "{line}");
                    let _ = f.flush();
                }
            }
            LogMsg::Shutdown => break,
        }
    }
    if let Some(f) = file.as_mut() { let _ = f.flush(); }
    let dropped = LOG_DROPPED.swap(0, Ordering::AcqRel);
    if dropped > 0 {
        if let Some(f) = file.as_mut() {
            let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = writeln!(f, "{t} log: {dropped} line(s) dropped because the queue was full");
            let _ = f.flush();
        }
    }
}

fn log_writer() -> Option<&'static LogWriter> {
    LOG_WRITER.get_or_init(|| {
        // 8192 lines is far above the startup volume and still a hard memory bound.
        let (tx, rx) = mpsc::sync_channel(8192);
        match std::thread::Builder::new().name("log-writer".into()).spawn(move || log_writer_body(rx)) {
            Ok(handle) => {
                let thread_id = handle.thread().id();
                Some(LogWriter { tx, join: Mutex::new(Some(handle)), thread_id })
            }
            Err(_) => None,
        }
    }).as_ref()
}

/// Append one line through the writer thread. A full queue drops the line and counts it; the
/// writer reports the total at shutdown. A missing writer falls back to the old synchronous
/// append so diagnostics still work if the thread could not be created.
pub fn log(msg: &str) {
    let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = format!("{t} {msg}");
    let Some(writer) = log_writer() else {
        log_sync(&line);
        return;
    };
    match writer.tx.try_send(LogMsg::Line(line)) {
        Ok(()) => {}
        Err(mpsc::TrySendError::Full(_)) => {
            LOG_DROPPED.fetch_add(1, Ordering::Relaxed);
        }
        Err(mpsc::TrySendError::Disconnected(LogMsg::Line(line))) => log_sync(&line),
        Err(mpsc::TrySendError::Disconnected(LogMsg::Shutdown)) => {}
    }
}

fn log_sync(line: &str) {
    use std::io::Write;
    let dir = log_path().parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = writeln!(f, "{line}");
    }
}

/// Drain the queue and stop the writer. Called on normal exit and from the panic hook. Idempotent;
/// a second call finds no join handle. The blocking `send` is deliberate here: shutdown is not
/// the first-paint path, and every queued diagnostic must reach the file.
pub fn log_shutdown() {
    let Some(writer) = log_writer() else { return; };
    if std::thread::current().id() == writer.thread_id {
        // A panic inside the writer must not join itself. Its file flushes as the thread unwinds.
        return;
    }
    let _ = writer.tx.send(LogMsg::Shutdown);
    if let Ok(mut guard) = writer.join.lock() {
        if let Some(handle) = guard.take() { let _ = handle.join(); }
    }
}

/// Route panics through the same log and drain it before the process exits. The previous hook is
/// preserved so the normal panic output is not lost.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(&format!("panic: {info}"));
        log_shutdown();
        previous(info);
    }));
}

fn mtime() -> Option<SystemTime> { std::fs::metadata(config::path()).and_then(|m| m.modified()).ok() }

/// What a configuration change means for the existing surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookChange {
    /// Nothing visual changed (sound, language, pause rules, autostart): keep everything.
    None,
    /// Only look options changed on screens that already exist: keep each Surface.
    InPlace,
    /// Quality or the screen set changed: rebuild surfaces and players.
    Rebuild,
}

/// One screen's visual difference. `file` replaces the player; `look` only changes how the
/// current player is placed, so a still is redrawn and a video reads the new options on its
/// next tick.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScreenChange { id: String, file: bool, look: bool }

fn same_fit(a: &config::ScreenCfg, b: &config::ScreenCfg) -> bool {
    a.fit == b.fit && a.anchor == b.anchor && a.zoom == b.zoom && a.bg == b.bg && a.blur == b.blur
}

/// Compare the visual part of two configs. A changed file never needs a new surface, and a
/// changed fit option does not either: the existing screen re-renders with the new options.
fn look_change(a: &Config, b: &Config) -> LookChange {
    if a.quality != b.quality || a.screens.len() != b.screens.len() { return LookChange::Rebuild; }
    // The set of screens (keys) is part of the geometry contract: it must rebuild.
    if !a.screens.keys().eq(b.screens.keys()) { return LookChange::Rebuild; }
    let changed = a.screens.iter().any(|(id, sa)| {
        let sb = &b.screens[id];
        sa.file != sb.file || !same_fit(sa, sb)
    });
    if changed { LookChange::InPlace } else { LookChange::None }
}

/// The screens whose file or fit options changed; only meaningful for `LookChange::InPlace`.
fn screen_changes(a: &Config, b: &Config) -> Vec<ScreenChange> {
    a.screens.iter()
        .filter_map(|(id, old)| {
            let new = b.screens.get(id)?;
            let file = old.file != new.file;
            let look = !same_fit(old, new);
            (file || look).then(|| ScreenChange { id: id.clone(), file, look })
        })
        .collect()
}

#[cfg(test)]
mod looks_tests {
    use super::*;

    fn config_with_file(file: Option<&str>) -> Config {
        let mut c = Config::default();
        c.screens.insert("S".into(), config::ScreenCfg { file: file.map(std::path::PathBuf::from), ..Default::default() });
        c
    }

    #[test]
    fn a_file_change_reuses_the_surface() {
        let a = config_with_file(Some("a.mp4"));
        let mut b = a.clone();
        b.screens.get_mut("S").unwrap().file = Some("b.mp4".into());
        assert_eq!(look_change(&a, &b), LookChange::InPlace);
        assert_eq!(screen_changes(&a, &b), vec![ScreenChange { id: "S".into(), file: true, look: false }]);
    }

    #[test]
    fn a_fit_change_reuses_the_surface_too() {
        let a = config_with_file(Some("a.mp4"));
        let mut b = a.clone();
        b.screens.get_mut("S").unwrap().zoom = 150;
        assert_eq!(look_change(&a, &b), LookChange::InPlace);
        assert_eq!(screen_changes(&a, &b), vec![ScreenChange { id: "S".into(), file: false, look: true }]);
    }

    #[test]
    fn a_file_and_fit_change_can_still_reuse_the_surface() {
        let a = config_with_file(Some("a.mp4"));
        let mut b = a.clone();
        let sc = b.screens.get_mut("S").unwrap();
        sc.file = Some("b.mp4".into());
        sc.zoom = 150;
        assert_eq!(look_change(&a, &b), LookChange::InPlace);
        assert_eq!(screen_changes(&a, &b), vec![ScreenChange { id: "S".into(), file: true, look: true }]);
    }

    #[test]
    fn fit_options_stay_in_place_and_quality_rebuilds() {
        let a = config_with_file(None);
        for f in [|s: &mut config::ScreenCfg| s.zoom = 150, |s: &mut config::ScreenCfg| s.blur = true,
                  |s: &mut config::ScreenCfg| s.bg = "#112233".into(), |s: &mut config::ScreenCfg| s.anchor = config::Anchor::TopLeft,
                  |s: &mut config::ScreenCfg| s.fit = config::Fit::Fit] {
            let mut b = a.clone(); f(b.screens.get_mut("S").unwrap());
            assert_eq!(look_change(&a, &b), LookChange::InPlace);
        }
        let mut b = a.clone(); b.quality = config::Quality::High;
        assert_eq!(look_change(&a, &b), LookChange::Rebuild);
    }

    #[test]
    fn sound_change_keeps_everything() {
        let a = config_with_file(None);
        let mut b = a.clone(); b.screens.get_mut("S").unwrap().volume = Some(40);
        assert_eq!(look_change(&a, &b), LookChange::None);
        assert!(screen_changes(&a, &b).is_empty());
    }

    #[test]
    fn a_different_screen_set_rebuilds() {
        let a = config_with_file(None);
        let mut b = a.clone();
        b.screens.insert("T".into(), config::ScreenCfg::default());
        assert_eq!(look_change(&a, &b), LookChange::Rebuild);
    }

    #[test]
    fn same_length_but_different_screen_keys_rebuilds() {
        let a = config_with_file(None);
        let mut b = a.clone();
        b.screens.remove("S");
        b.screens.insert("T".into(), config::ScreenCfg::default());
        assert_eq!(look_change(&a, &b), LookChange::Rebuild);
    }
}

/// A pause is held back only while a fresh video still needs its first frame. Stopping the
/// player now would destroy a new HW engine before it transfers a frame and would stop the SW
/// tick before it ever reads one; both leave the new surface blank.
fn pause_held(priming: bool, want_pause: bool) -> bool { priming && want_pause }

/// A screen is marked paused only once the requested pause has really been applied. A hardware
/// pause may wait for the fade-out to reach silence, and the screen must keep ticking until then.
fn pause_confirmed(requested: bool, engine_paused: bool) -> bool { !requested || engine_paused }

/// The `set_paused` arguments for the state a screen had while priming. `None` means the video
/// must keep playing.
fn pause_when_primed(act: Act) -> Option<(bool, bool)> {
    (act >= Act::Pause).then_some((true, act == Act::Stop))
}

/// Priming ends as soon as the first real live frame has been presented. `FIRSTFRAMEREADY` is
/// still recorded by the player for diagnostics, but it arrives asynchronously and must not keep
/// the priming pacing bypass alive after a frame is already on screen.
fn prime_complete(priming: bool, presented: bool) -> bool {
    priming && presented
}

/// A missing or hardware-default refresh is treated as 60 Hz.
fn hw_refresh(refresh: u32) -> u32 { if (24..=1000).contains(&refresh) { refresh } else { 60 } }

/// Target HW FPS: the profile's value, never above the display refresh.
fn hw_target_fps(quality: config::Quality, refresh: u32) -> u32 {
    quality.fps().min(hw_refresh(refresh)).max(1)
}

/// HW present rhythm. When refresh is a multiple of the target, a larger `Present` interval is
/// exact and needs no timer. A non-divisible refresh uses a monotonic deadline with `Present(1)`.
fn hw_pace(quality: config::Quality, refresh: u32) -> (u32, Duration, bool) {
    let refresh = hw_refresh(refresh);
    let fps = hw_target_fps(quality, refresh);
    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let divisor = refresh / fps;
    // Present accepts sync intervals 1..=4. A larger exact divisor (e.g. 30 fps on 240 Hz)
    // must use a timer with Present(1) instead of the invalid Present(8).
    let timer = refresh % fps != 0 || divisor > 4;
    let sync = if timer { 1 } else { divisor.max(1) };
    (sync, interval, timer)
}

fn hw_due(now: Instant, next: Instant) -> bool { now >= next }

/// Advance a timer-paced deadline without bunching frames after a stall. The scheduled deadline
/// keeps the long-term rate; if it is already in the past, restart one full interval from now.
fn hw_next_deadline(scheduled: Instant, interval: Duration, now: Instant) -> Instant {
    let next = scheduled + interval;
    if next < now { now + interval } else { next }
}

/// `next_present` after a successful Present. While priming the source may deliver frames faster
/// than the target FPS and the deadline gate is bypassed, so an early Present must restart the
/// clock from the actual Present instead of advancing a chain of scheduled deadlines. After
/// priming the scheduled deadline keeps the long-term rate.
fn hw_present_deadline(priming: bool, timer: bool, started: bool, scheduled: Instant, interval: Duration, now: Instant) -> Instant {
    if timer && started && !priming { hw_next_deadline(scheduled, interval, now) } else { now + interval }
}

/// How long one steady-state pacing sample runs. Long enough to contain real playback, short
/// enough that the log gets a single aggregate line instead of a permanent per-frame trace.
const PACE_WINDOW: Duration = Duration::from_secs(60);

/// Start the sample this long after the first real frame. It skips the bounded P1g visibility
/// probes (the first 5 s) and the one cache readback, so their one-off work is not reported as a
/// steady-state pacing fault.
const PACE_WARMUP: Duration = Duration::from_secs(5);

/// Upper bound on stored intervals per window. 60 s at 60 fps needs 3600; the rest is headroom for
/// no-frame polls. Intervals beyond the cap are still counted, just not in the percentile.
const PACE_MAX_SAMPLES: usize = 4096;

/// TEMPORARY diagnostics: a gap between two successful ticks at least this long is a stall worth
/// one line. It is well above a 60 Hz frame and catches the pauses seen while a file copy runs.
const PACE_STALL: Duration = Duration::from_millis(50);

/// Minimum distance between two `PACE_STALL` lines for the same screen, so a long stall cannot
/// produce a line per frame.
const PACE_STALL_LOG: Duration = Duration::from_millis(500);

/// A bounded, aggregate-only frame-pacing sample for one video screen. It records the intervals
/// between successful ticks and submitted frames, the engine retrieval and transfer costs, the
/// `Present` duration, and gaps in the engine's presentation timestamps. Nothing is logged per
/// frame: one line is produced when the window closes.
///
/// `Present` duration is explicitly not treated as proof of display; it only measures the call.
struct PaceWindow {
    started: Instant,
    until: Instant,
    target: Duration,
    ticks: u32,
    frames: u32,
    misses: u32,
    last_tick: Option<Instant>,
    last_present: Option<Instant>,
    tick_gaps: Vec<u32>,
    frame_gaps: Vec<u32>,
    retrieval: Duration,
    transfer: Duration,
    present: Duration,
    retrieval_max: Duration,
    transfer_max: Duration,
    present_max: Duration,
    pts_prev: Option<i64>,
    pts_deltas: Vec<i64>,
    repeats: u32,
    /// TEMPORARY diagnostics: tick gaps at or above `PACE_STALL`, and when the last stall line was
    /// written so a persistent stall is not logged per frame.
    stalls: u32,
    last_stall_log: Option<Instant>,
}

impl PaceWindow {
    fn new(now: Instant, target: Duration) -> Self {
        PaceWindow {
            started: now,
            until: now + PACE_WINDOW,
            target,
            ticks: 0,
            frames: 0,
            misses: 0,
            last_tick: None,
            last_present: None,
            tick_gaps: Vec::with_capacity(PACE_MAX_SAMPLES),
            frame_gaps: Vec::with_capacity(PACE_MAX_SAMPLES),
            retrieval: Duration::ZERO,
            transfer: Duration::ZERO,
            present: Duration::ZERO,
            retrieval_max: Duration::ZERO,
            transfer_max: Duration::ZERO,
            present_max: Duration::ZERO,
            pts_prev: None,
            pts_deltas: Vec::with_capacity(PACE_MAX_SAMPLES),
            repeats: 0,
            stalls: 0,
            last_stall_log: None,
        }
    }

    /// The gap since the previous successful tick, measured before `on_tick` replaces it.
    fn tick_gap(&self, at: Instant) -> Option<Duration> {
        self.last_tick.map(|prev| at.saturating_duration_since(prev))
    }

    /// True when a stall at `gap` should be logged now. A short gap never logs; a persistent stall
    /// is limited to one line per `PACE_STALL_LOG`.
    fn stall_due(&mut self, at: Instant, gap: Duration) -> bool {
        if gap < PACE_STALL { return false; }
        if let Some(prev) = self.last_stall_log {
            if at.saturating_duration_since(prev) < PACE_STALL_LOG { return false; }
        }
        self.last_stall_log = Some(at);
        true
    }

    fn expired(&self, now: Instant) -> bool { now >= self.until }

    /// One successful video tick: the engine returned a frame and it was transferred.
    fn on_tick(&mut self, at: Instant, cost: media::video_hw::TickCost) {
        self.ticks += 1;
        if let Some(prev) = self.last_tick.replace(at) {
            let gap = at.saturating_duration_since(prev);
            if gap >= PACE_STALL { self.stalls += 1; }
            push_us(&mut self.tick_gaps, gap);
        }
        if cost.pts > 0 {
            if let Some(prev) = self.pts_prev {
                let delta = cost.pts - prev;
                if delta == 0 { self.repeats += 1; }
                else if delta > 0 { push_pts(&mut self.pts_deltas, delta); }
            }
            self.pts_prev = Some(cost.pts);
        }
        self.retrieval += cost.retrieval;
        self.transfer += cost.transfer;
        self.retrieval_max = self.retrieval_max.max(cost.retrieval);
        self.transfer_max = self.transfer_max.max(cost.transfer);
    }

    /// A tick that found no new frame. Counted only, so the report can explain poll overhead.
    fn on_miss(&mut self) { self.misses += 1; }

    /// A `Present` that returned `S_OK`, with the time the call itself took. The timestamp is the
    /// moment the call returned; a successful call still does not prove the pixels were scanned out.
    fn on_present(&mut self, at: Instant, cost: Duration) {
        self.frames += 1;
        if let Some(prev) = self.last_present.replace(at) { push_us(&mut self.frame_gaps, at - prev); }
        self.present += cost;
        self.present_max = self.present_max.max(cost);
    }

    /// The one aggregate line. `why` distinguishes a completed window from an early close.
    fn report(&self, screen: &str, why: &str) -> String {
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);
        let fps = self.frames as f64 / elapsed;
        let (f_avg, f_p95, f_max, f_bad) = gap_stats(&self.frame_gaps);
        let (t_avg, t_p95, t_max, t_bad) = gap_stats(&self.tick_gaps);
        let cadence = median(&self.pts_deltas);
        let (cadence_fps, skipped) = match cadence {
            Some(d) if d > 0 => (10_000_000.0 / d as f64, skipped_frames(&self.pts_deltas, d)),
            _ => (0.0, 0),
        };
        format!(
            "PACE {screen} ({why}) {elapsed:.1}s target={:.2}fps frames={} fps={fps:.2} | \
             interval avg={f_avg:.2}ms p95={f_p95:.2} max={f_max:.2} anomalies={f_bad} | \
             tick avg={t_avg:.2}ms p95={t_p95:.2} max={t_max:.2} anomalies={t_bad} misses={} | \
             retrieval avg={:.3}ms max={:.2} | transfer avg={:.3}ms max={:.2} | \
             present avg={:.2}ms max={:.2} | pts cadence={cadence_fps:.2}fps skipped={skipped} repeats={} stalls={}",
            1.0 / self.target.as_secs_f64(),
            self.frames,
            self.misses,
            avg_ms(self.retrieval, self.ticks),
            ms(self.retrieval_max),
            avg_ms(self.transfer, self.ticks),
            ms(self.transfer_max),
            avg_ms(self.present, self.frames),
            ms(self.present_max),
            self.repeats,
            self.stalls,
        )
    }
}

/// Store one interval in microseconds, capped in count and width.
fn push_us(v: &mut Vec<u32>, d: Duration) {
    if v.len() < PACE_MAX_SAMPLES { v.push(d.as_micros().min(u32::MAX as u128) as u32); }
}

fn push_pts(v: &mut Vec<i64>, d: i64) {
    if v.len() < PACE_MAX_SAMPLES { v.push(d); }
}

fn ms(d: Duration) -> f64 { d.as_secs_f64() * 1000.0 }

fn avg_ms(total: Duration, n: u32) -> f64 { if n == 0 { 0.0 } else { ms(total) / n as f64 } }

fn median(v: &[i64]) -> Option<i64> {
    if v.is_empty() { return None; }
    let mut s = v.to_vec();
    s.sort_unstable();
    Some(s[s.len() / 2])
}

/// End one screen's bounded pacing sample (window elapsed, pause, player replaced) and return the
/// single aggregate line. `None` when no sample is running. The read-cache and Media Engine
/// counters are appended so a line can be correlated without a second log write.
fn finish_pace(s: &mut Screen, why: &str) -> Option<String> {
    let line = s.pace.take().map(|p| p.report(&s.mon.id, why))?;
    Some(with_diag_context(line, &s.content))
}

/// Append the current read-cache and Media Engine counters to one aggregate line.
fn with_diag_context(mut line: String, content: &Option<Content>) -> String {
    line.push_str(" | ");
    line.push_str(&media::stream_cache::summary());
    if let Some(Content::Video(v)) = content {
        if let Some(events) = v.media_event_stats() {
            line.push_str(" | ");
            line.push_str(&events.summary());
        }
    }
    line
}

/// Interval aggregates in milliseconds. Anomalies are measured against the observed median cadence,
/// not the configured target: a 24 fps source under a 30 fps target is not a missed frame. Pure, so
/// the percentile and anomaly rules are tested without a player.
fn gap_stats(gaps: &[u32]) -> (f64, f64, f64, u32) {
    if gaps.is_empty() { return (0.0, 0.0, 0.0, 0); }
    let mut sorted = gaps.to_vec();
    sorted.sort_unstable();
    let sum: u64 = gaps.iter().map(|&g| g as u64).sum();
    let avg = sum as f64 / gaps.len() as f64 / 1000.0;
    let p95 = sorted[(gaps.len() * 95 / 100).min(gaps.len() - 1)] as f64 / 1000.0;
    let max = *sorted.last().unwrap() as f64 / 1000.0;
    let med = sorted[sorted.len() / 2] as f64;
    // 1.5x the median: one missing frame at a steady cadence, or a long UI block.
    let anomalies = gaps.iter().filter(|&&g| g as f64 > med * 1.5).count() as u32;
    (avg, p95, max, anomalies)
}

/// Frames the presented cadence skipped: a PTS delta of `1.5 * nominal` or more. The nominal is the
/// observed median delta, so intentional dropping under a lower target FPS is not reported as a
/// missed frame; only unexpected holes in the presented cadence are.
fn skipped_frames(deltas: &[i64], nominal: i64) -> u64 {
    if nominal <= 0 { return 0; }
    deltas.iter().filter_map(|&d| {
        if d >= nominal + nominal / 2 {
            let n = (d + nominal / 2) / nominal;
            Some(n.saturating_sub(1) as u64)
        } else {
            None
        }
    }).sum()
}

/// The only Present results the frame loop distinguishes. `S_OK` alone means the frame was
/// submitted; `DXGI_STATUS_OCCLUDED` is a positive status but the frame was *not* submitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentClass { Submitted, Occluded, DeviceLost, Failed }

/// Classify the raw `Present` HRESULT. `HRESULT::is_ok()` cannot be used: it maps every positive
/// status, including `DXGI_STATUS_OCCLUDED`, to success. Pure so the decision is tested without a
/// swapchain.
fn classify_present(hr: HRESULT) -> PresentClass {
    if hr == S_OK { PresentClass::Submitted }
    else if hr == DXGI_STATUS_OCCLUDED { PresentClass::Occluded }
    else if gfx::is_device_loss(hr) { PresentClass::DeviceLost }
    else { PresentClass::Failed }
}

/// What must happen to a cache frame whose `Present` just returned. `Presented` is the only state
/// in which the window may be shown; `Retry` keeps the pixels for the next attempt; `Drop` means
/// the device is gone, so the stale frame must never be shown (the existing recovery rebuilds it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheOutcome { Presented, Retry, Drop }

fn cache_present_outcome(class: PresentClass, device_lost: bool) -> CacheOutcome {
    if class == PresentClass::DeviceLost || device_lost { CacheOutcome::Drop }
    else if class == PresentClass::Submitted { CacheOutcome::Presented }
    else { CacheOutcome::Retry }
}

/// What the frame loop must do with a scheduled player on this pass. `WaitForCache` is the whole
/// point of P1d: while a valid cache frame has not been submitted, the blocking Media Engine
/// creation must not run. There is no timer that can bypass this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaGate { None, WaitForCache, Start }

fn media_gate(task: Option<&MediaTask>, cache_pending: bool) -> MediaGate {
    match task {
        None => MediaGate::None,
        Some(_) if cache_pending => MediaGate::WaitForCache,
        Some(_) => MediaGate::Start,
    }
}

/// A deferred video may start only when its cache frame is not pending. A cache miss has nothing
/// to wait for and keeps the old immediate start.
fn media_due(task: Option<&MediaTask>, cache_pending: bool) -> bool {
    media_gate(task, cache_pending) == MediaGate::Start
}

/// Media Foundation must not start while a GDI bootstrap still exists but is not visible: the
/// whole point of the still is to cover engine initialization. A failed still construction drops
/// the `Some` entirely and leaves the old cache path in charge.
fn bootstrap_media_ready(bootstrap: Option<&BootstrapStill>) -> bool {
    bootstrap.map_or(true, BootstrapStill::is_visible)
}

/// Take a due task, so one screen can start at most one player. A waiting task stays in place:
/// it is retried on every later pass until the cache frame is presented.
fn take_due_media(task: &mut Option<MediaTask>, cache_pending: bool) -> Option<MediaTask> {
    if media_due(task.as_ref(), cache_pending) { task.take() } else { None }
}

/// A scheduled player is still valid only while the screen's configured file is the same path.
/// A config change normally cancels it; this is the last guard against starting a stale task on a
/// screen that was reused.
fn media_task_current(task: &MediaTask, configured: Option<&std::path::Path>) -> bool {
    configured.is_some_and(|p| p == task.path.as_path())
}

/// A Media Engine may only be created on a healthy device and while no recovery owns the
/// surfaces: a start during a fault would either fail or bind the DXGI manager to a dead device.
fn media_start_allowed(recovery_pending: bool, gfx_fault: bool, device_lost: bool) -> bool {
    !(recovery_pending || gfx_fault || device_lost)
}

/// Rebuild the swapchain of one screen whose cache frame stays occluded, then re-blit the retained
/// pixels and present. The old Surface is replaced only after the new one exists and the pixels
/// were copied, so a failure leaves the previous present path intact. Returns the raw `Present`
/// result of the new swapchain; no JPEG is decoded and no other screen is touched.
fn recover_cache_surface(
    gfx: &Gfx,
    parent: HWND,
    scale: f32,
    s: &mut Screen,
) -> std::result::Result<(HRESULT, bool), String> {
    let Some(frame) = s.cache_frame.as_ref() else {
        return Err("the cache frame is no longer retained".into());
    };
    let rect = monitors::to_parent(s.mon.rect, monitors::virtual_origin());
    let next = Surface::new(gfx, parent, rect, scale).map_err(|e| e.to_string())?;
    if (next.size.0 as u32, next.size.1 as u32) != (frame.width, frame.height) {
        return Err(format!(
            "new surface {}x{} does not match the frame {}x{}",
            next.size.0, next.size.1, frame.width, frame.height
        ));
    }
    let dst = RECT { left: 0, top: 0, right: frame.width as i32, bottom: frame.height as i32 };
    next.blit(gfx, dst, &frame.pixels, frame.width * 4).map_err(|e| e.to_string())?;
    // The replacement window is created hidden, so it can hit the same hidden-window occlusion as
    // the first show: present with interval 0, show it and re-present the retained pixels if asked.
    let (hr, _, showed) = present_show_if_hidden(&next, 0, false, &s.mon.id);
    // Drop the old window/swapchain only now: until this line the old back buffer still holds the
    // pending frame, so a failed recovery can keep retrying it.
    s.surface = next;
    // `s.visible` describes the *new* window: hidden until this call managed to show it.
    s.visible = showed;
    Ok((hr, showed))
}

/// Drop the retained pixels and reset the swapchain-recovery state. Used whenever the frame is no
/// longer valid (presented, invalidated, or belonging to a lost device).
fn clear_cache_frame(s: &mut Screen) {
    s.cache_pending = false;
    s.cache_frame = None;
    s.cache_retry_attempt = 0;
    s.cache_recovery_attempt = 0;
    s.cache_recovery_at = Instant::now();
    s.cache_recovery_limit_logged = false;
}

/// Drop a GDI still that belongs to a wallpaper/fit that is being replaced. The normal `Drop`
/// destroys the child window and the DIB; this only makes the reason explicit and cancels a
/// pending handoff, so no old frame can reappear on the new content.
fn release_bootstrap(s: &mut Screen, why: &str) {
    if s.bootstrap.take().is_some() {
        crate::bootdiag::mark(&format!("BOOTSTRAP_GDI_RELEASE {} ({why})", s.mon.id));
    }
    s.handoff_pending = false;
    s.handoff_attempt = 0;
}

/// Whether one screen needs the frame loop. A pending cache frame is retried even while paused,
/// because nothing else would wake the loop for it.
fn cache_frame_needs_loop(cache_pending: bool, video_active: bool, still_pending: bool) -> bool {
    cache_pending || video_active || still_pending
}

/// The `Present` interval for one screen. A hidden surface must neither wait for vsync nor consume
/// the frame's vsync credit: it always presents with 0. `shown` is the global "a visible screen has
/// already waited for the display" flag.
fn present_sync(visible: bool, shown: bool, hw: bool, hw_sync: u32, sw_sync: u32) -> u32 {
    if !visible || shown { 0 } else if hw { hw_sync } else { sw_sync }
}

/// The first-show rule behind `present_show_if_hidden`: only a hidden window whose Present says
/// `Occluded` is shown and re-presented once. A submitted frame takes the old path (the caller
/// shows it after the Present); an already visible screen must never be re-shown on occlusion.
fn show_after_occluded(visible: bool, class: PresentClass) -> bool {
    !visible && class == PresentClass::Occluded
}

/// Whether the show-and-retry escape may leave the window visible. `Present` returning `S_OK` is
/// the only proof that the frame is on screen; every other result (still occluded, failed, device
/// lost) leaves the window without a submitted frame, which is exactly the black desktop seen at
/// sign-in while the compositor is not ready yet. Such a window is hidden again and the existing
/// backoff retries the same back buffer with another show-and-present attempt.
fn keep_shown_after_retry(class: PresentClass) -> bool {
    class == PresentClass::Submitted
}

/// Present a frame that is already in the back buffer and break the hidden-window / occluded
/// deadlock on the first show. A hidden HWND can itself make `Present` return
/// `DXGI_STATUS_OCCLUDED`, while the old order required a successful Present before showing the
/// window; that state could last until an unrelated event such as `WM_DISPLAYCHANGE`. The caller
/// guarantees the back buffer holds valid pixels, so when the window is hidden and the first
/// Present is occluded we show it without activating and present the same retained buffer once
/// more. The retry uses interval 0 because the window was hidden during the first call.
///
/// Returns the final raw result, its class, and whether this call left the window visible. The
/// window stays visible only when the retry actually submitted the frame. Any other final result
/// hides it again: showing did not make the frame reach the screen, so keeping the window
/// exposed would only turn a not-yet-composited desktop into a visible black Surface until the
/// next retry. The next attempt performs the same show+present escape, so the deadlock fix is
/// preserved.
fn present_show_if_hidden(surface: &Surface, sync: u32, visible: bool, label: &str) -> (HRESULT, PresentClass, bool) {
    let first = surface.present(sync);
    let mut class = classify_present(first);
    if !show_after_occluded(visible, class) {
        return (first, class, false);
    }
    // The pixels are still in the back buffer: showing the window and re-presenting is the fix.
    surface.show_no_activate();
    let again = surface.present(0);
    class = classify_present(again);
    if !keep_shown_after_retry(class) {
        surface.hide();
        crate::bootdiag::mark(&format!(
            "surface {label}: shown then hidden (retry hr=0x{:08x} {class:?})",
            again.0
        ));
        return (again, class, false);
    }
    crate::bootdiag::mark(&format!(
        "surface {label}: shown after occluded first present (retry hr=0x{:08x})",
        again.0
    ));
    (again, class, true)
}

/// The result of the GDI-to-D3D handoff. The back buffer keeps the first real frame in every
/// non-presented case, so a retry is another Present, never another tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandoffOutcome { Presented, Retry, DeviceLost }

/// Hide the visible still, expose the already-composed D3D back buffer, and present it. The
/// still is destroyed only inside the `Presented` branch, after `Present` returned exactly S_OK.
/// On occlusion/failure the surface is hidden again and the still is restored. On device loss the
/// still is restored too and the caller uses the existing recovery path; no second engine and no
/// second device are created here.
fn handoff_to_d3d(gfx: &Gfx, s: &mut Screen) -> HandoffOutcome {
    s.handoff_attempt = s.handoff_attempt.saturating_add(1);
    let attempt = s.handoff_attempt;
    let gdi_hwnd = s.bootstrap.as_ref().map(|b| b.hwnd()).unwrap_or_default();
    crate::bootdiag::mark(&format!(
        "HANDOFF_ATTEMPT {} attempt={attempt} gdi={:?} d3d={:?}",
        s.mon.id, gdi_hwnd.0, s.surface.hwnd.0
    ));
    if let Some(bootstrap) = s.bootstrap.as_mut() { bootstrap.hide(); }
    s.surface.show_no_activate();
    let hr = s.surface.present(0);
    let class = classify_present(hr);
    if class == PresentClass::Submitted && !gfx.is_lost() {
        s.visible = true;
        s.handoff_pending = false;
        // The successful Present above is the proof required before the still may be destroyed.
        crate::bootdiag::mark(&format!(
            "HANDOFF_OK {} attempt={attempt} hr=0x{:08x} ({} ms)",
            s.mon.id, hr.0, crate::bootdiag::ms()
        ));
        crate::bootdiag::first_present();
        s.bootstrap = None;
        return HandoffOutcome::Presented;
    }
    // Never leave a D3D window exposed without a submitted frame.
    s.surface.hide();
    s.visible = false;
    if let Some(bootstrap) = s.bootstrap.as_mut() { bootstrap.show(); }
    let restore_visible = s.bootstrap.as_ref().is_some_and(BootstrapStill::is_visible);
    let lost = class == PresentClass::DeviceLost || gfx.is_lost();
    let reason = if lost {
        "device lost"
    } else if class == PresentClass::Occluded {
        "occluded"
    } else {
        "not submitted"
    };
    crate::bootdiag::mark(&format!(
        "HANDOFF_FAIL {} attempt={attempt} reason={reason} hr=0x{:08x} gdi_restored={restore_visible}",
        s.mon.id, hr.0
    ));
    if lost {
        s.handoff_pending = false;
        HandoffOutcome::DeviceLost
    } else {
        // The first live frame stays in the back buffer; the caller retries Present after the
        // existing bounded backoff and does not tick the player meanwhile.
        s.handoff_pending = true;
        HandoffOutcome::Retry
    }
}

/// Post-handoff bookkeeping shared by the first attempt and every retry. The real frame is on
/// screen now, so the cache is no longer the visible source, the HW pacing clock starts, and the
/// held-back pause (if any) may finally apply. This deliberately mirrors the normal submitted
/// path; steady-state pacing is unchanged after this point.
fn complete_bootstrap_handoff(s: &mut Screen, priming: bool) {
    s.idle_retry = 0;
    if s.cache_active {
        s.cache_active = false;
        crate::bootdiag::mark(&format!("cache {}: real frame replaced cache", s.mon.id));
    }
    let hw = matches!(s.content.as_ref(), Some(Content::Video(media::Player::Hw(_))));
    if hw {
        let t = Instant::now();
        s.next_present = hw_present_deadline(priming, s.hw_timer, s.hw_started, s.next_present, s.frame_interval, t);
        s.hw_started = true;
    }
    let Some(Content::Video(v)) = &mut s.content else { return };
    if prime_complete(priming, true) {
        // TEMPORARY startup diagnostics: readiness no longer gates priming, so record when the
        // first presented live frame beat FIRSTFRAMEREADY (the window the old condition waited out).
        if !v.first_frame_ready() {
            crate::bootdiag::mark(&format!("PRIME_PRESENT_BEFORE_READY {}", s.mon.id));
        }
        if let (Some(created), Some(ready)) = (v.created_ms(), v.first_ready_ms()) {
            let now_ms = crate::bootdiag::ms();
            crate::bootdiag::mark(&format!(
                "MEDIA_FIRST_RENDERED {} (init_end->ready={} ms, ready->present={} ms)",
                s.mon.id,
                (ready as u128).saturating_sub(created as u128),
                now_ms.saturating_sub(ready as u128)
            ));
        }
        let held_pause = pause_when_primed(s.act);
        if hw && s.pace.is_none() && s.pace_at.is_none() && held_pause.is_none() {
            s.pace_at = Some(Instant::now() + PACE_WARMUP);
        }
        s.priming = None;
        if let Some((paused, stop)) = held_pause {
            v.set_paused(paused, stop);
            s.paused = paused;
        }
    }
}

/// Wake timeout in whole milliseconds, rounded up so a 16.667 ms deadline is not woken early
/// and immediately retried (a truncated 16 ms wait would busy-spin for the remainder).
fn wait_ms(d: Duration) -> u32 {
    d.as_nanos().div_ceil(1_000_000).min(INFINITE as u128 - 1) as u32
}

/// The relative due time for `SetWaitableTimer`, in 100 ns units: negative means relative. `None`
/// for a zero wait, which the caller must handle without arming a timer in the past.
fn timer_due_units(d: Duration) -> Option<i64> {
    let units = d.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64;
    (units > 0).then_some(-units)
}

/// The main loop's frame clock.
///
/// `MsgWaitForMultipleObjects` rounds its timeout up to the system timer tick. Without a
/// `timeBeginPeriod`, that tick is ~15.6 ms: a 16.7 ms frame wait becomes 31.25 ms and a 33.3 ms
/// wait alternates between 31.25 and 46.875 ms. The display then holds every frame for an
/// irregular number of refreshes even though `Present(1)` waits for the correct vsync — the visible
/// judder. A high-resolution waitable timer gives the same message pump a ~1 ms deadline without
/// raising the timer resolution process-wide. If it cannot be created, `wait_ms` keeps the old
/// behaviour.
struct FrameTimer { handle: Option<HANDLE> }

impl FrameTimer {
    fn new() -> Self {
        unsafe {
            let handle = CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
            .ok();
            FrameTimer { handle }
        }
    }

    /// Wait for the message queue or `d`, whichever comes first.
    fn wait(&self, d: Duration) {
        let Some(h) = self.handle else {
            unsafe { MsgWaitForMultipleObjects(None, false, wait_ms(d), QS_ALLINPUT); }
            return;
        };
        let Some(due) = timer_due_units(d) else {
            // A zero wait cannot arm a relative timer; only poll the queue.
            unsafe { MsgWaitForMultipleObjects(None, false, 0, QS_ALLINPUT); }
            return;
        };
        if unsafe { SetWaitableTimer(h, &due, 0, None, None, false) }.is_err() {
            // Never wait INFINITE on a timer that was not armed.
            unsafe { MsgWaitForMultipleObjects(None, false, wait_ms(d), QS_ALLINPUT); }
            return;
        }
        unsafe { MsgWaitForMultipleObjects(Some(&[h]), false, INFINITE, QS_ALLINPUT); }
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() { unsafe { let _ = CloseHandle(h); } }
    }
}

/// No-frame retry delay: 4, 8, 16, 33 ms, then 33 ms. Pure so it is tested without a player.
fn idle_backoff(attempt: u32) -> Duration {
    IDLE_BACKOFF[(attempt as usize).min(IDLE_BACKOFF.len() - 1)]
}

/// The next retry level. A new frame resets to zero; otherwise the delay grows and caps.
fn idle_after(attempt: u32, frame: bool) -> u32 {
    if frame { 0 } else { attempt.saturating_add(1) }
}

/// The loop's next wake: the usual frame/config cadence, or an early Covered reveal confirmation
/// when one is pending. `next_probe` is the ordinary one-second deadline; `next_check` only exists
/// while a covered -> open transition is waiting for `REVEAL_DELAY`.
fn loop_wake(animating: bool, next_frame: Instant, next_cfg: Instant, next_probe: Instant, next_check: Option<Instant>, next_recovery: Option<Instant>) -> Instant {
    let probe = next_check.map_or(next_probe, |t| t.min(next_probe));
    let base = if animating { next_frame.min(next_cfg).min(probe) } else { next_cfg.min(probe) };
    next_recovery.map_or(base, |t| base.min(t))
}

/// The ordinary probe is due, or the pending reveal confirmation has reached its deadline.
fn probe_due(now: Instant, next_probe: Instant, next_check: Option<Instant>) -> bool {
    now >= next_probe || next_check.is_some_and(|t| now >= t)
}

/// Next debounced display check. `cap` is the hard deadline set by the first event of a burst;
/// `None` starts a new burst. Later events move the deadline but never past the cap.
fn display_deadline(event_now: Instant, cap: Option<Instant>) -> (Instant, Instant) {
    let cap = cap.unwrap_or(event_now + DISPLAY_MAX_WAIT);
    ((event_now + DISPLAY_DEBOUNCE).min(cap), cap)
}

impl App {
    /// Schedule the first recovery for a loss noticed by the render path. Repeated faults are
    /// ignored so the frame retry cannot queue more than one recovery.
    fn schedule_gfx_recovery(&mut self, now: Instant, why: &str) {
        if self.recovery.note_fault(now) {
            log(&format!("gfx: device lost ({why}); recovery scheduled"));
        }
    }

    /// Periodic health check on the existing 500 ms config tick. This catches a device that died
    /// while `HwPlayer::tick` returned false before Present, or while every screen was paused.
    fn check_gfx(&mut self, now: Instant) {
        if self.gfx.is_lost() { self.schedule_gfx_recovery(now, "health check"); }
    }

    /// One recovery attempt: either rebuild the device and all surfaces, or (for a partial set)
    /// repair only the missing surfaces on the current healthy device. Only called when the
    /// pending deadline is due.
    fn recover_gfx(&mut self) {
        let now = Instant::now();
        if !self.recovery.due(now) { return; }

        // A device loss found while only surfaces were being retried is promoted before the
        // attempt, so the surface attempt count cannot slow the device rebuild down.
        if !self.recovery.recreate_device && self.gfx.is_lost() {
            self.recovery.promote_to_device(now);
        }

        // A device loss needs a new Gfx. A surface-only retry keeps the healthy device, so the
        // existing screens and their video positions are left alone.
        let rebuild_device = self.recovery.recreate_device;
        if rebuild_device {
            // Content first: Media Engine, Aux and the DXGI device manager clones must go before
            // the Surfaces and the device they came from. Then the swapchains and child windows.
            self.cancel_all_pending_media("device recovery");
            for s in &mut self.screens { s.content = None; }
            self.screens.clear();

            self.gfx = match Gfx::new() {
                Ok(g) => g,
                Err(e) => {
                    log(&format!("gfx recovery: new device failed: {e}"));
                    self.recovery.failed(Instant::now());
                    return;
                }
            };
        }

        let rebuilt = if rebuild_device { self.rebuild() } else { self.repair_screens() };
        match recovery_outcome(self.gfx.is_lost(), rebuilt.expected, rebuilt.created) {
            RecoveryOutcome::Recovered => {
                self.probe_pause();
                self.recovery.succeeded();
                log(&format!("gfx recovery: {}/{} screen(s), warp={}", rebuilt.created, rebuilt.expected, self.gfx.is_warp()));
            }
            RecoveryOutcome::DeviceLost => {
                log("gfx recovery: the new device was lost again");
                note_device_lost(&mut self.recovery, Instant::now(), rebuild_device);
            }
            RecoveryOutcome::Incomplete => {
                // Keep the healthy screens running and retry only the missing surfaces.
                self.probe_pause();
                self.recovery.retry_surfaces(Instant::now());
                log(&format!("gfx recovery: {}/{} screen(s); retrying the missing surfaces", rebuilt.created, rebuilt.expected));
            }
            RecoveryOutcome::NoSurfaces => {
                // No monitors to draw on. Do not recreate Gfx in a loop; a display change or
                // re-attach will rebuild when the desktop comes back.
                log("gfx recovery: no monitors to draw on; waiting for the desktop");
                self.recovery.idle();
            }
        }
    }

    /// Ordinary rebuild used by startup, display/config changes and re-attach. A partial result
    /// schedules the shared surface-only repair; the D3D11 device is never touched here.
    fn rebuild_and_track(&mut self, now: Instant) {
        let rebuilt = self.rebuild();
        plan_surface_repair(&mut self.recovery, now, rebuilt);
    }

    /// Remove and finish one monitor's preload, but only if it still matches the live plan. The
    /// caller has already re-read the source metadata; a mismatched frame is dropped unseen.
    fn take_preload(&mut self, id: &str, plan: CachePlan) -> Option<(frame_cache::Load, bool)> {
        let held = self.preload.remove(id)?;
        if held.plan != plan {
            crate::bootdiag::mark(&format!("CACHE_PRELOAD_INVALIDATED {id} {:016x}", held.plan.key));
            return None;
        }
        Some(held.take(id))
    }

    fn rebuild(&mut self) -> Rebuilt {
        // Release players before their surfaces; a new video binds the manager lazily.
        self.cancel_all_pending_media("rebuild");
        for s in &mut self.screens { s.content = None; }
        self.screens.clear();
        // TEMPORARY startup diagnostics
        let diag_mons = Instant::now();
        let mons = monitors::list();
        crate::bootdiag::mark_span("monitors::list", diag_mons);
        let expected = mons.len();
        // TEMPORARY startup diagnostics
        let diag_rebuild = crate::bootdiag::rebuild_started();
        // Plan first and start/reuse the cache reads before the WorkerW lookup: the reads overlap
        // the parent search and Surface creation, and a failed lookup keeps them for the next
        // rebuild. A preload prepared by the bootstrap matches this plan and is reused, not read
        // again; changed geometry/fit/file invalidates it through the normal `PreloadAction`.
        let plans = screen_plans(&self.cfg, &mons);
        start_preloads_into(&mut self.preload, &plans);
        self.parent = match desktop::wallpaper_parent() {
            Ok(p) => p,
            Err(e) => { log(&format!("no desktop parent: {e}")); crate::bootdiag::rebuild_failed(diag_rebuild, expected); return Rebuilt { expected, created: 0 }; }
        };
        for plan in plans {
            self.spawn_screen(plan);
        }
        let created = self.screens.len();
        log(&format!("rebuilt: {created}/{expected} screen(s), quality {:?}, warp={}", self.cfg.quality, self.gfx.is_warp()));
        // TEMPORARY startup diagnostics
        crate::bootdiag::rebuild_finished(diag_rebuild, created, expected);
        Rebuilt { expected, created }
    }

    /// Create one planned screen's child window, swapchain and content, then push it. `false`
    /// means the Surface or the configured content could not be created; the monitor stays
    /// missing and a repair pass retries it with the existing backoff. A screen with no configured
    /// file is an intentional blank and is still pushed.
    fn spawn_screen(&mut self, plan: ScreenPlan) -> bool {
        let ScreenPlan { mon, sc, rect, size, fit, .. } = plan;
        let video_file = sc.file.as_ref().filter(|f| media::kind(f.as_path()) == Some("video"));

        // Load and validate the cache before any window exists. A GDI still can then be shown
        // before the D3D surface is created, so the first image does not depend on a successful
        // `Present`. The lookup is otherwise identical to the old path (same keys, same preload,
        // same first/rolling preference).
        let mut cache_key = None;
        let mut first_key = None;
        let mut cache_active = false;
        // A cache frame whose first Present did not submit it stays in the back buffer and is
        // retried by the frame loop; it is never decoded again. This is only used on the fallback
        // path where GDI could not own the still.
        let mut cache_pending = false;
        let mut cache_retry_at = Instant::now();
        let mut cache_retry_attempt = 0u32;
        let mut visible = false;
        // A validated hit is kept here until the content is known to work: if the content fails,
        // the repair pass reuses the frame instead of reading the file again.
        let mut pending: Option<(CachePlan, frame_cache::Load, bool)> = None;
        if let Some(f) = video_file {
            // The plan was built before the WorkerW lookup; the source file may have changed since.
            // Re-read the (cheap) metadata and only use a frame that still matches it.
            let fresh = cache_plan_now(f, &mon, size, &fit);
            if fresh.is_none() {
                if let Some(old) = self.preload.remove(&mon.id) {
                    crate::bootdiag::mark(&format!("CACHE_PRELOAD_INVALIDATED {} {:016x}", mon.id, old.plan.key));
                }
            }
            if let Some(c) = fresh {
                cache_key = Some(c.key);
                first_key = Some(c.first);
                crate::bootdiag::mark(&format!("cache {}: lookup begin", mon.id));
                let (mut load, mut cache_is_first) = match self.take_preload(&mon.id, c) {
                    Some(pair) => pair,
                    // No usable preload (cache disabled, file changed, or none started): the
                    // existing synchronous path keeps the behaviour identical, still preferring
                    // the dedicated first frame over the rolling one.
                    None => frame_cache::load_startup(c.first, c.key, c.width, c.height),
                };
                // Waiting for the worker (or reading synchronously) can take time; re-check once
                // more so a file that changed during the wait is never shown as its old frame.
                // A mismatch is a silent miss, exactly like any other cache failure.
                let current = cache_plan_now(f, &mon, size, &fit);
                if current != Some(c) {
                    if let Some(x) = current { cache_key = Some(x.key); first_key = Some(x.first); }
                    crate::bootdiag::mark(&format!("CACHE_PRELOAD_INVALIDATED {} {:016x}", mon.id, c.key));
                    load = frame_cache::Load::Miss;
                    cache_is_first = false;
                }
                match &load {
                    frame_cache::Load::Hit(frame) => {
                        crate::bootdiag::mark(&format!("cache {}: hit {}x{}", mon.id, frame.width, frame.height));
                        if cache_is_first {
                            crate::bootdiag::mark(&format!("CACHE_FIRST_FRAME_PREVIEW {} {:016x}", mon.id, c.first));
                        }
                    }
                    frame_cache::Load::Miss => crate::bootdiag::mark(&format!("cache {}: miss", mon.id)),
                    frame_cache::Load::Invalid(why) => crate::bootdiag::mark(&format!("cache {}: invalid ({why})", mon.id)),
                }
                crate::bootdiag::mark(&format!("cache {}: lookup end", mon.id));
                if matches!(&load, frame_cache::Load::Hit(_)) {
                    pending = Some((c, load, cache_is_first));
                }
            }
        }

        // GDI still first: it is visible before D3D exists, then the hidden Surface is placed
        // directly above it. Media Foundation is allowed to start only after this still is shown;
        // the D3D surface stays hidden until the first real frame is ready for handoff.
        let mut bootstrap = None;
        let gdi_supported = crate::bootstrap::gdi_still_supported(self.parent);
        if let Some((_, frame_cache::Load::Hit(frame), _)) = pending.as_ref() {
            if !gdi_supported {
                crate::bootdiag::mark(&format!(
                    "BOOTSTRAP_GDI_SKIP {} (shell composites via DirectComposition; D3D cached frame used instead)",
                    mon.id
                ));
            } else if (frame.width, frame.height) == (size.0.max(1) as u32, size.1.max(1) as u32) {
                match BootstrapStill::new(self.parent, rect, frame.width, frame.height, &frame.pixels) {
                    Ok(b) => { bootstrap = Some(b); cache_active = true; }
                    Err(e) => { log(&format!("bootstrap {}: {e}", mon.id)); }
                }
            } else {
                crate::bootdiag::mark(&format!(
                    "BOOTSTRAP_GDI_SKIP {} cached {}x{} != surface {}x{}",
                    mon.id, frame.width, frame.height, size.0, size.1
                ));
            }
        }

        // The Surface is created hidden, exactly as before. Its first real frame may only be shown
        // through the handoff below when a GDI still exists.
        let diag_surface = Instant::now();
        let surface = match Surface::new(&self.gfx, self.parent, rect, self.cfg.quality.scale()) {
            Ok(s) => { crate::bootdiag::mark(&format!("surface {}: created ({} ms)", mon.id, diag_surface.elapsed().as_millis())); s }
            Err(e) => {
                crate::bootdiag::mark(&format!("surface {}: failed: {e} ({} ms)", mon.id, diag_surface.elapsed().as_millis()));
                log(&format!("surface {}: {e}", mon.id));
                return false;
            }
        };
        // The planned size and the created backbuffer must agree, or the cache key would describe
        // a frame the swapchain cannot show.
        debug_assert_eq!(surface.size, size, "planned and created Surface sizes diverged");
        if let Some(b) = bootstrap.as_ref() {
            // The still must be directly below the D3D surface in WorkerW's child z-order. Then a
            // shown D3D surface wins at handoff, and hiding it exposes the still again.
            b.place_below(surface.hwnd);
        }

        // Fallback: GDI could not create the still. Keep the exact old cache path, including its
        // hidden-window Present retry and cache-surface recovery.
        if bootstrap.is_none() {
            if let Some((c, frame_cache::Load::Hit(frame), _)) = pending.as_ref() {
                let dst = RECT { left: 0, top: 0, right: frame.width as i32, bottom: frame.height as i32 };
                let diag_upload = Instant::now();
                match surface.blit(&self.gfx, dst, &frame.pixels, frame.width * 4) {
                    Ok(()) => {
                        crate::bootdiag::mark(&format!("cache {}: upload {} ms", mon.id, diag_upload.elapsed().as_millis()));
                        let (hr, class, showed) = present_show_if_hidden(&surface, 0, visible, &mon.id);
                        crate::bootdiag::mark(&format!("cache {}: present hr=0x{:08x}", mon.id, hr.0));
                        match cache_present_outcome(class, self.gfx.is_lost()) {
                            CacheOutcome::Presented => {
                                if !showed {
                                    surface.show_no_activate();
                                }
                                crate::bootdiag::mark(&format!("cache {}: show", mon.id));
                                visible = true;
                                cache_active = true;
                                // Deliberately not `first_present`: this is not a Media Foundation frame.
                                crate::bootdiag::mark(&format!("cache {}: cached frame presented", mon.id));
                                crate::bootdiag::mark(&format!("CACHE_FRAME_PRESENTED {} {:016x}", mon.id, c.key));
                            }
                            CacheOutcome::Drop => {
                                // Never retry pixels that belong to a lost device. The existing
                                // recovery rebuilds the device and the Surface. If the new
                                // first-show step already made the window visible, hide it: a
                                // dead swapchain must not stay exposed.
                                if showed { surface.hide(); }
                                self.schedule_gfx_recovery(Instant::now(), "cache present");
                                crate::bootdiag::mark(&format!("cache {}: pending frame dropped (device lost)", mon.id));
                            }
                            CacheOutcome::Retry => {
                                // Occluded (or another transient failure): keep the frame in the
                                // back buffer and let the frame loop retry Present. If showing the
                                // window already happened, remember it so the retries present as
                                // a visible screen instead of re-showing. This is the first failed
                                // Present, so the next backoff is 16 ms (one 60 Hz frame).
                                if showed { visible = true; }
                                cache_pending = true;
                                cache_retry_attempt = 1;
                                cache_retry_at = Instant::now() + cache_retry_delay(0);
                                let reason = if class == PresentClass::Occluded { "occluded" } else { "failed" };
                                crate::bootdiag::mark(&format!(
                                    "CACHE_PRESENT_RETRY {} reason={reason} attempt=1 backoff={} ms",
                                    mon.id,
                                    cache_retry_delay(0).as_millis()
                                ));
                            }
                        }
                    }
                    Err(e) => crate::bootdiag::mark(&format!("cache {}: blit failed: {e}", mon.id)),
                }
            }
        }

        // The Media Engine is not created here. The Surface exists and either the GDI still is
        // visible or the fallback cache frame has been presented (or is pending a retry); the main
        // loop creates the player afterwards, on the UI thread, so a multi-second
        // `CoCreateInstance`/`CreateInstance` can never delay the first image or the cache retries.
        // There is no timer: while the fallback cache frame is pending, the player stays scheduled
        // but does not start.
        let mut pending_media = None;
        let content = if let Some(f) = video_file {
            crate::bootdiag::mark(&format!(
                "MEDIA_INIT_SCHEDULED {} (cache_pending={}, gdi={})",
                mon.id, cache_pending, bootstrap.is_some()
            ));
            if cache_pending {
                crate::bootdiag::mark(&format!("MEDIA_INIT_WAIT_CACHE {}", mon.id));
            } else if cache_active {
                // The GDI still is already visible (or the fallback cache was submitted); the
                // player may start on the first main-loop pass, with no artificial delay.
                if bootstrap.is_some() {
                    crate::bootdiag::mark(&format!("MEDIA_INIT_RELEASED_GDI_SHOW {} (startup)", mon.id));
                } else {
                    crate::bootdiag::mark(&format!("MEDIA_INIT_RELEASED_CACHE_PRESENTED {} (startup)", mon.id));
                }
            }
            pending_media = Some(MediaTask::new(&mon.id, f));
            None
        } else {
            // TEMPORARY startup diagnostics
            let diag_open = Instant::now();
            sc.file.as_ref().and_then(|f| {
                let name = f.display().to_string();
                crate::bootdiag::mark(&format!("media::open {name}: begin"));
                let c = match media::open(&mut self.gfx, &surface, f, &fit) {
                    Ok(c) => Some(c),
                    Err(e) => { log(&format!("can't play {}: {e}", f.display())); None }
                };
                crate::bootdiag::mark(&format!("media::open {name}: ok={} ({} ms)", c.is_some(), diag_open.elapsed().as_millis()));
                c
            })
        };
        let content_ready = content.is_some() || pending_media.is_some();
        if !screen_is_complete(sc.file.is_some(), content_ready) {
            // The configured file produced no content. Do not push a permanently blank screen:
            // the monitor stays missing and the existing surface-repair backoff retries it.
            // A validated cache hit is put back so the repair reuses it instead of reading again.
            if let Some((c, load, is_first)) = pending {
                self.preload.insert(mon.id.clone(), Preloaded { plan: c, state: PreloadState::Ready((load, is_first)) });
            }
            return false;
        }
        // Keep the decoded pixels only while the frame is still pending. A bounded swapchain
        // recovery re-blits them instead of decoding the cache file again; a presented frame is
        // freed at once, and an immediate (non-pending) hit keeps the old, smaller footprint.
        let cache_frame = if cache_pending {
            match pending {
                Some((_, frame_cache::Load::Hit(frame), _)) => Some(frame),
                _ => None,
            }
        } else {
            None
        };
        let video = matches!(content, Some(Content::Video(_))) || pending_media.is_some();
        let still = matches!(content, Some(Content::Still));
        // A pending cache frame lives in the back buffer and a deferred video must keep it: only a
        // truly blank screen may be cleared.
        if content.is_none() && pending_media.is_none() { let _ = surface.clear(&self.gfx); }
        let mut still_submitted = false;
        if !video {
            let (hr, class, showed) = present_show_if_hidden(&surface, 0, visible, &mon.id);
            // TEMPORARY startup diagnostics: a still is presented here, not in draw_frame.
            crate::bootdiag::mark(&format!("first non-video Present hr=0x{:08x}", hr.0));
            still_submitted = still && class == PresentClass::Submitted;
            if still_submitted {
                if !showed {
                    surface.show_no_activate();
                }
                visible = true;
                crate::bootdiag::first_present();
                crate::bootdiag::mark(&format!("surface {}: shown", mon.id));
            } else if showed {
                // The window was shown but the re-present was still occluded: keep it visible and
                // let the still-retry path submit the retained back buffer.
                visible = true;
            }
        }
        let still_retry = still && !still_submitted;
        let next_show_retry = if still_retry { Instant::now() + SHOW_RETRY } else { Instant::now() };
        // A deferred video is not priming yet: its first-frame timeout starts when its player is
        // created, so the deferred wait can never trip it.
        let priming = if pending_media.is_some() { None } else { video.then_some(Instant::now() + PRIME_TIMEOUT) };
        let cache_save_at = if pending_media.is_some() { None } else { video.then_some(Instant::now() + CACHE_SAVE_DELAY) };
        let (hw_sync, frame_interval, hw_timer) = hw_pace(self.cfg.quality, mon.refresh);
        let file = sc.file.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned());
        self.screens.push(Screen {
            mon,
            content,
            pending_media,
            bootstrap,
            handoff_pending: false,
            handoff_attempt: 0,
            surface,
            file,
            fit,
            paused: false,
            act: Act::Keep,
            priming,
            visible,
            still_retry,
            next_show_retry,
            cache_pending,
            cache_retry_at,
            cache_retry_attempt,
            cache_frame,
            cache_recovery_attempt: 0,
            cache_recovery_at: Instant::now(),
            cache_recovery_limit_logged: false,
            hw_sync,
            hw_timer,
            frame_interval,
            next_present: Instant::now(),
            hw_started: false,
            cache_active,
            cache_save_at,
            cache_saved: false,
            cache_key,
            first_key,
            first_saved: false,
            idle_retry: 0,
            pace: None,
            pace_at: None,
        });
        true
    }

    /// Add surfaces only for monitors that have none, keeping every healthy screen (and its video
    /// position) untouched. Falls back to a full rebuild when the desktop parent is gone or the
    /// live monitor geometry no longer matches the existing screens.
    fn repair_screens(&mut self) -> Rebuilt {
        let mons = monitors::list();
        let expected = mons.len();
        let known: Vec<(String, RECT)> = self.screens.iter().map(|s| (s.mon.id.clone(), s.mon.rect)).collect();
        if desktop::needs_reattach(self.parent) || !screens_match(&mons, &known) {
            return self.rebuild();
        }
        let present: Vec<String> = self.screens.iter().map(|s| s.mon.id.clone()).collect();
        let scale = self.cfg.quality.scale();
        let origin = monitors::virtual_origin();
        let virt = monitors::virtual_size();
        for i in missing_monitors(&mons, &present) {
            let mon = mons[i].clone();
            let sc = self.cfg.screens.get(&mon.id).cloned().unwrap_or_default();
            let plan = ScreenPlan::new(mon, sc, origin, virt, scale);
            // Reuse a read that already finished (for example one saved when a previous Surface
            // failed) instead of touching the disk for every repair pass.
            ensure_preload_into(&mut self.preload, &plan);
            self.spawn_screen(plan);
        }
        let created = self.screens.len();
        log(&format!("repaired: {created}/{expected} screen(s)"));
        Rebuilt { expected, created }
    }

    /// Apply file and fit changes without touching the window or swapchain. A changed file is
    /// opened before the old player is released, so a failed open keeps the previous content; a
    /// changed fit is picked up by the renderer, and stills are redrawn immediately.
    fn apply_changes(&mut self, changes: &[ScreenChange]) {
        let scale = self.cfg.quality.scale();
        let origin = monitors::virtual_origin();
        let virt = monitors::virtual_size();
        let mut content_failed = false;
        for change in changes {
            let Some(sc) = self.cfg.screens.get(&change.id).cloned() else { continue };
            // An in-place change describes a new cache key: a held preload (kept only when the
            // screen is currently missing) belongs to the old file/fit and must not be shown.
            if let Some(old) = self.preload.remove(&change.id) {
                crate::bootdiag::mark(&format!("CACHE_PRELOAD_INVALIDATED {} {:016x}", change.id, old.plan.key));
            }
            // A scheduled or pending cache frame belongs to the old wallpaper/fit. It must never
            // be shown after this change, so both operations are invalidated together.
            self.cancel_pending_media(&change.id, "wallpaper change");
            let Some(s) = self.screens.iter_mut().find(|s| s.mon.id == change.id) else { continue };
            let span = media::fit::span_for(s.mon.rect, (origin.x, origin.y), virt, scale);
            let fit = media::fit::FitOpts::from_cfg(&sc, scale, Some(span));
            if change.file {
                // Build the replacement before releasing the current player so a failed open
                // leaves the old, working content on screen. Both exist only for this attempt;
                // if the decoder budget refuses a second instance, the open fails safely below
                // and the old content is kept.
                let had_content = s.content.is_some();
                let opened = match sc.file.as_ref() {
                    None => None,
                    Some(f) => match media::open(&mut self.gfx, &s.surface, f, &fit) {
                        Ok(c) => Some(c),
                        Err(e) => {
                            log(&format!("can't play {}: {e}{}", f.display(), if had_content { "; keeping the current content" } else { "" }));
                            None
                        }
                    },
                };
                let replaced = opened.is_some();
                let removed = sc.file.is_none();
                let content = content_after_change(s.content.take(), sc.file.is_some(), opened);
                if replaced || removed {
                    // The still belongs to the previous wallpaper. Never leave it on screen for
                    // the replacement, even if the new content takes a while to produce a frame.
                    release_bootstrap(s, if removed { "file removed" } else { "file changed" });
                    let video = matches!(content, Some(Content::Video(_)));
                    // A successful switch to video must not leave the old frame in place as if
                    // it were the new video's first frame. Hide before the new player starts; the
                    // frame loop shows the window again on the new player's first real frame.
                    if replaced && video && s.visible {
                        s.surface.hide();
                        s.visible = false;
                    }
                    // Removing the file leaves no real frame: hide instead of showing black.
                    if removed {
                        s.surface.hide();
                        s.visible = false;
                    }
                    s.fit = fit;
                    s.file = sc.file.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned());
                    s.content = content;
                    s.paused = false;
                    s.act = Act::Keep;
                    s.priming = video.then_some(Instant::now() + PRIME_TIMEOUT);
                    s.next_present = Instant::now();
                    s.hw_started = false;
                    s.pace = None;
                    s.pace_at = None;
                    s.still_retry = false;
                    s.next_show_retry = Instant::now();
                    // A runtime file change never shows the previous file's cached frame. The new
                    // video writes a fresh cache once it has played a while.
                    clear_cache_frame(s);
                    s.cache_active = false;
                    s.cache_saved = false;
                    s.cache_save_at = video.then_some(Instant::now() + CACHE_SAVE_DELAY);
                    let keys = if video {
                        sc.file.as_ref().and_then(|f| planned_keys(f, &s.mon, s.surface.size, &s.fit))
                    } else {
                        None
                    };
                    s.cache_key = keys.map(|(rolling, _)| rolling);
                    s.first_key = keys.map(|(_, first)| first);
                    s.first_saved = false;
                    s.idle_retry = 0;
                    if !video {
                        if s.content.is_none() {
                            let _ = s.surface.clear(&self.gfx);
                            let _ = s.surface.present(0);
                            // No real frame: keep the cleared surface hidden.
                            s.surface.hide();
                            s.visible = false;
                        } else {
                            let hr = s.surface.present(0);
                            if classify_present(hr) == PresentClass::Submitted {
                                if !s.visible {
                                    s.surface.show_no_activate();
                                    s.visible = true;
                                    crate::bootdiag::first_present();
                                    crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                                }
                            } else {
                                s.still_retry = true;
                                s.next_show_retry = Instant::now() + SHOW_RETRY;
                            }
                        }
                    }
                } else {
                    // Put the previous player back untouched. When there was none, the screen is
                    // dropped below so the missing-monitor repair retries the configured file.
                    s.content = content;
                    if s.content.is_none() { content_failed = true; }
                }
            } else if change.look {
                // Videos read `fit` on their next tick (a paused video keeps its last frame until
                // it resumes); a still is drawn once, so the new fit has to be painted now.
                s.fit = fit;
                if matches!(s.content, Some(Content::Video(_))) {
                    // The composed frame depends on the fit, so the old key no longer describes
                    // it. The GDI still is composed for the old fit and must not remain.
                    release_bootstrap(s, "fit changed");
                    // Keep the current pixels on screen and re-save after the next real frame.
                    clear_cache_frame(s);
                    s.cache_active = false;
                    s.cache_saved = false;
                    s.cache_save_at = Some(Instant::now() + CACHE_SAVE_DELAY);
                    let keys = sc.file.as_ref().and_then(|f| planned_keys(f, &s.mon, s.surface.size, &s.fit));
                    s.cache_key = keys.map(|(rolling, _)| rolling);
                    s.first_key = keys.map(|(_, first)| first);
                    s.first_saved = false;
                    s.idle_retry = 0;
                }
                if matches!(s.content, Some(Content::Still)) {
                    // Re-open only to repaint. A failed open keeps the old still; it must not be
                    // replaced by a blank or by a missing player.
                    let opened = sc.file.as_ref().and_then(|f| match media::open(&mut self.gfx, &s.surface, f, &s.fit) {
                        Ok(c) => Some(c),
                        Err(e) => { log(&format!("can't play {}: {e}; keeping the current still", f.display())); None }
                    });
                    if let Some(content) = opened {
                        s.content = Some(content);
                        s.still_retry = false;
                        s.next_show_retry = Instant::now();
                        let hr = s.surface.present(0);
                        if classify_present(hr) == PresentClass::Submitted {
                            if !s.visible {
                                s.surface.show_no_activate();
                                s.visible = true;
                                crate::bootdiag::first_present();
                                crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                            }
                        } else {
                            s.still_retry = true;
                            s.next_show_retry = Instant::now() + SHOW_RETRY;
                        }
                    }
                } else if s.content.is_none() {
                    if let Some(f) = sc.file.as_ref().filter(|f| media::kind(f.as_path()) == Some("video")) {
                        // A deferred video without a player yet: keep the Surface and schedule a
                        // fresh player with the new fit. Clearing here would leave a blank screen
                        // that no later pass would fill. The old cache key/pixels no longer match.
                        release_bootstrap(s, "fit changed before player");
                        clear_cache_frame(s);
                        s.cache_active = false;
                        s.cache_saved = false;
                        s.cache_save_at = None;
                        let keys = planned_keys(f, &s.mon, s.surface.size, &s.fit);
                        s.cache_key = keys.map(|(rolling, _)| rolling);
                        s.first_key = keys.map(|(_, first)| first);
                        s.first_saved = false;
                        s.pending_media = Some(MediaTask::new(&s.mon.id, f));
                        crate::bootdiag::mark(&format!("MEDIA_INIT_SCHEDULED {} (fit change)", s.mon.id));
                        s.idle_retry = 0;
                    } else {
                        let _ = s.surface.clear(&self.gfx);
                        let _ = s.surface.present(0);
                        // Never show a cleared, frameless surface.
                        s.surface.hide();
                        s.visible = false;
                    }
                }
            } else if s.content.is_none() {
                let _ = s.surface.clear(&self.gfx);
                let _ = s.surface.present(0);
                s.surface.hide();
                s.visible = false;
            }
        }
        if content_failed {
            // A configured screen with no content cannot be repaired in place: drop it so the
            // existing missing-monitor path re-creates it with the normal capped backoff. This
            // only happens when there was no working content to keep.
            {
                let cfg = &self.cfg;
                self.screens.retain(|s| {
                    s.content.is_some()
                        || s.pending_media.is_some()
                        || cfg.screens.get(&s.mon.id).map_or(true, |sc| sc.file.is_none())
                });
            }
            let expected = monitors::list().len();
            plan_surface_repair(&mut self.recovery, Instant::now(), Rebuilt { expected, created: self.screens.len() });
        }
        log(&format!("applied changes: {} screen(s), quality {:?}, warp={}", changes.len(), self.cfg.quality, self.gfx.is_warp()));
    }

    fn tip(&self) -> String {
        let primary = self.screens.iter().find(|s| s.mon.primary).or(self.screens.first());
        tray::tooltip(&self.cfg, primary.and_then(|s| s.file.as_deref()), self.ru)
    }

    fn apply_config(&mut self, new: Config) {
        let change = look_change(&self.cfg, &new);
        let changes = if change == LookChange::InPlace { screen_changes(&self.cfg, &new) } else { Vec::new() };
        self.cfg = new;
        self.ru = self.cfg.lang.is_russian();
        match change {
            LookChange::Rebuild => { self.rebuild_and_track(Instant::now()); }
            LookChange::InPlace if !changes.is_empty() => self.apply_changes(&changes),
            _ => {}
        }
        self.probe_pause();
        if self.tray_shown { tray::update(self.hwnd, &self.tip()); }
    }

    /// Apply a change to the current on-disk config under the shared process lock, then use the
    /// result. Clearing the cached mtime makes the next poll re-read the file, so an external write
    /// that lands just after ours cannot be mistaken for one already applied.
    fn update_and_apply(&mut self, f: impl FnOnce(&mut Config) -> bool) {
        match config::update_or_keep(&self.cfg, f) {
            Ok(Some(c)) => {
                self.cfg_mtime = None;
                self.apply_config(c);
            }
            Ok(None) => {}
            Err(e) => log(&format!("save config: {e}")),
        }
    }

    fn probe_pause(&mut self) {
        let mons: Vec<Monitor> = self.screens.iter().map(|s| s.mon.clone()).collect();
        // another app's sound matters when the rule pauses, or when a video that is audible could be muted by it
        let rule = self.cfg.auto_pause.audio;
        let audible = self.screens.iter().any(|s| matches!(s.content, Some(Content::Video(_))) && self.cfg.volume_for(&s.mon.id) > 0.0);
        let st = self.probe.run(&mons, self.locked, self.display_off, &self.cfg, rule >= Act::Pause || (rule == Act::Mute && audible));
        for s in &mut self.screens {
            let (act, why) = pause::decide(&s.mon.id, &st, &self.cfg);
            let p = act >= Act::Pause;
            let apply = !pause_held(s.priming.is_some(), p);
            let was_paused = s.paused;
            let mut engine_paused = true;
            if let Some(Content::Video(v)) = &mut s.content {
                v.set_volume(if act >= Act::Mute { 0.0 } else { self.cfg.volume_for(&s.mon.id) });
                if apply && (p != s.paused || act != s.act) { v.set_paused(p, act == Act::Stop); }
                // A hardware pause may wait for the fade-out to reach silence.
                engine_paused = v.is_paused();
            }
            if act != s.act {
                let vols = match &s.content {
                    Some(Content::Video(v)) => match v.volume() {
                        Some((cur, tgt)) => format!(
                            " volume {cur:.2} -> {tgt:.2} over {} ms",
                            media::video_hw::fade_ms(cur, tgt)
                        ),
                        None => String::new(),
                    },
                    _ => String::new(),
                };
                log(&format!(
                    "{}: {:?} -> {:?} ({:?}){}",
                    s.mon.id, s.act, act, why, vols
                ));
            }
            s.act = act;
            // A pause stops normal playback: close the bounded sample with what it measured so
            // far instead of counting the pause as a pacing anomaly. A pause before the warm-up
            // ends only holds the sample back: it must still start after the resume, or a single
            // transient Covered at startup would silently disable the measurement.
            if apply && p && !s.paused {
                if let Some(line) = finish_pace(s, "paused") { log(&line); }
            }
            if apply && p != s.paused {
                if pause_confirmed(p, engine_paused) {
                    s.paused = p;
                    s.idle_retry = 0;
                }
                // Either way the loop must run now: to apply a resume, or to keep the fade-out
                // ticking until the engine pauses itself (pause_confirmed is false).
                self.wake_now = true;
            }
            // Resume immediately; a paused HW screen must not wait for its old deadline and its
            // first resumed frame starts a fresh pacing clock.
            if apply && was_paused && !p {
                s.next_present = Instant::now();
                s.hw_started = false;
                s.idle_retry = 0;
                self.wake_now = true;
            }
        }
    }

    /// P1g diagnostic-only: one bounded sample of the Surface/WorkerW visibility state. Logs full
    /// details when anything changed and a compact line otherwise. Read-only; never blocks.
    fn vis_probe(&mut self, now: Instant) {
        let step = self.vis.step;
        self.vis.advance(now);
        let now_ms = crate::bootdiag::ms();
        let parent = self.parent;
        let fg = unsafe { GetForegroundWindow() };
        let details: Vec<String> = self.screens.iter().map(|s| {
            let h = s.surface.hwnd;
            let mut wr = RECT::default();
            let got = unsafe { GetWindowRect(h, &mut wr) }.is_ok() && wr.right > wr.left && wr.bottom > wr.top;
            let (cx, cy) = if got {
                ((wr.left + wr.right) / 2, (wr.top + wr.bottom) / 2)
            } else {
                ((s.mon.rect.left + s.mon.rect.right) / 2, (s.mon.rect.top + s.mon.rect.bottom) / 2)
            };
            let rect = if got { format!("{},{},{},{}", wr.left, wr.top, wr.right, wr.bottom) } else { "?".to_string() };
            let (conf, why) = desktop::visible_confirmed(h);
            format!(
                "app(visible={} paused={} act={:?} cache_pending={}) surface={} parent={} parent_z=[{}] chain={} z=[{}] confirmed={conf}({why}) rect=({rect}) center={}",
                s.visible,
                s.paused,
                s.act,
                s.cache_pending,
                desktop::window_brief(h),
                desktop::window_brief(parent),
                desktop::window_z(parent),
                desktop::window_chain(h),
                desktop::window_z(h),
                desktop::window_at_point(cx, cy),
            )
        }).collect();
        let fg_tag = desktop::window_tag(fg);
        let detail = if details.is_empty() {
            format!("fg={fg_tag} screens=0 parent={}", desktop::window_tag(parent))
        } else {
            format!("fg={fg_tag} {}", details.join(" ; "))
        };
        if detail != self.vis.last {
            crate::bootdiag::mark(&format!("VIS_PROBE #{step} +{now_ms}ms CHANGED {detail}"));
            self.vis.last = detail;
        } else {
            crate::bootdiag::mark(&format!(
                "VIS_PROBE #{step} +{now_ms}ms same fg={fg_tag} surfaces={}",
                self.screens.len()
            ));
        }
    }

    /// Update the monitor fields that can change without new geometry. Geometry and the monitor
    /// set still require a rebuild; `work`, `primary` and `refresh` only change what the probe,
    /// the tray and HW pacing see. Updating them keeps the Surface and the player untouched.
    fn sync_monitor_fields(&mut self, live: &[Monitor]) {
        let quality = self.cfg.quality;
        for s in &mut self.screens {
            let Some(m) = live.iter().find(|m| m.id == s.mon.id && m.rect == s.mon.rect) else { continue };
            s.mon.work = m.work;
            s.mon.primary = m.primary;
            if s.mon.refresh != m.refresh {
                s.mon.refresh = m.refresh;
                let (hw_sync, frame_interval, hw_timer) = hw_pace(quality, m.refresh);
                s.hw_sync = hw_sync;
                s.frame_interval = frame_interval;
                s.hw_timer = hw_timer;
                // Drop the old deadline and phase; the next presented frame starts a fresh clock.
                s.next_present = Instant::now();
                s.hw_started = false;
                s.pace = None;
                s.pace_at = None;
            }
        }
    }

    /// Whether the frame loop has any work left. Videos animate (or prime), and a still that is
    /// not visible yet, or whose Present did not submit it, must be retried. Without the still
    /// case a hidden still would never get another chance to appear.
    fn needs_frame(&self) -> bool {
        self.screens.iter().any(|s| {
            let video_active = (!s.paused || s.priming.is_some()) && matches!(s.content, Some(Content::Video(_)));
            let still_pending = matches!(s.content, Some(Content::Still)) && (!s.visible || s.still_retry);
            cache_frame_needs_loop(s.cache_pending || s.handoff_pending, video_active, still_pending)
        })
    }

    /// The next instant at which a deferred video wants attention. `Some(now)` when one may start
    /// immediately, so the loop does not sleep through a scheduled creation. A player waiting for
    /// its cache frame is woken by the cache retry deadline instead, never by a media timer. While
    /// a graphics recovery is pending (or the device is known lost) nothing may start: the rebuild
    /// schedules fresh tasks instead.
    fn next_media_wake(&self) -> Option<Instant> {
        if !media_start_allowed(self.recovery.is_pending(), self.gfx_fault, self.gfx.is_lost()) {
            return None;
        }
        let ready = self.screens.iter().any(|s| {
            media_due(s.pending_media.as_ref(), s.cache_pending)
                && bootstrap_media_ready(s.bootstrap.as_ref())
        });
        ready.then(Instant::now)
    }

    /// Record that a scheduled player will never start because its wallpaper, geometry or fit
    /// changed first. The task is plain data, so dropping it needs no COM or thread cleanup.
    fn cancel_pending_media(&mut self, id: &str, why: &str) {
        if let Some(s) = self.screens.iter_mut().find(|s| s.mon.id == id) {
            if let Some(task) = s.pending_media.take() {
                crate::bootdiag::mark(&format!(
                    "MEDIA_INIT_CANCELLED {id} ({why}) begun={}",
                    task.opening.begun()
                ));
            }
        }
    }

    /// Cancel every scheduled player on one screen (used when a screen is replaced).
    fn cancel_all_pending_media(&mut self, why: &str) {
        for s in &mut self.screens {
            if let Some(task) = s.pending_media.take() {
                crate::bootdiag::mark(&format!(
                    "MEDIA_INIT_CANCELLED {} ({why}) begun={}",
                    s.mon.id, task.opening.begun()
                ));
            }
        }
    }

    /// Advance every deferred video player that is due by exactly one stage. This is deliberately
    /// called from the main loop, after the cache retry and after the message pump, so the first
    /// image is already on screen before the expensive Media Foundation calls run, and the UI
    /// thread returns to the message pump between the remaining blocking calls. A player is due
    /// only once its cache frame has been submitted with `S_OK` (or when there was no cache
    /// frame): there is no timer that can start it while an occluded cache frame is still being
    /// retried. The engine itself is still made on the UI/MTA thread: the DXGI manager and the
    /// Media Engine are apartment-bound, so moving them to another thread would require COM
    /// marshaling of device-bound interfaces and would break the one-device rule. No COM object
    /// crosses a thread.
    fn start_due_media(&mut self) {
        // A pending recovery replaces the device and every Surface; a fault noticed by the last
        // draw or a lost device must not bind a manager to it. The rebuild schedules fresh tasks.
        if !media_start_allowed(self.recovery.is_pending(), self.gfx_fault, self.gfx.is_lost()) { return; }
        let ids: Vec<String> = self.screens.iter()
            .filter(|s| {
                media_due(s.pending_media.as_ref(), s.cache_pending)
                    && bootstrap_media_ready(s.bootstrap.as_ref())
            })
            .map(|s| s.mon.id.clone())
            .collect();
        let mut failed = false;
        let mut started = false;
        for id in ids {
            // Last guard against starting a stale task: the screen may have been reused after a
            // config change that cancelled its scheduled player.
            let configured = self.cfg.screens.get(&id).and_then(|sc| sc.file.clone());
            let Some(pos) = self.screens.iter().position(|s| s.mon.id == id) else { continue };
            let screen = &mut self.screens[pos];
            let cache_pending = screen.cache_pending;
            let Some(task) = take_due_media(&mut screen.pending_media, cache_pending) else { continue };
            if !media_task_current(&task, configured.as_deref()) {
                crate::bootdiag::mark(&format!("MEDIA_INIT_CANCELLED {id} (stale task)"));
                continue;
            }
            let MediaTask { path, opening } = task;
            // One stage per pass. `Pending` puts the task back and the next main-loop pass runs
            // the following stage, so `MsgWaitForMultipleObjects` and the frame loop come between
            // the blocking COM calls instead of after all of them.
            match opening.step(&mut self.gfx) {
                media::Progress::Pending(next) => {
                    if let Some(s) = self.screens.iter_mut().find(|s| s.mon.id == id) {
                        s.pending_media = Some(MediaTask { path, opening: next });
                    }
                }
                media::Progress::Ready(player) => {
                    let now = Instant::now();
                    if let Some(s) = self.screens.iter_mut().find(|s| s.mon.id == id) {
                        s.content = Some(Content::Video(player));
                        // Priming starts now, not when the Surface was made: the first-frame
                        // timeout must cover the player, not the deferred wait.
                        s.priming = Some(now + PRIME_TIMEOUT);
                        s.next_present = now;
                        s.hw_started = false;
                        s.pace = None;
                        s.pace_at = None;
                        s.idle_retry = 0;
                        s.cache_saved = false;
                        s.cache_save_at = Some(now + CACHE_SAVE_DELAY);
                        s.first_saved = false;
                    }
                    self.wake_now = true;
                    started = true;
                }
                media::Progress::Failed(e) => {
                    log(&format!("can't play {}: {e}", path.display()));
                    // No content can be made for this monitor: drop the screen so the existing
                    // missing-monitor repair retries it with its normal backoff.
                    if let Some(pos) = self.screens.iter().position(|s| s.mon.id == id) {
                        self.screens.remove(pos);
                    }
                    failed = true;
                }
            }
        }
        if started {
            // Apply the current volume/mute/pause state to the new player immediately, exactly as
            // the startup path did when the player was created synchronously. The held-back pause
            // still waits for the first frame through the existing priming rule.
            self.probe_pause();
        }
        if failed {
            let expected = monitors::list().len();
            plan_surface_repair(&mut self.recovery, Instant::now(), Rebuilt { expected, created: self.screens.len() });
        }
    }

    /// Present interval in refreshes: animation is paced by the display, never by a coarse timer
    /// (a 15.6 ms timer gave 31/47 ms frames at 30 fps).
    fn sync(&self) -> u32 { if self.cfg.quality.fps() >= 60 { 1 } else { 2 } }

    /// True when at least one frame was presented (and so waited for the display), plus the next
    /// instant at which a timer-paced HW screen should be tried again.
    fn draw_frame(&mut self) -> (bool, Option<Instant>) {
        let sw_sync = self.sync();
        let mut shown = false;
        let mut wake: Option<Instant> = None;
        let mut device_lost = false;
        for s in &mut self.screens {
            let now = Instant::now();
            let priming = s.priming.is_some();
            // A cache frame whose first Present did not submit it: its pixels are still in the
            // back buffer, so a retry is only another Present. It gets priority over the player
            // tick (which would overwrite those pixels) and is retried while paused too. The
            // frame loop provides the bounded backoff, so this can never busy-spin. A scheduled
            // Media Engine stays waiting all the while; only a submitted cache frame releases it.
            if s.cache_pending {
                if now < s.cache_retry_at {
                    wake = Some(wake.map_or(s.cache_retry_at, |w| w.min(s.cache_retry_at)));
                    continue;
                }
                let (_hr, class, showed) = present_show_if_hidden(
                    &s.surface,
                    present_sync(s.visible, shown, false, 0, sw_sync),
                    s.visible,
                    &s.mon.id,
                );
                match cache_present_outcome(class, self.gfx.is_lost()) {
                    CacheOutcome::Drop => {
                        // The cached pixels belong to a device that is gone. Drop them and let the
                        // existing recovery rebuild the Surface; never show an old device's frame.
                        if showed { s.surface.hide(); s.visible = false; }
                        clear_cache_frame(s);
                        s.cache_active = false;
                        device_lost = true;
                        crate::bootdiag::mark(&format!("cache {}: pending frame dropped (device lost)", s.mon.id));
                        continue;
                    }
                    CacheOutcome::Presented => {
                        clear_cache_frame(s);
                        s.cache_active = true;
                        if showed {
                            // The first Present was occluded while hidden, the helper showed the
                            // window and the retry submitted the retained buffer. No vsync credit
                            // is consumed: the window was hidden during that Present.
                            s.visible = true;
                        } else if s.visible {
                            shown = true;
                        } else {
                            s.surface.show_no_activate();
                            s.visible = true;
                            crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                        }
                        crate::bootdiag::mark(&format!("cache {}: cached frame presented after retry", s.mon.id));
                        crate::bootdiag::mark(&format!("CACHE_FRAME_PRESENTED {} {:016x}", s.mon.id, s.cache_key.unwrap_or(0)));
                        if s.pending_media.is_some() {
                            crate::bootdiag::mark(&format!("MEDIA_INIT_RELEASED_CACHE_PRESENTED {}", s.mon.id));
                        }
                        continue;
                    }
                    CacheOutcome::Retry => {}
                }
                if showed {
                    // Submission is the only proof that may leave the window visible, so a retry
                    // here never reports it. Keep the defensive no-flip-flop update in case the
                    // helper contract changes, but never show on a failure.
                    s.visible = true;
                    crate::bootdiag::mark(&format!("surface {}: shown, cache frame still pending", s.mon.id));
                }
                let delay = cache_retry_delay(s.cache_retry_attempt);
                s.cache_retry_attempt = s.cache_retry_attempt.saturating_add(1);
                s.cache_retry_at = now + delay;
                let reason = if class == PresentClass::Occluded { "occluded" } else { "failed" };
                crate::bootdiag::mark(&format!(
                    "CACHE_PRESENT_RETRY {} reason={reason} attempt={} backoff={} ms",
                    s.mon.id,
                    s.cache_retry_attempt,
                    delay.as_millis()
                ));
                // A transient occlusion clears on its own. One that survives several Present
                // retries may be a stale window/swapchain, so rebuild this Surface a bounded
                // number of times. Other screens are untouched and the retained pixels are
                // re-blitted, never decoded again.
                let attempt = s.cache_recovery_attempt.saturating_add(1);
                if cache_recovery_due(s.cache_retry_attempt, s.cache_recovery_attempt, now, s.cache_recovery_at) {
                    crate::bootdiag::mark(&format!("CACHE_PRESENT_RECOVERY_BEGIN {} attempt={attempt}", s.mon.id));
                    match recover_cache_surface(&self.gfx, self.parent, self.cfg.quality.scale(), s) {
                        Ok((hr, showed)) => match cache_present_outcome(classify_present(hr), self.gfx.is_lost()) {
                            CacheOutcome::Presented => {
                                clear_cache_frame(s);
                                s.cache_active = true;
                                if !showed {
                                    // The replacement window was still hidden when its Present
                                    // submitted: show it now. Its Present used interval 0, so it
                                    // consumes no vsync credit.
                                    s.surface.show_no_activate();
                                    crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                                }
                                s.visible = true;
                                crate::bootdiag::mark(&format!(
                                    "cache {}: cached frame presented after surface recovery",
                                    s.mon.id
                                ));
                                crate::bootdiag::mark(&format!("CACHE_FRAME_PRESENTED {} {:016x}", s.mon.id, s.cache_key.unwrap_or(0)));
                                crate::bootdiag::mark(&format!("CACHE_PRESENT_RECOVERY_END {} attempt={attempt}", s.mon.id));
                                if s.pending_media.is_some() {
                                    crate::bootdiag::mark(&format!("MEDIA_INIT_RELEASED_CACHE_PRESENTED {}", s.mon.id));
                                }
                            }
                            CacheOutcome::Drop => {
                                if showed { s.surface.hide(); s.visible = false; }
                                clear_cache_frame(s);
                                s.cache_active = false;
                                device_lost = true;
                                crate::bootdiag::mark(&format!(
                                    "CACHE_PRESENT_RECOVERY_FAILED {} attempt={attempt} reason=device lost",
                                    s.mon.id
                                ));
                                crate::bootdiag::mark(&format!("cache {}: pending frame dropped (device lost)", s.mon.id));
                            }
                            CacheOutcome::Retry => {
                                if showed { s.visible = true; }
                                s.cache_recovery_attempt = attempt;
                                s.cache_recovery_at = now + cache_recovery_delay(attempt);
                                crate::bootdiag::mark(&format!(
                                    "CACHE_PRESENT_RECOVERY_FAILED {} attempt={attempt} reason=not submitted",
                                    s.mon.id
                                ));
                            }
                        },
                        Err(e) => {
                            s.cache_recovery_attempt = attempt;
                            s.cache_recovery_at = now + cache_recovery_delay(attempt);
                            crate::bootdiag::mark(&format!(
                                "CACHE_PRESENT_RECOVERY_FAILED {} attempt={attempt} reason={e}",
                                s.mon.id
                            ));
                        }
                    }
                }
                if s.cache_recovery_attempt >= CACHE_RECOVERY_LIMIT && !s.cache_recovery_limit_logged {
                    // The attempts are exhausted. Keep the frame and keep the safe, rate-limited
                    // Present retries; only the swapchain recreation stops here.
                    crate::bootdiag::mark(&format!(
                        "CACHE_PRESENT_RECOVERY_LIMIT {} ({} attempts)",
                        s.mon.id, CACHE_RECOVERY_LIMIT
                    ));
                    s.cache_recovery_limit_logged = true;
                }
                wake = Some(wake.map_or(s.cache_retry_at, |w| w.min(s.cache_retry_at)));
                continue;
            }
            // A real frame is already in the D3D back buffer, but the handoff Present did not
            // submit. The GDI still is visible again; retry the same buffer without ticking the
            // player, so a slower retry can never overwrite the frame being handed off. This runs
            // even while paused because the first frame still has to reach the screen.
            if s.handoff_pending {
                if now < s.next_show_retry {
                    wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                    continue;
                }
                match handoff_to_d3d(&self.gfx, s) {
                    HandoffOutcome::Presented => complete_bootstrap_handoff(s, priming),
                    HandoffOutcome::Retry => {
                        let delay = cache_retry_delay(s.handoff_attempt.saturating_sub(1));
                        s.next_show_retry = Instant::now() + delay;
                        wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                    }
                    HandoffOutcome::DeviceLost => device_lost = true,
                }
                continue;
            }
            // A deferred pause is applied inside the player when its fade-out reaches silence.
            // Stop ticking as soon as that happened instead of waiting for the next probe.
            if !s.paused && s.act >= Act::Pause {
                if let Some(Content::Video(v)) = &s.content {
                    if v.is_paused() { s.paused = true; }
                }
            }
            if s.paused && !priming && !s.still_retry { continue; }
            // A player that never produces a frame must not keep priming (and, for SW, the
            // reader decoding) alive for ever: give up and apply the requested pause. A surface
            // that never showed a real frame is cleared while hidden; a visible one keeps its
            // last real frame instead of being blanked.
            if let Some(deadline) = s.priming {
                if now >= deadline {
                    s.priming = None;
                    let pause = pause_when_primed(s.act);
                    if let Some((paused, stop)) = pause {
                        if let Some(Content::Video(v)) = &mut s.content {
                            v.set_paused(paused, stop);
                            s.paused = paused;
                        }
                        // Never expose a blank surface. A visible screen keeps its last real
                        // frame; only a hidden one is cleared, and it stays hidden.
                        if !s.visible {
                            let _ = s.surface.clear(&self.gfx);
                            let _ = s.surface.present(0);
                        }
                    }
                    log(&format!(
                        "{}: no video frame within {} s{}",
                        s.mon.id,
                        PRIME_TIMEOUT.as_secs(),
                        if pause.is_some() { ", applying the pause" } else { "" }
                    ));
                    continue;
                }
            }
            // A still whose Present did not submit the image. The back buffer still holds the
            // composed picture, so re-presenting is enough. Rate limited through the existing
            // frame loop, and hidden => sync 0 so it takes no vsync credit.
            if s.still_retry && matches!(s.content, Some(Content::Still)) {
                if now < s.next_show_retry {
                    wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                    continue;
                }
                let (_hr, class, showed) = present_show_if_hidden(
                    &s.surface,
                    present_sync(s.visible, shown, false, 0, sw_sync),
                    s.visible,
                    &s.mon.id,
                );
                if class == PresentClass::Submitted {
                    s.still_retry = false;
                    if showed {
                        // The helper showed the hidden window and the re-present submitted the
                        // picture; no vsync credit is consumed for that hidden Present.
                        s.visible = true;
                        crate::bootdiag::first_present();
                        crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                    } else if s.visible {
                        shown = true;
                    } else {
                        s.surface.show_no_activate();
                        s.visible = true;
                        crate::bootdiag::first_present();
                        crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                    }
                } else {
                    let lost = class == PresentClass::DeviceLost || self.gfx.is_lost();
                    if showed {
                        if lost {
                            // The showed window must not expose a lost swapchain.
                            s.surface.hide();
                            s.visible = false;
                        } else {
                            // Submission is the only proof that may leave the window visible; the
                            // helper hides a failed retry itself, so this is defensive.
                            s.visible = true;
                            crate::bootdiag::mark(&format!("surface {}: shown, still pending", s.mon.id));
                        }
                    }
                    if lost { device_lost = true; }
                    s.next_show_retry = Instant::now() + SHOW_RETRY;
                    wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                }
                continue;
            }
            // GDI bootstrap still: the cached image is on screen and the D3D surface is hidden.
            // Tick the player until it produces the first real frame, then hand that frame off.
            // No ordinary Present is allowed before the handoff, and a failed handoff keeps the
            // still instead of exposing an empty swapchain.
            if s.bootstrap.is_some() {
                if let Some(Content::Video(v)) = &mut s.content {
                    if v.tick(&self.gfx, &s.surface, &s.fit) {
                        s.idle_retry = 0;
                        crate::bootdiag::mark(&format!(
                            "FIRST_LIVE_FRAME_READY {} size={}x{} (GDI still -> D3D handoff)",
                            s.mon.id, s.surface.size.0, s.surface.size.1
                        ));
                        // The first-frame cache entry is still the one and only decision for this
                        // player. Read the back buffer before the handoff Present; a flip-model
                        // back buffer is undefined after Present.
                        if !s.first_saved {
                            s.first_saved = true;
                            let cost = v.last_cost();
                            if cost.first {
                                if let Some(fk) = s.first_key {
                                    let pos = v.position();
                                    if first_frame_timestamp_ok(cost.pts) && first_frame_position_ok(pos) {
                                        let (w, h) = (s.surface.size.0.max(1) as u32, s.surface.size.1.max(1) as u32);
                                        crate::bootdiag::mark(&format!(
                                            "FIRSTFRAME_CAPTURED {} pts={} us pos={pos:.3} s",
                                            s.mon.id, cost.pts / 10
                                        ));
                                        match s.surface.read_bgra(&self.gfx, frame_cache::MAX_FRAME_BYTES) {
                                            Ok(px) => {
                                                let id = s.mon.id.clone();
                                                std::thread::spawn(move || match frame_cache::save_first(fk, w, h, &px) {
                                                    Ok(()) => crate::bootdiag::mark(&format!("FIRSTFRAME_SAVED {id}")),
                                                    Err(e) => crate::bootdiag::mark(&format!("FIRSTFRAME_SAVE_FAILED {id}: {e}")),
                                                });
                                            }
                                            Err(e) => crate::bootdiag::mark(&format!("FIRSTFRAME_SAVE_FAILED {}: {e}", s.mon.id)),
                                        }
                                    } else {
                                        crate::bootdiag::mark(&format!(
                                            "FIRSTFRAME_REJECTED {} pts={} us pos={pos:.3} s (not the video start)",
                                            s.mon.id, cost.pts / 10
                                        ));
                                    }
                                }
                            }
                        }
                        s.handoff_pending = true;
                        match handoff_to_d3d(&self.gfx, s) {
                            HandoffOutcome::Presented => complete_bootstrap_handoff(s, priming),
                            HandoffOutcome::Retry => {
                                let delay = cache_retry_delay(s.handoff_attempt.saturating_sub(1));
                                s.next_show_retry = Instant::now() + delay;
                                wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                            }
                            HandoffOutcome::DeviceLost => device_lost = true,
                        }
                    } else {
                        if let Some(p) = s.pace.as_mut() { p.on_miss(); }
                        let retry = match v.next_wake() {
                            Some(t) => { s.idle_retry = 0; t }
                            None => {
                                let d = idle_backoff(s.idle_retry);
                                s.idle_retry = idle_after(s.idle_retry, false);
                                Instant::now() + d
                            }
                        };
                        wake = Some(wake.map_or(retry, |w| w.min(retry)));
                    }
                }
                // Without a player yet the pending media task owns the wake (`next_media_wake`);
                // the still simply stays visible. Never fall through to the ordinary Present.
                continue;
            }
            let hw = matches!(s.content.as_ref(), Some(Content::Video(media::Player::Hw(_))));
            // A non-divisible refresh is paced by a monotonic deadline. Exact divisors use the
            // larger Present interval when this screen is the first to present; a later screen
            // must also respect its own deadline so another monitor's pacing cannot make it
            // exceed its target.
            if hw && !priming && (s.hw_timer || shown) && !hw_due(now, s.next_present) {
                wake = Some(wake.map_or(s.next_present, |w| w.min(s.next_present)));
                continue;
            }
            // After a Present that did not submit (occluded, transient failure), wait out the
            // backoff before ticking again. Another visible screen may keep the loop busy, and a
            // persistent failure must not become a tight Present loop.
            if now < s.next_show_retry {
                wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                continue;
            }
            if let Some(Content::Video(v)) = &mut s.content {
                let tick_at = Instant::now();
                // TEMPORARY diagnostics: the interval since the previous successful tick, read
                // before `on_tick` replaces the timestamp. Also the stall count source.
                let tick_gap = s.pace.as_ref().and_then(|p| p.tick_gap(tick_at));
                if v.tick(&self.gfx, &s.surface, &s.fit) {
                    // A real frame is ready: the next wait starts from the shortest delay again.
                    s.idle_retry = 0;
                    // Start/continue the bounded sample. The warm-up skips the startup-only probes
                    // and the single cache readback; nothing is logged per frame.
                    if s.pace.is_none() && s.pace_at.is_some_and(|t| tick_at >= t) {
                        s.pace = Some(PaceWindow::new(tick_at, s.frame_interval));
                        s.pace_at = None;
                    }
                    if let Some(p) = s.pace.as_mut() {
                        p.on_tick(tick_at, v.last_cost());
                    }
                    if s.pace.as_ref().is_some_and(|p| p.expired(tick_at)) {
                        if let Some(pace) = s.pace.take() {
                            let mut line = pace.report(&s.mon.id, "window");
                            line.push_str(" | ");
                            line.push_str(&media::stream_cache::summary());
                            if let Some(events) = v.media_event_stats() {
                                line.push_str(" | ");
                                line.push_str(&events.summary());
                            }
                            log(&line);
                        }
                    }
                    // P3: save the one verified first frame for the next launch. `first` marks the
                    // first successful OnVideoStreamTick of this player, so a later frame is never
                    // labelled first even if this one is rejected. The readback happens before
                    // Present (a flip-model back buffer after Present is undefined) and the disk
                    // write uses the existing worker, so playback is not blocked.
                    if !s.first_saved {
                        // The first successful tick is this player's only first-frame decision. A
                        // failed earlier transfer means no capture this launch, never a later frame.
                        s.first_saved = true;
                        let cost = v.last_cost();
                        if cost.first {
                            if let Some(fk) = s.first_key {
                                let pos = v.position();
                                if first_frame_timestamp_ok(cost.pts) && first_frame_position_ok(pos) {
                                    let (w, h) = (s.surface.size.0.max(1) as u32, s.surface.size.1.max(1) as u32);
                                    crate::bootdiag::mark(&format!(
                                        "FIRSTFRAME_CAPTURED {} pts={} us pos={pos:.3} s",
                                        s.mon.id, cost.pts / 10
                                    ));
                                    match s.surface.read_bgra(&self.gfx, frame_cache::MAX_FRAME_BYTES) {
                                        Ok(px) => {
                                            let id = s.mon.id.clone();
                                            std::thread::spawn(move || match frame_cache::save_first(fk, w, h, &px) {
                                                Ok(()) => crate::bootdiag::mark(&format!("FIRSTFRAME_SAVED {id}")),
                                                Err(e) => crate::bootdiag::mark(&format!("FIRSTFRAME_SAVE_FAILED {id}: {e}")),
                                            });
                                        }
                                        Err(e) => crate::bootdiag::mark(&format!("FIRSTFRAME_SAVE_FAILED {}: {e}", s.mon.id)),
                                    }
                                } else {
                                    crate::bootdiag::mark(&format!(
                                        "FIRSTFRAME_REJECTED {} pts={} us pos={pos:.3} s (not the video start)",
                                        s.mon.id, cost.pts / 10
                                    ));
                                }
                            }
                        }
                    }
                    // Save one startup frame for the next run. Read the back buffer before Present
                    // (a flip-model buffer after Present is undefined); the disk write is on a
                    // `frame-cache` thread and never blocks the following frames.
                    if !s.cache_saved && s.cache_save_at.is_some_and(|t| now >= t) {
                        s.cache_saved = true;
                        s.cache_save_at = None;
                        if let Some(key) = s.cache_key {
                            let (w, h) = (s.surface.size.0.max(1) as u32, s.surface.size.1.max(1) as u32);
                            crate::bootdiag::mark(&format!("cache {}: save begin", s.mon.id));
                            match s.surface.read_bgra(&self.gfx, frame_cache::MAX_FRAME_BYTES) {
                                Ok(px) => {
                                    let id = s.mon.id.clone();
                                    std::thread::spawn(move || match frame_cache::save(key, w, h, &px) {
                                        Ok(()) => crate::bootdiag::mark(&format!("cache {id}: save end")),
                                        Err(e) => crate::bootdiag::mark(&format!("cache {id}: save failed: {e}")),
                                    });
                                }
                                Err(e) => crate::bootdiag::mark(&format!("cache {}: save failed: {e}", s.mon.id)),
                            }
                        }
                    }
                    // A hidden surface never waits for the refresh and takes no vsync credit:
                    // its first real frame is presented with 0. Only a visible screen marks the
                    // frame as shown and consumes the credit for later screens.
                    let sync = present_sync(s.visible, shown, hw, s.hw_sync, sw_sync);
                    let present_at = Instant::now();
                    let (_hr, class, showed) = present_show_if_hidden(&s.surface, sync, s.visible, &s.mon.id);
                    let present_cost = present_at.elapsed();
                    // A plain Present failure can be transient; only the known device loss
                    // codes (or an already lost device) schedule a rebuild.
                    if class == PresentClass::DeviceLost || self.gfx.is_lost() { device_lost = true; }
                    let submitted = class == PresentClass::Submitted;
                    if submitted {
                        // The first real (Media Foundation / software) frame is now on screen.
                        // Idempotent, and called even when a cache frame had already made the
                        // window visible: `first_present` is about a real frame, not the cache.
                        crate::bootdiag::first_present();
                        // The real frame replaced the cached startup image (same pixels on
                        // screen; only the provenance changes).
                        if s.cache_active {
                            s.cache_active = false;
                            crate::bootdiag::mark(&format!("cache {}: real frame replaced cache", s.mon.id));
                        }
                        if showed {
                            // The first Present was occluded while hidden, so the helper showed the
                            // window and the retry submitted the frame with interval 0. The window
                            // was hidden during that Present, so it consumes no vsync credit.
                            s.visible = true;
                        } else if s.visible {
                            shown = true;
                        } else {
                            // A real frame is in the swapchain now (still: compose+blit,
                            // video: tick==true). Only this may expose the window; a surface
                            // that timed out while hidden also shows here on its next frame.
                            s.surface.show_no_activate();
                            s.visible = true;
                            crate::bootdiag::first_present();
                            crate::bootdiag::mark(&format!("surface {}: shown", s.mon.id));
                        }
                        if hw {
                            let t = Instant::now();
                            if let Some(p) = s.pace.as_mut() { p.on_present(t, present_cost); }
                            // TEMPORARY diagnostics: one line for a stall, rate-limited per
                            // screen. It ties the frame gap to retrieval/transfer/Present and to
                            // the read-cache and Media Engine counters.
                            if let Some(gap) = tick_gap {
                                if s.pace.as_mut().is_some_and(|p| p.stall_due(t, gap)) {
                                    let cost = v.last_cost();
                                    let mut line = format!(
                                        "PACE_STALL {} gap={} ms retrieval={:.2} transfer={:.2} present={:.2}",
                                        s.mon.id, gap.as_millis(), ms(cost.retrieval), ms(cost.transfer), ms(present_cost)
                                    );
                                    line.push_str(" | ");
                                    line.push_str(&media::stream_cache::summary());
                                    if let Some(events) = v.media_event_stats() {
                                        line.push_str(" | ");
                                        line.push_str(&events.summary());
                                    }
                                    crate::bootdiag::mark(&line);
                                }
                            }
                            s.next_present = hw_present_deadline(priming, s.hw_timer, s.hw_started, s.next_present, s.frame_interval, t);
                            s.hw_started = true;
                        }
                    } else {
                        // Occluded, device lost or another failure: never show an unsubmitted
                        // frame. The helper already hid the window again when its show-and-retry
                        // did not submit, so the Surface is not exposed as black; the frame loop
                        // retries the retained buffer after the backoff.
                        let lost = class == PresentClass::DeviceLost || self.gfx.is_lost();
                        if showed {
                            if lost {
                                s.surface.hide();
                                s.visible = false;
                            } else {
                                s.visible = true;
                                crate::bootdiag::mark(&format!("surface {}: shown, real frame still pending", s.mon.id));
                            }
                        }
                        s.next_show_retry = Instant::now() + SHOW_RETRY;
                        wake = Some(wake.map_or(s.next_show_retry, |w| w.min(s.next_show_retry)));
                    }
                    if prime_complete(priming, submitted) {
                        // TEMPORARY startup diagnostics: readiness no longer gates priming, so
                        // record when the first presented live frame beat FIRSTFRAMEREADY.
                        if !v.first_frame_ready() {
                            crate::bootdiag::mark(&format!("PRIME_PRESENT_BEFORE_READY {}", s.mon.id));
                        }
                        // TEMPORARY startup diagnostics: the first real frame is on screen. The
                        // player records when it was created and when FIRSTFRAMEREADY arrived, so
                        // the two halves of the remaining latency (init -> decode, decode ->
                        // Present) can be read without guessing.
                        if let (Some(created), Some(ready)) = (v.created_ms(), v.first_ready_ms()) {
                            let now_ms = crate::bootdiag::ms();
                            crate::bootdiag::mark(&format!(
                                "MEDIA_FIRST_RENDERED {} (init_end->ready={} ms, ready->present={} ms)",
                                s.mon.id,
                                (ready as u128).saturating_sub(created as u128),
                                now_ms.saturating_sub(ready as u128)
                            ));
                        }
                        // A real first frame is on screen: only now may the held-back pause take effect.
                        let held_pause = pause_when_primed(s.act);
                        if hw && s.pace.is_none() && s.pace_at.is_none() && held_pause.is_none() {
                            // Start the aggregate after the bounded startup probes, not on the
                            // first frame: their one-off work is not steady-state playback.
                            s.pace_at = Some(Instant::now() + PACE_WARMUP);
                        }
                        s.priming = None;
                        if let Some((paused, stop)) = held_pause {
                            v.set_paused(paused, stop);
                            s.paused = paused;
                        }
                    }
                } else {
                    if let Some(p) = s.pace.as_mut() { p.on_miss(); }
                    // No frame yet. A player that names its next deadline resets the backoff: the SW
                    // player gives its PTS, and a live HW engine asks for a 2 ms poll because its
                    // frame can arrive between two coarse backoff steps (33 ms is a whole frame at
                    // 30 fps). Only a screen with no owner falls back to 4, 8, 16, 33 ms.
                    let retry = match v.next_wake() {
                        Some(t) => { s.idle_retry = 0; t }
                        None => {
                            let d = idle_backoff(s.idle_retry);
                            s.idle_retry = idle_after(s.idle_retry, false);
                            Instant::now() + d
                        }
                    };
                    wake = Some(wake.map_or(retry, |w| w.min(retry)));
                }
            }
        }
        // Only record the fault here; the main loop schedules the rebuild outside the screen walk.
        if device_lost { self.gfx_fault = true; }
        (shown, wake)
    }

    /// Show the blocking menu on a short-lived thread. The main loop keeps drawing and pumping
    /// messages; only the command application returns to this thread through `WM_TRAY_CMD`.
    fn open_tray_menu(&mut self) {
        let Some(guard) = MenuGuard::acquire() else { return };
        let mut shown: Vec<&Screen> = self.screens.iter().collect();
        shown.sort_by_key(|s| (!s.mon.primary, s.mon.id.clone()));
        let nums: Vec<usize> = shown.iter().enumerate().map(|(i, s)| screen_number(&s.mon.id, i)).collect();
        let items = tray::model(&self.cfg, self.ru, &nums);
        // Make this process foreground while its own input message is being handled; the menu
        // thread can then activate its own owner window and the menu closes on an outside click.
        unsafe { let _ = SetForegroundWindow(self.hwnd); }
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new().name("tray-menu".into()).spawn(move || {
            let _guard = guard;
            let hwnd = HWND(hwnd as *mut _);
            let owner = match tray::create_menu_owner() {
                Ok(h) => h,
                Err(e) => { log(&format!("tray menu window: {e}")); return; }
            };
            let cmd = tray::menu(owner, &items);
            unsafe { let _ = DestroyWindow(owner); }
            if let Some(cmd) = cmd {
                let (code, arg) = tray::encode_cmd(cmd);
                unsafe {
                    let _ = PostMessageW(hwnd, tray::WM_TRAY_CMD, WPARAM(code), LPARAM(arg as isize));
                }
            }
            // Wakes the main loop and is the benign message documented for tray menus.
            unsafe { let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0)); }
        });
        if let Err(e) = spawned {
            log(&format!("tray menu thread: {e}"));
            MENU_OPEN.store(false, Ordering::Release);
        }
    }

    /// Apply a menu command on the main thread, where the config and screens live.
    fn apply_tray_cmd(&mut self, cmd: tray::Cmd) {
        match cmd {
            // Resolve the screen now: the monitor set may have changed while the menu was open.
            tray::Cmd::Next(i) => {
                let mut shown: Vec<&Screen> = self.screens.iter().collect();
                shown.sort_by_key(|s| (!s.mon.primary, s.mon.id.clone()));
                let Some(s) = shown.get(i) else { return };
                let id = s.mon.id.clone();
                self.update_and_apply(|c| next_wallpaper(c, &id).is_some());
            }
            tray::Cmd::Settings => open_settings(),
            tray::Cmd::Quit => unsafe { PostQuitMessage(0) },
            cmd => self.update_and_apply(|c| tray::apply(c, cmd)),
        }
    }
}

/// "Screen N" number from the device name (DISPLAY2 -> 2), the same one the settings window shows.
fn screen_number(id: &str, i: usize) -> usize {
    id.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(i + 1)
}

/// The file after `current` in the library (wrapping); an empty library gives None.
pub fn next_in(files: &[std::path::PathBuf], current: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let at = current.and_then(|c| files.iter().position(|f| f.to_string_lossy().eq_ignore_ascii_case(&c.to_string_lossy())));
    files.get(at.map_or(0, |i| (i + 1) % files.len())).cloned()
}

/// Create the library folder on first use instead of before the first frame. The folder is optional
/// and the listing below already tolerates it being absent, so a failed creation is not an error.
fn ensure_library(path: &std::path::Path) {
    if !path.exists() {
        // TEMPORARY startup diagnostics: only a real creation is measured, not every use.
        let diag = Instant::now();
        let _ = std::fs::create_dir_all(path);
        crate::bootdiag::mark_span("library mkdir", diag);
    }
}

/// Point screen `id` at the next library file.
fn next_wallpaper(c: &mut Config, id: &str) -> Option<()> {
    // same order as the library grid (random has no fixed order here, so seed 0)
    ensure_library(&c.library);
    let files: Vec<std::path::PathBuf> = crate::settings::library::list(&c.library, c.lib_sort, 0).into_iter().map(|e| e.path).collect();
    let sc = c.screens.entry(id.to_string()).or_default();
    sc.file = Some(next_in(&files, sc.file.as_deref())?);
    Some(())
}

pub fn open_settings() {
    // A running settings window is restored by the signal; only a missing one needs a new process.
    if crate::settings::signal_running() { return; }
    if let Ok(exe) = std::env::current_exe() {
        if let Err(e) = std::process::Command::new(exe).arg("/settings").spawn() { log(&format!("settings: {e}")); }
    }
}

pub fn run() -> Result<()> {
    unsafe {
        crate::bootdiag::mark("run begin");
        if let Ok(exe) = std::env::current_exe() {
            crate::bootdiag::mark(&format!("executable: {}", exe.display()));
        }
        // Start the independent startup work first: config, monitors, plans and cache reads run
        // while this thread creates D3D11 and the hidden host window. Nothing here touches a GPU,
        // HWND or COM object.
        crate::bootdiag::mark("bootstrap worker spawn");
        let bootstrap = std::thread::spawn(bootstrap_preloads);
        // Warm Media Foundation on a worker while this thread creates D3D11, reads the frame
        // cache and presents the first image. The worker only creates and releases its own COM
        // objects on the MTA; no interface, manager or device is handed back, so the UI thread
        // still owns the real DXGI manager and Media Engine. Joined before `MFShutdown`.
        let mut prewarm = media::prewarm::start();
        TASKBAR_CREATED = RegisterWindowMessageW(w!("TaskbarCreated"));
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: crate::install::host_class(), ..Default::default() };
        RegisterClassW(&wc);
        if let Err(e) = tray::register_menu_class() { log(&format!("tray menu class: {e}")); }
        // Created before the hidden window: a retry sleep must not block the TaskbarCreated
        // broadcast Explorer sends to existing top-level windows.
        crate::bootdiag::mark("initial_gfx begin");
        let gfx = initial_gfx()?;
        crate::bootdiag::mark("initial_gfx done");
        // hidden top-level window (message-only windows miss WM_DISPLAYCHANGE broadcasts)
        crate::bootdiag::mark("host window begin");
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, crate::install::host_class(), w!("LAVENDEL"), WS_POPUP, 0, 0, 0, 0, None, None, hinst, None)?;
        crate::bootdiag::mark("host window created");
        let diag_wts = Instant::now();
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        crate::bootdiag::mark_span("WTS session notification", diag_wts);

        // The bootstrap ran in parallel with Gfx and the host window. Wait only now, when its
        // result is actually needed; a worker panic falls back to a synchronous config load and
        // lets the normal rebuild start its own preloads.
        let diag_join = Instant::now();
        let bootstrap = match bootstrap.join() {
            Ok(b) => b,
            Err(_) => {
                log("bootstrap worker failed; loading config on the main thread");
                let cfg = config::load_or_keep(None);
                let cfg_mtime = mtime();
                Bootstrap { cfg, cfg_mtime, preload: BTreeMap::new() }
            }
        };
        crate::bootdiag::mark_span("bootstrap join", diag_join);
        let Bootstrap { cfg, cfg_mtime, preload } = bootstrap;
        let diag_app = Instant::now();
        let mut app = App { gfx, hwnd, parent: HWND::default(), cfg_mtime, ru: cfg.lang.is_russian(), cfg, screens: vec![], preload, locked: false, display_off: false, probe: pause::Probe::new(), recovery: Recovery::default(), gfx_fault: false, tray_shown: false, wake_now: false, vis: VisTrace::new() };
        crate::bootdiag::mark_span("app state built", diag_app);
        let diag_power = Instant::now();
        let power = RegisterPowerSettingNotification(HANDLE(hwnd.0), &CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE).ok();
        crate::bootdiag::mark_span("power notification", diag_power);
        if power.is_none() { log("display power notification unavailable"); }
        app.rebuild_and_track(Instant::now());
        let diag_probe = Instant::now();
        app.probe_pause();
        crate::bootdiag::mark_span("probe_pause", diag_probe);
        let diag_tray = Instant::now();
        app.tray_shown = tray::add(hwnd, &app.tip());
        crate::bootdiag::mark_span("tray add", diag_tray);
        crate::bootdiag::mark("main loop entered");
        // The tray never gives up: retries follow 500 ms -> 1 s -> 2 s -> 5 s -> 10 s -> 30 s and
        // are reset by a successful reconciliation (Explorer restarted).
        let mut tray_attempt = 0u32;
        let mut tray_retry_at = if app.tray_shown {
            None
        } else {
            log("tray: initial add failed; retrying with backoff");
            tray_attempt = 1;
            Some(Instant::now() + tray::retry_delay(0))
        };
        let mut idle_retry = 0u32;

        let (mut next_frame, mut next_cfg, mut next_probe, mut next_attach) = (Instant::now(), Instant::now(), Instant::now(), Instant::now());
        // Foreground changes are what usually start Covered/Fullscreen/Focus; a comparison here
        // lets the loop react at once instead of waiting for the one-second probe.
        let mut last_fg = GetForegroundWindow();
        // A display/DPI burst collapses into one check at this deadline. Until it fires, events
        // are only counted; the check re-reads the live monitor set when it runs.
        let mut next_display_check: Option<Instant> = None;
        // Set by the first notification of a burst and cleared when the check runs.
        let mut display_cap: Option<Instant> = None;
        let mut diag_flushed = false; // TEMPORARY startup diagnostics
        let mut diag_first_draw = false; // TEMPORARY startup diagnostics
        // The frame clock: message-wait timeouts alone are quantised to the ~15.6 ms system tick,
        // which is coarser than one video frame. See `FrameTimer`.
        let frame_timer = FrameTimer::new();
        'main: loop {
            let now = Instant::now();
            // A device-loss event recorded by draw_frame is handled here, outside the screen walk.
            if app.gfx_fault {
                app.gfx_fault = false;
                app.schedule_gfx_recovery(now, "render");
            }
            let drawing = should_draw(app.needs_frame(), &app.recovery);
            let mut wake = loop_wake(drawing, next_frame, next_cfg, next_probe, app.probe.next_check(), app.recovery.next);
            if let Some(deadline) = app.next_media_wake() { wake = wake.min(deadline); }
            if let Some(deadline) = app.vis.deadline() { wake = wake.min(deadline); }
            if let Some(deadline) = next_display_check { wake = wake.min(deadline); }
            if let Some(deadline) = tray_retry_at { wake = wake.min(deadline); }
            // Re-read the clock at the wait itself: the screen walk above already took time, and
            // waiting from a stale `now` would add that work to every frame deadline.
            let wait = wake.saturating_duration_since(Instant::now());
            frame_timer.wait(wait);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT { break 'main; }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let ev = EV.with(|e| std::mem::take(&mut *e.borrow_mut()));
            if ev.locked.is_some() || ev.display_off.is_some() {
                if let Some(l) = ev.locked { app.locked = l; }
                if let Some(off) = ev.display_off { app.display_off = off; }
                app.probe_pause();
            }
            if ev.taskbar {
                // Explorer restarted, but `TaskbarCreated` can also arrive while the old icon is
                // still present (for example around a display change). Do not assume it is gone:
                // ask the shell again after it has had time to rebuild the notification area.
                // `tray::add` then chooses NIM_MODIFY or NIM_ADD from the real state.
                app.tray_shown = false;
                tray_attempt = 0;
                tray_retry_at = Some(Instant::now() + tray::shell_ready_delay());
            }
            // TaskbarCreated keeps its original rule: a live parent needs no rebuild.
            let parent_gone = ev.taskbar && desktop::needs_reattach(app.parent);
            let mut rebuilt_this_pass = false;
            if rebuild_due_to_events(ev.taskbar, parent_gone) {
                app.rebuild_and_track(Instant::now());
                rebuilt_this_pass = true;
                // The rebuild already read the live monitor set; a pending display check is moot.
                next_display_check = None;
                display_cap = None;
            }
            if ev.display {
                if desktop::needs_reattach(app.parent) {
                    // A missing parent is not a display no-op: recover now and do not debounce.
                    // If the taskbar path already rebuilt, one attempt per batch is enough; the
                    // ordinary watchdog stays in charge of later retries.
                    crate::bootdiag::mark("DISPLAY_CHECK reattach (event path: desktop parent missing)");
                    next_display_check = None;
                    display_cap = None;
                    if !rebuilt_this_pass { app.rebuild_and_track(Instant::now()); }
                } else {
                    // Coalesce the burst, but never past the cap set by its first event. The check
                    // always reads the monitor set that is current at that moment.
                    let (deadline, cap) = display_deadline(Instant::now(), display_cap);
                    next_display_check = Some(deadline);
                    display_cap = Some(cap);
                }
            }
            if ev.tray_left { open_settings(); }
            if let Some(cmd) = ev.tray_cmd { app.apply_tray_cmd(cmd); }
            if ev.tray_right { app.open_tray_menu(); }

            let now = Instant::now();
            if now >= next_cfg {
                next_cfg = now + Duration::from_millis(500);
                // A dead device can stall tick() before Present, or no video may be ticking at
                // all; this cheap check is the required periodic detector.
                app.check_gfx(now);
                let m = mtime();
                if m != app.cfg_mtime {
                    app.cfg_mtime = m;
                    let new = config::load_or_keep(Some(&app.cfg));
                    if new != app.cfg { app.apply_config(new); }
                }
            }
            // Apply a deferred display/DPI check after config/GFX work in this pass. Reading the
            // monitor set here, not at message time, lets the display mode settle first.
            if let Some(deadline) = next_display_check {
                if now >= deadline {
                    next_display_check = None;
                    display_cap = None;
                    if desktop::needs_reattach(app.parent) {
                        crate::bootdiag::mark("DISPLAY_CHECK reattach (debounced: desktop parent missing)");
                        app.rebuild_and_track(now);
                    } else {
                        let live = monitors::list();
                        let screens: Vec<(String, RECT)> = app.screens.iter().map(|s| (s.mon.id.clone(), s.mon.rect)).collect();
                        if !display_state_matches(&live, &screens) {
                            crate::bootdiag::mark(&format!(
                                "DISPLAY_CHECK changed live={} screens={} -> rebuild",
                                live.len(), screens.len()
                            ));
                            app.rebuild_and_track(now);
                        } else {
                            crate::bootdiag::mark(&format!("DISPLAY_CHECK unchanged ({} monitor(s))", live.len()));
                            app.sync_monitor_fields(&live);
                            if app.tray_shown { tray::update(app.hwnd, &app.tip()); }
                        }
                    }
                }
            }
            // Tray recovery with bounded backoff. A live icon is reconciled with NIM_MODIFY, a
            // missing one with NIM_ADD, and a failed call never blocks the frame loop: the next
            // attempt is a wake deadline.
            if !app.tray_shown && tray_retry_at.map_or(true, |t| now >= t) {
                app.tray_shown = tray::add(hwnd, &app.tip());
                if app.tray_shown {
                    log("tray: reconciled");
                    tray_attempt = 0;
                    tray_retry_at = None;
                } else {
                    let delay = tray::retry_delay(tray_attempt);
                    tray_retry_at = Some(now + delay);
                    tray_attempt = tray_attempt.saturating_add(1);
                    log(&format!("tray: reconcile retry failed; next in {delay:?}"));
                }
            } else if app.tray_shown {
                tray_retry_at = None;
                tray_attempt = 0;
            }
            // A new foreground window is the usual start of a Covered/Fullscreen/Focus change.
            // Probe immediately; the existing debounce still decides when the change is certain.
            let fg = GetForegroundWindow();
            if fg != last_fg {
                last_fg = fg;
                next_probe = now + Duration::from_secs(1);
                app.probe_pause();
            }
            if probe_due(now, next_probe, app.probe.next_check()) {
                // TEMPORARY startup diagnostics: fallback flush if no frame has appeared for 10 s.
                if crate::bootdiag::ms() > 10_000 { crate::bootdiag::flush(); }
                // An early reveal check restarts the ordinary one-second cadence from here.
                next_probe = now + Duration::from_secs(1);
                app.probe_pause();
            }
            if app.vis.due(now) { app.vis_probe(now); }
            if now >= next_attach {
                next_attach = now + Duration::from_secs(2);
                if desktop::needs_reattach(app.parent) { log("desktop parent gone: re-attaching"); app.rebuild_and_track(now); }
            }
            if app.recovery.due(now) { app.recover_gfx(); }
            if app.wake_now { app.wake_now = false; next_frame = now; }
            if should_draw(app.needs_frame(), &app.recovery) && now >= next_frame {
                // A presented frame already waited for the display; without one, the screen walk
                // returns the next real deadline or nothing. Nothing means "no frame yet": back
                // off 4, 8, 16, 33 ms instead of polling every 4 ms.
                // TEMPORARY startup diagnostics: the whole first call, not just Present. A shown
                // frame proves only that Present returned, not that the pixels reached the screen.
                let diag_draw = if diag_first_draw { None } else { Some(Instant::now()) };
                let (shown, wake) = app.draw_frame();
                if let Some(t) = diag_draw { crate::bootdiag::mark_span("first draw_frame", t); diag_first_draw = true; }
                // TEMPORARY startup diagnostics: write the collected stages once the first frame is up.
                if shown && !diag_flushed { crate::bootdiag::flush(); diag_flushed = true; }
                if shown {
                    idle_retry = 0;
                    next_frame = Instant::now();
                } else {
                    next_frame = match wake {
                        Some(w) => { idle_retry = 0; w }
                        None => {
                            let d = idle_backoff(idle_retry);
                            idle_retry = idle_after(idle_retry, false);
                            now + d
                        }
                    };
                }
            }
            // Create a deferred video player only after the message pump and the cache retry:
            // the cache image (if any) is already on screen, so the expensive Media Foundation
            // calls can no longer delay the first image or the retry loop. A screen whose cache
            // frame is still pending is not started here; it waits for the submitted Present.
            app.start_due_media();
        }
        // TEMPORARY startup diagnostics: last chance to write the buffer if no frame ever appeared
        // (idempotent: after the first-frame flush this is a no-op).
        crate::bootdiag::flush();
        tray::remove(hwnd);
        if let Some(p) = power { let _ = UnregisterPowerSettingNotification(p); }
        // Players (and their manager clones) first, then the surfaces that share the device.
        for s in &mut app.screens { s.content = None; }
        app.screens.clear();
        // The warm-up worker must be gone before `main` calls `MFShutdown`.
        prewarm.join();
        desktop::restore();
        log("quit");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_frame_polling_backs_off_to_33_ms_and_caps() {
        assert_eq!(idle_backoff(0), Duration::from_millis(4));
        assert_eq!(idle_backoff(1), Duration::from_millis(8));
        assert_eq!(idle_backoff(2), Duration::from_millis(16));
        assert_eq!(idle_backoff(3), Duration::from_millis(33));
        assert_eq!(idle_backoff(99), Duration::from_millis(33), "never slower than ~30 Hz while waiting");
        assert!(idle_backoff(0) < idle_backoff(1) && idle_backoff(1) < idle_backoff(2));
    }

    #[test]
    fn a_new_frame_resets_the_no_frame_backoff() {
        let mut attempt = 0;
        for _ in 0..4 {
            attempt = idle_after(attempt, false);
        }
        assert_eq!(attempt, 4);
        assert_eq!(idle_backoff(attempt), Duration::from_millis(33));
        assert_eq!(idle_after(attempt, true), 0, "a real frame starts from 4 ms again");
        assert_eq!(idle_backoff(0), Duration::from_millis(4));
    }

    #[test]
    fn taskbar_created_with_a_live_parent_does_not_rebuild() {
        assert!(!rebuild_due_to_events(true, false));
    }

    #[test]
    fn taskbar_created_with_a_gone_parent_rebuilds() {
        assert!(rebuild_due_to_events(true, true));
    }

    #[test]
    fn no_taskbar_event_does_not_rebuild() {
        assert!(!rebuild_due_to_events(false, false));
        assert!(!rebuild_due_to_events(false, true));
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    fn monitor(id: &str, r: RECT) -> Monitor {
        Monitor { id: id.into(), rect: r, work: r, primary: false, refresh: 60 }
    }

    fn screen(id: &str, r: RECT) -> (String, RECT) { (id.into(), r) }

    #[test]
    fn an_identical_monitor_set_needs_no_rebuild() {
        let a = rect(0, 0, 1920, 1080);
        let b = rect(1920, 0, 3840, 1080);
        let live = [monitor("A", a), monitor("B", b)];
        let screens = [screen("A", a), screen("B", b)];
        assert!(display_state_matches(&live, &screens));
    }

    #[test]
    fn a_changed_rect_is_a_real_change() {
        let a = rect(0, 0, 1920, 1080);
        let live = [monitor("A", a)];
        assert!(!display_state_matches(&live, &[screen("A", rect(0, 0, 2560, 1440))]));
    }

    #[test]
    fn an_added_or_removed_monitor_is_a_real_change() {
        let a = rect(0, 0, 1920, 1080);
        let b = rect(1920, 0, 3840, 1080);
        assert!(!display_state_matches(&[monitor("A", a), monitor("B", b)], &[screen("A", a)]));
        assert!(!display_state_matches(&[monitor("A", a)], &[screen("A", a), screen("B", b)]));
    }

    #[test]
    fn a_reordered_monitor_set_is_not_a_change() {
        let a = rect(0, 0, 1920, 1080);
        let b = rect(1920, 0, 3840, 1080);
        let live = [monitor("B", b), monitor("A", a)];
        let screens = [screen("A", a), screen("B", b)];
        assert!(display_state_matches(&live, &screens), "order is irrelevant; screens are keyed by id");
    }

    #[test]
    fn an_early_reveal_shortens_the_wake_without_constant_polling() {
        let t0 = Instant::now();
        let cfg = t0 + Duration::from_millis(500);
        let probe = t0 + Duration::from_secs(1);
        let reveal = t0 + Duration::from_millis(150);
        assert_eq!(loop_wake(false, t0, cfg, probe, Some(reveal), None), reveal, "the pending reveal wins over the 500 ms config wake");
        let frame = t0 + Duration::from_millis(16);
        assert_eq!(loop_wake(true, frame, cfg, probe, Some(reveal), None), frame, "an animating frame still wakes sooner");
        assert_eq!(loop_wake(false, t0, cfg, probe, None, None), cfg, "no early wake without a pending reveal");
        let recovery = t0 + Duration::from_millis(30);
        assert_eq!(loop_wake(true, recovery + Duration::from_secs(1), cfg, probe, Some(reveal), Some(recovery)), recovery, "the recovery deadline wakes the loop");
        assert_eq!(loop_wake(false, t0, cfg, probe, None, Some(recovery)), recovery);
        assert!(!probe_due(t0, probe, Some(reveal)), "not before the reveal deadline");
        assert!(probe_due(reveal, probe, Some(reveal)), "the reveal deadline runs the probe");
        assert!(probe_due(probe, probe, None), "the ordinary tick still runs it");
    }

    #[test]
    fn the_first_display_event_starts_the_cap_and_the_short_debounce() {
        let t0 = Instant::now();
        let (deadline, cap) = display_deadline(t0, None);
        assert_eq!(deadline, t0 + DISPLAY_DEBOUNCE);
        assert_eq!(cap, t0 + DISPLAY_MAX_WAIT);
    }

    #[test]
    fn a_later_display_event_cannot_move_the_check_past_the_cap() {
        let t0 = Instant::now();
        let cap = t0 + DISPLAY_MAX_WAIT;
        // Still below the cap: the ordinary 200 ms debounce applies.
        let (deadline, kept) = display_deadline(t0 + Duration::from_millis(300), Some(cap));
        assert_eq!(deadline, t0 + Duration::from_millis(500));
        assert_eq!(kept, cap);
        // Past the cap: the check is due at once, not 200 ms later.
        let (deadline, kept) = display_deadline(t0 + DISPLAY_MAX_WAIT + Duration::from_millis(50), Some(cap));
        assert_eq!(deadline, cap, "a late event cannot postpone the check past the cap");
        assert_eq!(kept, cap);
    }

    #[test]
    fn the_cap_is_not_extended_by_a_later_burst() {
        let t0 = Instant::now();
        let (_, cap) = display_deadline(t0, None);
        let (deadline, cap) = display_deadline(t0 + Duration::from_millis(900), Some(cap));
        assert_eq!(deadline, cap, "the first event still bounds the whole burst");
        assert_eq!(cap, t0 + DISPLAY_MAX_WAIT);
    }

    #[test]
    fn recovery_backoff_is_ordered_and_capped() {
        let delays: Vec<Duration> = (0..10).map(recovery_delay).collect();
        assert_eq!(delays[0], Duration::ZERO, "the first attempt is immediate");
        assert_eq!(&delays[1..6], &[1, 2, 5, 15, 30].map(Duration::from_secs));
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "the backoff never shrinks");
        assert!(delays.iter().all(|d| *d <= Duration::from_secs(30)), "the backoff is capped at 30 s");
        assert_eq!(recovery_delay(100), Duration::from_secs(30));
    }

    #[test]
    fn initial_gfx_backoff_is_bounded() {
        assert_eq!(initial_gfx_delay(0), Some(Duration::from_millis(200)));
        assert_eq!(initial_gfx_delay(1), Some(Duration::from_millis(400)));
        assert_eq!(initial_gfx_delay(2), Some(Duration::from_millis(800)));
        assert_eq!(initial_gfx_delay(3), None, "three retries are the whole budget");
        // 200 + 400 + 800 ms stays under the 1.4 s cap.
        let total: Duration = (0..).map_while(initial_gfx_delay).sum();
        assert_eq!(total, Duration::from_millis(1400));
    }

    #[test]
    fn a_repeated_fault_does_not_schedule_a_second_recovery() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        assert!(should_draw(true, &recovery), "a healthy device draws normally");
        assert!(recovery.note_fault(t0));
        assert!(recovery.is_pending());
        assert_eq!(recovery.next, Some(t0), "the first attempt is immediate");
        assert!(!recovery.note_fault(t0 + Duration::from_millis(4)), "the 4 ms retry must not queue another recovery");
        assert_eq!(recovery.next, Some(t0), "the original deadline is unchanged");
        assert!(!should_draw(true, &recovery), "no drawing while recovery is pending");
        assert!(!should_draw(false, &recovery));
    }

    #[test]
    fn recovery_waits_for_its_deadline_and_backs_off_after_failures() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        recovery.note_fault(t0);
        let mut at = t0;
        for (attempt, secs) in [1u64, 2, 5, 15, 30, 30].into_iter().enumerate() {
            recovery.failed(at);
            assert_eq!(recovery.attempts, attempt as u32 + 1, "a failed attempt is counted");
            assert_eq!(recovery.next, Some(at + Duration::from_secs(secs)));
            assert!(!recovery.due(at + Duration::from_secs(secs) - Duration::from_millis(1)), "no attempt before the deadline");
            assert!(recovery.due(at + Duration::from_secs(secs)), "the attempt runs at the deadline");
            at = recovery.next.unwrap();
        }
        assert_eq!(recovery.next, Some(at), "repeated failures stay capped at 30 s");
    }

    #[test]
    fn a_confirmed_recovery_resets_the_counter() {
        let mut recovery = Recovery::default();
        let t0 = Instant::now();
        recovery.note_fault(t0);
        recovery.failed(t0);
        recovery.failed(t0);
        assert_eq!(recovery.attempts, 2);
        recovery.succeeded();
        assert!(!recovery.is_pending());
        assert_eq!(recovery.attempts, 0);
        assert!(should_draw(true, &recovery), "drawing resumes after a confirmed recovery");
    }

    #[test]
    fn a_configured_screen_without_content_is_not_complete() {
        assert!(!screen_is_complete(true, false), "a failed open must leave the monitor to the repair path");
        assert!(screen_is_complete(true, true));
        assert!(screen_is_complete(false, false), "an unconfigured screen is an intentional blank");
        // The incomplete screen is exactly what makes `plan_surface_repair` use the existing backoff.
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        plan_surface_repair(&mut recovery, t0, Rebuilt { expected: 2, created: 1 });
        assert!(recovery.is_pending() && !recovery.recreate_device);
        assert_eq!(recovery.next, Some(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn a_failed_file_change_keeps_the_old_content() {
        assert_eq!(content_after_change(Some("old"), true, None), Some("old"));
        assert_eq!(content_after_change(Some("old"), true, Some("new")), Some("new"));
        assert_eq!(content_after_change(Some("old"), false, None), None, "removing the file clears the screen");
        assert_eq!(content_after_change(None::<&str>, true, None), None);
    }

    #[test]
    fn recovery_outcome_covers_every_result() {
        assert_eq!(recovery_outcome(true, 2, 2), RecoveryOutcome::DeviceLost, "a lost device wins over surface counts");
        assert_eq!(recovery_outcome(true, 2, 1), RecoveryOutcome::DeviceLost);
        assert_eq!(recovery_outcome(false, 2, 2), RecoveryOutcome::Recovered);
        assert_eq!(recovery_outcome(false, 2, 1), RecoveryOutcome::Incomplete, "a partial set is not success");
        assert_eq!(recovery_outcome(false, 2, 0), RecoveryOutcome::Incomplete, "zero surfaces on live monitors is repairable");
        assert_eq!(recovery_outcome(false, 0, 0), RecoveryOutcome::NoSurfaces, "no monitors at all is not a repair loop");
    }

    #[test]
    fn a_partial_rebuild_schedules_a_surface_repair() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        plan_surface_repair(&mut recovery, t0, Rebuilt { expected: 2, created: 1 });
        assert!(recovery.is_pending());
        assert!(!recovery.recreate_device, "the healthy Gfx must not be recreated");
        assert_eq!(recovery.next, Some(t0 + Duration::from_secs(1)), "the repair uses the existing backoff");
        assert!(should_draw(true, &recovery), "the working screen keeps drawing while repair waits");
    }

    #[test]
    fn a_complete_rebuild_clears_a_pending_surface_repair() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        plan_surface_repair(&mut recovery, t0, Rebuilt { expected: 2, created: 1 });
        assert!(recovery.is_pending());
        plan_surface_repair(&mut recovery, t0 + Duration::from_millis(100), Rebuilt { expected: 2, created: 2 });
        assert!(!recovery.is_pending(), "a full set cancels the repair");
        assert_eq!(recovery.attempts, 0, "the backoff is reset");
        assert!(should_draw(true, &recovery));
    }

    #[test]
    fn a_rebuild_without_any_surfaces_retries_only_the_surfaces() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        plan_surface_repair(&mut recovery, t0, Rebuilt { expected: 2, created: 0 });
        assert!(recovery.is_pending());
        assert!(!recovery.recreate_device, "a missing WorkerW/surface must not recreate a healthy Gfx");
        assert_eq!(recovery.next, Some(t0 + Duration::from_secs(1)));
        assert!(should_draw(true, &recovery));
    }

    #[test]
    fn an_ordinary_rebuild_never_downgrades_a_device_recovery() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        recovery.note_fault(t0);
        let deadline = recovery.next;
        plan_surface_repair(&mut recovery, t0 + Duration::from_millis(100), Rebuilt { expected: 2, created: 2 });
        assert!(recovery.is_pending(), "the device recovery stays queued");
        assert!(recovery.recreate_device);
        assert_eq!(recovery.next, deadline, "its deadline is unchanged");
        assert!(!should_draw(true, &recovery), "device recovery still pauses drawing");
    }

    #[test]
    fn a_device_fault_during_an_ordinary_surface_retry_recreates_the_device_immediately() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        plan_surface_repair(&mut recovery, t0, Rebuilt { expected: 2, created: 1 });
        let later = recovery.next.unwrap() + Duration::from_secs(10);
        assert!(recovery.note_fault(later), "the device loss takes priority over the pending repair");
        assert!(recovery.recreate_device);
        assert_eq!(recovery.next, Some(later), "the device recovery runs now");
        assert!(!should_draw(true, &recovery));
    }

    #[test]
    fn a_surface_retry_keeps_the_device_and_drawing_alive() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        recovery.note_fault(t0);
        assert!(recovery.recreate_device, "a device fault recreates Gfx");
        assert!(!should_draw(true, &recovery), "device recovery pauses drawing");

        recovery.retry_surfaces(t0);
        assert!(!recovery.recreate_device, "a partial surface set reuses the healthy device");
        assert_eq!(recovery.next, Some(t0 + Duration::from_secs(1)), "the first surface retry backs off 1 s");
        assert!(should_draw(true, &recovery), "healthy screens keep drawing during a surface retry");
        assert!(!should_draw(false, &recovery));
    }

    #[test]
    fn a_device_fault_during_a_surface_retry_recreates_the_device_immediately() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        recovery.note_fault(t0);
        recovery.retry_surfaces(t0);
        let later = recovery.next.unwrap() + Duration::from_secs(20);
        assert!(recovery.due(later), "the surface retry is waiting");
        assert!(recovery.note_fault(later), "the device loss takes priority");
        assert!(recovery.recreate_device);
        assert_eq!(recovery.next, Some(later), "the device recovery runs now, not after the surface backoff");
        assert!(!should_draw(true, &recovery), "drawing stops until the device is rebuilt");
        assert!(!recovery.note_fault(later + Duration::from_millis(4)), "a second report does not queue another recovery");
    }

    #[test]
    fn a_surface_retry_backs_off_and_stays_capped() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        recovery.note_fault(t0);
        let mut at = t0;
        let mut delays = Vec::new();
        for _ in 0..8 {
            recovery.retry_surfaces(at);
            let next = recovery.next.unwrap();
            delays.push(next - at);
            at = next;
            assert!(!recovery.recreate_device);
        }
        assert_eq!(&delays[..5], &[1, 2, 5, 15, 30].map(Duration::from_secs));
        assert!(delays.iter().all(|d| *d <= Duration::from_secs(30)), "surface retries stay capped at 30 s");
    }

    #[test]
    fn several_surface_retries_grow_the_attempt_count() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        for n in 1..=3 {
            recovery.retry_surfaces(t0);
            assert_eq!(recovery.attempts, n);
            assert!(!recovery.recreate_device);
        }
    }

    #[test]
    fn a_device_loss_found_during_a_surface_retry_promotes_immediately() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        for _ in 0..4 { recovery.retry_surfaces(t0); }
        assert_eq!(recovery.attempts, 4);
        let now = t0 + Duration::from_secs(40);
        note_device_lost(&mut recovery, now, false);
        assert!(recovery.recreate_device);
        assert_eq!(recovery.attempts, 0, "the surface attempt count is not inherited");
        assert_eq!(recovery.next, Some(now), "the device retry is due immediately");
        assert!(!should_draw(true, &recovery), "drawing pauses until the device is rebuilt");
    }

    #[test]
    fn the_first_failed_device_attempt_after_promotion_uses_the_initial_backoff() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        for _ in 0..5 { recovery.retry_surfaces(t0); }
        note_device_lost(&mut recovery, t0 + Duration::from_secs(30), false);
        let at = t0 + Duration::from_secs(31);
        recovery.failed(at);
        assert_eq!(recovery.attempts, 1);
        assert_eq!(recovery.next, Some(at + Duration::from_secs(1)), "not the accumulated surface backoff");
    }

    #[test]
    fn repeated_device_failures_keep_the_normal_device_backoff() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        let mut at = t0;
        let mut delays = Vec::new();
        for _ in 0..7 {
            recovery.failed(at);
            let next = recovery.next.unwrap();
            delays.push(next - at);
            at = next;
        }
        assert_eq!(&delays[..5], &[1, 2, 5, 15, 30].map(Duration::from_secs));
        assert!(delays.iter().all(|d| *d <= Duration::from_secs(30)), "device retries stay capped at 30 s");
    }

    #[test]
    fn note_fault_promotes_a_surface_retry_without_its_attempt_count() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        for _ in 0..4 { recovery.retry_surfaces(t0); }
        assert_eq!(recovery.attempts, 4);
        let later = recovery.next.unwrap() + Duration::from_secs(5);
        assert!(recovery.note_fault(later), "the device loss takes priority");
        assert!(recovery.recreate_device);
        assert_eq!(recovery.attempts, 0, "surface attempts do not carry into device recovery");
        assert_eq!(recovery.next, Some(later), "the device recovery runs now");
        let at = later + Duration::from_secs(1);
        recovery.failed(at);
        assert_eq!(recovery.next, Some(at + Duration::from_secs(1)), "the first device failure backs off 1 s");
    }

    #[test]
    fn a_repeated_fault_during_device_recovery_keeps_the_backoff() {
        let t0 = Instant::now();
        let mut recovery = Recovery::default();
        recovery.note_fault(t0);
        recovery.failed(t0);
        recovery.failed(t0 + Duration::from_secs(1));
        assert_eq!(recovery.attempts, 2);
        let deadline = recovery.next;
        let later = t0 + Duration::from_secs(2);
        assert!(!recovery.note_fault(later), "device recovery is already queued");
        assert_eq!(recovery.attempts, 2, "a repeated report does not reset the device backoff");
        assert_eq!(recovery.next, deadline);
        assert!(recovery.recreate_device);
    }

    fn test_monitor(id: &str, rect: RECT) -> Monitor {
        Monitor { id: id.into(), rect, work: rect, primary: false, refresh: 60 }
    }

    #[test]
    fn repair_targets_only_the_missing_monitors() {
        let r = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let live = [test_monitor("A", r), test_monitor("B", r)];
        assert_eq!(missing_monitors(&live, &["A".to_string()]), vec![1], "only the monitor without a surface is created");
        assert!(missing_monitors(&live, &["A".to_string(), "B".to_string()]).is_empty());
        assert_eq!(missing_monitors(&live, &["A".to_string(), "A".to_string()]), vec![1], "duplicates do not hide a missing monitor");
    }

    #[test]
    fn repair_falls_back_when_the_existing_screens_no_longer_match() {
        let a = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let moved = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let live = [test_monitor("A", a), test_monitor("B", moved)];
        assert!(screens_match(&live, &[("A".to_string(), a)]), "an absent monitor is repairable in place");
        assert!(!screens_match(&live, &[("A".to_string(), moved)]), "changed geometry needs a full rebuild");
        assert!(!screens_match(&live, &[("C".to_string(), a)]), "a stale screen needs a full rebuild");
        assert!(!screens_match(&live, &[("A".to_string(), a), ("A".to_string(), a)]), "duplicate screens need a full rebuild");
    }

    #[test]
    fn rebuild_only_for_visual_changes() {
        let a = Config::default();
        let mut b = a.clone();
        b.paused = true;
        b.lang = config::Lang::Ru;
        assert_eq!(look_change(&a, &b), LookChange::None);
        b.quality = config::Quality::High;
        assert_eq!(look_change(&a, &b), LookChange::Rebuild);
    }

    #[test]
    fn sound_and_rules_never_restart_a_video() {
        let mut a = Config::default();
        a.screens.insert("A".into(), config::ScreenCfg { file: Some("a.mp4".into()), ..Default::default() });
        let mut b = a.clone();
        b.audio = config::AudioCfg { volume: 80, muted: false, ..Default::default() };
        b.auto_pause.audio = Act::Stop;
        b.screens.get_mut("A").unwrap().muted = true;
        b.screens.get_mut("A").unwrap().volume = Some(10);
        assert_eq!(look_change(&a, &b), LookChange::None);
        b.screens.get_mut("A").unwrap().fit = config::Fit::Fit;
        assert_eq!(look_change(&a, &b), LookChange::InPlace, "a different fit re-renders in place");
        let mut c = a.clone();
        c.screens.get_mut("A").unwrap().file = Some("b.mp4".into());
        assert_eq!(look_change(&a, &c), LookChange::InPlace);
    }

    #[test]
    fn next_wallpaper_walks_the_library_and_wraps() {
        let f: Vec<std::path::PathBuf> = ["a.jpg", "b.mp4", "c.png"].iter().map(Into::into).collect();
        assert_eq!(next_in(&f, None), Some("a.jpg".into()));
        assert_eq!(next_in(&f, Some(std::path::Path::new("a.jpg"))), Some("b.mp4".into()));
        assert_eq!(next_in(&f, Some(std::path::Path::new("C.PNG"))), Some("a.jpg".into()), "wraps; Windows paths ignore case");
        assert_eq!(next_in(&f, Some(std::path::Path::new("gone.jpg"))), Some("a.jpg".into()));
        assert_eq!(next_in(&[], None), None);
        assert_eq!(screen_number(r"\\.\DISPLAY2", 0), 2);
    }

    #[test]
    fn a_paused_switch_holds_the_pause_until_the_first_frame() {
        // HW and SW share this gate above the media layer: neither player may be stopped
        // before its first frame has been presented.
        let mut priming = true;
        let mut paused = false;
        assert!(pause_held(priming, true), "the pause is held while priming");
        assert!(!paused);
        // draw_frame ticks, presents, then clears priming and applies the held-back pause
        priming = false;
        if let Some((p, stop)) = pause_when_primed(Act::Pause) {
            paused = p;
            assert!(!stop);
        }
        assert!(paused, "the screen ends up paused exactly as requested");
        // the next probe applies the same state and does not resume it
        assert!(!pause_held(priming, true));
    }

    #[test]
    fn priming_does_not_delay_playback_or_unpause() {
        assert!(!pause_held(true, false), "a playing video is never held back");
        assert!(!pause_held(true, false), "unpausing is never held back either");
    }

    #[test]
    fn priming_maps_stop_and_pause_to_set_paused() {
        assert_eq!(pause_when_primed(Act::Keep), None);
        assert_eq!(pause_when_primed(Act::Mute), None);
        assert_eq!(pause_when_primed(Act::Pause), Some((true, false)));
        assert_eq!(pause_when_primed(Act::Stop), Some((true, true)));
    }

    #[test]
    fn a_deferred_pause_keeps_the_screen_running_until_the_engine_stops() {
        assert!(!pause_confirmed(true, false), "the fade-out is still running: keep ticking");
        assert!(pause_confirmed(true, true), "the engine is paused: the screen may stop");
        assert!(pause_confirmed(false, false), "a resume is never deferred");
    }

    #[test]
    fn priming_ends_on_the_first_presented_live_frame() {
        assert!(!prime_complete(true, false), "nothing was presented yet");
        assert!(prime_complete(true, true), "the first presented live frame ends priming");
        assert!(!prime_complete(false, true), "not priming");
    }

    #[test]
    fn the_first_frame_wait_is_bounded() {
        assert!(PRIME_TIMEOUT > Duration::ZERO);
        assert!(PRIME_TIMEOUT <= Duration::from_secs(10), "the main loop must not prime for ever");
        let deadline = Instant::now() + PRIME_TIMEOUT;
        assert!(deadline > Instant::now());
    }

    #[test]
    fn display_off_notification_values() {
        assert_eq!(display_off_from(&0u32.to_ne_bytes()), Some(true));
        assert_eq!(display_off_from(&1u32.to_ne_bytes()), Some(false));
        assert_eq!(display_off_from(&2u32.to_ne_bytes()), Some(false));
        assert_eq!(display_off_from(&[0, 0, 0]), None);
    }

    #[test]
    fn menu_guard_allows_one_menu_and_resets_on_drop() {
        let first = MenuGuard::acquire().expect("nothing else has a menu open");
        assert!(MenuGuard::acquire().is_none(), "a second menu must be refused");
        drop(first);
        assert!(MenuGuard::acquire().is_some(), "the drop must reset the flag");
    }

    #[test]
    fn hw_fps_is_capped_by_the_refresh() {
        use config::Quality;
        for q in [Quality::Low, Quality::Balanced] {
            assert_eq!(hw_target_fps(q, 60), 30);
            assert_eq!(hw_target_fps(q, 120), 30);
            assert_eq!(hw_target_fps(q, 144), 30);
            assert_eq!(hw_target_fps(q, 240), 30);
        }
        assert_eq!(hw_target_fps(Quality::High, 60), 60);
        assert_eq!(hw_target_fps(Quality::High, 120), 60);
        assert_eq!(hw_target_fps(Quality::High, 144), 60);
        assert_eq!(hw_target_fps(Quality::High, 240), 60);
        assert_eq!(hw_target_fps(Quality::High, 30), 30);
        assert_eq!(hw_target_fps(Quality::High, 24), 24);
        assert_eq!(hw_target_fps(Quality::High, 0), 60);
    }

    #[test]
    fn hw_pace_uses_exact_vsync_divisors_when_possible() {
        use config::Quality;
        for r in [60, 120, 144, 240] {
            for q in [Quality::Low, Quality::Balanced, Quality::High] {
                assert!(hw_pace(q, r).0 <= 4, "{q:?} at {r} Hz used Present({})", hw_pace(q, r).0);
            }
        }
        let (sync, interval, timer) = hw_pace(Quality::Balanced, 60);
        assert_eq!((sync, timer), (2, false));
        assert_eq!(interval, Duration::from_secs_f64(1.0 / 30.0));
        assert_eq!(hw_pace(Quality::Balanced, 120).0, 4);
        assert_eq!(hw_pace(Quality::Balanced, 240).0, 1);
        assert!(hw_pace(Quality::Balanced, 240).2);
        assert_eq!(hw_pace(Quality::Balanced, 144).0, 1);
        assert!(hw_pace(Quality::Balanced, 144).2);
        assert_eq!(hw_pace(Quality::High, 60).0, 1);
        assert_eq!(hw_pace(Quality::High, 120).0, 2);
        assert_eq!(hw_pace(Quality::High, 240).0, 4);
        assert!(!hw_pace(Quality::High, 240).2);
        assert!(hw_pace(Quality::High, 144).2);
        assert!(hw_pace(Quality::High, 480).2);
        assert_eq!(hw_pace(Quality::High, 24).0, 1);
        assert!(!hw_pace(Quality::High, 24).2);
    }

    #[test]
    fn hw_deadline_blocks_early_and_allows_due() {
        let t = Instant::now();
        assert!(!hw_due(t, t + Duration::from_millis(1)));
        assert!(hw_due(t + Duration::from_millis(1), t + Duration::from_millis(1)));
        assert!(hw_due(t + Duration::from_millis(2), t + Duration::from_millis(1)));
    }

    #[test]
    fn hw_deadline_does_not_bunch_after_a_stall() {
        let t = Instant::now();
        let interval = Duration::from_millis(16);
        assert_eq!(hw_next_deadline(t, interval, t), t + interval);
        assert_eq!(hw_next_deadline(t, interval, t + Duration::from_millis(100)), t + Duration::from_millis(116));
    }

    #[test]
    fn only_an_ok_present_submits_a_frame() {
        // Only S_OK proves the frame was accepted. DXGI_STATUS_OCCLUDED is a positive status but
        // the frame was not submitted, so is_ok() must not be used to decide a show.
        assert_eq!(classify_present(S_OK), PresentClass::Submitted);
        assert_eq!(classify_present(DXGI_STATUS_OCCLUDED), PresentClass::Occluded);
        assert_eq!(classify_present(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED), PresentClass::DeviceLost);
        assert_eq!(classify_present(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_RESET), PresentClass::DeviceLost);
        assert_eq!(classify_present(E_FAIL), PresentClass::Failed);
        assert!(DXGI_STATUS_OCCLUDED.is_ok(), "the positive status is why raw HRESULT matters");
    }

    #[test]
    fn a_hidden_occluded_present_is_the_only_one_that_shows_and_retries() {
        // The deadlock case: hidden + occluded => show and re-present once.
        assert!(show_after_occluded(false, PresentClass::Occluded));
        // A visible screen that is occluded is a real cover: keep retrying, never re-show.
        assert!(!show_after_occluded(true, PresentClass::Occluded));
        // A submitted hidden frame is shown by the caller after the Present, as before.
        assert!(!show_after_occluded(false, PresentClass::Submitted));
        // Failures must not expose the window; their existing paths handle recovery.
        assert!(!show_after_occluded(false, PresentClass::Failed));
        assert!(!show_after_occluded(false, PresentClass::DeviceLost));
    }

    #[test]
    fn only_a_submitted_retry_keeps_the_first_show_window_visible() {
        // The show-and-retry escape succeeded: the retained frame is on screen.
        assert!(keep_shown_after_retry(PresentClass::Submitted));
        // Showing did not make the frame reach the screen, so the window must be hidden again.
        // Leaving it visible is the black desktop observed at sign-in before the compositor is
        // ready; the next retry performs the same show+present escape.
        assert!(!keep_shown_after_retry(PresentClass::Occluded));
        assert!(!keep_shown_after_retry(PresentClass::Failed));
        assert!(!keep_shown_after_retry(PresentClass::DeviceLost));
    }

    #[test]
    fn cache_present_transitions_follow_the_outcome() {
        // Only a submitted Present may show the window and mark the frame as active.
        assert_eq!(cache_present_outcome(PresentClass::Submitted, false), CacheOutcome::Presented);
        // A temporary occlusion (or any other transient failure) keeps the frame for a retry.
        assert_eq!(cache_present_outcome(PresentClass::Occluded, false), CacheOutcome::Retry);
        assert_eq!(cache_present_outcome(PresentClass::Failed, false), CacheOutcome::Retry);
        // A device loss, or a device that is already confirmed lost, must never show the frame.
        assert_eq!(cache_present_outcome(PresentClass::DeviceLost, false), CacheOutcome::Drop);
        assert_eq!(cache_present_outcome(PresentClass::Failed, true), CacheOutcome::Drop);
        assert_eq!(cache_present_outcome(PresentClass::Submitted, true), CacheOutcome::Drop,
            "a submitted Present on a lost device still must not be trusted");
    }

    #[test]
    fn cache_retry_backs_off_and_is_capped() {
        let delays: Vec<Duration> = (0..8).map(cache_retry_delay).collect();
        assert_eq!(delays[0], Duration::from_millis(16));
        assert_eq!(delays[1], Duration::from_millis(33));
        assert_eq!(delays[2], Duration::from_millis(66));
        assert_eq!(delays[3], Duration::from_millis(150));
        assert_eq!(delays[4], Duration::from_millis(1000));
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "the retry never gets faster");
        assert_eq!(cache_retry_delay(100), Duration::from_millis(1000), "capped at 1 s, never a busy loop");
    }

    #[test]
    fn a_player_without_a_cache_frame_starts_immediately() {
        // Scenario 1: an absent cache frame must keep the old immediate Media Engine start.
        let task = MediaTask::new("", std::path::Path::new("v.mp4"));
        let mut slot = Some(task);
        assert_eq!(media_gate(slot.as_ref(), false), MediaGate::Start);
        assert!(media_due(slot.as_ref(), false));
        assert!(take_due_media(&mut slot, false).is_some());
        assert!(slot.is_none(), "a started player is never started a second time");
    }

    #[test]
    fn a_pending_cache_frame_holds_the_player_without_a_timer() {
        // Scenarios 2 and 3: one or many occluded Presents keep the same scheduled task; no
        // elapsed time can release it, because there is no timer any more.
        let mut slot = Some(MediaTask::new("", std::path::Path::new("v.mp4")));
        for _ in 0..10 {
            assert_eq!(media_gate(slot.as_ref(), true), MediaGate::WaitForCache);
            assert!(!media_due(slot.as_ref(), true));
            assert!(take_due_media(&mut slot, true).is_none());
            assert!(slot.is_some(), "the task stays scheduled while the cache retries run");
        }
        // A submitted cache frame releases it on the next pass.
        assert_eq!(media_gate(slot.as_ref(), false), MediaGate::Start);
        assert!(media_due(slot.as_ref(), false));
        assert!(take_due_media(&mut slot, false).is_some());
        assert!(slot.is_none());
    }

    #[test]
    fn a_presented_cache_frame_releases_the_player() {
        // Scenario 4: the gate opens without any artificial delay once `cache_pending` is false.
        let task = MediaTask::new("", std::path::Path::new("v.mp4"));
        assert_eq!(media_gate(Some(&task), false), MediaGate::Start);
        let empty: Option<MediaTask> = None;
        assert_eq!(media_gate(empty.as_ref(), false), MediaGate::None);
    }

    #[test]
    fn a_paused_screen_keeps_the_cache_wait_and_the_retry_loop() {
        // Scenario 5: pause does not drop the pending frame and does not release the player.
        assert!(cache_frame_needs_loop(true, false, false));
        let slot = Some(MediaTask::new("", std::path::Path::new("v.mp4")));
        assert_eq!(media_gate(slot.as_ref(), true), MediaGate::WaitForCache);
        assert!(!media_due(slot.as_ref(), true));
    }

    #[test]
    fn a_wallpaper_change_cancels_the_scheduled_player() {
        // Scenario 6: a different (or removed) configured file makes the task stale. The runtime
        // change also cancels it; this guard is the last line of defence.
        let task = MediaTask::new("", std::path::Path::new("old.mp4"));
        assert!(!media_task_current(&task, Some(std::path::Path::new("new.mp4"))));
        assert!(!media_task_current(&task, None));
        assert!(media_task_current(&task, Some(std::path::Path::new("old.mp4"))));
        // A cancelled task (slot None) is never started.
        let mut none: Option<MediaTask> = None;
        assert!(!media_due(none.as_ref(), false));
        assert!(take_due_media(&mut none, false).is_none());
    }

    #[test]
    fn device_recovery_blocks_the_player_start() {
        // Scenario 7: the old task cannot run while a recovery owns the device. The rebuild drops
        // the task and schedules a fresh one, so a stale task is not resurrected.
        assert!(!media_start_allowed(true, false, false), "recovery pending");
        assert!(!media_start_allowed(false, true, false), "fault seen by the last draw");
        assert!(!media_start_allowed(false, false, true), "device already lost");
        assert!(media_start_allowed(false, false, false));
    }

    #[test]
    fn swapchain_recovery_is_bounded() {
        // Scenarios 3 and 8: it starts only after enough occluded Presents, respects its backoff,
        // and stops for good at CACHE_RECOVERY_LIMIT (no endless surface recreation).
        let t0 = Instant::now();
        assert!(!cache_recovery_due(CACHE_RECOVERY_AFTER - 1, 0, t0, t0));
        assert!(!cache_recovery_due(CACHE_RECOVERY_AFTER, 0, t0, t0 + Duration::from_millis(1)));
        assert!(cache_recovery_due(CACHE_RECOVERY_AFTER, 0, t0, t0));
        for done in 0..CACHE_RECOVERY_LIMIT {
            assert!(cache_recovery_due(CACHE_RECOVERY_AFTER, done, t0, t0));
        }
        assert!(!cache_recovery_due(1_000_000, CACHE_RECOVERY_LIMIT, t0, t0),
            "the limit ends swapchain recreation; Present retries remain");
        // The delays grow and never shrink.
        assert_eq!(cache_recovery_delay(1), Duration::from_secs(2));
        assert_eq!(cache_recovery_delay(2), Duration::from_secs(5));
        assert_eq!(cache_recovery_delay(9), Duration::from_secs(5));
    }

    #[test]
    fn one_screen_waiting_does_not_block_another() {
        // Scenario 9: the gate is per screen. A waiting monitor leaves a ready monitor free to
        // start its player on the same pass.
        let waiting = Some(MediaTask::new("", std::path::Path::new("a.mp4")));
        let ready = Some(MediaTask::new("", std::path::Path::new("b.mp4")));
        assert_eq!(media_gate(waiting.as_ref(), true), MediaGate::WaitForCache);
        assert_eq!(media_gate(ready.as_ref(), false), MediaGate::Start);
        assert!(!media_due(waiting.as_ref(), true));
        assert!(media_due(ready.as_ref(), false));
    }

    #[test]
    fn a_staged_task_keeps_its_path_and_stage_between_passes() {
        // `start_due_media` takes the task, runs one stage, and (on `Pending`) puts it straight
        // back. The path must survive so the stale-task guard still matches the configured file,
        // and the `Opening` keeps its own path for the later stages.
        let task = MediaTask::new("DISPLAY1", std::path::Path::new("a.mp4"));
        assert_eq!(task.path, std::path::Path::new("a.mp4"));
        assert_eq!(task.opening.path(), std::path::Path::new("a.mp4"));
        assert!(media_task_current(&task, Some(std::path::Path::new("a.mp4"))));
        // Rebuild exactly as the Pending branch does and check nothing diverges.
        let MediaTask { path, opening } = task;
        let again = MediaTask { path, opening };
        assert_eq!(again.path, std::path::Path::new("a.mp4"));
        assert_eq!(again.opening.path(), std::path::Path::new("a.mp4"));
        assert!(media_task_current(&again, Some(std::path::Path::new("a.mp4"))));
    }

    #[test]
    fn a_pending_cache_frame_keeps_the_loop_awake_and_survives_pause() {
        // The same predicate drives `needs_frame`, so an occluded cache frame is retried even
        // while the screen is paused (nothing else would wake the loop for it).
        assert!(cache_frame_needs_loop(true, false, false), "a pending cache frame always needs a frame");
        assert!(!cache_frame_needs_loop(false, false, false), "a paused video with no cache frame may sleep");
        assert!(cache_frame_needs_loop(false, true, false), "a priming video still needs frames");
        assert!(cache_frame_needs_loop(false, false, true), "a still waiting to be shown still needs frames");
    }

    #[test]
    fn cache_frame_invalidation_on_a_new_key_is_a_real_change() {
        // The preload planner already treats a different key/size as invalidation; the pending
        // cache frame follows the same rule (the runtime change path clears it).
        let a = CachePlan { key: 1, first: 11, width: 100, height: 100 };
        let b = CachePlan { key: 2, first: 12, width: 100, height: 100 };
        assert_eq!(preload_action(Some(a), Some(b)), PreloadAction::Invalidate);
        assert_eq!(preload_action(Some(a), None), PreloadAction::Invalidate);
    }

    #[test]
    fn hidden_surfaces_take_no_vsync_credit() {
        // A hidden screen always presents with 0, whether or not another screen was shown.
        assert_eq!(present_sync(false, false, true, 2, 1), 0);
        assert_eq!(present_sync(false, true, false, 2, 1), 0);
        // The first visible screen uses its own interval; later screens in the same frame use 0.
        assert_eq!(present_sync(true, false, true, 2, 1), 2);
        assert_eq!(present_sync(true, false, false, 2, 1), 1);
        assert_eq!(present_sync(true, true, true, 2, 1), 0);
    }

    #[test]
    fn priming_presents_do_not_push_the_deadline_ahead_of_the_first_real_frame() {
        // A 60 fps source delivers frames every 16.7 ms while the target is 30 fps. Priming
        // bypasses the deadline gate, so several of them are presented before FIRSTFRAMEREADY.
        // Each early Present must restart the clock: the first ordinary deadline is one target
        // interval after the last presented frame, never a pile of scheduled deadlines.
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let source = Duration::from_secs_f64(1.0 / 60.0);
        let t0 = Instant::now();
        let mut scheduled = t0;
        let mut started = false;
        let mut now = t0;
        for _ in 0..5 {
            scheduled = hw_present_deadline(true, true, started, scheduled, interval, now);
            started = true;
            assert_eq!(scheduled, now + interval, "a priming Present must restart from the Present time");
            now += source;
        }
        // Priming ends on the last presented frame: the first normal sleep is one target interval,
        // not the (much later) end of an accumulated deadline chain.
        assert_eq!(scheduled, now - source + interval);
        // Normal timer pacing after priming is unchanged: the scheduled grid is kept.
        let first = scheduled;
        assert_eq!(hw_present_deadline(false, true, true, first, interval, first), first + interval);
        // A late Present still restarts instead of bunching (unchanged hw_next_deadline behaviour).
        let late = first + Duration::from_millis(100);
        assert_eq!(hw_present_deadline(false, true, true, first, interval, late), late + interval);
    }

    #[test]
    fn frame_wait_rounds_up_instead_of_waking_early() {
        assert_eq!(wait_ms(Duration::from_micros(16_667)), 17);
        assert_eq!(wait_ms(Duration::from_millis(4)), 4);
        assert_eq!(wait_ms(Duration::ZERO), 0);
    }

    #[test]
    fn a_high_resolution_timer_is_armed_in_relative_100ns_units() {
        // 16.667 ms is a 60 fps frame: the value must not be truncated to whole milliseconds.
        assert_eq!(timer_due_units(Duration::from_micros(16_667)), Some(-166_670));
        assert_eq!(timer_due_units(Duration::from_nanos(50)), Some(-1));
        // A zero wait must poll the queue instead of arming a timer whose due time is ambiguous.
        assert_eq!(timer_due_units(Duration::ZERO), None);
    }

    #[test]
    fn a_non_divisible_refresh_keeps_the_hw_timer_path() {
        use config::Quality;
        // The reported display: 2560x1440 at 179 Hz. 179 % 30 != 0 and 179 % 60 != 0, so the
        // pacing uses Present(1) plus a deadline; that deadline now has a precise timer.
        for q in [Quality::Balanced, Quality::High] {
            let (sync, interval, timer) = hw_pace(q, 179);
            assert_eq!(sync, 1);
            assert!(timer, "{q:?} at 179 Hz must not use a fractional Present interval");
            assert_eq!(interval, Duration::from_secs_f64(1.0 / hw_target_fps(q, 179) as f64));
        }
    }

    #[test]
    fn pacing_intervals_report_median_relative_anomalies() {
        // Three 30 fps frames and one 200 ms UI block: only the block is an anomaly.
        let (avg, p95, max, bad) = gap_stats(&[33_000, 33_000, 33_000, 200_000]);
        assert!((avg - 74.75).abs() < 0.001);
        assert!((p95 - 200.0).abs() < 0.001);
        assert!((max - 200.0).abs() < 0.001);
        assert_eq!(bad, 1);
        assert_eq!(gap_stats(&[]), (0.0, 0.0, 0.0, 0), "an empty window must not divide by zero");
    }

    #[test]
    fn pts_skips_are_measured_against_the_presented_cadence() {
        // A steady 30 fps presentation: no skipped frames even though the target may be 30 or 60.
        assert_eq!(skipped_frames(&[333_333, 333_333, 350_000], 333_333), 0);
        // One missing presented frame is a delta of about two nominal periods.
        assert_eq!(skipped_frames(&[333_333, 666_666, 333_333], 333_333), 1);
        assert_eq!(skipped_frames(&[333_333, 1_000_000], 333_333), 2);
        assert_eq!(median(&[3, 1, 2]), Some(2));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn a_pacing_window_counts_ticks_and_presents_without_logging_each_frame() {
        let t = Instant::now();
        let mut p = PaceWindow::new(t, Duration::from_millis(33));
        let cost = media::video_hw::TickCost {
            pts: 1000,
            retrieval: Duration::from_micros(10),
            transfer: Duration::from_micros(500),
            first: false,
        };
        p.on_tick(t, cost);
        p.on_tick(t + Duration::from_millis(33), media::video_hw::TickCost { pts: 0, ..cost });
        p.on_miss();
        p.on_present(t, Duration::from_millis(2));
        p.on_present(t + Duration::from_millis(33), Duration::from_millis(1));
        assert_eq!((p.ticks, p.frames, p.misses), (2, 2, 1));
        assert_eq!(p.last_tick, Some(t + Duration::from_millis(33)));
        assert_eq!(p.tick_gaps, vec![33_000], "only successful ticks form an interval");
        assert_eq!(p.frame_gaps, vec![33_000]);
        assert_eq!(p.repeats, 0, "a missing PTS is not a repeated frame");
        assert!(!p.expired(t + PACE_WINDOW - Duration::from_millis(1)));
        assert!(p.expired(t + PACE_WINDOW));
        let line = p.report("A", "window");
        assert!(line.contains("frames=2") && line.contains("target=30.30fps"), "{line}");
        assert!(line.contains("retrieval") && line.contains("transfer") && line.contains("present"));
        assert!(line.contains("stalls=0"), "{line}");
    }

    #[test]
    fn a_long_tick_gap_is_a_stall_but_a_normal_gap_is_not() {
        let t = Instant::now();
        let mut p = PaceWindow::new(t, Duration::from_millis(16));
        // A gap below the threshold never logs and does not arm the rate limit.
        assert!(!p.stall_due(t, PACE_STALL - Duration::from_millis(1)));
        assert!(p.stall_due(t, PACE_STALL));
        // A second stall inside the interval is suppressed; after it the line is allowed again.
        assert!(!p.stall_due(t + Duration::from_millis(100), PACE_STALL));
        assert!(p.stall_due(t + PACE_STALL_LOG, PACE_STALL));
    }

    #[test]
    fn a_stalled_interval_is_counted_in_the_window() {
        let t = Instant::now();
        let mut p = PaceWindow::new(t, Duration::from_millis(16));
        let cost = media::video_hw::TickCost::default();
        p.on_tick(t, cost);
        p.on_tick(t + PACE_STALL, cost);
        assert_eq!(p.stalls, 1, "a gap at the threshold is one stall");
        p.on_tick(t + PACE_STALL + Duration::from_millis(10), cost);
        assert_eq!(p.stalls, 1, "a normal gap after it is not");
    }

    fn p1a_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lavendel-p1a-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let p = dir.join(name);
        std::fs::write(&p, bytes).expect("temp file");
        p
    }

    #[test]
    fn preload_action_starts_reuses_and_invalidates() {
        let a = CachePlan { key: 1, first: 11, width: 1920, height: 1080 };
        let b = CachePlan { key: 2, first: 12, width: 1920, height: 1080 };
        assert_eq!(preload_action(None, None), PreloadAction::Idle);
        assert_eq!(preload_action(None, Some(a)), PreloadAction::Start);
        assert_eq!(preload_action(Some(a), Some(a)), PreloadAction::Reuse, "same key and size: no read");
        assert_eq!(preload_action(Some(a), Some(b)), PreloadAction::Invalidate);
        assert_eq!(preload_action(Some(a), None), PreloadAction::Invalidate, "a still or removed file drops the frame");
    }

    #[test]
    fn a_planned_screen_uses_the_shared_size_and_a_stable_key() {
        let f = p1a_file("stable.mp4", b"video bytes");
        let r = rect(0, 0, 1920, 1080);
        let mon = monitor("DISPLAY1", r);
        let sc = config::ScreenCfg { file: Some(f.clone()), ..Default::default() };
        let a = ScreenPlan::new(mon.clone(), sc.clone(), POINT { x: 0, y: 0 }, (1920, 1080), 1.0);
        let b = ScreenPlan::new(mon.clone(), sc.clone(), POINT { x: 0, y: 0 }, (1920, 1080), 1.0);
        assert_eq!(a.size, crate::surface::size_for(r, 1.0));
        assert_eq!(a.cache, b.cache, "the same file, fit, size and monitor reuse the same key");
        assert!(a.cache.is_some(), "a video with readable metadata is preloadable");

        let mut moved = mon.clone();
        moved.rect = rect(0, 0, 2560, 1440);
        let c = ScreenPlan::new(moved, sc.clone(), POINT { x: 0, y: 0 }, (1920, 1080), 1.0);
        assert_ne!(a.cache, c.cache, "a monitor geometry change changes the key");

        let mut zoom = sc.clone();
        zoom.zoom = 150;
        let d = ScreenPlan::new(mon, zoom, POINT { x: 0, y: 0 }, (1920, 1080), 1.0);
        assert_ne!(a.cache, d.cache, "a fit change changes the key");
    }

    #[test]
    fn a_still_or_missing_file_has_no_preload() {
        let r = rect(0, 0, 1920, 1080);
        let mon = monitor("DISPLAY1", r);
        let still = config::ScreenCfg { file: Some(p1a_file("still.jpg", b"jpeg")), ..Default::default() };
        assert_eq!(ScreenPlan::new(mon.clone(), still, POINT { x: 0, y: 0 }, (1920, 1080), 1.0).cache, None);
        let missing = config::ScreenCfg { file: Some("this-file-does-not-exist.mp4".into()), ..Default::default() };
        assert_eq!(ScreenPlan::new(mon, missing, POINT { x: 0, y: 0 }, (1920, 1080), 1.0).cache, None, "unreadable metadata is a silent miss");
    }

    #[test]
    fn a_changed_source_file_yields_a_new_key() {
        let r = rect(0, 0, 1920, 1080);
        let mon = monitor("DISPLAY1", r);
        let f = p1a_file("changed.mp4", b"one");
        let sc = config::ScreenCfg { file: Some(f.clone()), ..Default::default() };
        let span = media::fit::span_for(r, (0, 0), (1920, 1080), 1.0);
        let fit = media::fit::FitOpts::from_cfg(&sc, 1.0, Some(span));
        let before = cache_plan_now(&f, &mon, (1920, 1080), &fit);
        std::fs::write(&f, b"a different, longer body").expect("rewrite");
        let after = cache_plan_now(&f, &mon, (1920, 1080), &fit);
        assert!(before.is_some() && after.is_some());
        assert_ne!(before, after, "a rewritten file never reuses the old frame");
    }

    #[test]
    fn a_panicked_preload_worker_is_a_silent_miss() {
        let plan = CachePlan { key: 7, first: 17, width: 16, height: 16 };
        let handle = std::thread::spawn(|| -> (frame_cache::Load, bool) { panic!("simulated worker panic") });
        let got = Preloaded { plan, state: PreloadState::Running(handle) }.take("DISPLAY1");
        assert_eq!(got, (frame_cache::Load::Miss, false));
    }

    #[test]
    fn a_finished_preload_is_returned_without_another_read() {
        let plan = CachePlan { key: 9, first: 19, width: 2, height: 2 };
        let frame = frame_cache::Frame { width: 2, height: 2, pixels: (0..16).collect() };
        let got = Preloaded { plan, state: PreloadState::Ready((frame_cache::Load::Hit(frame.clone()), true)) }.take("DISPLAY1");
        assert_eq!(got, (frame_cache::Load::Hit(frame), true));
    }

    #[test]
    fn only_a_frame_at_the_start_is_stored_as_the_first_frame() {
        // PTS is in 100 ns units. The boundary is accepted inclusively, anything later rejects.
        assert!(first_frame_timestamp_ok(0));
        assert!(first_frame_timestamp_ok(333_333), "33 ms is a normal first-frame PTS");
        assert!(first_frame_timestamp_ok(FIRST_FRAME_PTS_TOLERANCE_100NS));
        assert!(first_frame_timestamp_ok(-FIRST_FRAME_PTS_TOLERANCE_100NS));
        assert!(!first_frame_timestamp_ok(FIRST_FRAME_PTS_TOLERANCE_100NS + 1));
        assert!(!first_frame_timestamp_ok(10_000_000), "one second into the video is a later frame");
        // The engine-clock sanity bound rejects a resume/seek, never a fresh start.
        assert!(first_frame_position_ok(0.0));
        assert!(first_frame_position_ok(0.2));
        assert!(first_frame_position_ok(FIRST_FRAME_POSITION_TOLERANCE_S));
        assert!(!first_frame_position_ok(2.1));
        assert!(!first_frame_position_ok(f64::NAN));
        assert!(!first_frame_position_ok(f64::INFINITY));
    }

    #[test]
    fn a_changed_first_key_invalidates_a_held_preload() {
        // Even when the rolling key is unchanged, a different first-frame key must drop the read.
        let a = CachePlan { key: 1, first: 11, width: 100, height: 100 };
        let b = CachePlan { key: 1, first: 12, width: 100, height: 100 };
        assert_eq!(preload_action(Some(a), Some(b)), PreloadAction::Invalidate);
    }
}
