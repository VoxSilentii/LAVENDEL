#![windows_subsystem = "windows"]
mod app;
mod autostart;
mod bootstrap;
mod bootdiag; // cold-start diagnostics
mod config;
mod desktop;
mod frame_cache;
mod gfx;
mod install;
mod media;
mod monitors;
mod occlusion;
mod pause;
mod settings;
mod surface;
mod tray;

use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a.eq_ignore_ascii_case(&format!("/{name}")) || a.eq_ignore_ascii_case(&format!("--{name}")))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect(); // sabotage-ok: skips argv[0] (the exe path), not a test
    // One-shot helper for the protected Task Scheduler task. Only this child is elevated; the
    // wallpaper and the settings page keep the user's normal token.
    if has(&args, "autostart-task") {
        let code = autostart::run_task_helper(&args);
        // The helper leaves through `process::exit`; drain the asynchronous log first so its
        // diagnostics (decoded schtasks output, exit code) are on disk.
        app::log_shutdown();
        std::process::exit(code);
    }
    app::install_panic_hook();
    bootdiag::start(); // cold-start diagnostics: first point inside our code
    let settings = has(&args, "settings");
    if has(&args, "uninstall") {
        install::stop_running();
        autostart::remove_all();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        desktop::restore();
        app::log("uninstalled (autostart removed; files kept in %LOCALAPPDATA%\\NJ-Wallpaper)");
        app::log_shutdown();
        return;
    }
    // NJW_DEV: run a build in place (no self-install, which would stop and replace the installed copy)
    if !install::dev() && install::relocate_if_needed(&args) { app::log_shutdown(); return; }
    unsafe {
        // Created before the settings mutex, so a second launch can always signal the running window.
        let show = if settings { settings::create_show_event().ok() } else { None };
        let name = match (settings, install::dev()) {
            (true, false) => w!("Local\\NJ-Wallpaper-Settings"), (false, false) => w!("Local\\NJ-Wallpaper"),
            (true, true) => w!("Local\\NJ-Wallpaper-Settings-Dev"), (false, true) => w!("Local\\NJ-Wallpaper-Dev"),
        };
        let _mutex = CreateMutexW(None, false, name);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // double-click while running opens the settings window (like NJ-Flush's panel)
            if settings {
                if let Some(h) = show { settings::signal_show_event(h); }
            } else {
                app::open_settings();
            }
            app::log_shutdown();
            return;
        }
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if settings { settings::run(); app::log_shutdown(); return; } // WebView2 needs an STA thread, so it initialises COM itself
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // TEMPORARY startup diagnostics
        bootdiag::mark("MFStartup begin");
        let mf_at = std::time::Instant::now();
        let mf = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        bootdiag::mark(&format!("MFStartup end: ok={} ({} ms)", mf.is_ok(), mf_at.elapsed().as_millis()));
        if let Err(e) = mf {
            // Without the MF platform the hardware path would fail in MFCreateDXGIDeviceManager
            // (gfx.rs) and end as a fatal error. Report it and release what has been started.
            app::log(&format!("Media Foundation unavailable: {e}; not starting the wallpaper"));
            let _ = MFShutdown();
            app::log_shutdown();
            return;
        }
        if let Err(e) = app::run() { app::log(&format!("fatal: {e}")); }
        let _ = MFShutdown();
        app::log_shutdown();
    }
}
