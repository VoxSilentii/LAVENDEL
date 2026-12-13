//! `NJ-Wallpaper.exe /settings`: a short-lived WebView2 window. Every control writes `config.toml`
//! (the wallpaper process re-reads it every 500 ms); the only other things it does are thumbnails
//! and file copies, on background threads.
pub(crate) mod library;
mod thumbs;
mod workshop;

use crate::config::{self, AutostartMode, Config, Theme};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use windows::core::*;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, FindWindowW, SetWindowLongPtrW, ShowWindow, GWLP_WNDPROC,
    SW_RESTORE, SW_SHOWNORMAL, WM_DISPLAYCHANGE, WNDPROC,
};
use wry::{DragDropEvent, WebContext, WebViewBuilder};

const I18N: &str = include_str!("ui/i18n.json");
const HTML: &str = include_str!("ui/index.html");
const CSS: &str = include_str!("ui/style.css");
const JS: &str = include_str!("ui/app.js");
const SIG: &str = include_str!("ui/nj-signature.js");
const VGRID: &str = include_str!("ui/vgrid.js");
const THUMBS: &str = include_str!("ui/thumbcache.js");

/// Same lists as `media::kind` (a test keeps them in step).
const EXTS: &[&str] = &["jpg", "jpeg", "png", "bmp", "webp", "tif", "tiff", "mp4", "webm", "mkv", "mov", "m4v", "wmv"];

/// Official Wallpaper Engine Workshop browse page; opened in the user's browser, never in the webview.
const WORKSHOP_URL: &str = "https://steamcommunity.com/workshop/browse/?appid=431960";

enum Ev { Js(String), Exit, Theme(Option<bool>), Show, Displays }

type Proxy = EventLoopProxy<Ev>;

fn push(p: &Proxy, v: Value) { let _ = p.send_event(Ev::Js(format!("njw.recv({v})"))); }

// The settings window's original proc and the proxy, kept for the process lifetime so the
// display-change hook can forward every message to tao unchanged.
thread_local! {
    static DISPLAY_HOOK: RefCell<Option<(WNDPROC, Proxy)>> = const { RefCell::new(None) };
}

/// tao 0.38 does not surface `WM_DISPLAYCHANGE`; subclassing the window turns the broadcast into
/// an event, so the open page can refresh its monitor list without polling.
unsafe extern "system" fn display_hook(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let prev = DISPLAY_HOOK.with(|h| {
        let h = h.borrow();
        let Some((prev, proxy)) = h.as_ref() else { return None };
        if msg == WM_DISPLAYCHANGE { let _ = proxy.send_event(Ev::Displays); }
        *prev
    });
    match prev {
        Some(prev) => unsafe { CallWindowProcW(Some(prev), hwnd, msg, wp, lp) },
        None => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// The embedded translation table, parsed once for the life of the process.
fn i18n() -> &'static Value {
    static PARSED: OnceLock<Value> = OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(I18N).unwrap_or(Value::Null))
}

/// UI string in one language from the embedded table.
pub fn tr(key: &str, ru: bool) -> String {
    i18n()[key][if ru { "ru" } else { "en" }]
        .as_str()
        .map(String::from)
        .unwrap_or_default()
}

// ---- config: read-modify-write, never over a file that does not parse ----

fn load_strict() -> Option<Config> {
    let p = config::path();
    match std::fs::read_to_string(&p) {
        Ok(s) => toml::from_str(&s).ok(),
        Err(_) => if p.exists() { None } else { Some(Config::default()) },
    }
}

fn cfg_mtime() -> Option<SystemTime> {
    std::fs::metadata(config::path()).and_then(|m| m.modified()).ok()
}

/// A named auto-reset event shared by every copy of the settings process. A second launch signals it
/// so the already running window restores itself instead of creating another window.
fn show_event_name() -> PCWSTR {
    if crate::install::dev() { w!("Local\\NJ-Wallpaper-ShowSettings-Dev") } else { w!("Local\\NJ-Wallpaper-ShowSettings") }
}

/// Created before the single-instance mutex, so a second launch can always signal it.
pub fn create_show_event() -> Result<HANDLE> {
    unsafe { CreateEventW(None, false, false, show_event_name()) }
}

pub fn signal_show_event(h: HANDLE) {
    unsafe { let _ = SetEvent(h); }
}

/// True when a settings window is already running and was asked to show itself.
pub fn signal_running() -> bool {
    unsafe {
        match OpenEventW(EVENT_MODIFY_STATE, false, show_event_name()) {
            Ok(h) => {
                let ok = SetEvent(h).is_ok();
                let _ = CloseHandle(h);
                ok
            }
            Err(_) => false,
        }
    }
}

/// Every edit reads the current file and writes it back under the cross-process config mutex.
fn update(f: impl FnOnce(&mut Config)) -> Option<Config> {
    match config::update(f) {
        Ok(c) => c,
        Err(e) => {
            crate::app::log(&format!("settings: save config: {e}"));
            None
        }
    }
}

/// Set `value` at `path` ("screens", "\\.\DISPLAY1", "file") in the config's JSON shape; the result must still be a valid Config.
fn set_path(c: &Config, path: &[String], value: Value) -> Option<Config> {
    let mut v = serde_json::to_value(c).ok()?;
    let mut cur = &mut v;
    for k in path { cur = cur.as_object_mut()?.entry(k.clone()).or_insert(json!({})); }
    *cur = value;
    serde_json::from_value(v).ok()
}

// ---- library ----

fn is_media(p: &Path) -> bool { crate::media::kind(p).is_some() }

