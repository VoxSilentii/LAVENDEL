//! Cold-start diagnostics for the first-frame path.
//!
//! Measures the path from the first line of `main` to the first presented frame. Timestamps are
//! `Instant` offsets in milliseconds from `start()`; every line is tagged `BOOTDIAG`.
//!
//! Records are kept in memory and written through the normal `app::log` after the first frame (or
//! after a 10 s fallback / a normal exit), so the diagnostics themselves do not add disk I/O to
//! the stages being measured. Events that arrive after that first write, such as a late
//! `FIRSTFRAMEREADY`, are appended immediately instead of being dropped.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

static T0: OnceLock<Instant> = OnceLock::new();
static BUF: Mutex<Vec<String>> = Mutex::new(Vec::new());
static FLUSHED: AtomicBool = AtomicBool::new(false);
static REBUILDS: AtomicU32 = AtomicU32::new(0);
static DISPLAY_EVENTS: AtomicU32 = AtomicU32::new(0);

/// Identifies the diagnostics revision in every log. A stale installed EXE without this line is
/// immediately distinguishable from the current source tree.
pub const BUILD: &str = "p3-first-frame-cache";

/// Call once as the first statement of `main`. Loader time before `main` is not covered.
pub fn start() {
    T0.get_or_init(Instant::now);
    mark(&format!("build: {BUILD}"));
    mark("process: main entered");
    match process_age_ms() {
        Some(age) => mark(&format!("process: created {age} ms before main entered")),
        None => mark("process: creation time unavailable"),
    }
}

/// A read-only process memory snapshot. The fields are deliberately separate: working set is
/// what the process currently has resident, private working set excludes pages shared with other
/// processes, private bytes is the private commit charge and commit is the whole pagefile-backed
/// commit. They must never be reported interchangeably.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Memory {
    pub working_set: usize,
    pub private_working_set: usize,
    pub private_bytes: usize,
    pub commit: usize,
    pub peak_working_set: usize,
    pub peak_commit: usize,
}

/// One `GetProcessMemoryInfo` call. Cheap enough for the existing 5 s aggregate; never called per
/// frame or per read. `None` when the query fails, so diagnostics can continue without it.
pub fn memory() -> Option<Memory> {
    unsafe {
        let mut m = PROCESS_MEMORY_COUNTERS_EX2::default();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX2).cast(),
            m.cb,
        )
        .ok()?;
        Some(Memory {
            working_set: m.WorkingSetSize,
            private_working_set: m.PrivateWorkingSetSize,
            private_bytes: m.PrivateUsage,
            commit: m.PagefileUsage,
            peak_working_set: m.PeakWorkingSetSize,
            peak_commit: m.PeakPagefileUsage,
        })
    }
}

/// Milliseconds since the Unix epoch, for correlating the monotonic `+N ms` offsets with ETW.
fn wall_ms() -> i128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i128)
}

/// Milliseconds between this process being created and `start()` running. That gap is exactly the
/// loader/antivirus time before `main`. `None` when the creation time cannot be read; startup must
/// continue regardless.
fn process_age_ms() -> Option<i128> {
    unsafe {
        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user).ok()?;
        // FILETIME counts 100 ns ticks since 1601-01-01; the Unix epoch is 11644473600 s later.
        let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
        let created_unix_ms = (ticks / 10_000) as i128 - 11_644_473_600_000;
        Some(wall_ms() - created_unix_ms)
    }
}

/// Milliseconds since `start()`, or 0 if it was never called.
pub fn ms() -> u128 {
    T0.get().map_or(0, |t| t.elapsed().as_micros() / 1000)
}

/// True only while the P1g visibility trace may log: `start()` has run and less than 5 s have
/// passed. All new window/message probes are bounded by this, so the steady-state loop stays free
/// of both the probes and their log I/O. `false` in unit tests, which never call `start()`.
pub fn active() -> bool {
    T0.get().is_some() && ms() <= 5_000
}

/// Record one stage. Before the first flush lines stay in memory so startup remains I/O-free.
/// After it they are appended immediately: a late event (`FIRSTFRAMEREADY` can arrive after the
/// first frame) must not be lost. The buffer is drained exactly once, so no line is duplicated.
pub fn mark(msg: &str) {
    let mut line = Some(format!("BOOTDIAG +{} ms | wall={} {msg}", ms(), wall_ms()));
    if !FLUSHED.load(Ordering::Acquire) {
        if let Ok(mut buf) = BUF.lock() {
            // A flush may have drained the buffer while this call waited for the lock. Re-check
            // under the lock so a line cannot be pushed into a drained buffer and then forgotten.
            if !FLUSHED.load(Ordering::Acquire) {
                if let Some(l) = line.take() { buf.push(l); }
            }
        }
    }
    // A late event after the initial flush, or a poisoned buffer lock: write it now. A line is
    // either in the buffer (written once by `flush`) or written here, never both.
    if let Some(l) = line { crate::app::log(&l); }
}

/// Record a completed stage with its own duration.
pub fn mark_span(what: &str, started: Instant) {
    mark(&format!("{what} took {} ms", started.elapsed().as_millis()));
}

/// Number of a `wallpaper_parent()` attempt.
pub fn wallpaper_attempt() -> u32 {
    static ATTEMPTS: AtomicU32 = AtomicU32::new(0);
    ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1
}

/// Number of a full surface rebuild.
pub fn rebuild_started() -> u32 {
    let n = REBUILDS.fetch_add(1, Ordering::Relaxed) + 1;
    mark(&format!("rebuild #{n} begin"));
    n
}

pub fn rebuild_failed(n: u32, expected: usize) {
    mark(&format!("rebuild #{n} end: no desktop parent, 0/{expected} screen(s)"));
}

pub fn rebuild_finished(n: u32, created: usize, expected: usize) {
    mark(&format!("rebuild #{n} end: {created}/{expected} screen(s)"));
}

/// One WM_DISPLAYCHANGE / WM_DPICHANGED arrival. Only the first 64 are recorded; all are counted.
pub fn display_event(kind: &str) {
    let n = DISPLAY_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 64 {
        mark(&format!("{kind} event #{n}"));
    } else if n == 65 {
        mark("display/dpi events: further ones are counted only");
    }
}

/// The first successfully presented frame. Idempotent.
pub fn first_present() {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        mark(&format!(
            "FIRST FRAME presented (rebuilds so far={}, display/dpi events so far={})",
            REBUILDS.load(Ordering::Relaxed),
            DISPLAY_EVENTS.load(Ordering::Relaxed)
        ));
    }
}

/// Write everything collected so far through the normal logger, exactly once. Later `mark` calls
/// append directly instead of being dropped, so events that arrive after the first frame still
/// reach the log. Idempotent, so an early exit can call it even if it already ran.
pub fn flush() {
    if FLUSHED.swap(true, Ordering::AcqRel) {
        return;
    }
    let lines = BUF.lock().map(|mut buf| std::mem::take(&mut *buf)).unwrap_or_default();
    for line in lines {
        crate::app::log(&line);
    }
}
