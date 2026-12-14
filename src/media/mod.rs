pub mod fit;
pub mod gpu;
pub mod prewarm;
pub mod still;
pub mod stream_cache;
pub mod video_hw;
pub mod video_sw;

use fit::FitOpts;
use crate::gfx::Gfx;
use crate::surface::Surface;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;

pub enum Content { Still, Video(Player) }

pub enum Player { Hw(video_hw::HwPlayer), Sw(video_sw::SwPlayer) }

impl Player {
    /// Draw the next frame if one is due. Returns true when the backbuffer changed.
    pub fn tick(&mut self, gfx: &Gfx, s: &Surface, fit: &FitOpts) -> bool {
        match self {
            Player::Hw(p) => p.tick(gfx, s, fit),
            Player::Sw(p) => p.tick(gfx, s, fit),
        }
    }
    /// The earliest instant at which a player knows its next frame will be due, a fine poll for a
    /// live HW engine with no frame yet, or a failed HW resume retry.
    pub fn next_wake(&self) -> Option<Instant> {
        match self {
            Player::Hw(p) => p.next_wake(),
            Player::Sw(p) => p.next_wake(),
        }
    }
    /// Cost of the last successful tick, for the bounded pacing aggregate. The software player has
    /// no separate retrieval/transfer split, so its costs stay zero.
    pub fn last_cost(&self) -> video_hw::TickCost {
        match self { Player::Hw(p) => p.last_cost(), Player::Sw(_) => video_hw::TickCost::default() }
    }
    /// TEMPORARY diagnostics: Media Engine event counters for the PACE/PACE_STALL lines. The
    /// software player has no engine and therefore no events.
    pub fn media_event_stats(&self) -> Option<video_hw::EventStats> {
        match self { Player::Hw(p) => Some(p.event_stats()), Player::Sw(_) => None }
    }
    /// Live playback position for the one-time first-frame check. The software player has no
    /// comparable engine clock and never contributes a first-frame entry.
    pub fn position(&self) -> f64 {
        match self { Player::Hw(p) => p.position(), Player::Sw(_) => 0.0 }
    }
    /// True once the player has really stopped playback. A hardware pause may be deferred until
    /// its fade-out reaches silence, so the app must not mark the screen paused earlier.
    pub fn is_paused(&self) -> bool {
        match self {
            Player::Hw(p) => p.is_paused(),
            Player::Sw(p) => p.is_paused(),
        }
    }
    /// (current, target) volume levels for the transition log; the software player has no sound.
    pub fn volume(&self) -> Option<(f32, f32)> {
        match self {
            Player::Hw(p) => Some(p.volume()),
            Player::Sw(_) => None,
        }
    }
    pub fn set_paused(&mut self, paused: bool, stop: bool) {
        match self {
            Player::Hw(p) => p.set_paused(paused, stop),
            Player::Sw(p) => p.set_paused(paused, stop),
        }
    }
    /// A real first frame is available from this player: HW waits for the Media Engine's
    /// FIRSTFRAMEREADY event. SW has no separate readiness signal, but its `tick()` returns
    /// true only after ReadSample produced a decoded sample and the blit succeeded, so the
    /// caller's tick+present gate is already the first-sample confirmation.
    pub fn first_frame_ready(&self) -> bool {
        match self { Player::Hw(p) => p.first_frame_ready(), Player::Sw(_) => true }
    }
    /// TEMPORARY startup diagnostics: when FIRSTFRAMEREADY arrived, and when the player was
    /// created, both in `bootdiag` milliseconds. SW has no equivalent event.
    pub fn first_ready_ms(&self) -> Option<u64> {
        match self { Player::Hw(p) => p.first_ready_ms(), Player::Sw(_) => None }
    }
    pub fn created_ms(&self) -> Option<u64> {
        match self { Player::Hw(p) => Some(p.created_ms()), Player::Sw(_) => None }
    }
    /// 0..1, faded. The no-GPU fallback has no sound.
    pub fn set_volume(&mut self, v: f32) {
        if let Player::Hw(p) = self { p.set_volume(v) }
    }
}