/// Numbers the temporary part files; the free-name + copy + rename sequence itself is serialized
/// by `library::lock_ops`, together with moves, renames and removals.
static COPY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Copy one media file into `lib` under a free name; returns the new path. Streams the bytes (a
/// large video is never read into memory), writes a temporary `.part` and never overwrites.
fn copy_one(f: &Path, lib: &Path) -> Option<PathBuf> {
    copy_one_checked(f, lib, |_| true)
}

/// Copy one media file into `lib` under a free name; `check` sees the opened source first (the
/// Workshop import validates the exact handle it copies). Streams the bytes, writes a temporary
/// `.part` and never overwrites.
fn copy_one_checked(
    f: &Path,
    lib: &Path,
    check: impl Fn(&mut std::fs::File) -> bool,
) -> Option<PathBuf> {
    let _g = library::lock_ops();
    if !f.is_file() || !is_media(f) {
        return None;
    }
    let mut src = std::fs::File::open(f).ok()?;
    if !check(&mut src) {
        return None;
    }
    if std::io::Seek::seek(&mut src, std::io::SeekFrom::Start(0)).is_err() {
        return None;
    }
    if std::fs::create_dir_all(lib).is_err() {
        return None;
    }
    let (stem, ext) = (
        f.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        f.extension()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    );
    for _ in 0..8 {
        let dest = library::free_name(lib, &stem, &ext);
        if dest.exists() {
            continue;
        }
        let part = lib.join(format!(
            ".njw-{}-{}.part",
            std::process::id(),
            COPY_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut out = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
        {
            Ok(x) => x,
            Err(_) => continue,
        };
        let copied = std::io::copy(&mut src, &mut out);
        drop(out);
        if copied.is_err() {
            let _ = std::fs::remove_file(&part);
            return None;
        }
        if dest.exists() {
            let _ = std::fs::remove_file(&part);
            if std::io::Seek::seek(&mut src, std::io::SeekFrom::Start(0)).is_err() {
                return None;
            }
            continue;
        }
        if library::rename_noreplace(&part, &dest).is_ok() {
            return Some(dest);
        }
        let _ = std::fs::remove_file(&part);
        return None;
    }
    None
}

/// Copy picked/dropped files into the library under a free name; returns how many.
fn copy_in(files: &[PathBuf], lib: &Path) -> usize {
    let _ = std::fs::create_dir_all(lib);
    files
        .iter()
        .filter(|f| f.parent() != Some(lib))
        .filter(|f| copy_one(f, lib).is_some())
        .count()
}

// ---- library commands from the page: files, folders, Recycle Bin ----

/// Seed of the Random sort: kept for the session so the grid does not reshuffle on every repaint.
static SEED: AtomicU64 = AtomicU64::new(0x4e4a_5741);
fn seed() -> u64 { SEED.load(Ordering::Relaxed) }
fn reshuffle() { SEED.store(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1), Ordering::Relaxed); }

fn paths_of(m: &Value) -> Vec<PathBuf> { m["paths"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(PathBuf::from)).collect() }

/// One library operation's temporary screen state. A release writes `file = None` only for the
/// videos it selected; the token lets the matching repoint restore exactly those blanks and never
/// a screen that the user picked or another operation blanked in the meantime.
#[derive(Clone, Debug)]
struct Release { token: u64, screens: Vec<(String, PathBuf)> }

static RELEASE_SEQ: AtomicU64 = AtomicU64::new(1);
/// Screen id -> token of the operation that currently owns its temporary `None`. It is only
/// bookkeeping for `repoint`; config.toml itself is still changed under `config::update`.
static RELEASE_OWNERS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn owners() -> std::sync::MutexGuard<'static, BTreeMap<String, u64>> {
    RELEASE_OWNERS.lock().unwrap_or_else(|e| e.into_inner())
}
fn claim_owner(id: &str, token: u64) { owners().insert(id.to_string(), token); }
fn forget_owner(id: &str) { owners().remove(id); }
fn take_owner(id: &str, token: u64) -> bool {
    let mut m = owners();
    if m.get(id) == Some(&token) { m.remove(id); true } else { false }
}

/// Blank the videos selected by `pred` and record them for `token`.
fn release_in(c: &mut Config, token: u64, pred: &dyn Fn(&Path) -> bool, out: &mut Vec<(String, PathBuf)>) {
    for (id, s) in c.screens.iter_mut() {
        if let Some(f) = s.file.clone().filter(|f| crate::media::kind(f) == Some("video") && pred(f)) {
            s.file = None;
            out.push((id.clone(), f));
            claim_owner(id, token);
        }
    }
}

/// Stop videos that `pred` selects from playing (a playing video holds its file open): their screens go
/// blank in config.toml and the wallpaper process lets go within its 500 ms poll.
fn release_videos(pred: impl Fn(&Path) -> bool) -> Release {
    let token = RELEASE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut release = Release { token, screens: Vec::new() };
    let saved = update(|c| release_in(c, token, &pred, &mut release.screens));
    if saved.is_none() {
        // The write failed: do not restore anything, and give up claims another write may have made.
        for (id, _) in &release.screens { take_owner(id, token); }
        release.screens.clear();
    }
    if !release.screens.is_empty() { std::thread::sleep(std::time::Duration::from_millis(900)); }
    release
}

/// The page assigned a wallpaper to a screen: any older release no longer owns that screen's
/// temporary state, even if the new value is `None`.
fn user_screen_file(path: &[String]) -> Option<&str> {
    if path.len() != 3 || path[0] != "screens" || path[2] != "file" {
        return None;
    }
    Some(path[1].as_str())
}

/// Restore only the screens this release blanked and that are still blank. A screen blanked by a
/// newer operation keeps that operation's token; a screen the user changed is left alone.
fn repoint_in(c: &mut Config, release: &Release, map: &dyn Fn(&Path) -> Option<PathBuf>) {
    for (id, f) in &release.screens {
        if take_owner(id, release.token) && c.screens.get(id).is_some_and(|s| s.file.is_none()) {
            let to = map(f).unwrap_or_else(|| f.clone());
            c.screens.entry(id.clone()).or_default().file = Some(to);
        }
    }
    library::remap(c, map);
}

/// Point every screen at the new place of its file (`map` = None leaves it), and put back only the
/// screens this operation itself blanked in `release_videos`.
fn repoint(release: Release, map: &dyn Fn(&Path) -> Option<PathBuf>) {
    update(|c| repoint_in(c, &release, map));
}

/// One library command: affected files, failures, and moves that had to take a new name because
/// the destination already held a file with that name.
type Op = std::result::Result<(usize, usize, usize), &'static str>;

/// Moves that could not keep their name because the destination already had one.
fn renamed_count(done: &[(PathBuf, PathBuf)]) -> usize {
    done.iter().filter(|(from, to)| from.file_name() != to.file_name()).count()
}

fn op_move(c: &Config, m: &Value) -> Op {
    let (paths, folder) = (paths_of(m), str_of(m, "folder"));
    if m["create"].as_bool() == Some(true) && !folder.is_empty() {
        match library::make_folder(&c.library, folder) { Ok(_) | Err("lib_err_exists") => {}, Err(e) => return Err(e) }
    }
    let release = release_videos(|f| paths.iter().any(|p| crate::install::same_path(p, f)));
    let (done, failed) = library::move_files(&c.library, &paths, folder);
    repoint(release, &|f| done.iter().find(|(a, _)| crate::install::same_path(a, f)).map(|(_, b)| b.clone()));
    if done.is_empty() && failed > 0 { Err("lib_err_move") } else { Ok((done.len(), failed, renamed_count(&done))) }
}

fn op_rename(c: &Config, m: &Value) -> Op {
    let old = PathBuf::from(str_of(m, "path"));
    let release = release_videos(|f| crate::install::same_path(&old, f));
    let r = library::rename_file(&c.library, &old, str_of(m, "name"));
    let new = r.as_ref().ok().cloned();
    repoint(release, &|f| new.clone().filter(|_| crate::install::same_path(&old, f)));
    r.map(|_| (1, 0, 0))
}

fn op_remove(c: &Config, m: &Value) -> Op {
    let all = paths_of(m);
    let paths = library::removable(&c.library, &all);
    let order: Vec<PathBuf> = library::list(&c.library, c.lib_sort, seed()).into_iter().map(|e| e.path).collect();
    // a screen showing a removed file moves on first; a video is let go before the file is touched
    let mut video = false;
    update(|c| for (_, s) in c.screens.iter_mut() {
        if let Some(f) = s.file.clone().filter(|f| paths.iter().any(|p| crate::install::same_path(p, f))) {
            video |= crate::media::kind(&f) == Some("video");
            s.file = library::fallback(&order, &paths, &f);
        }
    });
    if video { std::thread::sleep(std::time::Duration::from_millis(900)); }
    let ok = paths.iter().filter(|p| library::recycle_checked(&c.library, p).is_ok()).count();
    if ok == 0 && !all.is_empty() { Err("lib_err_remove") } else { Ok((ok, all.len() - ok, 0)) }
}

fn op_folder(c: &Config, m: &Value) -> Op {
    match str_of(m, "cmd") {
        "mkdir" => library::make_folder(&c.library, str_of(m, "name")).map(|_| (1, 0, 0)),
        "rmdir" => library::remove_folder(&c.library, str_of(m, "name")).map(|_| (1, 0, 0)),
        _ => {
            let (from, to) = (str_of(m, "from"), str_of(m, "to"));
            let (old, new) = (c.library.join(from), c.library.join(to));
            let release = release_videos(|f| f.parent().is_some_and(|d| crate::install::same_path(d, &old)));
            let r = library::rename_folder(&c.library, from, to);
            let moved = r.is_ok();
            repoint(release, &|f| (moved && f.parent().is_some_and(|d| crate::install::same_path(d, &old))).then(|| new.join(f.file_name().unwrap_or_default())));
            r.map(|_| (1, 0, 0))
        }
    }
}

/// Run one library command off the UI thread, then tell the page what happened and send the fresh list.
fn lib_cmd(p: &Proxy, m: Value) {
    let p = p.clone();
    std::thread::spawn(move || {
        unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
        let cmd = str_of(&m, "cmd").to_string();
        let Some(c) = load_strict() else { return };
        let r = match cmd.as_str() { "move" => op_move(&c, &m), "rename" => op_rename(&c, &m), "remove" => op_remove(&c, &m), _ => op_folder(&c, &m) };
        let key = format!("lib_msg_{cmd}");
        push(&p, match r {
            Ok((n, failed, renamed)) => json!({"type": "libop", "ok": true, "key": key, "n": n, "failed": failed, "renamed": renamed}),
            Err(e) => json!({"type": "libop", "ok": false, "key": e}),
        });
        if let Some(c) = load_strict() { push_cfg(&p, &c); }
    });
}

/// Show one library file in Explorer (only files inside the library).
fn reveal(c: &Config, path: &str) {
    use std::os::windows::process::CommandExt;
    let f = PathBuf::from(path);
    if library::in_library(&c.library, &f) && f.is_file() {
        let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", f.display())).spawn();
    }
}

// ---- state sent to the page ----

fn screens_json(mut m: Vec<crate::monitors::Monitor>) -> Value {
    m.sort_by_key(|x| (!x.primary, x.id.clone()));
    Value::Array(m.iter().enumerate().map(|(i, x)| {
        let digits: String = x.id.chars().filter(|c| c.is_ascii_digit()).collect();
        json!({"id": x.id, "n": digits.parse::<usize>().unwrap_or(i + 1), "w": x.rect.right - x.rect.left, "h": x.rect.bottom - x.rect.top, "primary": x.primary})
    }).collect())
}

fn screens() -> Value { screens_json(crate::monitors::list()) }

fn running() -> bool { unsafe { FindWindowW(crate::install::host_class(), None).is_ok() } }

fn state(cfg: &Config, st: &crate::autostart::Status) -> Value {
    let (files, folders) = library::payload(cfg, seed());
    json!({"type": "init", "cfg": cfg, "screens": screens(), "autoRu": config::Lang::Auto.is_russian(), "running": running(),
           "version": env!("CARGO_PKG_VERSION"), "files": files, "folders": folders, "autostart": autostart_fields(st)})
}

/// The real autostart state (Task Scheduler / legacy Run), not the TOML mirror. Called only on
/// `init` and after an explicit change, so the `schtasks` query is never on the poll path.
fn autostart_fields(st: &crate::autostart::Status) -> Value {
    let mode = st.mode();
    json!({
        "mode": mode.unwrap_or(AutostartMode::Disabled).as_str(),
        "known": mode.is_some(),
        "task": st.task.as_str(),
        "run": st.run.as_str(),
        "conflict": st.conflict,
        "error": st.error,
        "needsAdmin": st.needs_admin,
        "adminMember": crate::autostart::can_elevate(),
    })
}

fn autostart_message(ok: bool, st: &crate::autostart::Status) -> Value {
    let mut v = autostart_fields(st);
    v["type"] = json!("autostart");
    v["ok"] = json!(ok);
    v
}

/// The mode to keep when both mechanisms are active. An explicit user choice wins; otherwise the
/// existing fast task is kept because it is the canonical recommended mechanism.
fn conflict_choice(stored: Option<AutostartMode>) -> AutostartMode {
    match stored {
        Some(AutostartMode::Disabled) => AutostartMode::Disabled,
        Some(AutostartMode::Standard) => AutostartMode::Standard,
        _ => AutostartMode::Fast,
    }
}

/// Load the config and make the autostart mirror match the real Windows state. Older files with
/// `start_with_windows` are migrated once; the actual mechanisms are always checked first.
fn load_migrated() -> Option<(Config, crate::autostart::Status)> {
    let mut c = load_strict()?;
    let legacy = c.start_with_windows;
    let stored = c.autostart;
    let mut st = crate::autostart::status();
    if let Some(e) = &st.error {
        crate::app::log(&format!("autostart: Windows query problem: {e}"));
    }

    if st.conflict {
        let choice = conflict_choice(stored);
        crate::app::log(&format!(
            "autostart: both mechanisms are active; keeping {}",
            choice.as_str()
        ));
        match crate::autostart::apply(choice) {
            Ok(()) => st = crate::autostart::status(),
            Err(e) => crate::app::log(&format!("autostart: the conflict could not be resolved: {e}")),
        }
    }

    let migrating = stored.is_none() || legacy.is_some();
    if migrating {
        match crate::autostart::migrate_mode(stored, legacy, st.mode()) {
            Some(mode) => {
                if stored != Some(mode) || legacy.is_some() {
                    if let Some(n) = update(|c| {
                        c.autostart = Some(mode);
                        c.start_with_windows = None;
                    }) {
                        c = n;
                    }
                }
            }
            None if legacy == Some(true) => crate::app::log(
                "autostart: start_with_windows was true but Windows could not be read; autostart was not enabled",
            ),
            None => crate::app::log(
                "autostart: Windows did not report the autostart state; the config was left unchanged",
            ),
        }
    } else if let Some(mode) = st.mode() {
        // Windows is the source of truth: an external change is reflected in the TOML mirror.
        if Some(mode) != stored {
            crate::app::log(&format!(
                "autostart: Windows reports {}; updating the config mirror",
                mode.as_str()
            ));
            if let Some(n) = update(|c| { c.autostart = Some(mode); }) {
                c = n;
            }
        }
    }
    Some((c, st))
}

fn autostart_failure(e: &crate::autostart::AutostartError, admin_member: bool) -> (&'static str, String) {
    if e.needs_admin {
        let key = if admin_member {
            "autostart_needs_admin"
        } else {
            "autostart_admin_required"
        };
        (key, e.user_detail())
    } else {
        ("autostart_failed", e.user_detail())
    }
}

/// Change one system mechanism, verify both, and only then write the config mirror. A failed
/// change keeps the old config and sends the real (rolled-back) state so the page can revert.
fn set_autostart(p: &Proxy, want: AutostartMode) {
    let result = crate::autostart::apply(want);
    if let Some(mode) = crate::autostart::verified_mode(&result, want) {
        match update(|c| {
            c.autostart = Some(mode);
            c.start_with_windows = None;
        }) {
            Some(c) => {
                let st = crate::autostart::status();
                push(p, autostart_message(true, &st));
                push_cfg(p, &c);
            }
            None => {
                crate::app::log("autostart: the mechanism changed but config.toml could not be updated");
                let st = crate::autostart::status();
                let mut msg = autostart_message(false, &st);
                msg["key"] = json!("autostart_failed");
                msg["detail"] = json!("config.toml could not be saved");
                push(p, msg);
            }
        }
        return;
    }
    let e = result.unwrap_err();
    crate::app::log(&format!("autostart: {e}"));
    let st = crate::autostart::status();
    let mut msg = autostart_message(false, &st);
    let (key, detail) = autostart_failure(&e, crate::autostart::can_elevate());
    msg["key"] = json!(key);
    if !detail.is_empty() {
        msg["detail"] = json!(detail);
    }
    msg["stage"] = json!(e.stage);
    push(p, msg);
}

fn push_cfg(p: &Proxy, c: &Config) {
    let (files, folders) = library::payload(c, seed());
    push(p, json!({"type": "cfg", "cfg": c, "files": files, "folders": folders}));
}

// ---- native dialogs (run on the window's thread, owned by it) ----

unsafe fn dialog(owner: HWND, folders: bool, ru: bool) -> Result<Vec<PathBuf>> {
    let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
    let o = d.GetOptions()?;
    if folders { d.SetOptions(o | FOS_PICKFOLDERS)?; } else {
        d.SetOptions(o | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM)?;
        let spec = HSTRING::from(EXTS.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";"));
        let name = HSTRING::from(tr("dlg_media", ru));
        d.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) }])?;
    }
    d.SetTitle(&HSTRING::from(tr(if folders { "dlg_folder" } else { "dlg_add" }, ru)))?;
    d.Show(owner)?;
    let res = d.GetResults()?;
    let mut out = Vec::new();
    for i in 0..res.GetCount()? {
        let name = res.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
        out.push(PathBuf::from(name.to_string()?));
        CoTaskMemFree(Some(name.0 as _));
    }
    Ok(out)
}

