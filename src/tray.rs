//! Tray icon: left-click opens Settings; right-click opens the control menu (see `model`).
use crate::config::{Config, Quality, Rule};
use crate::settings::tr;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_TRAY: u32 = WM_APP + 1;

/// Result of the menu thread: `wparam` is a command code and `lparam` its payload.
pub const WM_TRAY_CMD: u32 = WM_APP + 2;

/// Delay before the first probe after `TaskbarCreated`: Explorer may still be rebuilding the
/// notification area, so an immediate `NIM_ADD` is premature and likely to fail.
pub fn shell_ready_delay() -> std::time::Duration {
    std::time::Duration::from_millis(1_000)
}

/// Retry delay after `attempt` failed reconciliations: 500 ms, 1 s, 2 s, 5 s, 10 s, then 30 s.
/// The cap keeps a broken shell from being hammered every few seconds. Pure so it is testable.
pub fn retry_delay(attempt: u32) -> std::time::Duration {
    const DELAYS: [u64; 6] = [500, 1_000, 2_000, 5_000, 10_000, 30_000];
    std::time::Duration::from_millis(DELAYS[(attempt as usize).min(DELAYS.len() - 1)])
}

/// The menu is owned by a window created on the same thread as `TrackPopupMenu`, so no
/// cross-thread window ownership is involved. The class is registered once by the main thread.
fn menu_class() -> PCWSTR { w!("NJ-Wallpaper-TrayMenu") }

extern "system" fn menu_wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// Register the menu owner class. Repeated calls are harmless: an existing class is reused.
pub fn register_menu_class() -> Result<()> {
    unsafe {
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(menu_wndproc),
            hInstance: hinst.into(),
            lpszClassName: menu_class(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            let err = GetLastError();
            if err != ERROR_CLASS_ALREADY_EXISTS { return Err(Error::from_win32()); }
        }
        Ok(())
    }
}

/// A hidden top-level owner for the menu, created on the calling (menu) thread.
pub fn create_menu_owner() -> Result<HWND> {
    unsafe {
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            menu_class(),
            w!("LAVENDEL tray menu"),
            WS_POPUP | WS_VISIBLE,
            0, 0, 0, 0,
            None, None, hinst, None,
        )
    }
}

/// The exe's own icon (resource 1, embedded by build.rs from assets/app.ico) at the exact size: Windows picks
/// the hand-tuned frame. Reading the .ico bytes with LookupIconIdFromDirectoryEx was wrong: that wants a
/// resource directory, not a file, so the tray showed a wrong or default icon.
pub fn icon(px: i32) -> HICON {
    // The tray icon is loaded once per process: repeated NIM_ADD attempts must reuse the same
    // handle instead of leaking a new HICON each time. The size is fixed by the only caller.
    static ICON: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    let raw = *ICON.get_or_init(|| unsafe {
        let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        match LoadImageW(HINSTANCE(module.0), PCWSTR(1 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR) {
            Ok(h) => h.0 as isize,
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default().0 as isize,
        }
    });
    HICON(raw as *mut std::ffi::c_void)
}

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() }
}

pub fn tooltip(cfg: &Config, current: Option<&str>, ru: bool) -> String {
    let q = tr(&format!("q_{:?}", cfg.quality), ru);
    match (cfg.paused, current) {
        (true, _) => format!("LAVENDEL — {}", tr("paused", ru)),
        (false, Some(f)) => format!("LAVENDEL — {f} · {q}"),
        (false, None) => format!("LAVENDEL · {q}"),
    }
}

/// Copy `text` into a fixed UTF-16 field of the notify structure, cut to fit and NUL-ended.
fn put(dst: &mut [u16], text: &str) {
    let w: Vec<u16> = text.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn set_tip(nid: &mut NOTIFYICONDATAW, tip: &str) { put(&mut nid.szTip, tip); }

/// The operation chosen from the shell's actual icon state. `Modify` is never used blindly for a
/// missing icon and `Add` is never used for one that is already present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IconOp { Add, Modify }

fn op_for_present(present: bool) -> IconOp {
    if present { IconOp::Modify } else { IconOp::Add }
}

impl IconOp {
    fn code(self) -> NOTIFY_ICON_MESSAGE {
        match self { IconOp::Add => NIM_ADD, IconOp::Modify => NIM_MODIFY }
    }
    /// The opposite operation, used once to close the race between the probe and the call.
    fn flip(self) -> IconOp {
        match self { IconOp::Add => IconOp::Modify, IconOp::Modify => IconOp::Add }
    }
    fn name(self) -> &'static str {
        match self { IconOp::Add => "NIM_ADD", IconOp::Modify => "NIM_MODIFY" }
    }
}