const STILL: &[&str] = &["jpg", "jpeg", "png", "bmp", "webp", "tif", "tiff"];
const VIDEO: &[&str] = &["mp4", "webm", "mkv", "mov", "m4v", "wmv"];

pub fn kind(path: &Path) -> Option<&'static str> {
    let e = path.extension()?.to_str()?.to_ascii_lowercase();
    if STILL.contains(&e.as_str()) { Some("still") } else if VIDEO.contains(&e.as_str()) { Some("video") } else { None }
}

/// Where a newly opened video starts. Always the very beginning: the dedicated first-frame cache is
/// a still preview only, so it must never move the live start position or cause a seek.
pub fn fresh_start_seconds() -> f64 { 0.0 }

/// One stage of opening a video. The cold Media Foundation work is split so the UI thread returns
/// to its message pump between the blocking calls: bind the DXGI manager to the device, create the
/// Media Engine, then configure and play it. Every object is created and used on the UI/MTA thread;
/// no interface is handed to another thread.
pub struct Opening {
    id: String,
    path: std::path::PathBuf,
    step: Step,
    started: Instant,
    begun: bool,
    ui_blocked: Duration,
    diag: bool,
}

enum Step {
    Bind,
    Engine(IMFDXGIDeviceManager),
    Configure(IMFDXGIDeviceManager, video_hw::Engine),
    Done,
}

/// What the caller must do after one stage. `Pending` means: put the task back and run the next
/// stage on a later pass, so the message pump and the frame loop keep running in between.
pub enum Progress {
    Pending(Opening),
    Ready(Player),
    Failed(windows::core::Error),
}

impl Opening {
    pub fn new(id: &str, path: &Path) -> Opening {
        Opening {
            id: id.to_string(), path: path.to_path_buf(), step: Step::Bind,
            started: Instant::now(), begun: false, ui_blocked: Duration::ZERO, diag: !id.is_empty(),
        }
    }

    pub fn path(&self) -> &Path { &self.path }

    /// TEMPORARY startup diagnostics: whether this opening has already emitted its begin line.
    /// Used when the task is cancelled to tell a real in-progress init from one that never ran.
    pub fn begun(&self) -> bool { self.begun }

