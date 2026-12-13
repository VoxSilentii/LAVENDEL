use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Quality { Low, #[default] Balanced, High }

impl Quality {
    pub fn fps(&self) -> u32 { match self { Quality::High => 60, _ => 30 } }
    pub fn scale(&self) -> f32 { match self { Quality::Low => 2.0 / 3.0, _ => 1.0 } }
}

/// How a picture or video meets the screen. Old files only hold the first four; they load unchanged.
/// Fill = cover and crop, Fit = contain with a letterbox, Stretch = ignore the aspect, Center = actual size,
/// Tile = repeat at actual size, Span = one picture across all screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Fit { #[default] Fill, Fit, Stretch, Center, Tile, Span }

/// Where the picture sits when it does not fill the screen exactly (the 9-point anchor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Anchor { TopLeft, Top, TopRight, Left, #[default] Center, Right, BottomLeft, Bottom, BottomRight }

impl Anchor {
    /// (horizontal, vertical) position as 0.0 = start, 0.5 = middle, 1.0 = end.
    pub fn xy(self) -> (f64, f64) {
        let i = self as usize;
        ((i % 3) as f64 / 2.0, (i / 3) as f64 / 2.0)
    }
}

/// How the library grid is ordered (kept between runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortKey { #[default] Name, Added, Modified, Size, Type, Random }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LibSort { pub key: SortKey, pub desc: bool }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Lang {
    /// Russian is the default; an old `lang = "Ar"` config loads as Russian.
    #[default]
    #[serde(alias = "Ar")]
    Ru,
    En,
    Auto,
}

impl Lang {
    /// Auto uses Russian when Windows is Russian; every other Windows language uses English.
    pub fn is_russian(&self) -> bool {
        match self {
            Lang::Ru => true,
            Lang::En => false,
            Lang::Auto => unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() & 0x3FF == 0x19 },
        }
    }
}

/// Settings-window look (Auto follows the Windows app mode, like `Lang::Auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Theme { #[default] Auto, Light, Dark }

impl Theme {
    /// Windows "Choose your default app mode": HKCU ...\Themes\Personalize AppsUseLightTheme (1 = light); light when unreadable.
    pub fn system_light() -> bool {
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let mut v = 1u32; let mut len = 4u32;
        unsafe {
            let ok = RegGetValueW(HKEY_CURRENT_USER, windows::core::w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"), windows::core::w!("AppsUseLightTheme"),
                RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut len)).is_ok();
            !ok || v != 0
        }
    }
    pub fn is_light(&self) -> bool { Self::resolve(*self, Self::system_light()) }
    /// The pure part of `is_light`, so the mapping is testable without the registry.
    pub fn resolve(t: Theme, system_light: bool) -> bool { match t { Theme::Light => true, Theme::Dark => false, Theme::Auto => system_light } }
}

/// One screen: its wallpaper and how it is fitted. `zoom` is a percent (100..300, Fill only); `bg` is the
/// letterbox colour `#rrggbb` and `blur` swaps it for a blurred copy of the picture (Fit and Center).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenCfg {
    pub file: Option<PathBuf>, pub fit: Fit, pub anchor: Anchor, pub zoom: u32, pub bg: String, pub blur: bool,
    /// This screen's own sound; `volume` None follows the global volume.
    pub muted: bool, pub volume: Option<u8>,
}

impl Default for ScreenCfg {
    fn default() -> Self { ScreenCfg { file: None, fit: Fit::default(), anchor: Anchor::default(), zoom: 100, bg: "#000000".into(), blur: false, muted: false, volume: None } }
}

/// What a playback rule does while its condition holds. Ordered by strength: the strongest rule wins.
/// Pause keeps the last frame and resumes where it stopped; Stop also releases the video and starts over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Default)]
pub enum Act { #[default] Keep, Mute, Pause, Stop }

impl<'de> Deserialize<'de> for Act {
    /// Old configs held `true`/`false` per rule: true = Pause, false = Keep.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        enum Name { Keep, Mute, Pause, Stop }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum In { Flag(bool), Name(Name) }
        Ok(match In::deserialize(d)? {
            In::Flag(true) | In::Name(Name::Pause) => Act::Pause,
            In::Flag(false) | In::Name(Name::Keep) => Act::Keep,
            In::Name(Name::Mute) => Act::Mute,
            In::Name(Name::Stop) => Act::Stop,
        })
    }
}