/// Ask the shell whether this window's icon (`uID` 1) currently exists.
/// `Shell_NotifyIconGetRect` reports the real notification-area state, unlike a local "registered"
/// flag, which can desync after `TaskbarCreated` or a display change.
fn icon_present(hwnd: HWND) -> bool {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    unsafe { Shell_NotifyIconGetRect(&id).is_ok() }
}

fn full(hwnd: HWND, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = data(hwnd);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon(unsafe { GetSystemMetrics(SM_CXSMICON) });
    set_tip(&mut nid, tip);
    nid
}

fn send(op: IconOp, hwnd: HWND, tip: &str) -> bool {
    unsafe { Shell_NotifyIconW(op.code(), &full(hwnd, tip)).as_bool() }
}

/// Keep the callback format used by `wndproc`: version 4 places the notification message in the
/// low word of `lParam`, which is exactly what the current handler masks.
fn set_version(hwnd: HWND) {
    let mut nid = data(hwnd);
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    unsafe { let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid); }
}

/// Reconcile the tray icon with the shell: probe the real state, use `NIM_MODIFY` when the icon is
/// present and `NIM_ADD` only when it is absent. The opposite operation is tried once if the first
/// fails, closing the race between the probe and the shell call. `GetLastError` is logged only as
/// a hint; `Shell_NotifyIconW` does not define it as a reliable reason.
pub fn add(hwnd: HWND, tip: &str) -> bool {
    // TEMPORARY startup diagnostics
    let diag_at = std::time::Instant::now();
    let present = icon_present(hwnd);
    let first = op_for_present(present);
    let mut op = first;
    let mut ok = send(first, hwnd, tip);
    if !ok {
        op = first.flip();
        ok = send(op, hwnd, tip);
    }
    if ok {
        set_version(hwnd);
    } else {
        let hint = unsafe { GetLastError() };
        crate::app::log(&format!(
            "tray: {} failed (last op {}; GetLastError={hint:?} is not a reliable reason)",
            first.name(), op.name()
        ));
    }
    // TEMPORARY startup diagnostics
    crate::bootdiag::mark(&format!(
        "tray add: ok={ok} present={present} op={} ({} ms)",
        op.name(), diag_at.elapsed().as_millis()
    ));
    ok
}

pub fn update(hwnd: HWND, tip: &str) {
    let mut nid = data(hwnd);
    nid.uFlags = NIF_TIP;
    set_tip(&mut nid, tip);
    unsafe { let _ = Shell_NotifyIconW(NIM_MODIFY, &nid); }
}

/// Delete on exit unconditionally. A local flag can be stale after `TaskbarCreated` or a raced
/// probe, and skipping `NIM_DELETE` would leave a ghost icon until Explorer restarts.
pub fn remove(hwnd: HWND) {
    unsafe { let _ = Shell_NotifyIconW(NIM_DELETE, &data(hwnd)); }
}

/// What a menu entry does. The wallpaper process turns each into a config change or an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd { Pause, Mute, Volume(u8), Next(usize), Rule(Rule), Quality(Quality), Settings, Quit }

/// Encode a menu command into two plain words for `PostMessageW`. No Rust object or pointer
/// crosses the thread boundary; the main thread decodes the message again.
pub fn encode_cmd(cmd: Cmd) -> (usize, usize) {
    match cmd {
        Cmd::Pause => (0, 0),
        Cmd::Mute => (1, 0),
        Cmd::Volume(v) => (2, v as usize),
        Cmd::Next(i) => (3, i),
        Cmd::Rule(Rule::Audio) => (4, 0),
        Cmd::Rule(Rule::Focus) => (4, 1),
        Cmd::Rule(Rule::Covered) => (4, 2),
        Cmd::Rule(Rule::Fullscreen) => (4, 3),
        Cmd::Rule(Rule::Battery) => (4, 4),
        Cmd::Rule(Rule::Saver) => (4, 5),
        Cmd::Rule(Rule::Locked) => (4, 6),
        Cmd::Quality(Quality::Low) => (5, 0),
        Cmd::Quality(Quality::Balanced) => (5, 1),
        Cmd::Quality(Quality::High) => (5, 2),
        Cmd::Settings => (6, 0),
        Cmd::Quit => (7, 0),
    }
}