    /// Run exactly one stage. The caller keeps the returned `Pending` task and calls `step` again;
    /// this is what keeps each UI-thread block bounded to a single COM call.
    pub fn step(mut self, gfx: &mut Gfx) -> Progress {
        self.begin();
        match std::mem::replace(&mut self.step, Step::Done) {
            Step::Bind => {
                let at = Instant::now();
                if !self.path.is_file() {
                    self.stage("bind", at);
                    return self.fail(Error::new(E_INVALIDARG, "wallpaper file not found"));
                }
                if gfx.is_warp() {
                    self.stage("bind", at);
                    return match video_sw::SwPlayer::new(&self.path) {
                        Ok(p) => { self.end_ok(); Progress::Ready(Player::Sw(p)) }
                        Err(e) => self.fail(e),
                    };
                }
                let mgr = match gfx.bind_video() {
                    Ok(mgr) => mgr,
                    Err(e) if must_propagate_bind_error(gfx.is_lost()) => {
                        self.stage("bind", at);
                        crate::bootdiag::mark(&format!("video hardware: binding failed: {e}; device is lost"));
                        return self.fail(e);
                    }
                    Err(e) => {
                        self.stage("bind", at);
                        crate::app::log(&format!("video binding failed for {}: {e}; using the software player", self.path.display()));
                        crate::bootdiag::mark(&format!("video hardware: binding failed: {e}"));
                        return self.software(&format!("binding error: {e}"));
                    }
                };
                self.stage("bind", at);
                self.step = Step::Engine(mgr);
                Progress::Pending(self)
            }
            Step::Engine(mgr) => {
                let at = Instant::now();
                // TEMPORARY startup diagnostics: prewarm may finish between Bind and this stage,
                // so record its state immediately before the real engine is constructed.
                if self.diag {
                    crate::bootdiag::mark(&format!(
                        "MEDIA_INIT_ENGINE_STAGE {} prewarmed={}",
                        self.id, prewarm::is_done()
                    ));
                }
                let result = video_hw::create_engine(&mgr);
                self.stage("engine", at);
                match result {
                    Ok(engine) => { self.step = Step::Configure(mgr, engine); Progress::Pending(self) }
                    Err(e) if hw_player_failure_reaches_recovery(gfx.is_lost()) => {
                        crate::bootdiag::mark(&format!("video hardware: player failed: {e}; device is lost"));
                        self.fail(e)
                    }
                    Err(e) => {
                        crate::app::log(&format!("hardware video player failed for {}: {e}; using the software player", self.path.display()));
                        crate::bootdiag::mark(&format!("video hardware: player failed: {e}"));
                        self.software(&format!("hardware player error: {e}"))
                    }
                }
            }
            Step::Configure(mgr, engine) => {
                let at = Instant::now();
                let result = video_hw::finish(engine, mgr, &self.path, fresh_start_seconds(), 0.0, None);
                self.stage("configure", at);
                match result {
                    Ok(player) => { self.end_ok(); Progress::Ready(Player::Hw(player)) }
                    Err(e) if hw_player_failure_reaches_recovery(gfx.is_lost()) => {
                        crate::bootdiag::mark(&format!("video hardware: player failed: {e}; device is lost"));
                        self.fail(e)
                    }
                    Err(e) => {
                        crate::app::log(&format!("hardware video player failed for {}: {e}; using the software player", self.path.display()));
                        crate::bootdiag::mark(&format!("video hardware: player failed: {e}"));
                        self.software(&format!("hardware player error: {e}"))
                    }
                }
            }
            Step::Done => self.fail(Error::new(E_FAIL, "player initialisation already finished")),
        }
    }

    fn begin(&mut self) {
        if self.begun { return; }
        self.begun = true;
        if self.diag {
            // A process-wide sequence number makes a cancelled attempt and a retried one easy to
            // tell apart from two separate screens starting at the same time.
            static INIT_SEQ: AtomicU32 = AtomicU32::new(0);
            let n = INIT_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
            crate::bootdiag::mark(&format!(
                "MEDIA_INIT_BEGIN #{n} {} {} prewarmed={}",
                self.id, self.path.display(), prewarm::is_done()
            ));
        }
    }

    fn stage(&mut self, name: &str, at: Instant) {
        let blocked = at.elapsed();
        self.ui_blocked += blocked;
        if self.diag {
            crate::bootdiag::mark(&format!(
                "MEDIA_INIT_STAGE {} {name} blocked_ui={} ms",
                self.id, blocked.as_millis()
            ));
        }
    }

    fn end_ok(&self) {
        if self.diag {
            crate::bootdiag::mark(&format!(
                "MEDIA_INIT_END {} ok (total={} ms, ui_blocked={} ms)",
                self.id, self.started.elapsed().as_millis(), self.ui_blocked.as_millis()
            ));
        }
    }

    fn fail(&self, error: windows::core::Error) -> Progress {
        if self.diag {
            crate::bootdiag::mark(&format!(
                "MEDIA_INIT_END {} failed (total={} ms, ui_blocked={} ms): {error}",
                self.id, self.started.elapsed().as_millis(), self.ui_blocked.as_millis()
            ));
        }
        Progress::Failed(error)
    }

    /// The hardware path failed for a non-device reason: keep the screen alive with the software
    /// player, exactly as the old synchronous `open_player` did. This stays in the same stage.
    fn software(&self, why: &str) -> Progress {
        match open_software(&self.path, why) {
            Ok(p) => { self.end_ok(); Progress::Ready(Player::Sw(p)) }
            Err(e) => self.fail(e),
        }
    }
}

