//! Playback rules: what each monitor's wallpaper does (Keep / Mute / Pause / Stop) from the user's Pause,
//! a locked or remote session, battery, battery saver, another app's sound or focus, a maximised or
//! full-screen window on that monitor. `decide` is pure; `Probe` reads the system once per tick.
use crate::config::{Act, Config};
use crate::monitors::Monitor;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Power::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SysState {
    pub fullscreen_on: Vec<String>,
    pub covered: Vec<String>,
    /// Monitors whose foreground window is another app (not the desktop, not us).
    pub focused_on: Vec<String>,
    pub on_battery: bool,
    pub saver: bool,
    pub locked: bool,
    pub remote: bool,
    /// Another process is playing sound on the default output.
    pub audio: bool,
    /// The console display is off (power notification), not a lock or sleep.
    pub display_off: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason { Manual, Locked, Display, Battery, Saver, Audio, Fullscreen, Covered, Focus }

/// What this monitor's wallpaper does now and why: the strongest applicable rule (the first one on a tie).
pub fn decide(monitor_id: &str, s: &SysState, cfg: &Config) -> (Act, Option<Reason>) {
    let r = cfg.auto_pause;
    let on = |cond: bool, a: Act| if cond { a } else { Act::Keep };
    let here = |v: &[String]| v.iter().any(|m| m == monitor_id);
    [
        (Reason::Manual, on(cfg.paused, Act::Pause)),
        (Reason::Locked, on(s.locked || s.remote, r.locked)),
        (Reason::Display, on(s.display_off, Act::Pause)),
        (Reason::Battery, on(s.on_battery, r.battery)),
        (Reason::Saver, on(s.saver, r.saver)),
        (Reason::Audio, on(s.audio, r.audio)),
        (Reason::Fullscreen, on(here(&s.fullscreen_on), r.fullscreen)),
        (Reason::Covered, on(here(&s.covered), r.covered)),
        (Reason::Focus, on(here(&s.focused_on), r.focus)),
    ].into_iter().fold((Act::Keep, None), |best, (why, a)| if a > best.0 { (a, Some(why)) } else { best })
}

/// Monitors whose whole work area is covered by the union of the window rectangles.
/// One rectangle list is reused for every monitor; `union_covers` clips it per work area.
/// An empty list (no opaque windows) covers nothing, so the result is empty too.
fn covered_monitors(mons: &[Monitor], rects: &[RECT]) -> Vec<String> {
    mons.iter().filter(|m| crate::occlusion::union_covers(m.work, rects)).map(|m| m.id.clone()).collect()
}

/// The scanner must leave out only the window the foreground probe already classified as
/// fullscreen. Every other class (notably Maximized) still contributes to `Covered`.
fn scan_exclusion(class: WindowClass, fg: HWND) -> Option<HWND> {
    class.fullscreen().then_some(fg)
}

/// A full coverage must persist this long before it pauses; a visible gap this long before it
/// resumes. The loop wakes at the pending deadline, so these are the real confirmation delays,
/// not just the minimum of a one-second poll.
const COVER_DELAY: Duration = Duration::from_millis(200);
const REVEAL_DELAY: Duration = Duration::from_millis(150);

/// Per-monitor debounce for the geometric Covered state. The raw scan is exact; this only decides
/// when a change is stable enough to act on, so dragging a window cannot flap pause/resume.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CoverState {
    /// The confirmed state, the one the rules see.
    covered: bool,
    /// The opposite raw state being timed, and since when. `None` when raw and confirmed agree.
    pending: Option<(bool, Instant)>,
}

impl CoverState {
    /// When a pending transition may be confirmed. Both directions are scheduled: a cover is
    /// confirmed 200 ms after the first scan that saw it, instead of waiting for the next
    /// one-second probe, which used to add up to a second of latency.
    fn pending_deadline(&self) -> Option<Instant> {
        self.pending.map(|(target, since)| since + if target { COVER_DELAY } else { REVEAL_DELAY })
    }
}

/// One update of a monitor's debounce with the raw result of `union_covers`.
/// Monotonic `Instant` only; the pending transition is dropped as soon as the raw state agrees
/// with the confirmed one again, so a transient change is never acted on.
/// `hold_reveal` (an active move/size loop) blocks only the confirmation of covered -> open:
/// `pending` keeps its original `since`, so the reveal is confirmed on the first update after the
/// interaction ends, provided the normal reveal delay has already passed. Pausing is never blocked.
fn settle(state: &mut CoverState, raw: bool, now: Instant, hold_reveal: bool) -> bool {
    if raw == state.covered {
        state.pending = None;
        return state.covered;
    }
    let delay = if raw { COVER_DELAY } else { REVEAL_DELAY };
    match state.pending {
        Some((target, since)) if target == raw => {
            if now.saturating_duration_since(since) >= delay {
                if hold_reveal && !raw { return state.covered; }
                state.covered = raw;
                state.pending = None;
            }
        }
        _ => state.pending = Some((raw, now)),
    }
    state.covered
}

/// Debounce state for every monitor, keyed by `Monitor::id` and dropped when a monitor disappears.
#[derive(Debug, Default)]
struct CoveredStabilizer { states: Vec<(String, CoverState)> }

impl CoveredStabilizer {
    /// Feed one raw scan and get the confirmed covered monitor ids.
    fn update(&mut self, now: Instant, mons: &[Monitor], raw: &[String], hold_reveal: bool) -> Vec<String> {
        self.states.retain(|(id, _)| mons.iter().any(|m| &m.id == id));
        let mut out = Vec::new();
        for m in mons {
            let raw_here = raw.iter().any(|id| id == &m.id);
            let state = match self.states.iter().position(|(id, _)| id == &m.id) {
                Some(i) => &mut self.states[i].1,
                None => {
                    self.states.push((m.id.clone(), CoverState::default()));
                    &mut self.states.last_mut().unwrap().1
                }
            };
            if settle(state, raw_here, now, hold_reveal) { out.push(m.id.clone()); }
        }
        out
    }

