//! Self-install like NJ-Flush / NJ-Sort: run from anywhere, live in %LOCALAPPDATA%\NJ-Wallpaper.
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};

pub fn dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default().join("NJ-Wallpaper")
}

/// NJW_DEV: a dev run must not meet the installed copy (mutex, host window), so it gets its own names.
pub fn dev() -> bool { std::env::var_os("NJW_DEV").is_some() }

pub fn host_class() -> PCWSTR { if dev() { w!("NJWallpaperHostDev") } else { w!("NJWallpaperHost") } }

pub fn installed_exe() -> PathBuf { dir().join("LAVENDEL.exe") }

/// The pre-rename installed name. An upgrade must stop a running old copy before the new EXE takes over.
pub fn legacy_exe() -> PathBuf { dir().join("NJ-Wallpaper.exe") }

/// Windows paths compare case-insensitively.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase().trim_end_matches('\\') == b.to_string_lossy().to_lowercase().trim_end_matches('\\')
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::read(a), std::fs::read(b)) { (Ok(x), Ok(y)) => x == y, _ => false }
}

/// Ask a running wallpaper process to quit (its hidden host window handles WM_CLOSE).
pub fn stop_running() -> bool {
    unsafe {
        match FindWindowW(host_class(), None) {
            Ok(h) => PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok(),
            Err(_) => false,
        }
    }
}

/// When started from outside the install folder: copy in, start the installed copy, return true
/// (the caller exits). A running older copy is stopped and replaced.
pub fn relocate_if_needed(args: &[String]) -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    let target = installed_exe();
    if same_path(&me, &target) { return false; }
    let _ = std::fs::create_dir_all(dir());
    if same_file(&me, &target) {
        // already installed: hand over (a running copy then opens Settings)
        let _ = Command::new(&target).args(args).spawn();
        return true;
    }
    if target.exists() || legacy_exe().exists() {
        if stop_running() { std::thread::sleep(std::time::Duration::from_millis(1500)); }
    }
    if target.exists() {
        let old = target.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&target, &old); // a locked exe can still be renamed
    }
    if let Err(e) = std::fs::copy(&me, &target) {
        crate::app::log(&format!("install copy failed: {e}; running from {}", me.display()));
        return false;
    }
    crate::app::log(&format!("installed to {}", target.display()));
    let _ = Command::new(&target).args(args).spawn();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_path_ignores_case_and_trailing_slash() {
        assert!(same_path(Path::new(r"C:\Users\A\AppData\Local\NJ-Wallpaper\LAVENDEL.exe"),
                          Path::new(r"c:\users\a\appdata\local\nj-wallpaper\LAVENDEL.EXE")));
        assert!(!same_path(Path::new(r"C:\Users\A\Desktop\LAVENDEL.exe"), &PathBuf::from(r"C:\Users\A\AppData\Local\NJ-Wallpaper\LAVENDEL.exe")));
        assert_eq!(installed_exe().file_name().unwrap(), "LAVENDEL.exe");
    }
}