/// The playback rules (each: Keep / Mute / Pause / Stop). The first three keep their old auto-pause names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoPause {
    pub fullscreen: Act, pub covered: Act, pub battery: Act,
    /// Another app plays sound.
    pub audio: Act,
    /// Another app has the focus.
    pub focus: Act,
    pub saver: Act,
    /// Screen locked or a remote session.
    pub locked: Act,
}

impl Default for AutoPause {
    // battery off by default (Nader 2026-11-29); covered off by default too: a maximized window is
    // not a fullscreen window, and the Fullscreen rule handles true fullscreen. A locked screen
    // always paused before it became a rule.
    fn default() -> Self {
        AutoPause { fullscreen: Act::Pause, covered: Act::Keep, battery: Act::Keep, audio: Act::Mute, focus: Act::Keep, saver: Act::Keep, locked: Act::Pause }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule { Audio, Focus, Covered, Fullscreen, Battery, Saver, Locked }

impl Rule {
    pub const ALL: [Rule; 7] = [Rule::Audio, Rule::Focus, Rule::Covered, Rule::Fullscreen, Rule::Battery, Rule::Saver, Rule::Locked];
}

impl AutoPause {
    pub fn get(&self, r: Rule) -> Act {
        match r { Rule::Audio => self.audio, Rule::Focus => self.focus, Rule::Covered => self.covered, Rule::Fullscreen => self.fullscreen,
            Rule::Battery => self.battery, Rule::Saver => self.saver, Rule::Locked => self.locked }
    }
    /// Quick on/off from the tray: Keep <-> the usual action (Mute for sound, Pause for the rest).
    pub fn toggle(&mut self, r: Rule) {
        let on = if r == Rule::Audio { Act::Mute } else { Act::Pause };
        let new = if self.get(r) == Act::Keep { on } else { Act::Keep };
        match r { Rule::Audio => self.audio = new, Rule::Focus => self.focus = new, Rule::Covered => self.covered = new, Rule::Fullscreen => self.fullscreen = new,
            Rule::Battery => self.battery = new, Rule::Saver => self.saver = new, Rule::Locked => self.locked = new }
    }
}

/// Sound of the video wallpapers. Silent on first run; the volume is remembered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioCfg {
    pub volume: u8, pub muted: bool,
    /// Programs whose sound never counts as "another app plays sound" (part of the exe path, any case):
    /// audio processors like FxSound play back everything they hear, ours included, which would make the rule chase its own tail.
    pub ignore: Vec<String>,
}

impl Default for AudioCfg {
    fn default() -> Self { AudioCfg { volume: 50, muted: true, ignore: vec!["fxsound".into(), "voicemeeter".into()] } }
}

/// Settings window size (logical px), remembered between runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowCfg { pub w: u32, pub h: u32 }

impl Default for WindowCfg {
    fn default() -> Self { WindowCfg { w: 960, h: 680 } }
}

/// A Workshop item id and the local library file it was imported into. The field is additive:
/// old configs load with an empty list, and ids are never guessed for files imported before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopImport {
    pub id: u64,
    pub file: PathBuf,
}

/// How LAVENDEL starts with Windows. Exactly one mechanism is active at a time.
///
/// `Standard` uses the per-user `Run` value, `Fast` the existing early-start Task Scheduler
/// task. The fast mechanism is intentionally not reimplemented here: its task name, trigger and
/// action stay exactly as they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AutostartMode {
    #[default]
    Disabled,
    Standard,
    Fast,
}

impl AutostartMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AutostartMode::Disabled => "disabled",
            AutostartMode::Standard => "standard",
            AutostartMode::Fast => "fast",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "disabled" | "off" | "none" => Some(AutostartMode::Disabled),
            "standard" | "run" => Some(AutostartMode::Standard),
            "fast" | "task" => Some(AutostartMode::Fast),
            _ => None,
        }
    }
}