    /// The earliest moment a pending transition can be confirmed across all monitored screens.
    /// `None` when nothing is waiting. A move/size interaction only holds back the reveal.
    fn next_deadline(&self, hold_reveal: bool) -> Option<Instant> {
        self.states.iter().filter_map(|(_, s)| match s.pending {
            Some((false, _)) if hold_reveal => None,
            _ => s.pending_deadline(),
        }).min()
    }

    /// Drop every monitor's debounce: a disabled Covered rule must leave no stale state behind.
    fn reset(&mut self) { self.states.clear(); }
}

/// The next early confirmation to wake for, or `None` when the ordinary probe is enough.
/// A cover is confirmed after `COVER_DELAY`, a reveal after `REVEAL_DELAY`, without waiting for
/// the next one-second scan. While a move/size interaction is active the reveal cannot be
/// confirmed anyway, so that direction is not scheduled.
fn early_check(covered: &CoveredStabilizer, hold_reveal: bool) -> Option<Instant> {
    covered.next_deadline(hold_reveal)
}

/// True while the user is moving or sizing a window: the system's move/size loop belongs to the
/// foreground thread, which exposes it as `hwndMoveSize`. Any error means "not interacting", so a
/// transient API failure can never freeze the reveal for ever.
fn move_size_active() -> bool {
    let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    unsafe { GetGUIThreadInfo(0, &mut gti).is_ok() && !gti.hwndMoveSize.0.is_null() }
}

/// How the foreground window relates to the monitor it is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowClass {
    /// An ordinary, minimized or hidden window: not fullscreen, not maximized.
    Normal,
    /// A maximized window: the Covered rule may act on it.
    Maximized,
    /// A borderless/F11 window whose client area fills the monitor.
    Fullscreen,
    /// The same, with the shell reporting an exclusive Direct3D fullscreen app.
    Exclusive,
}

impl WindowClass {
    pub fn fullscreen(self) -> bool { matches!(self, Self::Fullscreen | Self::Exclusive) }
}

/// A client area may be a couple of pixels smaller than the monitor because of DPI/rounding.
const FULLSCREEN_SLACK: i32 = 2;

fn covers_monitor(client: RECT, monitor: RECT) -> bool {
    client.left <= monitor.left + FULLSCREEN_SLACK
        && client.top <= monitor.top + FULLSCREEN_SLACK
        && client.right >= monitor.right - FULLSCREEN_SLACK
        && client.bottom >= monitor.bottom - FULLSCREEN_SLACK
}

/// Classify the foreground window from its client area (screen coordinates) and state.
/// A maximized window is never fullscreen: its client area is the work area, not the monitor.
/// `d3d` only confirms an already-fullscreen client area; a global `QUNS_RUNNING_D3D_FULL_SCREEN`
/// must not make a normal window on another monitor pause. `presentation` is the shell's explicit
/// presentation mode, which keeps its previous meaning for the foreground monitor.
pub fn classify(client: RECT, monitor: RECT, zoomed: bool, iconic: bool, visible: bool, d3d: bool, presentation: bool) -> WindowClass {
    if iconic || !visible { return WindowClass::Normal; }
    if presentation { return WindowClass::Fullscreen; }
    if zoomed { return WindowClass::Maximized; }
    if covers_monitor(client, monitor) {
        if d3d { WindowClass::Exclusive } else { WindowClass::Fullscreen }
    } else {
        WindowClass::Normal
    }
}

/// Which QUNS states are safe to use per monitor. `QUNS_BUSY` is a global mixed state (a full-screen
/// app or presentation settings), so it is deliberately not used here; the explicit presentation
/// state is. `QUNS_RUNNING_D3D_FULL_SCREEN` only confirms a strict fullscreen client area.
fn quns_flags(quns: QUERY_USER_NOTIFICATION_STATE) -> (bool, bool) {
    (quns == QUNS_RUNNING_D3D_FULL_SCREEN, quns == QUNS_PRESENTATION_MODE)
}

unsafe fn client_screen_rect(h: HWND) -> Option<RECT> {
    let mut client = RECT::default();
    if GetClientRect(h, &mut client).is_err() { return None; }
    let mut origin = POINT { x: 0, y: 0 };
    if !ClientToScreen(h, &mut origin).as_bool() { return None; }
    Some(RECT { left: origin.x, top: origin.y, right: origin.x + client.right, bottom: origin.y + client.bottom })
}

/// How long another app's sound must persist before the Audio rule acts. A notification beep or a
/// single click is not "music or a video playing somewhere else", and acting on one would mute the
/// wallpaper for the hold below on every short sound.
const AUDIO_ONSET: Duration = Duration::from_secs(2);
/// How long the Audio rule stays active after the last audible sample, so the gap between two
/// tracks does not resume the wallpaper and mute it again a second later.
const AUDIO_HOLD: Duration = Duration::from_secs(3);

/// Debounce for the Audio rule: an onset delay and a release hold over the per-second scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AudioGate {
    /// First audible sample of the current run; kept across gaps shorter than `AUDIO_HOLD`.
    since: Option<Instant>,
    /// The rule turns off at this instant unless another audible sample arrives.
    until: Option<Instant>,
    /// What the rules see now.
    on: bool,
}

impl AudioGate {
    /// `loud`: `Some` from a completed scan, `None` when the scan itself failed. A failed scan is
    /// not silence: it keeps the last decision until the hold runs out, so a transient COM error
    /// cannot unmute the wallpaper and mute it again a second later. A scan that stays broken
    /// past the hold fails open to Keep rather than muting for ever.
    fn observe(&mut self, loud: Option<bool>, now: Instant) -> bool {
        if loud == Some(true) {
            let since = *self.since.get_or_insert(now);
            self.until = Some(now + AUDIO_HOLD);
            if !self.on && now.saturating_duration_since(since) >= AUDIO_ONSET { self.on = true; }
        } else if self.until.is_none_or(|t| now >= t) {
            self.since = None;
            self.on = false;
        }
        self.on
    }

    /// A rule that no longer looks at other apps' sound must leave no stale onset behind.
    fn reset(&mut self) { *self = AudioGate::default(); }
}