pub fn decode_cmd(code: usize, arg: usize) -> Option<Cmd> {
    match code {
        0 => Some(Cmd::Pause),
        1 => Some(Cmd::Mute),
        2 => u8::try_from(arg).ok().map(Cmd::Volume),
        3 => Some(Cmd::Next(arg)),
        4 => Rule::ALL.get(arg).copied().map(Cmd::Rule),
        5 => [Quality::Low, Quality::Balanced, Quality::High].get(arg).copied().map(Cmd::Quality),
        6 => Some(Cmd::Settings),
        7 => Some(Cmd::Quit),
        _ => None,
    }
}

/// The menu as plain data (labels already in the app language), so it can be tested without a window.
#[derive(Debug, Clone, PartialEq)]
pub enum Item { Cmd { cmd: Cmd, label: String, on: bool }, Sub(String, Vec<Item>), Sep }

pub const VOLUMES: [u8; 5] = [10, 25, 50, 75, 100];

fn rule_key(r: Rule) -> &'static str {
    match r { Rule::Audio => "ap_audio", Rule::Focus => "ap_focus", Rule::Covered => "ap_covered", Rule::Fullscreen => "ap_fullscreen",
        Rule::Battery => "ap_battery", Rule::Saver => "ap_saver", Rule::Locked => "ap_locked" }
}

/// `screens` = the number shown for each screen ("Screen 2"), main one first.
pub fn model(cfg: &Config, ru: bool, screens: &[usize]) -> Vec<Item> {
    let item = |cmd, key: &str, on| Item::Cmd { cmd, label: tr(key, ru), on };
    let screen = |n: usize| tr("screen", ru).replace("{n}", &n.to_string());
    let mut m = vec![
        item(Cmd::Pause, if cfg.paused { "tray_resume" } else { "tray_pause" }, false),
        item(Cmd::Mute, "tray_mute", cfg.audio.muted),
        Item::Sub(tr("tray_volume", ru), VOLUMES.iter().map(|&v| Item::Cmd { cmd: Cmd::Volume(v), label: format!("{v}%"), on: cfg.audio.volume == v }).collect()),
    ];
    match screens {
        [] => {}
        [_] => m.push(item(Cmd::Next(0), "tray_next", false)),
        _ => m.push(Item::Sub(tr("tray_next", ru), screens.iter().enumerate().map(|(i, &n)| Item::Cmd { cmd: Cmd::Next(i), label: screen(n), on: false }).collect())),
    }
    m.push(Item::Sub(tr("tray_rules", ru), Rule::ALL.iter().map(|&r| item(Cmd::Rule(r), rule_key(r), cfg.auto_pause.get(r) != crate::config::Act::Keep)).collect()));
    m.push(Item::Sub(tr("quality", ru), [Quality::Low, Quality::Balanced, Quality::High].iter().map(|&q| item(Cmd::Quality(q), &format!("q_{q:?}"), cfg.quality == q)).collect()));
    m.extend([Item::Sep, item(Cmd::Settings, "tray_settings", false), Item::Sep, item(Cmd::Quit, "footer_quit", false)]);
    m
}

/// Apply a command that only changes the config; false for the ones the app handles itself.
pub fn apply(cfg: &mut Config, cmd: Cmd) -> bool {
    match cmd {
        Cmd::Pause => cfg.paused = !cfg.paused,
        Cmd::Mute => cfg.audio.muted = !cfg.audio.muted,
        // picking a level is asking to hear it
        Cmd::Volume(v) => { cfg.audio.volume = v; cfg.audio.muted = false; }
        Cmd::Rule(r) => cfg.auto_pause.toggle(r),
        Cmd::Quality(q) => cfg.quality = q,
        Cmd::Next(_) | Cmd::Settings | Cmd::Quit => return false,
    }
    true
}

unsafe fn build(items: &[Item], cmds: &mut Vec<Cmd>) -> Option<HMENU> {
    let m = CreatePopupMenu().ok()?;
    for it in items {
        let _ = match it {
            Item::Sep => AppendMenuW(m, MF_SEPARATOR, 0, None),
            Item::Cmd { cmd, label, on } => {
                cmds.push(*cmd);
                AppendMenuW(m, if *on { MF_STRING | MF_CHECKED } else { MF_STRING }, cmds.len(), &HSTRING::from(label.as_str()))
            }
            Item::Sub(label, kids) => match build(kids, cmds) { Some(s) => AppendMenuW(m, MF_POPUP, s.0 as usize, &HSTRING::from(label.as_str())), None => Ok(()) },
        };
    }
    Some(m)
}