/// Old configs only had `start_with_windows: bool`. Read it tolerantly (a malformed value must
/// not make the whole file unreadable) and keep it only until the first migration, which decides
/// from the real Windows state instead of trusting this mirror. New files omit the key.
fn legacy_start_with_windows<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = toml::Value::deserialize(deserializer)?;
    Ok(match v {
        toml::Value::Boolean(b) => Some(b),
        toml::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        toml::Value::Integer(i) => match i {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        _ => None,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub quality: Quality,
    pub paused: bool,
    pub auto_pause: AutoPause,
    pub library: PathBuf,
    pub lib_sort: LibSort,
    pub lang: Lang,
    pub theme: Theme,
    /// Three-mode autostart choice. `None` means the file predates it and will be migrated on
    /// the first settings open; a fresh default is `Disabled` once migrated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autostart: Option<AutostartMode>,
    /// Legacy mirror, read-only. Cleared as soon as the real Windows state has been adopted.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "legacy_start_with_windows")]
    pub start_with_windows: Option<bool>,
    pub window: WindowCfg,
    pub audio: AudioCfg,
    pub screens: BTreeMap<String, ScreenCfg>,
    /// Workshop id -> local library file; one id is imported at most once.
    pub workshop_imports: Vec<WorkshopImport>,
}

/// The library folder used before the user picks another one: `%USERPROFILE%\Pictures\NJ-Wallpaper`.
pub fn default_library() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Pictures")
        .join("NJ-Wallpaper")
}

impl Default for Config {
    fn default() -> Self {
        Config {
            quality: Quality::default(), paused: false, auto_pause: AutoPause::default(),
            library: default_library(), lib_sort: LibSort::default(), lang: Lang::default(), theme: Theme::default(),
            autostart: None, start_with_windows: None,
            window: WindowCfg::default(), audio: AudioCfg::default(),
            screens: BTreeMap::new(), workshop_imports: Vec::new(),
        }
    }
}

impl Config {
    /// Volume (0..1) screen `id` plays at when no rule mutes it; 0 when it or everything is muted.
    pub fn volume_for(&self, id: &str) -> f32 {
        let sc = self.screens.get(id);
        if self.audio.muted || sc.is_some_and(|s| s.muted) { return 0.0; }
        sc.and_then(|s| s.volume).unwrap_or(self.audio.volume).min(100) as f32 / 100.0
    }
}

pub fn path() -> PathBuf {
    // NJW_CONFIG: a dev or bench run uses its own file and leaves the user's settings alone
    if let Some(p) = std::env::var_os("NJW_CONFIG") { return PathBuf::from(p); }
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default().join("NJ-Wallpaper").join("config.toml")
}

/// Load from `p`; on a missing or invalid file keep `prev` (a half-written file must not reset settings).
pub fn load_or_keep_at(p: &Path, prev: Option<&Config>) -> Config {
    match std::fs::read_to_string(p).ok().and_then(|s| toml::from_str::<Config>(&s).ok()) {
        Some(c) => c,
        None => prev.cloned().unwrap_or_default(),
    }
}

pub fn load_or_keep(prev: Option<&Config>) -> Config { load_or_keep_at(&path(), prev) }

/// Atomic save: write a unique temp file next to the target, then rename over it.
pub fn save_at(p: &Path, c: &Config) -> std::io::Result<()> {
    if let Some(d) = p.parent() { std::fs::create_dir_all(d)?; }
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = p.with_extension(format!("toml.{}.{}.tmp", std::process::id(), seq));
    let body = toml::to_string_pretty(c).map_err(std::io::Error::other)?;
    let result = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, p));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// One owner of the cross-process config mutex. Released even on an early return or a panic.
struct ConfigLock(HANDLE);

impl Drop for ConfigLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// How long a writer waits for the other process. Read-modify-write is short; a timeout is reported
/// instead of blocking a process for ever.
const CONFIG_LOCK_TIMEOUT_MS: u32 = 5_000;