// ---- commands from the page ----

struct Ctx { proxy: Proxy, hwnd: HWND, thumbs: Arc<thumbs::Queue>, dev: bool }

fn str_of<'a>(m: &'a Value, k: &str) -> &'a str { m[k].as_str().unwrap_or("") }

fn handle(ctx: &Ctx, m: Value) {
    let p = &ctx.proxy;
    // the page sends {"cmd": ...}
    let cmd = if str_of(&m, "cmd").is_empty() { str_of(&m, "type") } else { str_of(&m, "cmd") };
    match cmd {
        "get" => if let Some((c, st)) = load_migrated() {
            let _ = std::fs::create_dir_all(&c.library);
            push(p, state(&c, &st));
        },
        "set" => {
            let path: Vec<String> = m["path"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            if path.is_empty() { return; }
            // Autostart is a system state, not a plain TOML field: change exactly one mechanism,
            // verify both, then mirror the actual result. A failure leaves the config untouched
            // and sends the real (rolled-back) state so the page can revert its selection.
            if path.len() == 1 && path[0] == "autostart" {
                let Some(want) = m["value"].as_str().and_then(AutostartMode::from_str) else {
                    let st = crate::autostart::status();
                    let mut msg = autostart_message(false, &st);
                    msg["key"] = json!("autostart_failed");
                    msg["detail"] = json!("unknown autostart mode");
                    push(p, msg);
                    return;
                };
                set_autostart(p, want);
                return;
            }
            // Compatibility with a page cached from an older build: `true` meant the fast task.
            if path.len() == 1 && path[0] == "start_with_windows" {
                let want = if m["value"].as_bool().unwrap_or(false) {
                    AutostartMode::Fast
                } else {
                    AutostartMode::Disabled
                };
                set_autostart(p, want);
                return;
            }
            // a value that no longer fits the config shape is refused, the file stays as it was
            if path.len() == 2 && path[0] == "lib_sort" && path[1] == "key" && m["value"] == "Random" { reshuffle(); }
            let mut ok = false;
            let c = update(|c| if let Some(n) = set_path(c, &path, m["value"].clone()) {
                *c = n;
                ok = true;
                // The user picked a wallpaper for this screen; an in-flight release must not put
                // the old video back, even if the new value is None (cleared).
                if let Some(id) = user_screen_file(&path) { forget_owner(id); }
            });
            if let (Some(c), true) = (c, ok) {
                // the native title bar follows the page's theme (None = follow Windows)
                if path[0] == "theme" { let _ = p.send_event(Ev::Theme(match c.theme { Theme::Auto => None, t => Some(t.is_light()) })); }
                push_cfg(p, &c);
            }
        }
        "thumb" => {
            let path = PathBuf::from(str_of(&m, "path"));
            if !path.as_os_str().is_empty() {
                ctx.thumbs.request(path, m["pri"].as_u64().unwrap_or(0) != 0);
            }
        }
        // The page drops cards that scrolled away (or a filtered-out list) from the waiting set.
        "thumbCancel" => {
            if let Some(paths) = m["paths"].as_array() {
                for p in paths.iter().filter_map(|v| v.as_str()) { ctx.thumbs.cancel(Path::new(p)); }
            } else if let Some(p) = m["path"].as_str() {
                ctx.thumbs.cancel(Path::new(p));
            }
        }
        "workshop" => {
            let full = m["full"].as_bool().unwrap_or(true);
            let p = p.clone();
            std::thread::spawn(move || {
                if let Some(v) = workshop::scan_json(full) {
                    push(&p, v);
                }
            });
        }
        "openWorkshop" => unsafe {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(WORKSHOP_URL),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        },
        "wsImport" => {
            let id = m["id"].as_u64().unwrap_or(0);
            if id == 0 {
                return;
            }
            let p = p.clone();
            std::thread::spawn(move || {
                let Some(c) = load_strict() else {
                    push(
                        &p,
                        json!({"type": "wsimport", "ok": false, "id": id, "key": "ws_err_config"}),
                    );
                    return;
                };
                let existing = |id: u64| {
                    load_strict().and_then(|c| {
                        c.workshop_imports
                            .into_iter()
                            .find(|w| w.id == id)
                            .map(|w| w.file)
                    })
                };
                let record = |id: u64, file: &Path| -> std::result::Result<Option<PathBuf>, ()> {
                    let mut other = None;
                    let c = update(|c| {
                        if let Some(w) = c.workshop_imports.iter().find(|w| w.id == id) {
                            other = Some(w.file.clone());
                        } else {
                            c.workshop_imports.push(config::WorkshopImport {
                                id,
                                file: file.to_path_buf(),
                            });
                        }
                    });
                    match c {
                        Some(_) => Ok(other),
                        None => Err(()),
                    }
                };
                match workshop::import(id, &c.library, existing, record) {
                    Ok(workshop::Import::New(dest)) => {
                        let name = dest
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        push(
                            &p,
                            json!({"type": "wsimport", "ok": true, "id": id, "path": dest, "name": name, "existing": false}),
                        );
                        if let Some(c) = load_strict() {
                            push_cfg(&p, &c);
                        }
                    }
                    Ok(workshop::Import::Existing(path)) => {
                        let name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        push(
                            &p,
                            json!({"type": "wsimport", "ok": true, "id": id, "path": path, "name": name, "existing": true}),
                        );
                        if let Some(c) = load_strict() {
                            push_cfg(&p, &c);
                        }
                    }
                    Err(key) => push(
                        &p,
                        json!({"type": "wsimport", "ok": false, "id": id, "key": key}),
                    ),
                }
            });
        }
        "pickFolder" => {
            let ru = m["ru"].as_bool().unwrap_or(true);
            if let Ok(v) = unsafe { dialog(ctx.hwnd, true, ru) } {
                if let Some(f) = v.into_iter().next() { if let Some(c) = update(|c| c.library = f) { push_cfg(p, &c); } }
            }
        }
        "defaultFolder" => {
            let lib = config::default_library();
            // Same path the config default uses; create it only when it is not there yet.
            if let Some(c) = update(|c| c.library = lib) {
                let _ = std::fs::create_dir_all(&c.library);
                push_cfg(p, &c);
            }
        }
        "addFiles" => {
            let ru = m["ru"].as_bool().unwrap_or(true);
            if let Ok(v) = unsafe { dialog(ctx.hwnd, false, ru) } { add_files(p, v); }
        }
        "addPaths" if ctx.dev => add_files(p, m["paths"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(PathBuf::from)).collect()),
        "ready" if ctx.dev => {
            if let Some(js) = std::env::var_os("NJW_TEST").and_then(|f| std::fs::read_to_string(f).ok()) { let _ = p.send_event(Ev::Js(js)); }
        }
        "move" | "rename" | "remove" | "mkdir" | "rmdir" | "mvdir" => lib_cmd(p, m),
        "reveal" => if let Some(c) = load_strict() { reveal(&c, str_of(&m, "path")); },
        "quit" => { crate::install::stop_running(); let _ = p.send_event(Ev::Exit); }
        "close" => { let _ = p.send_event(Ev::Exit); }
        // test hooks, only with NJW_DEV
        "shot" if ctx.dev => { let _ = thumbs::shot_window(ctx.hwnd, Path::new(str_of(&m, "path"))); push(p, json!({"type": "shot"})); }
        "exit" if ctx.dev => { let _ = p.send_event(Ev::Exit); }
        _ => {}
    }
}

fn add_files(p: &Proxy, files: Vec<PathBuf>) {
    let Some(c) = load_strict() else { return };
    let p = p.clone();
    std::thread::spawn(move || { copy_in(&files, &c.library); push_cfg(&p, &c); });
}

/// A page part: the embedded text, or (debug builds only) the same file from `NJW_UI_DIR` so a dev run needs no rebuild.
fn part(name: &str, built: &'static str) -> String {
    #[cfg(debug_assertions)]
    if let Some(s) = std::env::var_os("NJW_UI_DIR").and_then(|d| std::fs::read_to_string(Path::new(&d).join(name)).ok()) { return s; }
    let _ = name;
    built.to_string()
}

/// `light` is the theme already resolved (Auto read from Windows), so the first paint has the right colours.
fn page(ru: bool, light: bool) -> String {
    part("index.html", HTML).replace("/*STYLE*/", &part("style.css", CSS)).replace("/*I18N*/", &part("i18n.json", I18N)).replace("/*APP*/", &part("app.js", JS)).replace("/*SIG*/", &part("nj-signature.js", SIG)).replace("/*VGRID*/", &part("vgrid.js", VGRID)).replace("/*THUMBS*/", &part("thumbcache.js", THUMBS))
        .replace("{{LANG}}", if ru { "ru" } else { "en" }).replace("{{THEME}}", if light { "light" } else { "dark" })
}

/// Webview background before the page paints: the page's `--bg` in each theme (no dark flash in light mode).
fn bg_color(light: bool) -> (u8, u8, u8, u8) { if light { (233, 240, 238, 255) } else { (8, 22, 28, 255) } }

pub fn run() {
    unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
    let dev = std::env::var_os("NJW_DEV").is_some();
    let cfg = load_strict().unwrap_or_default();
    let ev = EventLoopBuilder::<Ev>::with_user_event().build();
    let proxy = ev.create_proxy();
    // A second launch signals this event; restore this window instead of opening another one.
    let sp = proxy.clone();
    std::thread::spawn(move || {
        let Ok(h) = (unsafe { CreateEventW(None, false, false, show_event_name()) }) else { return };
        loop {
            if unsafe { WaitForSingleObject(h, INFINITE) } != WAIT_OBJECT_0 { break; }
            if sp.send_event(Ev::Show).is_err() { break; }
        }
        unsafe { let _ = CloseHandle(h); }
    });
    use tao::platform::windows::IconExtWindows;
    let light = cfg.theme.is_light();
    let window = match WindowBuilder::new().with_title("LAVENDEL")
        .with_theme(match cfg.theme { Theme::Auto => None, t => Some(if t.is_light() { tao::window::Theme::Light } else { tao::window::Theme::Dark }) })
        .with_window_icon(tao::window::Icon::from_resource(1, None).ok())
        .with_inner_size(LogicalSize::new(cfg.window.w.max(720) as f64, cfg.window.h.max(520) as f64))
        .with_min_inner_size(LogicalSize::new(720.0, 520.0)).build(&ev) {
        Ok(w) => w, Err(e) => { crate::app::log(&format!("settings window: {e}")); return; }
    };
    let hwnd = HWND(window.hwnd() as _);
    // Catch the `WM_DISPLAYCHANGE` broadcast that tao drops, so an open page updates its list.
    let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, display_hook as *const () as usize as isize) };
    let prev: WNDPROC = if prev == 0 { None } else { Some(unsafe { std::mem::transmute(prev) }) };
    DISPLAY_HOOK.with(|h| *h.borrow_mut() = Some((prev, proxy.clone())));

    // one worker for thumbnails: shell thumbnails of videos can be slow, the page never waits;
    // visible cards jump ahead of prefetch and requests for cards that scrolled away are dropped
    let thumbs_q = Arc::new(thumbs::Queue::new(thumbs::QUEUE_CAP));
    let wq = thumbs_q.clone();
    let tp = proxy.clone();
    std::thread::spawn(move || {
        unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
        let dir = thumbs::cache_dir();
        while let Some(f) = wq.next() {
            let url = thumbs::data_url(&dir, &f);
            push(&tp, json!({"type": "thumb", "path": f, "url": url}));
            wq.finish(&f);   // the same picture may be asked for again from now on
        }
    });

    let ctx = Ctx { proxy: proxy.clone(), hwnd, thumbs: thumbs_q, dev };
    let dp = proxy.clone();
    // the profile folder is the shared one under %LOCALAPPDATA%\NJ-Wallpaper
    let web_dir = crate::install::dir().join("webview");
    let mut web = WebContext::new(Some(web_dir));
    let webview = WebViewBuilder::new_with_web_context(&mut web)
        .with_html(page(cfg.lang.is_russian(), light))
        .with_background_color(bg_color(light))
        .with_ipc_handler(move |req| { if let Ok(m) = serde_json::from_str::<Value>(req.body()) { handle(&ctx, m); } })
        .with_drag_drop_handler(move |e| { if let DragDropEvent::Drop { paths, .. } = e { add_files(&dp, paths); } true })
        .with_navigation_handler(|u| u.starts_with("data:") || u.starts_with("about:"))
        .build(&window);
    let webview = match webview {
        Ok(w) => w, Err(e) => { crate::app::log(&format!("settings webview: {e} (is WebView2 installed?)")); return; }
    };
    let mut next_cfg = Instant::now() + Duration::from_millis(500);
    let mut seen_mtime = cfg_mtime();
    ev.run(move |event, _, flow| {
        // Read the config here, on the event loop, so a UI change that arrives later is always
        // applied after this push and can never be overwritten by an older snapshot.
        let now = Instant::now();
        if now >= next_cfg {
            next_cfg = now + Duration::from_millis(500);
            let m = cfg_mtime();
            if m != seen_mtime {
                seen_mtime = m;
                if let Some(c) = load_strict() { push_cfg(&proxy, &c); }
            }
        }
        *flow = ControlFlow::WaitUntil(next_cfg);
        match event {
            Event::UserEvent(Ev::Js(s)) => { let _ = webview.evaluate_script(&s); }
            Event::UserEvent(Ev::Displays) => push(&proxy, json!({"type": "screens", "screens": screens()})),
            Event::UserEvent(Ev::Theme(t)) => window.set_theme(t.map(|l| if l { tao::window::Theme::Light } else { tao::window::Theme::Dark })),
            Event::UserEvent(Ev::Show) => {
                unsafe { let _ = ShowWindow(hwnd, SW_RESTORE); }
                window.set_minimized(false);
                window.set_visible(true);
                window.set_focus();
            }
            // the webview keeps its first size after maximize / DPI change unless told: the footer then floats mid-window
            Event::WindowEvent { event: WindowEvent::Resized(s), .. } => {
                let _ = webview.set_bounds(wry::Rect { position: wry::dpi::PhysicalPosition::new(0, 0).into(), size: wry::dpi::PhysicalSize::new(s.width, s.height).into() });
            }
            Event::UserEvent(Ev::Exit) | Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                let s = window.inner_size().to_logical::<f64>(window.scale_factor());
                let (w, h) = (s.width.round() as u32, s.height.round() as u32);
                if (w, h) != (cfg.window.w, cfg.window.h) && w >= 720 && h >= 520 { update(|c| c.window = config::WindowCfg { w, h }); }
                *flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScreenCfg;

    #[test]
    fn autostart_failures_pick_the_truthful_message_and_keep_the_system_detail() {
        let protected = crate::autostart::AutostartError {
            stage: "preflight",
            command: None,
            exit_code: None,
            system_code: Some(5),
            message: "the fast-start task is read-only for this account".into(),
            needs_admin: true,
        };
        let (key, detail) = autostart_failure(&protected, false);
        assert_eq!(key, "autostart_admin_required");
        assert!(detail.contains("read-only"), "{detail}");
        assert!(detail.contains("0x00000005"), "{detail}");
        assert_eq!(autostart_failure(&protected, true).0, "autostart_needs_admin");

        let failed = crate::autostart::AutostartError {
            stage: "disable task",
            command: Some("schtasks /Change".into()),
            exit_code: Some(1),
            system_code: Some(5),
            message: "ОШИБКА: Отказано в доступе.".into(),
            needs_admin: true,
        };
        let (key, detail) = autostart_failure(&failed, false);
        assert_eq!(key, "autostart_admin_required");
        assert!(detail.contains("Отказано в доступе"), "{detail}");
        assert!(detail.contains("exit code 1"), "{detail}");
    }

    #[test]
    fn i18n_complete() {
        let t: Value = serde_json::from_str(I18N).expect("i18n.json is valid JSON");
        let o = t.as_object().unwrap();
        assert!(o.len() > 40);
        for (k, v) in o {
            for l in ["en", "ru"] {
                assert!(v[l].as_str().map(|s| !s.trim().is_empty()).unwrap_or(false), "i18n key {k} has no {l}");
            }
        }
    }

    #[test]
    fn the_page_offers_the_three_mode_select_instead_of_the_old_checkbox() {
        assert!(HTML.contains("id=\"autostart\""));
        assert!(!HTML.contains("data-k=\"start_with_windows\""));
        assert!(JS.contains("[\"autostart\"]"));
        for key in ["auto_disabled", "auto_standard", "auto_fast"] {
            assert!(I18N.contains(key));
        }
    }

    #[test]
    fn a_conflict_keeps_an_explicit_choice_or_the_fast_task() {
        assert_eq!(conflict_choice(Some(AutostartMode::Disabled)), AutostartMode::Disabled);
        assert_eq!(conflict_choice(Some(AutostartMode::Standard)), AutostartMode::Standard);
        assert_eq!(conflict_choice(Some(AutostartMode::Fast)), AutostartMode::Fast);
        assert_eq!(conflict_choice(None), AutostartMode::Fast, "the canonical fast task wins");
    }

    /// Every key the page or Rust asks for exists (a typo would show an empty label).
    #[test]
    fn i18n_keys_used_exist() {
        let t: Value = serde_json::from_str(I18N).unwrap();
        let mut used: Vec<String> = Vec::new();
        for src in [HTML, JS, include_str!("mod.rs"), include_str!("../tray.rs")] {
            for pat in ["data-i=\"", "L(\"", "data-ip=\"", "tr(\""] {
                for part in src.split(pat).skip(1) { // sabotage-ok: skips the text before the first match, not a test
                    let k: String = part.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                    if !k.is_empty() && !k.ends_with('_') && part[k.len()..].starts_with('"') { used.push(k); }
                }
            }
        }
        assert!(used.len() > 30, "found only {} keys", used.len());
        for k in used { assert!(!t[&k].is_null(), "i18n key {k} is used but not defined"); }
    }

    /// The Workshop card builds type/reason keys dynamically, so check them explicitly.
    #[test]
    fn workshop_ui_dynamic_keys_exist() {
        let t = i18n();
        for k in [
            "ws_type_video",
            "ws_type_scene",
            "ws_type_web",
            "ws_type_application",
            "ws_type_unknown",
            "ws_reason_scene",
            "ws_reason_web",
            "ws_reason_application",
            "ws_reason_unknown",
            "ws_reason_video_format",
            "ws_reason_video_missing",
            "ws_reason_video_too_large",
            "ws_reason_unsupported",
        ] {
            for l in ["en", "ru"] {
                assert!(
                    t[k][l].as_str().is_some_and(|s| !s.trim().is_empty()),
                    "i18n key {k} has no {l}"
                );
            }
        }
    }

    /// The page carries its resolved theme, and the webview background is the page's own `--bg`.
    #[test]
    fn page_has_theme_and_matching_background() {
        assert!(page(false, true).contains("data-theme=\"light\"") && page(true, false).contains("data-theme=\"dark\""));
        assert!(!page(false, true).contains("{{"), "a placeholder was left in the page");
        for (light, hex) in [(true, "#E9F0EE"), (false, "#08161C")] {
            let (r, g, b, a) = bg_color(light);
            assert_eq!(format!("#{r:02X}{g:02X}{b:02X}"), hex);
            assert_eq!(a, 255);
            let css = CSS.split(if light { ":root[data-theme=\"light\"]" } else { "[data-theme=\"dark\"]" }).nth(1).unwrap();
            let head: String = css.chars().take(400).collect(); // the block's own first lines
            assert!(head.contains(&format!("--bg:        {hex};")), "--bg of the {} theme is not {hex}", if light { "light" } else { "dark" });
        }
    }

    #[test]
    fn dialog_extensions_match_media() {
        for e in EXTS { assert!(crate::media::kind(Path::new(&format!("a.{e}"))).is_some(), "{e}"); }
    }

    /// Importing only copies a file; assigning is a separate, explicit Use action.
    #[test]
    fn workshop_import_never_assigns_on_its_own() {
        let start = JS.find("case \"wsimport\"").expect("the import handler");
        let rest = &JS[start..];
        let end = rest.find("case \"").unwrap_or(rest.len());
        assert!(
            !rest[..end].contains("useOn"),
            "the import handler must not assign a wallpaper"
        );
        let start = JS.find("function useWs").expect("the Use handler");
        let rest = &JS[start..];
        let end = rest.find("\nfunction ").unwrap_or(rest.len());
        assert!(
            rest[..end].contains("useOn"),
            "Use must go through the existing assignment"
        );
    }

    #[test]
    fn set_path_edits_and_refuses_bad_values() {
        let c = Config::default();
        let n = set_path(&c, &["quality".into()], json!("High")).unwrap();
        assert_eq!(n.quality, config::Quality::High);
        let n = set_path(&c, &["screens".into(), r"\\.\DISPLAY2".into(), "file".into()], json!(r"C:\w\a.jpg")).unwrap();
        assert_eq!(n.screens[r"\\.\DISPLAY2"].file.as_deref(), Some(Path::new(r"C:\w\a.jpg")));
        assert!(set_path(&c, &["quality".into()], json!("Ultra")).is_none());
    }

    #[test]
    fn user_screen_file_only_accepts_a_screen_file_path() {
        // Top-level settings are one-element paths. Indexing path[1] eagerly here used to
        // panic and abort the settings process; none of these may touch an out-of-range index.
        assert_eq!(user_screen_file(&[]), None);
        for key in ["theme", "lang", "quality", "paused"] {
            assert_eq!(user_screen_file(&[key.to_string()]), None, "{key} must be ignored");
        }
        // Malformed screen paths are ignored too.
        assert_eq!(user_screen_file(&["screens".to_string(), r"\\.\DISPLAY1".to_string()]), None);
        assert_eq!(user_screen_file(&["screens".to_string(), r"\\.\DISPLAY1".to_string(), "fit".to_string()]), None);
        assert_eq!(user_screen_file(&["audio".to_string(), "volume".to_string()]), None);
        assert_eq!(user_screen_file(&["screens".to_string(), r"\\.\DISPLAY1".to_string(), "file".to_string(), "x".to_string()]), None);
        // The one shape the page sends for a screen wallpaper.
        assert_eq!(
            user_screen_file(&["screens".to_string(), r"\\.\DISPLAY1".to_string(), "file".to_string()]),
            Some(r"\\.\DISPLAY1")
        );
    }

    #[test]
    fn renamed_count_reports_only_changed_names() {
        let kept = (PathBuf::from(r"C:\lib\a.jpg"), PathBuf::from(r"C:\lib\Cars\a.jpg"));
        let renamed = (PathBuf::from(r"C:\lib\b.jpg"), PathBuf::from(r"C:\lib\Cars\b (2).jpg"));
        assert_eq!(renamed_count(&[]), 0);
        assert_eq!(renamed_count(&[kept.clone()]), 0);
        assert_eq!(renamed_count(&[renamed.clone()]), 1);
        assert_eq!(renamed_count(&[kept, renamed]), 1);
    }

    #[test]
    fn screens_payload_reports_each_resolution() {
        use crate::monitors::Monitor;
        use windows::Win32::Foundation::RECT;
        let rect = |r, b| RECT { left: 0, top: 0, right: r, bottom: b };
        let v = screens_json(vec![
            Monitor { id: r"\\.\DISPLAY2".into(), rect: rect(1920, 1080), work: rect(1920, 1040), primary: false, refresh: 60 },
            Monitor { id: r"\\.\DISPLAY1".into(), rect: rect(2560, 1440), work: rect(2560, 1400), primary: true, refresh: 144 },
        ]);
        let a = v.as_array().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0]["id"], r"\\.\DISPLAY1", "the primary screen comes first");
        assert_eq!((a[0]["w"].as_u64(), a[0]["h"].as_u64()), (Some(2560), Some(1440)));
        assert_eq!((a[1]["w"].as_u64(), a[1]["h"].as_u64()), (Some(1920), Some(1080)));
        assert_eq!(a[1]["n"].as_u64(), Some(2));
        // the same screen after a resolution change carries the new size into the page
        let v = screens_json(vec![Monitor { id: r"\\.\DISPLAY1".into(), rect: rect(1280, 720), work: rect(1280, 680), primary: true, refresh: 60 }]);
        assert_eq!((v[0]["w"].as_u64(), v[0]["h"].as_u64()), (Some(1280), Some(720)));
    }

    #[test]
    fn repoint_restores_its_own_blanked_video() {
        let (id, old, moved) = (r"\\.\NJ-TEST-OWN", r"C:\lib\old.mp4", r"C:\lib\moved.mp4");
        let mut c = Config::default();
        c.screens.insert(id.into(), ScreenCfg { file: Some(PathBuf::from(old)), ..Default::default() });
        let mut screens = Vec::new();
        release_in(&mut c, 101, &|p: &Path| p == Path::new(old), &mut screens);
        assert!(c.screens[id].file.is_none());
        let release = Release { token: 101, screens };
        repoint_in(&mut c, &release, &|p: &Path| (p == Path::new(old)).then(|| PathBuf::from(moved)));
        assert_eq!(c.screens[id].file.as_deref(), Some(Path::new(moved)));
        assert!(!take_owner(id, 101), "the restore consumed the owner");
    }

    #[test]
    fn a_new_choice_during_release_is_not_overwritten() {
        let (id, old, picked, moved) = (r"\\.\NJ-TEST-USER", r"C:\lib\old.mp4", r"C:\lib\picked.mp4", r"C:\lib\moved.mp4");
        let mut c = Config::default();
        c.screens.insert(id.into(), ScreenCfg { file: Some(PathBuf::from(old)), ..Default::default() });
        let mut screens = Vec::new();
        release_in(&mut c, 102, &|p: &Path| p == Path::new(old), &mut screens);
        assert!(c.screens[id].file.is_none());
        // What handle("set") does for screens/<id>/file: store the choice and drop the old owner.
        let path = vec!["screens".to_string(), id.to_string(), "file".to_string()];
        c.screens.get_mut(id).unwrap().file = Some(PathBuf::from(picked));
        forget_owner(user_screen_file(&path).unwrap());
        let release = Release { token: 102, screens };
        repoint_in(&mut c, &release, &|p: &Path| (p == Path::new(old)).then(|| PathBuf::from(moved)));
        assert_eq!(c.screens[id].file.as_deref(), Some(Path::new(picked)), "the user's newer choice wins");
    }

    #[test]
    fn a_non_blank_screen_is_left_alone_even_without_invalidation() {
        let (id, old, picked) = (r"\\.\NJ-TEST-NONBLANK", r"C:\lib\old.mp4", r"C:\lib\picked.mp4");
        let mut c = Config::default();
        c.screens.insert(id.into(), ScreenCfg { file: Some(PathBuf::from(old)), ..Default::default() });
        let mut screens = Vec::new();
        release_in(&mut c, 103, &|p: &Path| p == Path::new(old), &mut screens);
        c.screens.get_mut(id).unwrap().file = Some(PathBuf::from(picked));
        let release = Release { token: 103, screens };
        repoint_in(&mut c, &release, &|_| None);
        assert_eq!(c.screens[id].file.as_deref(), Some(Path::new(picked)));
    }

    #[test]
    fn parallel_releases_restore_only_their_own_screens() {
        let (a, b) = (r"\\.\NJ-TEST-PAR-A", r"\\.\NJ-TEST-PAR-B");
        let (fa, fb) = (r"C:\lib\a.mp4", r"C:\lib\b.mp4");
        let mut c = Config::default();
        c.screens.insert(a.into(), ScreenCfg { file: Some(PathBuf::from(fa)), ..Default::default() });
        c.screens.insert(b.into(), ScreenCfg { file: Some(PathBuf::from(fb)), ..Default::default() });
        let (mut sa, mut sb) = (Vec::new(), Vec::new());
        release_in(&mut c, 201, &|p: &Path| p == Path::new(fa), &mut sa);
        release_in(&mut c, 202, &|p: &Path| p == Path::new(fb), &mut sb);
        assert!(c.screens[a].file.is_none() && c.screens[b].file.is_none());
        repoint_in(&mut c, &Release { token: 201, screens: sa }, &|p: &Path| (p == Path::new(fa)).then(|| PathBuf::from(r"C:\lib\a2.mp4")));
        assert_eq!(c.screens[a].file.as_deref(), Some(Path::new(r"C:\lib\a2.mp4")));
        assert!(c.screens[b].file.is_none(), "the other operation's screen stays blank");
        repoint_in(&mut c, &Release { token: 202, screens: sb }, &|p: &Path| (p == Path::new(fb)).then(|| PathBuf::from(r"C:\lib\b2.mp4")));
        assert_eq!(c.screens[b].file.as_deref(), Some(Path::new(r"C:\lib\b2.mp4")));
    }

    #[test]
    fn a_later_release_of_the_same_screen_owns_the_restore() {
        let (id, old, picked, moved) = (r"\\.\NJ-TEST-REBLANK", r"C:\lib\old.mp4", r"C:\lib\picked.mp4", r"C:\lib\moved.mp4");
        let mut c = Config::default();
        c.screens.insert(id.into(), ScreenCfg { file: Some(PathBuf::from(old)), ..Default::default() });
        let mut first = Vec::new();
        release_in(&mut c, 301, &|p: &Path| p == Path::new(old), &mut first);
        // The user picks another video, then a second operation releases that one.
        c.screens.get_mut(id).unwrap().file = Some(PathBuf::from(picked));
        forget_owner(id);
        let mut second = Vec::new();
        release_in(&mut c, 302, &|p: &Path| p == Path::new(picked), &mut second);
        assert!(c.screens[id].file.is_none());
        // The first operation finishes late: it must not restore `old` over the second blank.
        repoint_in(&mut c, &Release { token: 301, screens: first }, &|_| None);
        assert!(c.screens[id].file.is_none(), "the newer release still owns the screen");
        repoint_in(&mut c, &Release { token: 302, screens: second }, &|p: &Path| (p == Path::new(picked)).then(|| PathBuf::from(moved)));
        assert_eq!(c.screens[id].file.as_deref(), Some(Path::new(moved)));
    }

    #[test]
    fn library_lists_media_and_copy_in_never_overwrites() {
        let d = std::env::temp_dir().join(format!("njw-lib-{}", std::process::id()));
        // A reused PID can inherit the previous run's directory; start from a clean one.
        let _ = std::fs::remove_dir_all(&d);
        let (lib, src) = (d.join("lib"), d.join("src"));
        std::fs::create_dir_all(lib.join("Sub")).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(lib.join("b.jpg"), b"x").unwrap();
        std::fs::write(lib.join("notes.txt"), b"x").unwrap();
        std::fs::write(lib.join("Sub").join("a.png"), b"x").unwrap();
        std::fs::write(lib.join("Sub").join("c.png.part"), b"x").unwrap();
        let names: Vec<String> = library::list(&lib, config::LibSort::default(), 0).iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, ["a.png", "b.jpg"]);
        std::fs::write(src.join("b.jpg"), b"new").unwrap();
        std::fs::write(src.join("clip.mp4"), b"v").unwrap();
        std::fs::write(src.join("x.exe"), b"v").unwrap();
        assert_eq!(copy_in(&[src.join("b.jpg"), src.join("clip.mp4"), src.join("x.exe")], &lib), 2);
        assert_eq!(std::fs::read(lib.join("b.jpg")).unwrap(), b"x");
        assert_eq!(std::fs::read(lib.join("b (2).jpg")).unwrap(), b"new");
        assert!(lib.join("clip.mp4").is_file() && !lib.join("x.exe").exists());
    }
}