/// Create the player for a video file. The main startup path runs one `Opening::step` per
/// message-pump pass; callers that need the player immediately (wallpaper changes) drain it here.
pub fn open_player(gfx: &mut Gfx, path: &Path) -> Result<Player> {
    let mut opening = Opening::new("", path);
    loop {
        match opening.step(gfx) {
            Progress::Pending(next) => opening = next,
            Progress::Ready(player) => return Ok(player),
            Progress::Failed(e) => return Err(e),
        }
    }
}

/// A failed video binding reaches the graphics recovery only when `Gfx::is_lost` confirms the
/// device is gone. A device-loss HRESULT on a device that still reports healthy uses the safe
/// software fallback instead of dropping the content.
fn must_propagate_bind_error(device_lost: bool) -> bool { device_lost }

/// After a successful binding, a `HwPlayer` failure is a recovery signal only when the device is
/// confirmed lost. Otherwise the problem is the player, not the device, and the software player
/// keeps the screen alive. Pure so the choice is tested without COM or a GPU.
fn hw_player_failure_reaches_recovery(device_lost: bool) -> bool { device_lost }

/// Create the software player and record whether it was only attempted, became ready, or failed.
/// The caller passes the hardware-side reason so BOOTDIAG separates a binding error from a
/// hardware-player error and never reports an attempt as a successful fallback.
fn open_software(path: &Path, why: &str) -> Result<video_sw::SwPlayer> {
    crate::bootdiag::mark(&format!("video fallback: software player attempt ({why})"));
    match video_sw::SwPlayer::new(path) {
        Ok(p) => {
            crate::bootdiag::mark(&format!("video fallback: software player ready ({why})"));
            Ok(p)
        }
        Err(e) => {
            crate::bootdiag::mark(&format!("video fallback: software player failed ({why}): {e}"));
            Err(Error::new(e.code(), format!("software player failed ({why}): {e}")))
        }
    }
}

/// Open a wallpaper file onto a surface. Stills are drawn once here; videos return a player.
pub fn open(gfx: &mut Gfx, s: &Surface, path: &Path, fit: &FitOpts) -> Result<Content> {
    if !path.is_file() { return Err(Error::new(E_INVALIDARG, "wallpaper file not found")); }
    match kind(path) {
        Some("still") => { still::draw(gfx, s, path, fit)?; Ok(Content::Still) }
        Some(_) => Ok(Content::Video(open_player(gfx, path)?)),
        None => Err(Error::new(E_INVALIDARG, "unsupported wallpaper file type")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kind_by_extension() {
        assert_eq!(kind(Path::new("a.MP4")), Some("video"));
        assert_eq!(kind(Path::new("a.jpeg")), Some("still"));
        assert_eq!(kind(Path::new("a.txt")), None);
    }

    #[test]
    fn a_binding_failure_falls_back_unless_the_device_is_confirmed_lost() {
        // A device-loss HRESULT on its own is not a confirmed loss: software is safer than a
        // blank screen, and the periodic health check still catches a device that later dies.
        assert!(crate::gfx::is_device_loss(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED));
        assert!(!must_propagate_bind_error(false));
        // GetDeviceRemovedReason confirming the loss always reaches recovery.
        assert!(must_propagate_bind_error(true));
    }

    #[test]
    fn a_hardware_player_failure_uses_software_unless_the_device_is_lost() {
        // The binding succeeded, so a player error on a healthy device is not a device problem.
        assert!(!hw_player_failure_reaches_recovery(false));
        // A confirmed loss is never hidden behind the software player.
        assert!(hw_player_failure_reaches_recovery(true));
    }

    #[test]
    fn playback_always_starts_at_zero_regardless_of_the_cached_frame() {
        // A cached startup image must never change where the live stream begins or trigger a seek.
        assert_eq!(fresh_start_seconds(), 0.0);
    }
}