/// Take the mutex shared by the wallpaper and settings processes. `WAIT_ABANDONED` still grants
/// ownership (the previous owner died), so it is treated as success.
fn config_lock() -> std::io::Result<ConfigLock> {
    unsafe {
        let h = CreateMutexW(None, false, w!("Local\\NJ-Wallpaper-Config"))
            .map_err(|e| std::io::Error::other(format!("config mutex: {e}")))?;
        match WaitForSingleObject(h, CONFIG_LOCK_TIMEOUT_MS) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(ConfigLock(h)),
            WAIT_TIMEOUT => {
                let _ = CloseHandle(h);
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "config mutex timed out"))
            }
            _ => {
                let _ = CloseHandle(h);
                Err(std::io::Error::other("config mutex wait failed"))
            }
        }
    }
}

/// Strict read-modify-write for the settings process: a missing file starts from the defaults, but
/// an unreadable or invalid file is left untouched (the closure does not run).
pub fn update_at(p: &Path, f: impl FnOnce(&mut Config)) -> std::io::Result<Option<Config>> {
    let _lock = config_lock()?;
    let Some(mut c) = load_strict_at(p) else { return Ok(None) };
    f(&mut c);
    save_at(p, &c)?;
    Ok(Some(c))
}

pub fn update(f: impl FnOnce(&mut Config)) -> std::io::Result<Option<Config>> { update_at(&path(), f) }

/// Read-modify-write for the wallpaper process: an unreadable file falls back to `prev`, and the
/// write is skipped when `f` reports that nothing changed.
pub fn update_or_keep_at(p: &Path, prev: &Config, f: impl FnOnce(&mut Config) -> bool) -> std::io::Result<Option<Config>> {
    let _lock = config_lock()?;
    let mut c = load_or_keep_at(p, Some(prev));
    if !f(&mut c) { return Ok(None); }
    save_at(p, &c)?;
    Ok(Some(c))
}

pub fn update_or_keep(prev: &Config, f: impl FnOnce(&mut Config) -> bool) -> std::io::Result<Option<Config>> {
    update_or_keep_at(&path(), prev, f)
}