/// Shows the menu at the cursor and returns the chosen command.
pub fn menu(hwnd: HWND, items: &[Item]) -> Option<Cmd> {
    unsafe {
        let mut cmds = Vec::new();
        let m = build(items, &mut cmds)?;
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd); // so the menu closes when clicking elsewhere
        let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_LEFTALIGN;
        let id = TrackPopupMenu(m, flags, pt.x, pt.y, 0, hwnd, None);
        // The documented benign message: makes a second menu appear normally and lets the
        // foreground switch complete after a tray menu.
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
        (id.0 as usize).checked_sub(1).and_then(|i| cmds.get(i).copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tooltip_text() {
        let mut c = Config::default();
        assert_eq!(tooltip(&c, Some("Rain.mp4"), false), "LAVENDEL — Rain.mp4 · Balanced");
        assert_eq!(tooltip(&c, Some("Rain.mp4"), true), "LAVENDEL — Rain.mp4 · Сбалансированное");
        c.paused = true;
        assert_eq!(tooltip(&c, None, false), "LAVENDEL — Paused");
        assert_eq!(tooltip(&c, None, true), "LAVENDEL — Пауза");
    }
    fn cmds(items: &[Item]) -> Vec<(Cmd, bool)> {
        items.iter().flat_map(|i| match i {
            Item::Cmd { cmd, on, .. } => vec![(*cmd, *on)],
            Item::Sub(_, k) => cmds(k),
            Item::Sep => vec![],
        }).collect()
    }
    fn label(items: &[Item], c: Cmd) -> String {
        items.iter().find_map(|i| match i {
            Item::Cmd { cmd, label, .. } if *cmd == c => Some(label.clone()),
            Item::Sub(_, k) => Some(label(k, c)).filter(|l| !l.is_empty()),
            _ => None,
        }).unwrap_or_default()
    }

    #[test]
    fn menu_model_has_every_control_and_reflects_state() {
        let mut c = Config::default();
        let m = model(&c, false, &[1]);
        let all = cmds(&m);
        for want in [Cmd::Pause, Cmd::Mute, Cmd::Volume(50), Cmd::Next(0), Cmd::Rule(Rule::Audio),
                     Cmd::Rule(Rule::Locked), Cmd::Quality(Quality::High), Cmd::Settings, Cmd::Quit] {
            assert!(all.iter().any(|(x, _)| *x == want), "{want:?} missing");
        }
        let on = |c: Cmd| all.iter().find(|(x, _)| *x == c).unwrap().1;
        assert!(on(Cmd::Mute) && on(Cmd::Volume(50)) && !on(Cmd::Volume(25)), "muted on first run, 50 %");
        assert!(on(Cmd::Rule(Rule::Audio)) && on(Cmd::Rule(Rule::Fullscreen)) && !on(Cmd::Rule(Rule::Battery)));
        assert!(on(Cmd::Quality(Quality::Balanced)));
        assert_eq!(label(&m, Cmd::Pause), "Pause all");
        c.paused = true; c.audio.muted = false;
        let m = model(&c, false, &[1]);
        assert_eq!(label(&m, Cmd::Pause), "Resume all");
        assert!(!cmds(&m).iter().find(|(x, _)| *x == Cmd::Mute).unwrap().1);
    }

    #[test]
    fn next_wallpaper_is_per_screen_only_with_several_screens() {
        let c = Config::default();
        assert!(!model(&c, false, &[1]).iter().any(|i| matches!(i, Item::Sub(l, _) if l == "Next wallpaper")));
        let m = model(&c, false, &[1, 2]);
        assert_eq!(label(&m, Cmd::Next(1)), "Screen 2");
        assert!(cmds(&model(&c, false, &[])).iter().all(|(x, _)| !matches!(x, Cmd::Next(_))));
    }

    #[test]
    fn menu_is_russian_when_asked() {
        let c = Config::default();
        let (en, ru) = (model(&c, false, &[1]), model(&c, true, &[1]));
        assert_eq!(cmds(&en), cmds(&ru));
        assert_eq!(label(&ru, Cmd::Pause), "Приостановить всё");
        assert_ne!(label(&ru, Cmd::Quit), label(&en, Cmd::Quit));
    }

    #[test]
    fn every_menu_label_exists_in_both_languages() {
        fn labels(items: &[Item], out: &mut Vec<String>) {
            for i in items { match i { Item::Cmd { label, .. } => out.push(label.clone()), Item::Sub(l, k) => { out.push(l.clone()); labels(k, out); } Item::Sep => {} } }
        }
        for ru in [false, true] {
            let mut all = vec![];
            labels(&model(&Config::default(), ru, &[1, 2]), &mut all);
            assert!(all.len() > 20 && all.iter().all(|l| !l.trim().is_empty() && !l.contains("{n}")), "ru={ru}: {all:?}");
        }
    }

    #[test]
    fn commands_change_the_config() {
        let mut c = Config::default();
        assert!(apply(&mut c, Cmd::Volume(75)));
        assert_eq!((c.audio.volume, c.audio.muted), (75, false), "a volume preset unmutes");
        assert!(apply(&mut c, Cmd::Mute) && c.audio.muted);
        assert!(apply(&mut c, Cmd::Pause) && c.paused);
        assert!(apply(&mut c, Cmd::Rule(Rule::Battery)) && c.auto_pause.battery == crate::config::Act::Pause);
        assert!(apply(&mut c, Cmd::Rule(Rule::Battery)) && c.auto_pause.battery == crate::config::Act::Keep);
        let before = c.clone();
        assert!(!apply(&mut c, Cmd::Quit) && !apply(&mut c, Cmd::Next(0)) && !apply(&mut c, Cmd::Settings));
        assert_eq!(c, before);
    }

    #[test]
    fn the_embedded_icon_loads_at_tray_sizes() {
        for px in [16, 20, 24, 32] {
            let module = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap() };
            assert!(unsafe { LoadImageW(HINSTANCE(module.0), PCWSTR(1 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR) }.is_ok(), "{px} px");
        }
    }

    #[test]
    fn commands_round_trip_through_the_post_message_words() {
        let mut all = vec![Cmd::Pause, Cmd::Mute, Cmd::Volume(0), Cmd::Volume(100), Cmd::Next(0), Cmd::Next(7), Cmd::Settings, Cmd::Quit];
        all.extend(Rule::ALL.iter().copied().map(Cmd::Rule));
        all.extend([Quality::Low, Quality::Balanced, Quality::High].into_iter().map(Cmd::Quality));
        for cmd in all {
            let (code, arg) = encode_cmd(cmd);
            assert_eq!(decode_cmd(code, arg), Some(cmd), "{cmd:?}");
        }
        assert_eq!(decode_cmd(99, 0), None);
        assert_eq!(decode_cmd(2, 256), None);
        assert_eq!(decode_cmd(4, Rule::ALL.len()), None);
        assert_eq!(decode_cmd(5, 3), None);
    }

    #[test]
    fn the_menu_owner_window_is_created_on_the_menu_thread() {
        register_menu_class().unwrap();
        std::thread::spawn(|| {
            let owner = create_menu_owner().unwrap();
            assert!(!owner.0.is_null());
            assert!(unsafe { DestroyWindow(owner).is_ok() });
        }).join().unwrap();
    }

    #[test]
    fn existing_icon_uses_modify_and_missing_icon_uses_add() {
        assert_eq!(op_for_present(true), IconOp::Modify, "an existing icon is never added again");
        assert_eq!(op_for_present(false), IconOp::Add, "a missing icon is only added");
        assert_eq!(IconOp::Add.flip(), IconOp::Modify, "a failed add retries as modify");
        assert_eq!(IconOp::Modify.flip(), IconOp::Add, "a failed modify retries as add");
    }

    #[test]
    fn tray_retry_backoff_grows_and_caps() {
        use std::time::Duration;
        assert_eq!(shell_ready_delay(), Duration::from_secs(1), "give Explorer time to rebuild its tray");
        assert_eq!(retry_delay(0), Duration::from_millis(500));
        assert_eq!(retry_delay(1), Duration::from_secs(1));
        assert_eq!(retry_delay(2), Duration::from_secs(2));
        assert_eq!(retry_delay(3), Duration::from_secs(5));
        assert_eq!(retry_delay(4), Duration::from_secs(10));
        assert_eq!(retry_delay(5), Duration::from_secs(30));
        assert_eq!(retry_delay(50), Duration::from_secs(30), "never exceeds the cap");
    }
}