/// Reads the system. Holds the audio-session manager (re-fetched now and then so a new default
/// output is followed), the Audio onset/hold debounce, and the per-monitor Covered debounce.
pub struct Probe { mgr: Option<IAudioSessionManager2>, mgr_age: u32, cap: Option<IAudioSessionManager2>, cap_age: u32, audio: AudioGate, audio_warned: bool, covered: CoveredStabilizer, next_check: Option<Instant>, fake: Vec<String>, diag_raw: Vec<String> }

impl Probe {
    pub fn new() -> Probe {
        // dev only: NJW_FAKE=battery,saver,locked,remote,audio forces what a laptop on battery or a locked session would report
        let fake = if crate::install::dev() { std::env::var("NJW_FAKE").unwrap_or_default().split(',').map(str::to_string).collect() } else { vec![] };
        Probe { mgr: None, mgr_age: 0, cap: None, cap_age: 0, audio: AudioGate::default(), audio_warned: false, covered: CoveredStabilizer::default(), next_check: None, fake, diag_raw: Vec::new() }
    }

    /// When the loop should run the next probe earlier than the ordinary one-second tick, because a
    /// covered -> open transition is waiting for `REVEAL_DELAY`. `None` otherwise.
    pub fn next_check(&self) -> Option<Instant> { self.next_check }

    /// `covered` comes from one scan of all top-level windows, shared by every monitor.
    /// `listen`: read other apps' sound (only worth it when the answer can change what anything does).
    pub fn run(&mut self, mons: &[Monitor], locked: bool, display_off: bool, cfg: &Config, listen: bool) -> SysState {
        let mut s = SysState { locked, display_off, ..Default::default() };
        // The exact window the foreground probe recognises as fullscreen: it must stay out of the
        // geometric Covered calculation, so `fullscreen` keeps owning it at any rule strengths.
        let mut fullscreen_win: Option<HWND> = None;
        unsafe {
            let mut ps = SYSTEM_POWER_STATUS::default();
            if GetSystemPowerStatus(&mut ps).is_ok() { s.on_battery = ps.ACLineStatus == 0; s.saver = ps.SystemStatusFlag == 1; }
            s.remote = GetSystemMetrics(SM_REMOTESESSION) != 0;
            if listen {
                let now = Instant::now();
                let loud = self.audio_elsewhere(&cfg.audio.ignore);
                s.audio = self.audio.observe(loud, now);
            } else {
                self.audio.reset();
            }
            let fg = GetForegroundWindow();
            // The Windows screenshot overlay is a fullscreen window of a known tool, not a reason to pause.
            if !(fg.0.is_null() || is_desktop(fg) || is_own(fg) || is_snipping_tool(fg)) {
                if let Some(mon) = mons.iter().find(|m| monitor_id(MonitorFromWindow(fg, MONITOR_DEFAULTTONULL)).as_deref() == Some(m.id.as_str())) {
                    let quns = SHQueryUserNotificationState().unwrap_or(QUNS_ACCEPTS_NOTIFICATIONS);
                    let (d3d, presentation) = quns_flags(quns);
                    let client = client_screen_rect(fg).unwrap_or_default();
                    let class = classify(
                        client,
                        mon.rect,
                        IsZoomed(fg).as_bool(),
                        IsIconic(fg).as_bool(),
                        IsWindowVisible(fg).as_bool(),
                        d3d,
                        presentation,
                    );
                    s.focused_on.push(mon.id.clone());
                    if class.fullscreen() {
                        s.fullscreen_on.push(mon.id.clone());
                        fullscreen_win = scan_exclusion(class, fg);
                    }
                }
            }
        }
        // The foreground probe only feeds Fullscreen/Focus; coverage is geometric and per monitor,
        // with the recognised fullscreen window left out so Fullscreen keeps its old meaning.
        // The raw scan is then debounced per monitor so transient geometry does not flap playback.
        // The Covered rule is off by default: skip the expensive window scan entirely then, and
        // clear the debounce so enabling the rule later starts from a clean state.
        if cfg.auto_pause.covered == Act::Keep {
            self.covered.reset();
            self.next_check = None;
            self.diag_raw.clear();
        } else {
            let raw = covered_monitors(mons, &crate::occlusion::scan_occluders(fullscreen_win));
            if crate::bootdiag::active() && raw != self.diag_raw {
                let details = crate::occlusion::describe_occluders(fullscreen_win);
                crate::bootdiag::mark(&format!(
                    "COVERED_STATE raw=[{}] occluders=[{}]",
                    raw.join(","),
                    details.join(" | ")
                ));
                self.diag_raw = raw.clone();
            }
            let now = Instant::now();
            let hold = move_size_active();
            s.covered = self.covered.update(now, mons, &raw, hold);
            self.next_check = early_check(&self.covered, hold);
        }
        for f in &self.fake {
            match f.as_str() { "battery" => s.on_battery = true, "saver" => s.saver = true, "locked" => s.locked = true, "remote" => s.remote = true, "audio" => s.audio = true, _ => {} }
        }
        s
    }

    /// `Some(loud)` from a completed scan, `None` when the scan itself failed (unknown is not
    /// silence: the gate keeps the last decision until its hold runs out).
    fn audio_elsewhere(&mut self, ignore: &[String]) -> Option<bool> {
        match unsafe { self.loud_session(ignore) } {
            Ok((loud, skipped)) => {
                if skipped > 0 {
                    self.warn_audio(format!("audio session scan skipped {skipped} unreadable session(s); the rest were used"));
                } else if self.audio_warned {
                    self.audio_warned = false;
                    crate::app::log("audio session scan recovered");
                }
                Some(loud)
            }
            Err(e) => {
                self.warn_audio(format!("audio session scan failed: {e}"));
                None
            }
        }
    }

    /// Log a persistent scan problem once, not once per probe: the probe runs about every second.
    fn warn_audio(&mut self, msg: String) {
        if !self.audio_warned {
            self.audio_warned = true;
            crate::app::log(&msg);
        }
    }