/// `None` for an existing but unreadable/invalid file, `Some(default)` when it is missing.
fn load_strict_at(p: &Path) -> Option<Config> {
    match std::fs::read_to_string(p) {
        Ok(s) => toml::from_str(&s).ok(),
        Err(_) => if p.exists() { None } else { Some(Config::default()) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("njw-test-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.quality, Quality::Balanced);
        assert_eq!(c.auto_pause, AutoPause { fullscreen: Act::Pause, covered: Act::Keep, battery: Act::Keep, audio: Act::Mute, focus: Act::Keep, saver: Act::Keep, locked: Act::Pause });
        assert_eq!((c.audio.volume, c.audio.muted), (50, true), "silent on first run");
        assert!(!c.paused);
        assert_eq!(c.lang, Lang::Ru);
        assert_eq!(c.theme, Theme::Auto);
        assert!(c.workshop_imports.is_empty());
    }

    #[test]
    fn autostart_three_modes_round_trip_and_old_booleans_load() {
        let old: Config = toml::from_str("start_with_windows = true\n").unwrap();
        assert_eq!(old.start_with_windows, Some(true));
        assert_eq!(old.autostart, None, "an old file is migrated later, not at parse time");

        let old: Config = toml::from_str("start_with_windows = false\n").unwrap();
        assert_eq!(old.start_with_windows, Some(false));

        // A malformed or missing legacy value must not make the whole file unreadable.
        let odd: Config = toml::from_str("start_with_windows = 'maybe'\n").unwrap();
        assert_eq!(odd.start_with_windows, None);
        let odd: Config = toml::from_str("start_with_windows = 7\n").unwrap();
        assert_eq!(odd.start_with_windows, None);
        let none: Config = toml::from_str("quality = 'High'\n").unwrap();
        assert_eq!(none.start_with_windows, None);

        for (value, mode) in [
            ("disabled", AutostartMode::Disabled),
            ("standard", AutostartMode::Standard),
            ("fast", AutostartMode::Fast),
        ] {
            let text = format!("autostart = '{value}'\n");
            let c: Config = toml::from_str(&text).unwrap();
            assert_eq!(c.autostart, Some(mode));
            let saved = toml::to_string(&c).unwrap();
            assert!(saved.contains(&format!("autostart = \"{value}\"")), "new mode is written as TOML: {saved}");
        }

        let saved = toml::to_string(&Config { autostart: Some(AutostartMode::Fast), start_with_windows: Some(true), ..Config::default() }).unwrap();
        assert!(saved.contains("autostart = \"fast\""));
        // Once migrated, the legacy key is not written again.
        let migrated: Config = toml::from_str(&saved).unwrap();
        let clean = toml::to_string(&Config { start_with_windows: None, ..migrated }).unwrap();
        assert!(!clean.contains("start_with_windows"));
    }

    #[test]
    fn config_survives_the_json_round_trip_used_by_settings() {
        for c in [
            Config::default(),
            Config { autostart: Some(AutostartMode::Fast), ..Config::default() },
            Config { start_with_windows: Some(true), ..Config::default() },
            Config { autostart: Some(AutostartMode::Standard), start_with_windows: Some(false), ..Config::default() },
        ] {
            let v = serde_json::to_value(&c).unwrap();
            let back: Config = serde_json::from_value(v).unwrap();
            assert_eq!(back, c);
        }
    }

    #[test]
    fn default_library_matches_the_config_default() {
        let p = default_library();
        assert_eq!(p, Config::default().library);
        assert_eq!(p.file_name(), Some(std::ffi::OsStr::new("NJ-Wallpaper")));
        assert_eq!(p.parent().and_then(|p| p.file_name()), Some(std::ffi::OsStr::new("Pictures")));
    }

    #[test]
    fn covered_defaults_to_keep_but_an_explicit_pause_is_kept() {
        assert_eq!(Config::default().auto_pause.covered, Act::Keep);
        // a config that explicitly saved the old choice keeps it; no silent migration
        let c: Config = toml::from_str("[auto_pause]\ncovered = 'Pause'\n").unwrap();
        assert_eq!(c.auto_pause.covered, Act::Pause);
        // a missing field (an older file, or a new file) takes the new default
        let c: Config = toml::from_str("[auto_pause]\nfullscreen = 'Pause'\n").unwrap();
        assert_eq!(c.auto_pause.covered, Act::Keep);
        let c: Config = toml::from_str("[auto_pause]\ncovered = false\n").unwrap();
        assert_eq!(c.auto_pause.covered, Act::Keep);
    }

    /// A config written before the updater was removed still loads: its old [update] section is ignored.
    #[test]
    fn old_update_section_is_ignored() {
        let c: Config = toml::from_str("[update]\ncheck_on_start = false\n").unwrap();
        assert_eq!(c, Config::default());
    }

    /// A config written before the pet was removed still loads: its old [pet] section is ignored.
    #[test]
    fn old_pet_section_is_ignored() {
        let c: Config = toml::from_str("[pet]
enabled = false
kind = \"Lizard\"
").unwrap();
        assert_eq!(c, Config::default());
    }

    /// Auto follows Windows' app mode; an explicit choice ignores it; a config from before `theme` existed loads as Auto.
    #[test]
    fn theme_mapping_and_old_config() {
        for (t, sys, light) in [(Theme::Auto, true, true), (Theme::Auto, false, false), (Theme::Light, false, true), (Theme::Dark, true, false)] {
            assert_eq!(Theme::resolve(t, sys), light, "{t:?} with system_light={sys}");
        }
        let old = toml::from_str::<Config>("lang = \"Ar\"").unwrap();
        assert_eq!((old.lang, old.theme), (Lang::Ru, Theme::Auto));
        assert_eq!(toml::from_str::<Config>("theme = \"Light\"").unwrap().theme, Theme::Light);
    }

    #[test]
    fn presets() {
        assert_eq!((Quality::Low.fps(), Quality::Low.scale()), (30, 2.0 / 3.0));
        assert_eq!((Quality::Balanced.fps(), Quality::Balanced.scale()), (30, 1.0));
        assert_eq!((Quality::High.fps(), Quality::High.scale()), (60, 1.0));
    }

    #[test]
    fn roundtrip() {
        let p = tmpdir("rt").join("config.toml");
        let mut c = Config::default();
        c.quality = Quality::High;
        c.lang = Lang::Ru;
        c.screens.insert(r"\\.\DISPLAY1".into(), ScreenCfg { file: Some("C:\\w\\rain.mp4".into()), fit: Fit::Tile, anchor: Anchor::TopLeft, zoom: 140, bg: "#112233".into(), blur: true, muted: true, volume: Some(30) });
        save_at(&p, &c).unwrap();
        assert_eq!(load_or_keep_at(&p, None), c);
    }

    #[test]
    fn update_reads_the_current_file_and_writes_under_the_lock() {
        let p = tmpdir("update").join("config.toml");
        save_at(&p, &Config::default()).unwrap();
        let c = update_at(&p, |c| { c.paused = true; c.quality = Quality::High; }).unwrap().unwrap();
        assert!(c.paused);
        let on_disk = load_or_keep_at(&p, None);
        assert!(on_disk.paused);
        assert_eq!(on_disk.quality, Quality::High);
    }

    #[test]
    fn a_concurrent_update_builds_on_the_latest_file() {
        let p = tmpdir("update-race").join("config.toml");
        save_at(&p, &Config::default()).unwrap();
        let (a, b) = (p.clone(), p.clone());
        let one = std::thread::spawn(move || update_at(&a, |c| c.paused = true).unwrap().is_some());
        let two = std::thread::spawn(move || update_at(&b, |c| c.quality = Quality::High).unwrap().is_some());
        assert!(one.join().unwrap() && two.join().unwrap());
        let c = load_or_keep_at(&p, None);
        assert!(c.paused, "the first change survived");
        assert_eq!(c.quality, Quality::High, "the second change built on it");
    }

    #[test]
    fn update_leaves_an_invalid_file_untouched() {
        let p = tmpdir("update-invalid").join("config.toml");
        std::fs::write(&p, "not = [valid").unwrap();
        let mut ran = false;
        assert!(update_at(&p, |_| ran = true).unwrap().is_none());
        assert!(!ran, "the closure never runs over a file that does not parse");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "not = [valid");
    }

    #[test]
    fn update_or_keep_builds_on_prev_and_skips_a_noop_write() {
        let p = tmpdir("update-keep").join("config.toml");
        std::fs::write(&p, "not = [valid").unwrap();
        let mut prev = Config::default();
        prev.theme = Theme::Light;
        let c = update_or_keep_at(&p, &prev, |c| { c.quality = Quality::High; true }).unwrap().unwrap();
        assert_eq!((c.theme, c.quality), (Theme::Light, Quality::High), "the fallback keeps the previous config and applies the change");
        assert!(update_or_keep_at(&p, &c, |_| false).unwrap().is_none(), "no change means no write");
        assert_eq!(load_or_keep_at(&p, None), c);
    }

    #[test]
    fn saving_leaves_no_temporary_file_behind() {
        let d = tmpdir("unique-tmp");
        let p = d.join("config.toml");
        save_at(&p, &Config::default()).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(&d).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn workshop_imports_roundtrip_and_old_config_defaults_empty() {
        let p = tmpdir("ws-imports").join("config.toml");
        let mut c = Config::default();
        c.workshop_imports.push(WorkshopImport { id: 42, file: PathBuf::from(r"C:\lib\rain.mp4") });
        save_at(&p, &c).unwrap();
        assert_eq!(load_or_keep_at(&p, None), c);
        // an old file without the field is still valid and gets an empty list
        let old = toml::from_str::<Config>("quality = \"High\"\n").unwrap();
        assert!(old.workshop_imports.is_empty());
    }

    /// A config written before the playback rules existed: bools become actions, nothing else is lost.
    #[test]
    fn old_config_still_loads() {
        let p = tmpdir("old").join("config.toml");
        std::fs::write(&p, r#"quality = "High"
paused = true
[auto_pause]
fullscreen = false
covered = true
battery = true

[screens.'\\.\DISPLAY1']
file = 'C:\w\rain.mp4'
fit = "Fit"
"#).unwrap();
        let c = load_or_keep_at(&p, None);
        assert_eq!((c.quality, c.paused), (Quality::High, true));
        assert_eq!((c.auto_pause.fullscreen, c.auto_pause.covered, c.auto_pause.battery), (Act::Keep, Act::Pause, Act::Pause));
        assert_eq!((c.auto_pause.audio, c.auto_pause.locked), (Act::Mute, Act::Pause), "new rules take their defaults");
        let s = &c.screens[r"\\.\DISPLAY1"];
        assert_eq!((s.file.as_deref(), s.fit, s.muted, s.volume), (Some(Path::new(r"C:\w\rain.mp4")), Fit::Fit, false, None));
        assert_eq!(c.audio, AudioCfg::default());
        assert!(c.workshop_imports.is_empty(), "a config from before the link existed loads without guessing ids");
    }

    #[test]
    fn volume_follows_global_screen_and_mute() {
        let mut c = Config::default();
        assert_eq!(c.volume_for("A"), 0.0, "muted on first run");
        c.audio.muted = false;
        assert_eq!(c.volume_for("A"), 0.5);
        c.screens.insert("A".into(), ScreenCfg { volume: Some(20), ..Default::default() });
        assert_eq!((c.volume_for("A"), c.volume_for("B")), (0.2, 0.5));
        c.screens.get_mut("A").unwrap().muted = true;
        assert_eq!((c.volume_for("A"), c.volume_for("B")), (0.0, 0.5));
        c.audio.volume = 250;
        assert_eq!(c.volume_for("B"), 1.0);
    }

    #[test]
    fn rule_toggle_flips_between_keep_and_the_usual_action() {
        let mut a = AutoPause::default();
        a.toggle(Rule::Audio);
        a.toggle(Rule::Battery);
        a.toggle(Rule::Fullscreen);
        assert_eq!((a.audio, a.battery, a.fullscreen), (Act::Keep, Act::Pause, Act::Keep));
        assert!(Act::Keep < Act::Mute && Act::Mute < Act::Pause && Act::Pause < Act::Stop);
    }

    #[test]
    fn old_config_without_lib_sort_loads() {
        let c: Config = toml::from_str("quality = 'High'\n[screens.A]\nfit = 'Fit'\n").unwrap();
        assert_eq!(c.lib_sort, LibSort { key: SortKey::Name, desc: false });
        assert_eq!(c.screens["A"].fit, Fit::Fit);
        assert_eq!((c.screens["A"].anchor, c.screens["A"].zoom, c.screens["A"].bg.as_str(), c.screens["A"].blur), (Anchor::Center, 100, "#000000", false));
        let c: Config = toml::from_str("[lib_sort]\nkey = 'Size'\ndesc = true\n").unwrap();
        assert_eq!(c.lib_sort, LibSort { key: SortKey::Size, desc: true });
    }

    #[test]
    fn anchor_points() {
        assert_eq!(Anchor::TopLeft.xy(), (0.0, 0.0));
        assert_eq!(Anchor::Center.xy(), (0.5, 0.5));
        assert_eq!(Anchor::Right.xy(), (1.0, 0.5));
        assert_eq!(Anchor::BottomRight.xy(), (1.0, 1.0));
        assert_eq!(Anchor::Top.xy(), (0.5, 0.0));
    }

    #[test]
    fn invalid_keeps_previous() {
        let p = tmpdir("bad").join("config.toml");
        std::fs::write(&p, "quality = [[[ half written").unwrap();
        let mut prev = Config::default();
        prev.paused = true;
        assert_eq!(load_or_keep_at(&p, Some(&prev)), prev);
        assert_eq!(load_or_keep_at(&p, None), Config::default());
    }
}