    /// Executables that currently hold an active microphone capture stream. A process recording
    /// from the microphone is in a voice call, and its output is conversation, not media: it must
    /// not mute the wallpaper. Empty on any failure, so an unreadable capture side changes nothing.
    unsafe fn voice_exes(&mut self) -> Vec<String> {
        if self.cap.is_none() || self.cap_age >= 30 {
            let en: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(en) => en,
                Err(_) => return Vec::new(),
            };
            let dev = en.GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| en.GetDefaultAudioEndpoint(eCapture, eConsole));
            let Ok(dev) = dev else { return Vec::new() };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return Vec::new() };
            self.cap = Some(mgr);
            self.cap_age = 0;
        }
        self.cap_age += 1;
        let Some(mgr) = self.cap.as_ref() else { return Vec::new() };
        let Ok(list) = mgr.GetSessionEnumerator() else { return Vec::new() };
        let Ok(count) = list.GetCount() else { return Vec::new() };
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(c) = list.GetSession(i) else { continue };
            let Ok(state) = c.GetState() else { continue };
            if state != AudioSessionStateActive { continue; }
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            if c2.IsSystemSoundsSession() == S_OK { continue; }
            let Ok(pid) = c2.GetProcessId() else { continue };
            if pid == 0 { continue; }
            if let Some(exe) = exe_of(pid) { if !exe.is_empty() && !out.contains(&exe) { out.push(exe); } }
        }
        out
    }

    /// One scan of the default output, read-only. `skipped` counts sessions that could not be read:
    /// a single broken session must not hide every other one, which is what one `?` on the first
    /// `GetState` would do. An error here means the endpoint or its manager could not be opened.
    unsafe fn loud_session(&mut self, ignore: &[String]) -> windows::core::Result<(bool, u32)> {
        if self.mgr.is_none() || self.mgr_age >= 30 {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            self.mgr = Some(en.GetDefaultAudioEndpoint(eRender, eMultimedia)?.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?);
            self.mgr_age = 0;
        }
        self.mgr_age += 1;
        let list = self.mgr.as_ref().unwrap().GetSessionEnumerator()?;
        let me = GetCurrentProcessId();
        let voice = self.voice_exes();
        let mut skipped = 0u32;
        for i in 0..list.GetCount()? {
            let Ok(c) = list.GetSession(i) else { skipped += 1; continue; };
            let Ok(state) = c.GetState() else { skipped += 1; continue; };
            if state != AudioSessionStateActive { continue; }
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { skipped += 1; continue; };
            if c2.IsSystemSoundsSession() == S_OK { continue; }
            let Ok(pid) = c2.GetProcessId() else { skipped += 1; continue; };
            if pid == me { continue; }
            let Ok(meter) = c.cast::<IAudioMeterInformation>() else { skipped += 1; continue; };
            let Ok(peak) = meter.GetPeakValue() else { skipped += 1; continue; };
            if peak <= 0.001 { continue; }
            // loud: only now look up whose it is (another copy of this program, or a processor that echoes everything, is not "another app")
            let exe = exe_of(pid).unwrap_or_default();
            if voice_call_exe(&exe, &voice) { continue; }
            if !is_ours(&exe) && !ignore.iter().any(|i| exe.contains(&i.to_lowercase())) { return Ok((true, skipped)); }
        }
        Ok((false, skipped))
    }
}

/// The desktop itself (not the taskbar) is the foreground window.
pub fn desktop_in_front() -> bool {
    let h = unsafe { GetForegroundWindow() };
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    matches!(String::from_utf16_lossy(&buf[..n]).as_str(), "Progman" | "WorkerW")
}

fn is_desktop(h: HWND) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    matches!(String::from_utf16_lossy(&buf[..n]).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd")
}

/// Windows screenshot tools own fullscreen overlay windows. Match the executable name only, so a
/// normal fullscreen app is never excluded; `exe_of` already returns a lower-case path.
pub(crate) fn is_snipping_exe(exe: &str) -> bool {
    let name = exe.rsplit('\\').next().unwrap_or(exe);
    matches!(name, "snippingtool.exe" | "screensketch.exe" | "screenclippinghost.exe")
}

/// Whether this window belongs to the Windows screenshot tool (its snip overlay covers a monitor).
fn is_snipping_tool(h: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
    exe_of(pid).is_some_and(|e| is_snipping_exe(&e))
}

/// Lower-case full path of a process's exe (None when it cannot be opened).
pub(crate) fn exe_of(pid: u32) -> Option<String> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(p);
        ok.then(|| String::from_utf16_lossy(&buf[..n as usize]).to_lowercase())
    }
}

/// Any copy of this program (the wallpaper, its settings window, an installed copy).
fn is_ours(exe: &str) -> bool { exe.ends_with("\\lavendel.exe") || exe.ends_with("\\nj-wallpaper.exe") }

/// Whether a render session belongs to an executable that is using the microphone right now. Such
/// a process is in a voice call: its output is conversation, not media, and must not mute the
/// wallpaper. Matching by executable also covers multi-process apps (Discord, browsers), where the
/// process that records is not the one that renders.
fn voice_call_exe(exe: &str, voice: &[String]) -> bool { !exe.is_empty() && voice.iter().any(|v| v == exe) }

/// A window of this program (its tray menu or the settings window): not "another app".
pub(crate) fn is_own(h: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
    pid == unsafe { GetCurrentProcessId() } || exe_of(pid).is_some_and(|e| is_ours(&e))
}

fn monitor_id(h: HMONITOR) -> Option<String> {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(h, &mut mi as *mut _ as *mut MONITORINFO).as_bool() }.then(|| {
        let n = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
        String::from_utf16_lossy(&mi.szDevice[..n])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn st() -> SysState { SysState::default() }
    fn with(f: impl FnOnce(&mut crate::config::AutoPause)) -> Config { let mut c = Config::default(); f(&mut c.auto_pause); c }
    fn on(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn our_own_exe_is_never_another_app() {
        assert!(is_ours(r"c:\users\a\appdata\local\nj-wallpaper\lavendel.exe") && is_ours(r"c:\temp\lavendel-update\lavendel.exe"));
        assert!(is_ours(r"c:\users\a\appdata\local\nj-wallpaper\nj-wallpaper.exe") && is_ours(r"c:\temp\nj-wallpaper-update\nj-wallpaper.exe"));
        assert!(!is_ours(r"c:\program files\spotify\spotify.exe") && !is_ours(""));
        let ig = crate::config::AudioCfg::default().ignore;
        assert!(ig.iter().any(|i| r"c:\program files\fxsound\fxsound.exe".contains(i.as_str())));
    }

    #[test]
    fn a_process_using_the_microphone_is_a_call_not_media() {
        let voice = vec![r"c:\users\a\appdata\local\discord\app-1.0\discord.exe".to_string()];
        assert!(voice_call_exe(r"c:\users\a\appdata\local\discord\app-1.0\discord.exe", &voice));
        assert!(!voice_call_exe(r"c:\program files\google\chrome\chrome.exe", &voice), "another app still counts");
        assert!(!voice_call_exe("", &voice), "an unknown executable is never assumed to be a call");
        assert!(!voice_call_exe(r"c:\users\a\appdata\local\discord\app-1.0\discord.exe", &[]), "no microphone, no exemption");
    }

    #[test]
    fn screenshot_tool_executables_are_recognised_but_other_apps_are_not() {
        assert!(is_snipping_exe(r"c:\program files\windowsapps\microsoft.screensketch_11.2609.15.0_x64__8wekyb3d8bbwe\snippingtool\snippingtool.exe"));
        assert!(is_snipping_exe(r"c:\windows\system32\screensketch.exe"));
        assert!(is_snipping_exe(r"c:\windows\systemapps\microsoftwindows.client.cbs_cw5n1h2txyewy\screenclippinghost.exe"));
        assert!(!is_snipping_exe(r"c:\program files\game\game.exe"));
        assert!(!is_snipping_exe(""));
    }

    #[test]
    fn manual_and_locked_pause() {
        let mut c = Config::default();
        assert_eq!(decide("A", &st(), &c), (Act::Keep, None));
        c.paused = true;
        assert_eq!(decide("A", &st(), &c), (Act::Pause, Some(Reason::Manual)));
        assert_eq!(decide("A", &SysState { locked: true, ..st() }, &Config::default()), (Act::Pause, Some(Reason::Locked)));
        assert_eq!(decide("A", &SysState { remote: true, ..st() }, &Config::default()), (Act::Pause, Some(Reason::Locked)));
    }

    #[test]
    fn display_off_pauses_without_lifting_manual_pause() {
        let off = SysState { display_off: true, ..st() };
        let mut c = Config::default();
        assert_eq!(decide("A", &off, &c), (Act::Pause, Some(Reason::Display)));
        // A display-off pause is stronger than the default audio Mute.
        assert_eq!(decide("A", &SysState { audio: true, ..off.clone() }, &c), (Act::Pause, Some(Reason::Display)));
        c.paused = true;
        assert_eq!(decide("A", &off, &c), (Act::Pause, Some(Reason::Manual)));
        let on = SysState { display_off: false, ..st() };
        assert_eq!(decide("A", &on, &c), (Act::Pause, Some(Reason::Manual)), "display on must not clear a manual pause");
        c.paused = false;
        assert_eq!(decide("A", &on, &c), (Act::Keep, None));
    }

    /// The whole table: every rule, each action, on the screen it applies to and on the one it does not.
    #[test]
    fn each_rule_does_what_it_is_set_to() {
        let cases: [(&str, SysState, fn(&mut crate::config::AutoPause, Act)); 7] = [
            ("audio", SysState { audio: true, ..st() }, |a, x| a.audio = x),
            ("focus", SysState { focused_on: on(&["A"]), ..st() }, |a, x| a.focus = x),
            ("covered", SysState { covered: on(&["A"]), ..st() }, |a, x| a.covered = x),
            ("fullscreen", SysState { fullscreen_on: on(&["A"]), ..st() }, |a, x| a.fullscreen = x),
            ("battery", SysState { on_battery: true, ..st() }, |a, x| a.battery = x),
            ("saver", SysState { saver: true, ..st() }, |a, x| a.saver = x),
            ("locked", SysState { locked: true, ..st() }, |a, x| a.locked = x),
        ];
        for (name, s, set) in cases {
            for act in [Act::Keep, Act::Mute, Act::Pause, Act::Stop] {
                let c = with(|a| set(a, act));
                assert_eq!(decide("A", &s, &c).0, act, "{name} = {act:?} on A");
            }
            let c = with(|a| set(a, Act::Stop));
            let global = matches!(name, "audio" | "battery" | "saver" | "locked");
            assert_eq!(decide("B", &s, &c).0, if global { Act::Stop } else { Act::Keep }, "{name} on the other screen");
        }
    }

    #[test]
    fn battery_only_when_opted_in() {
        let s = SysState { on_battery: true, ..st() };
        let mut c = Config::default();
        assert_eq!(decide("A", &s, &c).0, Act::Keep);
        c.auto_pause.battery = Act::Pause;
        assert_eq!(decide("A", &s, &c), (Act::Pause, Some(Reason::Battery)));
    }

    #[test]
    fn fullscreen_is_per_monitor() {
        let s = SysState { fullscreen_on: on(&["B"]), ..st() };
        let c = Config::default();
        assert_eq!(decide("A", &s, &c).0, Act::Keep);
        assert_eq!(decide("B", &s, &c), (Act::Pause, Some(Reason::Fullscreen)));
        assert_eq!(decide("B", &s, &with(|a| a.fullscreen = Act::Keep)).0, Act::Keep);
    }

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT { RECT { left: l, top: t, right: r, bottom: b } }
    fn monitor() -> RECT { rect(0, 0, 1920, 1080) }

    #[test]
    fn fullscreen_is_a_strict_client_area() {
        let m = monitor();
        assert_eq!(classify(rect(100, 100, 900, 700), m, false, false, true, false, false), WindowClass::Normal);
        assert_eq!(classify(rect(0, 40, 1920, 1080), m, false, false, true, false, false), WindowClass::Normal, "a title bar keeps the client area smaller");
        assert_eq!(classify(rect(10, 10, 1910, 1070), m, false, false, true, false, false), WindowClass::Normal, "99% is not fullscreen");
        assert_eq!(classify(m, m, false, false, true, false, false), WindowClass::Fullscreen);
        assert_eq!(classify(rect(2, 2, 1918, 1078), m, false, false, true, false, false), WindowClass::Fullscreen, "2 px slack");
        assert_eq!(classify(rect(3, 3, 1917, 1077), m, false, false, true, false, false), WindowClass::Normal, "3 px is outside the slack");
    }

    #[test]
    fn maximized_minimized_and_hidden_are_not_fullscreen() {
        let m = monitor();
        assert_eq!(classify(rect(0, 0, 1920, 1040), m, true, false, true, false, false), WindowClass::Maximized);
        assert_eq!(classify(m, m, true, false, true, false, false), WindowClass::Maximized, "a maximized window is still not fullscreen");
        assert_eq!(classify(m, m, true, false, true, true, false), WindowClass::Maximized, "global D3D does not make a maximized window fullscreen");
        assert_eq!(classify(m, m, false, true, true, false, false), WindowClass::Normal, "minimized");
        assert_eq!(classify(m, m, false, false, false, false, false), WindowClass::Normal, "hidden");
    }

    #[test]
    fn exclusive_and_f11_are_fullscreen() {
        let m = monitor();
        assert_eq!(classify(m, m, false, false, true, false, false), WindowClass::Fullscreen);
        assert_eq!(classify(m, m, false, false, true, true, false), WindowClass::Exclusive);
        assert!(classify(m, m, false, false, true, true, false).fullscreen());
        assert!(!classify(rect(10, 10, 1910, 1070), m, false, false, true, true, false).fullscreen(), "global D3D does not mark a 99% window");
    }

    #[test]
    fn presentation_keeps_its_previous_meaning() {
        let m = monitor();
        assert_eq!(classify(rect(100, 100, 900, 700), m, false, false, true, false, true), WindowClass::Fullscreen);
        assert_eq!(classify(m, m, true, false, true, false, true), WindowClass::Fullscreen, "presentation wins over maximize");
    }

    #[test]
    fn quns_mapping_keeps_presentation_and_ignores_busy() {
        assert_eq!(quns_flags(QUNS_RUNNING_D3D_FULL_SCREEN), (true, false));
        assert_eq!(quns_flags(QUNS_PRESENTATION_MODE), (false, true));
        assert_eq!(quns_flags(QUNS_BUSY), (false, false));
        assert_eq!(quns_flags(QUNS_ACCEPTS_NOTIFICATIONS), (false, false));
    }

    #[test]
    fn covered_default_is_keep_but_explicit_pause_still_works() {
        let s = SysState { covered: on(&["A"]), ..st() };
        assert_eq!(decide("A", &s, &Config::default()), (Act::Keep, None));
        let mut c = Config::default();
        c.auto_pause.covered = Act::Pause;
        assert_eq!(decide("A", &s, &c), (Act::Pause, Some(Reason::Covered)));
    }

    #[test]
    fn covered_is_computed_per_monitor_from_one_rectangle_list() {
        let mons = [
            Monitor { id: "A".into(), rect: rect(0, 0, 1920, 1080), work: rect(0, 0, 1920, 1040), primary: true, refresh: 60 },
            Monitor { id: "B".into(), rect: rect(1920, 0, 3840, 1080), work: rect(1920, 0, 3840, 1040), primary: false, refresh: 60 },
        ];
        assert!(covered_monitors(&mons, &[]).is_empty(), "no windows means nothing is covered");
        assert_eq!(covered_monitors(&mons, &[rect(0, 0, 1920, 1040)]), vec!["A".to_string()], "only the work area matters");
        assert!(covered_monitors(&mons, &[rect(0, 0, 1920, 1039)]).is_empty(), "a one-pixel gap leaves the monitor visible");
        let both = [rect(0, 0, 1920, 1040), rect(1920, 0, 3840, 1040)];
        assert_eq!(covered_monitors(&mons, &both), vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn only_a_recognised_fullscreen_window_is_excluded_from_covered() {
        let fg = HWND(std::ptr::null_mut());
        assert_eq!(scan_exclusion(WindowClass::Normal, fg), None);
        assert_eq!(scan_exclusion(WindowClass::Maximized, fg), None, "a maximized window still feeds Covered");
        assert_eq!(scan_exclusion(WindowClass::Fullscreen, fg), Some(fg));
        assert_eq!(scan_exclusion(WindowClass::Exclusive, fg), Some(fg));
    }

    #[test]
    fn a_fullscreen_pause_is_not_overridden_by_covered_stop() {
        // After the exclusion the fullscreen window is absent from `covered`, so Fullscreen decides.
        let s = SysState { fullscreen_on: on(&["A"]), ..st() };
        let mut c = Config::default();
        c.auto_pause.fullscreen = Act::Pause;
        c.auto_pause.covered = Act::Stop;
        assert_eq!(decide("A", &s, &c), (Act::Pause, Some(Reason::Fullscreen)));
    }

    #[test]
    fn a_fullscreen_stop_still_wins_over_covered_pause() {
        let s = SysState { fullscreen_on: on(&["A"]), ..st() };
        let mut c = Config::default();
        c.auto_pause.fullscreen = Act::Stop;
        c.auto_pause.covered = Act::Pause;
        assert_eq!(decide("A", &s, &c), (Act::Stop, Some(Reason::Fullscreen)));
    }

    fn mon(id: &str, left: i32) -> Monitor {
        Monitor {
            id: id.into(),
            rect: rect(left, 0, left + 1920, 1080),
            work: rect(left, 0, left + 1920, 1040),
            primary: left == 0,
            refresh: 60,
        }
    }

    #[test]
    fn a_brief_open_area_does_not_resume() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        assert!(settle(&mut s, false, t0, false), "a gap starts the 150 ms wait");
        assert!(settle(&mut s, false, t0 + Duration::from_millis(149), false), "still covered before the delay");
        assert!(settle(&mut s, true, t0 + Duration::from_millis(149), false), "the gap disappeared: stay covered");
        assert_eq!(s.pending, None, "the pending resume is cancelled");
    }

    #[test]
    fn a_sustained_open_area_resumes() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        assert!(settle(&mut s, false, t0, false));
        assert!(!settle(&mut s, false, t0 + Duration::from_millis(300), false), "300 ms of a visible gap resume");
        assert_eq!(s.pending, None);
    }

    #[test]
    fn a_brief_full_cover_does_not_pause() {
        let t0 = Instant::now();
        let mut s = CoverState::default();
        assert!(!settle(&mut s, true, t0, false), "coverage starts the 200 ms wait");
        assert!(!settle(&mut s, false, t0 + Duration::from_millis(199), false), "a brief cover never pauses");
        assert_eq!(s.pending, None, "the pending pause is cancelled");
    }

    #[test]
    fn a_sustained_full_cover_pauses() {
        let t0 = Instant::now();
        let mut s = CoverState::default();
        assert!(!settle(&mut s, true, t0, false));
        assert!(!settle(&mut s, true, t0 + Duration::from_millis(199), false), "not before 200 ms");
        assert!(settle(&mut s, true, t0 + Duration::from_millis(200), false));
    }

    #[test]
    fn a_change_back_cancels_the_pending_transition() {
        let t0 = Instant::now();
        let mut s = CoverState::default();
        settle(&mut s, true, t0, false);
        assert!(!settle(&mut s, false, t0 + Duration::from_millis(50), false), "cancelled before the delay");
        settle(&mut s, true, t0 + Duration::from_millis(100), false);
        assert!(!settle(&mut s, true, t0 + Duration::from_millis(250), false), "the wait restarts from the new change");
        assert!(settle(&mut s, true, t0 + Duration::from_millis(300), false));
    }

    #[test]
    fn open_area_during_a_move_does_not_resume() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        assert!(settle(&mut s, false, t0, true));
        assert!(settle(&mut s, false, t0 + Duration::from_secs(2), true), "the 300 ms passed, but the window is still being moved");
        assert!(s.covered);
        assert_eq!(s.pending, Some((false, t0)), "the original moment is kept while the move lasts");
    }

    #[test]
    fn resume_is_immediate_after_the_move_if_the_delay_already_passed() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        assert!(settle(&mut s, false, t0, true));
        assert!(settle(&mut s, false, t0 + Duration::from_millis(299), true));
        assert!(!settle(&mut s, false, t0 + Duration::from_millis(300), false), "the move ended and 300 ms have passed");
        assert_eq!(s.pending, None);
    }

    #[test]
    fn resume_still_waits_when_the_move_ends_before_the_delay() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        assert!(settle(&mut s, false, t0, true));
        assert!(settle(&mut s, false, t0 + Duration::from_millis(100), false), "only 100 ms so far");
        assert!(settle(&mut s, false, t0 + Duration::from_millis(149), false));
        assert!(!settle(&mut s, false, t0 + Duration::from_millis(150), false));
    }

    #[test]
    fn a_full_cover_during_a_move_still_pauses() {
        let t0 = Instant::now();
        let mut s = CoverState::default();
        assert!(!settle(&mut s, true, t0, true));
        assert!(settle(&mut s, true, t0 + Duration::from_millis(200), true), "holding the reveal never blocks pausing");
    }

    #[test]
    fn turning_hold_off_unblocks_the_pending_reveal() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        settle(&mut s, false, t0, true);
        assert!(settle(&mut s, false, t0 + Duration::from_millis(500), true), "blocked while the move is active");
        assert!(!settle(&mut s, false, t0 + Duration::from_millis(501), false), "released at the next probe");
        assert_eq!(s.pending, None);
    }

    #[test]
    fn each_monitor_has_its_own_debounce() {
        let (a, b) = (mon("A", 0), mon("B", 1920));
        let mons = [a.clone(), b.clone()];
        let t0 = Instant::now();
        let mut st = CoveredStabilizer::default();
        assert!(st.update(t0, &mons, &on(&["A"]), false).is_empty(), "A is still waiting");
        assert_eq!(st.update(t0 + Duration::from_millis(200), &mons, &on(&["A"]), false), on(&["A"]));
        // A starts revealing while B starts covering: their timers must not interfere.
        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(st.update(t1, &mons, &on(&["B"]), false), on(&["A"]), "A holds the confirmed state, B is still waiting");
        assert_eq!(st.update(t0 + Duration::from_millis(500), &mons, &on(&["B"]), false), on(&["B"]), "A resumed, B covered");
    }

    #[test]
    fn an_unplugged_monitor_forgets_its_debounce() {
        let (a, b) = (mon("A", 0), mon("B", 1920));
        let t0 = Instant::now();
        let mut st = CoveredStabilizer::default();
        st.update(t0, &[a.clone(), b.clone()], &on(&["A"]), false);
        st.update(t0 + Duration::from_millis(200), &[a.clone(), b], &on(&["A"]), false);
        assert_eq!(st.states.len(), 2);
        st.update(t0 + Duration::from_millis(300), &[a], &on(&["A"]), false);
        assert_eq!(st.states.len(), 1, "the removed monitor's state is dropped");
        assert_eq!(st.states[0].0, "A");
    }

    #[test]
    fn a_pending_reveal_has_a_deadline_at_the_reveal_delay() {
        let t0 = Instant::now();
        let s = CoverState { covered: true, pending: Some((false, t0)) };
        assert_eq!(s.pending_deadline(), Some(t0 + REVEAL_DELAY));
        assert_eq!(REVEAL_DELAY, Duration::from_millis(150));
    }

    #[test]
    fn a_move_holds_back_the_early_deadline() {
        let t0 = Instant::now();
        let st = CoveredStabilizer { states: vec![("A".into(), CoverState { covered: true, pending: Some((false, t0)) })] };
        assert_eq!(early_check(&st, true), None, "no early probe while the reveal cannot be confirmed");
        assert_eq!(early_check(&st, false), Some(t0 + REVEAL_DELAY));
    }

    #[test]
    fn the_earliest_reveal_across_monitors_wins() {
        let t0 = Instant::now();
        let st = CoveredStabilizer {
            states: vec![
                ("A".into(), CoverState { covered: true, pending: Some((false, t0 + Duration::from_millis(80))) }),
                ("B".into(), CoverState { covered: true, pending: Some((false, t0 + Duration::from_millis(20))) }),
            ],
        };
        assert_eq!(st.next_deadline(false), Some(t0 + Duration::from_millis(20) + REVEAL_DELAY));
    }

    #[test]
    fn cancelling_the_pending_reveal_removes_the_deadline() {
        let t0 = Instant::now();
        let mut s = CoverState { covered: true, pending: None };
        settle(&mut s, false, t0, false);
        assert!(s.pending_deadline().is_some());
        settle(&mut s, true, t0 + Duration::from_millis(10), false);
        assert_eq!(s.pending_deadline(), None, "the gap disappeared before confirming");
    }

    #[test]
    fn a_pending_cover_gets_an_early_deadline_too() {
        let t0 = Instant::now();
        let s = CoverState { covered: false, pending: Some((true, t0)) };
        assert_eq!(s.pending_deadline(), Some(t0 + COVER_DELAY));
        let st = CoveredStabilizer { states: vec![("A".into(), s)] };
        assert_eq!(st.next_deadline(false), Some(t0 + COVER_DELAY));
        assert_eq!(st.next_deadline(true), Some(t0 + COVER_DELAY), "a move never blocks a cover");
    }

    #[test]
    fn strongest_rule_wins_and_the_first_on_a_tie() {
        let s = SysState { audio: true, locked: true, fullscreen_on: on(&["A"]), ..st() };
        // audio mutes, locked and fullscreen pause: the first Pause in rule order is Locked
        assert_eq!(decide("A", &s, &Config::default()), (Act::Pause, Some(Reason::Locked)));
        let c = with(|a| a.fullscreen = Act::Stop);
        assert_eq!(decide("A", &s, &c), (Act::Stop, Some(Reason::Fullscreen)));
        // sound elsewhere alone only mutes, and a manual Pause beats it
        let only_audio = SysState { audio: true, ..st() };
        assert_eq!(decide("A", &only_audio, &Config::default()), (Act::Mute, Some(Reason::Audio)));
        let mut c = Config::default();
        c.paused = true;
        assert_eq!(decide("A", &only_audio, &c), (Act::Pause, Some(Reason::Manual)));
    }

    #[test]
    fn a_single_short_sound_does_not_mute() {
        let t0 = Instant::now();
        let mut g = AudioGate::default();
        assert!(!g.observe(Some(true), t0), "one sample is not sustained sound");
        assert!(!g.observe(Some(false), t0 + Duration::from_secs(1)));
        assert!(!g.observe(Some(false), t0 + Duration::from_secs(3)), "the hold ends");
        assert!(!g.observe(Some(true), t0 + Duration::from_secs(5)), "a later blip starts a fresh onset");
    }

    #[test]
    fn sustained_sound_mutes_after_the_onset_and_holds_for_three_seconds() {
        let t0 = Instant::now();
        let mut g = AudioGate::default();
        assert!(!g.observe(Some(true), t0));
        assert!(!g.observe(Some(true), t0 + Duration::from_secs(1)), "the onset is two seconds");
        assert!(g.observe(Some(true), t0 + Duration::from_secs(2)));
        assert!(g.observe(Some(false), t0 + Duration::from_secs(3)), "the hold keeps the rule on");
        assert!(g.observe(Some(false), t0 + Duration::from_secs(4)), "just before the hold ends");
        assert!(!g.observe(Some(false), t0 + Duration::from_secs(5)), "three seconds after the last sound");
    }

    #[test]
    fn a_failed_scan_is_not_silence() {
        let t0 = Instant::now();
        let mut g = AudioGate::default();
        g.observe(Some(true), t0);
        assert!(g.observe(Some(true), t0 + Duration::from_secs(2)));
        assert!(g.observe(None, t0 + Duration::from_secs(3)), "a transient error keeps the decision");
        assert!(g.observe(None, t0 + Duration::from_secs(4)), "still inside the hold");
        assert!(!g.observe(None, t0 + Duration::from_secs(5)), "a scan broken past the hold fails open to Keep");
    }

    #[test]
    fn a_repeating_blip_never_reaches_the_onset() {
        let t0 = Instant::now();
        let sec = Duration::from_secs(1);
        let mut g = AudioGate::default();
        for n in 0..8u32 {
            let t = t0 + sec * (n * 4);
            assert!(!g.observe(Some(true), t), "blip {n} must not mute");
            assert!(!g.observe(Some(false), t + sec));
            assert!(!g.observe(Some(false), t + sec * 2));
            assert!(!g.observe(Some(false), t + sec * 3), "the hold expires before the next blip");
        }
    }

    #[test]
    fn a_rule_that_stops_listening_drops_its_onset() {
        let t0 = Instant::now();
        let mut g = AudioGate::default();
        g.observe(Some(true), t0);
        assert!(g.observe(Some(true), t0 + Duration::from_secs(2)));
        g.reset();
        assert_eq!(g, AudioGate::default(), "no stale on state when the rule is re-enabled");
    }

    #[test]
    fn music_from_another_app_mutes_and_releases_the_wallpaper() {
        let c = with(|a| a.audio = Act::Mute);
        let loud = SysState { audio: true, ..st() };
        assert_eq!(decide("A", &loud, &c), (Act::Mute, Some(Reason::Audio)));
        assert_eq!(decide("A", &loud, &c), (Act::Mute, Some(Reason::Audio)), "the same state changes nothing");
        assert_eq!(decide("A", &st(), &c), (Act::Keep, None), "silence restores the wallpaper");
    }

    #[test]
    fn a_covered_screen_pauses_and_resumes() {
        let c = with(|a| a.covered = Act::Pause);
        let covered = SysState { covered: vec!["A".into()], ..st() };
        assert_eq!(decide("A", &covered, &c), (Act::Pause, Some(Reason::Covered)));
        assert_eq!(decide("A", &covered, &c), (Act::Pause, Some(Reason::Covered)), "no change on repeat");
        assert_eq!(decide("A", &st(), &c), (Act::Keep, None));
    }

    #[test]
    fn a_pending_cover_is_confirmed_at_its_deadline_not_at_the_next_poll() {
        let t0 = Instant::now();
        let mut s = CoverState::default();
        assert!(!settle(&mut s, true, t0, false));
        assert_eq!(s.pending_deadline(), Some(t0 + COVER_DELAY));
        assert!(settle(&mut s, true, t0 + COVER_DELAY, false));
        assert_eq!(s.pending_deadline(), None, "nothing left to wake for");
    }
}
