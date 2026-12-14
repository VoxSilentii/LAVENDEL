//! Hardware video: Media Engine decodes and converts colour on the GPU (spike 2026-11-29: <1 % CPU).
//! An ordinary pause keeps the engine and its decoder alive and only stops playback, so a resume
//! is a `Play()` with no source reopen or re-decode; a Stop (or a failed pause) releases it and the
//! next resume restarts from the saved position. The last frame stays on screen while paused.
//! Sound is the engine's own: volume 0 and muted until the app asks for more, faded over 300 ms.
use super::fit::{clip, cover_rect, layout, needs_bg, FitOpts};
use super::gpu::Aux;
use super::stream_cache::{self, CacheHandle};
use crate::config::Fit;
use crate::gfx::Gfx;
use crate::surface::Surface;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::{RECT, S_OK};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

/// TEMPORARY diagnostics: slots indexed by the bit position from `event_label`, plus one for
/// `ERROR` which is not part of the labelled timeline. `counts` records every arrival, so a repeated
/// stall is visible even when its line is rate-limited.
const EV_WAITING: usize = 6;
const EV_STALLED: usize = 7;
const EV_BUFFERING_STARTED: usize = 8;
const EV_BUFFERING_ENDED: usize = 9;
const EV_ERROR: usize = 18;
const EV_SLOTS: usize = 19;

/// TEMPORARY diagnostics: a repeated stall/buffering event is logged at most this many times.
const EVENT_REPEAT_LOGS: u32 = 64;
/// TEMPORARY diagnostics: minimum distance between two repeat lines of the same event.
const EVENT_REPEAT_INTERVAL_MS: u64 = 200;

/// Per-player signals written by the Media Engine's own callback thread. `first` is the flag the
/// frame loop needs (a real frame has been decoded). `ready_ms` is diagnostics only: when that
/// event arrived, as milliseconds since the startup diagnostics began. `seen` marks which
/// diagnostic events have already been logged once, so the startup timeline is not flooded.
struct Signals {
    first: AtomicBool,
    ready_ms: AtomicU64,
    seen: AtomicU32,
    /// TEMPORARY diagnostics: arrivals per event and the last arrival time, in `bootdiag` ms.
    counts: [AtomicU32; EV_SLOTS],
    last_ms: [AtomicU64; EV_SLOTS],
    /// How many repeat lines were already emitted per event, so a WAITING flood stays bounded.
    repeat_logged: [AtomicU32; EV_SLOTS],
}

impl Signals {
    fn new() -> Arc<Signals> {
        Arc::new(Signals {
            first: AtomicBool::new(false),
            ready_ms: AtomicU64::new(u64::MAX),
            seen: AtomicU32::new(0),
            counts: std::array::from_fn(|_| AtomicU32::new(0)),
            last_ms: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            repeat_logged: std::array::from_fn(|_| AtomicU32::new(0)),
        })
    }

    /// Record one arrival. Only stall/buffering events are interesting as repeats, only the first
    /// `EVENT_REPEAT_LOGS` are logged, and never closer than `EVENT_REPEAT_INTERVAL_MS`. Every
    /// arrival is counted regardless. Returns `(arrival_number, gap_ms)` when a line should be
    /// written. Pure enough to test with fixed timestamps.
    fn note(&self, idx: usize, now_ms: u64, interesting: bool) -> Option<(u32, u64)> {
        let n = self.counts[idx].fetch_add(1, Ordering::Relaxed) + 1;
        let prev = self.last_ms[idx].swap(now_ms, Ordering::Relaxed);
        if !interesting || n <= 1 { return None; }
        let prev = if prev == u64::MAX { now_ms } else { prev };
        if now_ms.saturating_sub(prev) < EVENT_REPEAT_INTERVAL_MS { return None; }
        let logged = self.repeat_logged[idx].fetch_add(1, Ordering::Relaxed) + 1;
        if logged > EVENT_REPEAT_LOGS { return None; }
        Some((n, now_ms.saturating_sub(prev)))
    }

    fn stats(&self) -> EventStats {
        let last = |idx: usize| match self.last_ms[idx].load(Ordering::Relaxed) {
            u64::MAX => 0,
            ms => ms,
        };
        EventStats {
            waiting: self.counts[EV_WAITING].load(Ordering::Relaxed),
            stalled: self.counts[EV_STALLED].load(Ordering::Relaxed),
            buffering_started: self.counts[EV_BUFFERING_STARTED].load(Ordering::Relaxed),
            buffering_ended: self.counts[EV_BUFFERING_ENDED].load(Ordering::Relaxed),
            errors: self.counts[EV_ERROR].load(Ordering::Relaxed),
            last_waiting_ms: last(EV_WAITING),
            last_stalled_ms: last(EV_STALLED),
        }
    }
}

/// TEMPORARY diagnostics: the Media Engine's own view of a stall, for correlating it with a read.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct EventStats {
    pub waiting: u32,
    pub stalled: u32,
    pub buffering_started: u32,
    pub buffering_ended: u32,
    pub errors: u32,
    pub last_waiting_ms: u64,
    pub last_stalled_ms: u64,
}

impl EventStats {
    /// One short correlation field; no path and no per-event line.
    pub fn summary(&self) -> String {
        format!(
            "mf wait={} stalled={} buf={}/{} err={} last_wait={} ms last_stall={} ms",
            self.waiting,
            self.stalled,
            self.buffering_started,
            self.buffering_ended,
            self.errors,
            self.last_waiting_ms,
            self.last_stalled_ms,
        )
    }
}

/// TEMPORARY startup diagnostics: the Media Engine events worth timing. High-frequency events
/// (`TIMEUPDATE`, `PROGRESS`, `DURATIONCHANGE`, `VOLUMECHANGE`, `RATECHANGE`) are deliberately
/// absent. The returned bit is used to log each event only on its first arrival.
fn event_label(event: u32) -> Option<(&'static str, u32)> {
    let e = |x: MF_MEDIA_ENGINE_EVENT| x.0 as u32;
    let (name, bit) =
        if event == e(MF_MEDIA_ENGINE_EVENT_LOADSTART) { ("LOADSTART", 0) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA) { ("LOADEDMETADATA", 1) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_LOADEDDATA) { ("LOADEDDATA", 2) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_CANPLAY) { ("CANPLAY", 3) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_PLAY) { ("PLAY", 4) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_PLAYING) { ("PLAYING", 5) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_WAITING) { ("WAITING", 6) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_STALLED) { ("STALLED", 7) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_BUFFERINGSTARTED) { ("BUFFERINGSTARTED", 8) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_BUFFERINGENDED) { ("BUFFERINGENDED", 9) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_FORMATCHANGE) { ("FORMATCHANGE", 10) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_AUDIOENDPOINTCHANGE) { ("AUDIOENDPOINTCHANGE", 11) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_PAUSE) { ("PAUSE", 12) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_SEEKING) { ("SEEKING", 13) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_SEEKED) { ("SEEKED", 14) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_ENDED) { ("ENDED", 15) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_SUSPEND) { ("SUSPEND", 16) }
        else if event == e(MF_MEDIA_ENGINE_EVENT_ABORT) { ("ABORT", 17) }
        else { return None };
    Some((name, 1u32 << bit))
}

#[implement(IMFMediaEngineNotify)]
struct Notify { signals: Arc<Signals> }
impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _p1: usize, p2: u32) -> Result<()> {
        let now = crate::bootdiag::ms() as u64;
        // TEMPORARY startup diagnostics: the engine timeline (source open, metadata, first
        // decode). Log each event once from whichever Media Foundation thread delivers it; every
        // arrival is counted, and a repeated stall/buffering event adds a rate-limited line.
        if let Some((name, bit)) = event_label(event) {
            let idx = bit.trailing_zeros() as usize;
            let interesting =
                matches!(idx, EV_WAITING | EV_STALLED | EV_BUFFERING_STARTED | EV_BUFFERING_ENDED);
            if self.signals.seen.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
                self.signals.counts[idx].fetch_add(1, Ordering::Relaxed);
                self.signals.last_ms[idx].store(now, Ordering::Relaxed);
                crate::bootdiag::mark(&format!("video event: {name}"));
            } else if let Some((n, gap)) = self.signals.note(idx, now, interesting) {
                crate::bootdiag::mark(&format!("video event repeat: {name} #{n} after {gap} ms"));
            }
        }
        // The engine sends this once the first frame is actually ready to render. The callback
        // runs on a Media Foundation thread, so the shared fields must be atomic.
        // TEMPORARY startup diagnostics: the timestamp is stored before the flag is published,
        // so a reader that sees the flag also sees the time (Acquire/Release).
        if event == MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0 as u32 {
            if !self.signals.first.load(Ordering::Relaxed) {
                self.signals.ready_ms.store(crate::bootdiag::ms() as u64, Ordering::Relaxed);
                if !self.signals.first.swap(true, Ordering::AcqRel) { crate::bootdiag::mark("video: FIRSTFRAMEREADY"); }
            }
        }
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            // TEMPORARY diagnostics: count errors and timestamp the last one; the existing error
            // line is still written on every ERROR, exactly as before.
            let n = self.signals.counts[EV_ERROR].fetch_add(1, Ordering::Relaxed) + 1;
            self.signals.last_ms[EV_ERROR].store(now, Ordering::Relaxed);
            crate::app::log(&format!("video error hr=0x{p2:08x}"));
            if n > 1 && n <= EVENT_REPEAT_LOGS {
                crate::bootdiag::mark(&format!("video error repeat #{n} hr=0x{p2:08x}"));
            }
        }
        Ok(())
    }
}

/// Ticks in a row the engine may refuse the helper texture before it is given up on (about 3 s at 30 fps).
/// The first few misses are normal: no frame has been decoded yet.
const AUX_MISS_MAX: u32 = 90;

/// A blurred background is the frame drawn this much smaller and scaled back up.
const BLUR_DOWN: i32 = 24;
/// Fade used when the rules silence a playing video (Keep -> Mute, Keep -> Pause).
const FADE_OUT: Duration = Duration::from_millis(250);
/// Fade used when sound comes back (Mute/Pause -> Keep). Slightly longer, so a resume never clicks.
const FADE_IN: Duration = Duration::from_millis(350);

/// Silencing is quicker than restoring.
fn fade_time(from: f32, to: f32) -> Duration { if to < from { FADE_OUT } else { FADE_IN } }

/// The ramp length for (from, to), for the frame loop's single transition line.
pub fn fade_ms(from: f32, to: f32) -> u128 { fade_time(from, to).as_millis() }

/// One ramp sample: the level at `elapsed` and whether it has reached its target.
fn ramp_at(from: f32, to: f32, elapsed: Duration) -> (f32, bool) {
    let total = fade_time(from, to).as_secs_f32();
    let k = (elapsed.as_secs_f32() / total).min(1.0);
    (if k >= 1.0 { to } else { from + (to - from) * k }, k >= 1.0)
}
/// A failed resume is retried at most once per this interval: the frame loop's 4 ms retry must
/// not hammer a decoder/GPU that is still busy.
const RESUME_RETRY: Duration = Duration::from_secs(1);

/// An active hardware player that has no frame yet is polled at this interval.
///
/// `OnVideoStreamTick` returns `S_FALSE` until the engine's next frame is due, and the generic
/// no-frame backoff grows to 33 ms. That is a whole 30 fps frame: a frame that became ready just
/// after a tick would wait for the next coarse poll, so the video would be presented in bursts
/// instead of on its own cadence. The fine poll only runs while the pacing gate is already open
/// (between two frames of a slower source), so it costs a few cheap COM calls, never a re-decode.
const HW_FRAME_POLL: Duration = Duration::from_millis(2);

/// The next instant after a failed `tick`. A live engine is polled at `HW_FRAME_POLL`; a released
/// one only wakes for its bounded resume retry.
fn frame_retry(now: Instant, engine_alive: bool, retry_at: Option<Instant>) -> Option<Instant> {
    if engine_alive { Some(now + HW_FRAME_POLL) } else { retry_at }
}

/// The next retry instant after a resume attempt; `None` once the engine starts.
fn retry_at_after<T, E>(result: &std::result::Result<T, E>, now: Instant) -> Option<Instant> {
    result.is_err().then(|| now + RESUME_RETRY)
}

/// True when a previously failed resume may be attempted again (not on every frame retry).
fn retry_due(retry_at: Option<Instant>, now: Instant) -> bool {
    retry_at.is_some_and(|at| now >= at)
}

/// What one `tick` cost and which frame it pulled. Kept for the bounded pacing aggregate, so the
/// frame loop can separate engine retrieval, transfer/copy and `Present` instead of logging a line
/// per frame. `pts` is the engine's presentation timestamp in 100 ns units (0 when unavailable).
#[derive(Clone, Copy, Default)]
pub struct TickCost {
    pub pts: i64,
    pub retrieval: Duration,
    pub transfer: Duration,
    /// True only for the first successful `OnVideoStreamTick` of this player. The frame loop uses
    /// it to pick the one frame that may be stored as the dedicated first-frame entry; a later
    /// frame is never labelled first.
    pub first: bool,
}

pub struct HwPlayer {
    eng: Option<IMFMediaEngine>, cache: Option<CacheHandle>, mgr: IMFDXGIDeviceManager, path: PathBuf, pos: f64,
    /// True while an ordinary pause has stopped playback but kept the engine and its decoder.
    /// A stop or a failed pause releases the engine (`eng == None`), so resume starts it again.
    paused: bool,
    /// When a failed resume may try `start` again; `None` while there is no pending retry.
    retry_at: Option<Instant>,
    /// Set by MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY; never cleared while this player lives.
    signals: Arc<Signals>,
    /// When this player was created, in startup-diagnostics milliseconds (diagnostics only).
    created_ms: u64,
    /// Current volume, the one it is fading to, and where and when the fade began.
    vol: f32, tgt: f32, from: f32, t0: Instant,
    /// Set when a pause must wait for the fade-out to reach silence; `fade()` then pauses the engine.
    pause_after_fade: bool,
    /// TEMPORARY startup diagnostics: the first successful `OnVideoStreamTick` and the first
    /// successful `TransferVideoFrame`, logged once each to separate decode from presentation.
    first_tick: bool, first_transfer: bool,
    /// Texture + Direct2D helper for Stretch and the blurred background; dropped for good if the GPU refuses it.
    aux: Option<Aux>, aux_failed: bool, aux_miss: u32,
    /// Cost of the last successful tick, for the bounded steady-state pacing aggregate.
    last_cost: TickCost,
}

/// A video frame is available only when OnVideoStreamTick returns exactly S_OK.
/// S_FALSE (no new frame) is still a non-negative HRESULT and must not be treated as success.
fn new_frame(hr: windows::core::HRESULT) -> bool { hr == S_OK }

/// The texture `stretch` copies a frame through: the whole picture scaled uniformly, just enough
/// to cover `dst` and never above its native size, so Direct2D only ever shrinks it. A 4K frame on
/// a 1080p screen therefore needs a 1080p texture instead of a 4K one. An unusable geometry keeps
/// the previous native-sized texture rather than creating an invalid one.
fn stretch_size(native: (u32, u32), dst: (i32, i32)) -> (u32, u32) {
    let (nw, nh) = (native.0 as u128, native.1 as u128);
    if nw == 0 || nh == 0 || dst.0 <= 0 || dst.1 <= 0 { return native; }
    let (dw, dh) = (dst.0 as u128, dst.1 as u128);
    // Upscaling the source on either axis cannot shrink the texture: keep the native size.
    if dw > nw || dh > nh { return native; }
    // k = min(1, max(dw / nw, dh / nh)), with the ratios compared as products to stay exact.
    if dw * nh >= dh * nw {
        // Width limits k, so it is exactly the destination and the height rounds up to at least it.
        (dw as u32, div_round(nh * dw, nw) as u32)
    } else {
        (div_round(nw * dh, nh) as u32, dh as u32)
    }
}

/// `a / b` rounded to the nearest integer (`b > 0`), without floating point.
fn div_round(a: u128, b: u128) -> u128 { (a + b / 2) / b }

/// A Media Engine created but not yet configured. The staged startup keeps it between two
/// message-pump passes instead of holding the UI thread through the whole creation.
pub struct Engine { eng: IMFMediaEngine, signals: Arc<Signals> }

/// The largest edge an H.264 hardware decoder (NVDEC included) accepts. A larger source is decoded
/// in software; this constant only decides which Media Foundation decode mode to ask for.
const HW_EDGE_MAX: u32 = 4096;

/// The source's coded frame size from its container metadata, without decoding a frame. `None`
/// when the probe fails, which keeps the existing low-latency path unchanged.
fn native_frame_size(path: &Path) -> Option<(u32, u32)> {
    unsafe {
        let url = HSTRING::from(path.as_os_str().to_string_lossy().as_ref());
        let reader = MFCreateSourceReaderFromURL(&url, None).ok()?;
        let mt = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0).ok()?;
        let packed = mt.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
        let (w, h) = ((packed >> 32) as u32, packed as u32);
        (w > 0 && h > 0).then_some((w, h))
    }
}

/// The engine-construction half of `start`: attributes, class factory and `CreateInstance`.
/// This is the cold call that loads mfmediaengine.dll. It stays on the UI/MTA thread; nothing
/// created here is handed to another thread.
fn create_engine_with(mgr: &IMFDXGIDeviceManager, signals: &Arc<Signals>) -> Result<IMFMediaEngine> {
    // TEMPORARY startup diagnostics
    let diag_at = std::time::Instant::now();
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 3)?;
        let attrs: IMFAttributes = attrs.unwrap();
        let notify: IMFMediaEngineNotify = Notify { signals: signals.clone() }.into();
        attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, mgr)?;
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        // TEMPORARY startup diagnostics: split the engine-creation span into its two COM calls.
        crate::bootdiag::mark("video engine: CoCreateInstance begin");
        let co_at = std::time::Instant::now();
        let cf: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        crate::bootdiag::mark_span("video engine: CoCreateInstance done", co_at);
        crate::bootdiag::mark("video engine: CreateInstance begin");
        let create_at = std::time::Instant::now();
        let eng = cf.CreateInstance(0, &attrs)?;
        crate::bootdiag::mark_span("video engine: CreateInstance done", create_at);
        // TEMPORARY startup diagnostics
        crate::bootdiag::mark_span("video engine: attributes + instance created", diag_at);
        Ok(eng)
    }
}

/// Create one engine with fresh signals. The caller keeps it until the configuration step.
pub fn create_engine(mgr: &IMFDXGIDeviceManager) -> Result<Engine> {
    let signals = Signals::new();
    let eng = create_engine_with(mgr, &signals)?;
    Ok(Engine { eng, signals })
}

/// The configuration half: volume, loop, byte stream, source and `Play`. Cheap once the engine
/// exists, so it is a separate, short stage.
fn configure(eng: &IMFMediaEngine, path: &Path, pos: f64, vol: f32, reuse: Option<&CacheHandle>) -> Result<CacheHandle> {
    unsafe {
        // TEMPORARY startup diagnostics: each call is measured on its own so the cold-start
        // cost can be attributed to one of them.
        let volume_at = std::time::Instant::now();
        eng.SetVolume(vol as f64)?;
        crate::bootdiag::mark_span("video engine: SetVolume", volume_at);
        let muted_at = std::time::Instant::now();
        eng.SetMuted(vol <= 0.0)?;
        crate::bootdiag::mark_span("video engine: SetMuted", muted_at);
        let loop_at = std::time::Instant::now();
        eng.SetLoop(true)?;
        crate::bootdiag::mark_span("video engine: SetLoop", loop_at);
        // A bounded read cache in front of the file: the engine reads through it, and a resume
        // opens a fresh stream over the same pinned blocks, so the cache survives without making
        // Close a no-op.
        let stream_at = std::time::Instant::now();
        let (stream, cache) = stream_cache::attach(path, reuse)?;
        // TEMPORARY startup diagnostics
        crate::bootdiag::mark_span("video engine: stream open/cache attach", stream_at);
        let ex_at = std::time::Instant::now();
        let ex: IMFMediaEngineEx = eng.cast()?;
        crate::bootdiag::mark_span("video engine: cast to IMFMediaEngineEx", ex_at);
        // Real time mode applies to the next load: it keeps the frame pull near the display rate
        // instead of dropping to the engine's slow fallback, and keeps the decoded-frame queue
        // small. A source above the hardware decoder's limits is decoded in software, where that
        // queue is the only thing that hides the periodic IDR decode cost, so such a source is
        // loaded in the normal buffered mode instead. Everything the hardware can decode keeps
        // the old low-latency path and its small memory footprint.
        let realtime_at = std::time::Instant::now();
        let size = native_frame_size(path);
        if size.is_some_and(|(w, h)| w > HW_EDGE_MAX || h > HW_EDGE_MAX) {
            let (w, h) = size.unwrap();
            crate::app::log(&format!("media: {w}x{h} above the hardware decoder limit, using buffered decode"));
        } else if let Err(e) = ex.SetRealTimeMode(windows::Win32::Foundation::TRUE) {
            crate::app::log(&format!("real time mode unavailable: {e}"));
        }
        crate::bootdiag::mark_span("video engine: SetRealTimeMode", realtime_at);
        let source_at = std::time::Instant::now();
        ex.SetSourceFromByteStream(&stream, &BSTR::from(path.to_string_lossy().as_ref()))?;
        // TEMPORARY startup diagnostics
        crate::bootdiag::mark_span("video engine: SetSourceFromByteStream", source_at);
        crate::bootdiag::mark("MEDIA_SOURCE_SET (source accepted; file reads may now begin)");
        if pos > 0.0 { let _ = eng.SetCurrentTime(pos); }
        let play_at = std::time::Instant::now();
        eng.Play()?;
        // TEMPORARY startup diagnostics
        crate::bootdiag::mark_span("video engine: Play", play_at);
        crate::bootdiag::mark("MEDIA_PLAY_CALLED (Play returned; first frame is not ready yet)");
        Ok(cache)
    }
}

fn start(mgr: &IMFDXGIDeviceManager, path: &Path, pos: f64, vol: f32, signals: &Arc<Signals>, reuse: Option<&CacheHandle>) -> Result<(IMFMediaEngine, CacheHandle)> {
    // TEMPORARY startup diagnostics
    let diag_at = std::time::Instant::now();
    let eng = create_engine_with(mgr, signals)?;
    let cache = configure(&eng, path, pos, vol, reuse)?;
    crate::bootdiag::mark_span("video engine: start() total", diag_at);
    Ok((eng, cache))
}

/// Finish a staged engine into a player: configure it and start playback. The blocking engine
/// construction already happened in `create_engine`, on the same thread.
pub fn finish(engine: Engine, mgr: IMFDXGIDeviceManager, path: &Path, pos: f64, vol: f32, reuse: Option<&CacheHandle>) -> Result<HwPlayer> {
    // TEMPORARY startup diagnostics
    let diag_at = std::time::Instant::now();
    let cache = configure(&engine.eng, path, pos, vol, reuse)?;
    crate::bootdiag::mark_span("video engine: finish() total", diag_at);
    Ok(HwPlayer {
        eng: Some(engine.eng), cache: Some(cache), mgr, path: path.to_path_buf(), pos, paused: false, retry_at: None,
        signals: engine.signals, created_ms: crate::bootdiag::ms() as u64,
        vol, tgt: vol, from: vol, t0: Instant::now(), pause_after_fade: false, aux: None, aux_failed: false, aux_miss: 0,
        first_tick: false, first_transfer: false, last_cost: TickCost::default(),
    })
}

impl HwPlayer {
    /// True once the Media Engine has reported a real first frame (not merely a successful blit).
    pub fn first_frame_ready(&self) -> bool { self.signals.first.load(Ordering::Acquire) }

    /// TEMPORARY startup diagnostics: when FIRSTFRAMEREADY arrived (milliseconds since `bootdiag`
    /// began), or `None` before it did. Used to time init end -> ready and ready -> Present.
    pub fn first_ready_ms(&self) -> Option<u64> {
        match self.signals.ready_ms.load(Ordering::Acquire) {
            u64::MAX => None,
            ms => Some(ms),
        }
    }

    /// TEMPORARY startup diagnostics: when this player was created.
    pub fn created_ms(&self) -> u64 { self.created_ms }

    /// The warmed cache, so a resume opens a fresh stream over the same blocks instead of
    /// reading the file again.
    fn reuse(&self) -> Option<CacheHandle> { self.cache.clone() }

    /// The retry after a failed resume, so the main loop sleeps until then instead of polling.
    /// With a live engine this is the fine no-frame poll: a cancelled frame must not wait out the
    /// generic 33 ms backoff, which is a whole frame period.
    pub fn next_wake(&self) -> Option<Instant> {
        frame_retry(Instant::now(), self.eng.is_some(), self.retry_at)
    }

    /// Cost of the last successful tick; read by the frame loop's pacing aggregate only.
    pub fn last_cost(&self) -> TickCost { self.last_cost }

    /// TEMPORARY diagnostics: the Media Engine event counters, for correlating a frame stall with
    /// the engine's own WAITING/STALLED/BUFFERING view. Read-only and never logged per frame.
    pub fn event_stats(&self) -> EventStats { self.signals.stats() }

    /// The live playback position in seconds, from the engine while it exists. Called once for the
    /// first-frame PTS/position check, never in the steady-state frame loop.
    pub fn position(&self) -> f64 {
        match &self.eng {
            Some(eng) => unsafe { eng.GetCurrentTime() },
            None => self.pos,
        }
    }

    pub fn tick(&mut self, gfx: &Gfx, s: &Surface, o: &FitOpts) -> bool {
        self.fade();
        self.last_cost = TickCost::default();
        if self.eng.is_none() {
            let now = Instant::now();
            if retry_due(self.retry_at, now) {
                let reuse = self.reuse();
                let result = start(&self.mgr, &self.path, self.pos, self.vol, &self.signals, reuse.as_ref());
                self.retry_at = retry_at_after(&result, now);
                match result {
                    Ok((e, c)) => { crate::app::log(&format!("video resumed from {:.1} s at volume {:.2}", self.pos, self.vol)); self.eng = Some(e); self.cache = Some(c) }
                    Err(e) => crate::app::log(&format!("resume video: {e}")),
                }
            }
        }
        let Some(eng) = self.eng.clone() else { return false };
        unsafe {
            // OnVideoStreamTick returns S_FALSE when there is no new frame. windows-rs maps every
            // non-negative HRESULT to Ok, so the generated wrapper cannot distinguish S_FALSE from
            // S_OK. Call the vtable slot directly and accept only exactly S_OK.
            let retrieve_at = Instant::now();
            let mut pts = 0i64;
            let hr = (windows::core::Interface::vtable(&eng).OnVideoStreamTick)(windows::core::Interface::as_raw(&eng), &mut pts);
            if !new_frame(hr) { return false; }
            // The one tick that may be stored as the first-frame entry: captured before the flag
            // is consumed, so every later successful tick is `first == false`.
            let first = !self.first_tick;
            // TEMPORARY startup diagnostics: the first time the engine reports a decoded frame
            // that can be pulled, before any copy to the backbuffer.
            if first {
                self.first_tick = true;
                crate::bootdiag::mark("MEDIA_FIRST_TICK (OnVideoStreamTick returned S_OK)");
            }
            let (mut w, mut h) = (0u32, 0u32);
            if eng.GetNativeVideoSize(Some(&mut w), Some(&mut h)).is_err() || w == 0 { return false; }
            // Engine side of the frame: the tick and the size query. The copy below is measured
            // separately so a slow retrieval is never mistaken for a slow transfer.
            let retrieval = retrieve_at.elapsed();
            let transfer_at = Instant::now();
            let Ok(bb) = s.backbuffer() else { return false };
            let border = MFARGB { rgbBlue: o.bg[2], rgbGreen: o.bg[1], rgbRed: o.bg[0], rgbAlpha: 255 };
            // Stretch: the engine would letterbox, so the frame goes through a texture
            if o.fit == Fit::Stretch && !self.aux_failed {
                match self.stretch(gfx, &eng, &bb, (w, h), s.size, &border) {
                    Ok(true) => {
                        self.aux_miss = 0;
                        self.last_cost = TickCost { pts, retrieval, transfer: transfer_at.elapsed(), first };
                        return true;
                    }
                    Ok(false) => if self.miss("stretch") { return false; },
                    Err(e) => { crate::app::log(&format!("stretch via Direct2D failed, showing Fit: {e}")); self.aux_failed = true; }
                }
            }
            if needs_bg(o) {
                if o.blur && !self.aux_failed {
                    match self.blur_bg(gfx, &eng, &bb, (w, h), s.size, &border) {
                        Ok(true) => self.aux_miss = 0,
                        Ok(false) => if self.miss("blurred background") { return false; } else { let _ = s.clear_rgb(gfx, o.bg); },
                        Err(e) => { crate::app::log(&format!("blurred background failed, using the colour: {e}")); self.aux_failed = true; let _ = s.clear_rgb(gfx, o.bg); }
                    }
                } else { let _ = s.clear_rgb(gfx, o.bg); }
            }
            // 0xC00D4E26 before the first sample is queued: just no frame yet.
            let mut any = false;
            for p in layout((w, h), s.size, o) {
                let src = MFVideoNormalizedRect { left: p.src[0], top: p.src[1], right: p.src[2], bottom: p.src[3] };
                let copied = eng.TransferVideoFrame(&bb, Some(&src), &p.dst, Some(&border)).is_ok();
                if copied { self.note_transfer(); }
                any |= copied;
            }
            self.last_cost = TickCost { pts, retrieval, transfer: transfer_at.elapsed(), first };
            any
        }
    }

    /// The engine refused the helper texture this tick. True = keep waiting for a frame; false = gave up (logged, plain path from now on).
    fn miss(&mut self, what: &str) -> bool {
        self.aux_miss += 1;
        if self.aux_miss <= AUX_MISS_MAX { return true; }
        crate::app::log(&format!("{what}: the Media Engine never filled the helper texture, using the plain path"));
        self.aux_failed = true;
        false
    }

    /// TEMPORARY startup diagnostics: the first frame actually copied into the backbuffer/helper
    /// texture. Logged once; later frames are normal playback.
    fn note_transfer(&mut self) {
        if !self.first_transfer {
            self.first_transfer = true;
            crate::bootdiag::mark("MEDIA_FIRST_TRANSFER (frame copied to a render target)");
        }
    }

    fn aux(&mut self, gfx: &Gfx) -> Result<&mut Aux> {
        if self.aux.is_none() { self.aux = Some(Aux::new(gfx)?); }
        Ok(self.aux.as_mut().unwrap())
    }

    /// Ok(false) = the engine has no frame yet; Err = the GPU path itself failed.
    unsafe fn stretch(&mut self, gfx: &Gfx, eng: &IMFMediaEngine, bb: &ID3D11Texture2D, native: (u32, u32), dst: (i32, i32), border: &MFARGB) -> Result<bool> {
        let size = stretch_size(native, dst);
        let tex = self.aux(gfx)?.texture(gfx, size)?;
        let whole = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
        if eng.TransferVideoFrame(&tex, None, &whole, Some(border)).is_err() { return Ok(false); }
        self.note_transfer();
        self.aux(gfx)?.draw(&tex, bb, RECT { left: 0, top: 0, right: dst.0, bottom: dst.1 })?;
        Ok(true)
    }

    /// Paint the whole buffer with a blurred copy of the frame: the frame covering the buffer is copied small, then drawn large.
    unsafe fn blur_bg(&mut self, gfx: &Gfx, eng: &IMFMediaEngine, bb: &ID3D11Texture2D, native: (u32, u32), dst: (i32, i32), border: &MFARGB) -> Result<bool> {
        let Some(c) = clip(cover_rect(native, dst), dst) else { return Ok(true) };
        let small = ((dst.0 / BLUR_DOWN).max(2) as u32, (dst.1 / BLUR_DOWN).max(2) as u32);
        let tex = self.aux(gfx)?.texture(gfx, small)?;
        let src = MFVideoNormalizedRect { left: c.src[0], top: c.src[1], right: c.src[2], bottom: c.src[3] };
        let whole = RECT { left: 0, top: 0, right: small.0 as i32, bottom: small.1 as i32 };
        if eng.TransferVideoFrame(&tex, Some(&src), &whole, Some(border)).is_err() { return Ok(false); }
        self.note_transfer();
        self.aux(gfx)?.draw(&tex, bb, RECT { left: 0, top: 0, right: dst.0, bottom: dst.1 })?;
        Ok(true)
    }

    /// Fade to `v` (0..1): 250 ms when silencing, 350 ms when restoring. A change made while a
    /// ramp is running starts a new one from the level reached so far, so a reversal never jumps.
    /// A released (paused, stopped) video applies `v` at once; a kept-but-paused engine fades as
    /// soon as playback resumes.
    pub fn set_volume(&mut self, v: f32) {
        let v = v.clamp(0.0, 1.0);
        if v == self.tgt { return; }
        let old = self.tgt;
        let was = self.vol;
        let interrupted = (self.vol - self.tgt).abs() > 0.001;
        (self.from, self.tgt, self.t0) = (was, v, Instant::now());
        if self.eng.is_none() { self.vol = v; }
        if interrupted {
            crate::app::log(&format!(
                "audio ramp replaced at {was:.2}: {old:.2} -> {v:.2} over {} ms",
                fade_time(was, v).as_millis()
            ));
        }
    }

    /// (current, target) levels, for the frame loop's single transition line.
    pub fn volume(&self) -> (f32, f32) { (self.vol, self.tgt) }

    /// True once the engine has actually been paused (immediately, or after a fade-out).
    pub fn is_paused(&self) -> bool { self.paused }

    /// Called every frame while the video plays, so the fade needs no timer of its own. A pause
    /// requested by the rules is applied here, once the level reaches zero.
    fn fade(&mut self) {
        if self.vol != self.tgt {
            let (v, done) = ramp_at(self.from, self.tgt, self.t0.elapsed());
            self.vol = v;
            if let Some(e) = &self.eng { unsafe { let _ = e.SetVolume(v as f64); let _ = e.SetMuted(v <= 0.0); } }
            if !done { return; }
        }
        if self.pause_after_fade { self.pause_after_ramp(); }
    }

    /// Finish a deferred pause at silence. The engine and its decoder stay alive, exactly like a
    /// direct `Pause`, so a resume is a `Play()` with no source reopen or re-decode.
    fn pause_after_ramp(&mut self) {
        self.pause_after_fade = false;
        let Some(eng) = self.eng.clone() else { self.paused = true; return };
        unsafe {
            self.pos = eng.GetCurrentTime();
            if eng.Pause().is_ok() {
                self.paused = true;
                self.retry_at = None;
                self.aux = None;
                self.aux_miss = 0;
                crate::app::log(&format!(
                    "video paused at {:.1} s (engine kept, after {} ms fade-out)",
                    self.pos,
                    FADE_OUT.as_millis()
                ));
            } else {
                // The engine refused to pause: fall back to releasing it.
                let _ = eng.Shutdown();
                self.eng = None;
                self.vol = self.tgt;
                self.paused = true;
                self.retry_at = None;
                self.aux = None;
                self.aux_miss = 0;
                crate::app::log(&format!(
                    "video paused at {:.1} s (engine released after Pause failed)",
                    self.pos
                ));
            }
        }
    }

    /// `stop` (only meaningful with `paused`): the next resume starts from the beginning.
    ///
    /// An ordinary pause first fades the sound out and only then pauses the engine: a direct
    /// `Pause()` would cut the last samples off at full level. The pause itself is applied by
    /// `fade()` from the frame loop, so the UI thread never sleeps. The engine, its decoder and
    /// its decoded position stay alive, so a resume is a `Play()` instead of a fresh source open
    /// + seek + decode. A Stop, a stream that is already silent, or a pause the engine cannot
    /// honour keeps the old release path (`Shutdown`, `eng = None`); resuming such a player starts
    /// the engine again from the saved position.
    pub fn set_paused(&mut self, paused: bool, stop: bool) {
        if paused {
            if self.paused { return; }
            if !stop && self.eng.is_some() && self.vol > 0.0005 {
                self.pause_after_fade = true;
                if self.tgt != 0.0 {
                    let was = self.vol;
                    (self.from, self.tgt, self.t0) = (was, 0.0, Instant::now());
                    crate::app::log(&format!(
                        "audio fade: {was:.2} -> 0.00 over {} ms (pause after fade)",
                        FADE_OUT.as_millis()
                    ));
                }
                return;
            }
            self.pause_after_fade = false;
            match (self.eng.clone(), stop) {
                (Some(eng), false) => unsafe {
                    self.pos = eng.GetCurrentTime();
                    if eng.Pause().is_ok() {
                        self.paused = true;
                        crate::app::log(&format!("video paused at {:.1} s (engine kept)", self.pos));
                    } else {
                        // The engine refused to pause: fall back to releasing it.
                        let _ = eng.Shutdown();
                        self.eng = None;
                        self.vol = self.tgt;
                        self.paused = true;
                        crate::app::log(&format!(
                            "video paused at {:.1} s (engine released after Pause failed)",
                            self.pos
                        ));
                    }
                },
                (Some(eng), true) => unsafe {
                    let at = eng.GetCurrentTime();
                    self.pos = 0.0;
                    let _ = eng.Shutdown();
                    self.eng = None;
                    // The stream and its warmed cache stay: the next resume reuses them.
                    self.vol = self.tgt;
                    self.paused = true;
                    crate::app::log(&format!("video stopped at {at:.1} s (engine released)"));
                },
                (None, true) => { self.pos = 0.0; self.paused = true; }
                (None, false) => self.paused = true,
            }
            // A pause/stop cancels a pending resume: nothing may restart the engine behind it.
            self.retry_at = None;
            // The helper texture is only needed while a frame is being drawn. The swapchain keeps
            // the last frame; drop the extra D2D/VRAM resources and recreate them lazily on resume.
            self.aux = None;
            self.aux_miss = 0;
            return;
        }

        // Resume. A kept engine continues from the paused position without reopening the source;
        // only a released engine (Stop, failed Pause, device recovery) starts from `self.pos`.
        self.pause_after_fade = false;
        if let Some(eng) = self.eng.clone() {
            if !self.paused {
                return; // already playing (for example, only the volume action changed)
            }
            unsafe {
                if eng.Play().is_ok() {
                    self.paused = false;
                    // The fade-in starts now, from the level the engine actually has.
                    (self.from, self.t0) = (self.vol, Instant::now());
                    crate::app::log(&format!(
                        "video resumed at {:.1} s (engine kept, {} ms fade-in)",
                        self.pos,
                        FADE_IN.as_millis()
                    ));
                    return;
                }
                let _ = eng.Shutdown();
            }
            self.eng = None;
            self.vol = self.tgt;
            crate::app::log("video resume: Play failed, restarting the engine");
        }
        self.paused = false;
        (self.from, self.t0) = (self.vol, Instant::now());
        let now = Instant::now();
        let reuse = self.reuse();
        let result = start(&self.mgr, &self.path, self.pos, self.vol, &self.signals, reuse.as_ref());
        self.retry_at = retry_at_after(&result, now);
        match result {
            Ok((e, c)) => { crate::app::log(&format!("video resumed from {:.1} s at volume {:.2}", self.pos, self.vol)); self.eng = Some(e); self.cache = Some(c) }
            Err(e) => crate::app::log(&format!("resume video: {e}")),
        }
    }
}

impl Drop for HwPlayer {
    fn drop(&mut self) {
        if let Some(e) = &self.eng { unsafe { let _ = e.Shutdown(); } }
        self.eng = None;
        self.cache = None;
        // TEMPORARY diagnostics: one line per player teardown, paired with `finish()`/resume lines.
        // This makes an overlapping old/new pipeline visible without logging every tick.
        let now = crate::bootdiag::ms() as u64;
        crate::bootdiag::mark(&format!(
            "video player drop: created at +{} ms, lifetime {} ms",
            self.created_ms,
            now.saturating_sub(self.created_ms),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{S_FALSE, S_OK};

    #[test]
    fn fades_are_shorter_when_silencing_than_when_restoring() {
        assert_eq!(fade_time(0.8, 0.0), FADE_OUT);
        assert_eq!(fade_time(1.0, 0.0), FADE_OUT);
        assert_eq!(fade_time(0.0, 0.8), FADE_IN);
        assert_eq!(fade_time(0.2, 1.0), FADE_IN);
    }

    #[test]
    fn a_fade_reaches_zero_and_returns_the_user_level_exactly() {
        let (v, done) = ramp_at(0.8, 0.0, Duration::from_millis(125));
        assert!((v - 0.4).abs() < 0.01 && !done, "halfway: {v}");
        assert_eq!(ramp_at(0.8, 0.0, FADE_OUT), (0.0, true));
        let (v, done) = ramp_at(0.0, 0.8, Duration::from_millis(175));
        assert!((v - 0.4).abs() < 0.01 && !done, "halfway in: {v}");
        assert_eq!(ramp_at(0.0, 0.8, FADE_IN), (0.8, true), "a lower user level is restored exactly");
        assert_eq!(ramp_at(0.0, 0.8, FADE_IN * 2), (0.8, true), "never overshoots");
    }

    #[test]
    fn reversing_mid_fade_starts_from_the_level_reached_so_far() {
        let (mid, done) = ramp_at(1.0, 0.0, Duration::from_millis(125));
        assert!(!done);
        assert!((mid - 0.5).abs() < 0.01);
        // A new ramp from the current level must not jump: 175 ms of the 350 ms fade-in.
        let (back, done) = ramp_at(mid, 1.0, Duration::from_millis(175));
        assert!(!done);
        assert!((back - 0.75).abs() < 0.02, "got {back}");
    }

    #[test]
    fn only_s_ok_confirms_a_new_frame() {
        assert!(new_frame(S_OK));
        assert!(!new_frame(S_FALSE), "S_FALSE means no new frame");
    }

    #[test]
    fn an_active_engine_polls_finer_than_a_frame_period() {
        let t = Instant::now();
        // A live engine with no frame yet must not wait for the generic 33 ms backoff.
        assert_eq!(frame_retry(t, true, None), Some(t + HW_FRAME_POLL));
        assert!(HW_FRAME_POLL <= Duration::from_millis(4), "a 33 ms poll is a whole 30 fps frame");
        // A released engine keeps the bounded resume retry and never polls at frame rate.
        assert_eq!(frame_retry(t, false, Some(t + RESUME_RETRY)), Some(t + RESUME_RETRY));
        assert_eq!(frame_retry(t, false, None), None);
    }

    #[test]
    fn a_failed_resume_is_retried_only_after_the_delay_and_a_success_clears_it() {
        let t = Instant::now();
        // No failure yet: the frame loop must not start an engine on its own.
        assert!(!retry_due(None, t));
        // The initial resume failed and armed the retry; the 4 ms frame wake must not retry it.
        let retry_at = retry_at_after(&Err::<(), &str>("busy"), t);
        assert_eq!(retry_at, Some(t + RESUME_RETRY));
        assert!(!retry_due(retry_at, t + Duration::from_millis(4)), "the frame retry must not restart the engine");
        assert!(!retry_due(retry_at, t + RESUME_RETRY - Duration::from_millis(1)));
        // The next opportunity retries; another failure moves the deadline by the same interval.
        assert!(retry_due(retry_at, t + RESUME_RETRY));
        let again = retry_at_after(&Err::<(), &str>("busy"), t + RESUME_RETRY);
        assert_eq!(again, Some(t + RESUME_RETRY + RESUME_RETRY));
        // A successful retry stops the retries.
        assert_eq!(retry_at_after(&Ok::<(), &str>(()), t + RESUME_RETRY), None);
        assert!(!retry_due(None, t + Duration::from_secs(10)));
    }

    #[test]
    fn stretch_texture_is_the_smallest_cover_size_and_never_enlarges() {
        // 4K on a 1080p and a 720p screen: the intermediate is exactly the destination.
        assert_eq!(stretch_size((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(stretch_size((3840, 2160), (1280, 720)), (1280, 720));
        // Upscaling keeps the native size: Direct2D must enlarge, not the texture.
        assert_eq!(stretch_size((1920, 1080), (3840, 2160)), (1920, 1080));
        assert_eq!(stretch_size((1920, 1080), (2560, 1080)), (1920, 1080));
        // Equal sizes are left alone.
        assert_eq!(stretch_size((1920, 1080), (1920, 1080)), (1920, 1080));
    }

    #[test]
    fn stretch_texture_keeps_the_aspect_and_covers_a_portrait_destination() {
        // A portrait 9:16 target from a 16:9 source: the height limits, the width follows.
        let (w, h) = stretch_size((3840, 2160), (1080, 1920));
        assert_eq!(h, 1920, "the limiting axis is exactly the destination");
        assert_eq!(w, 3413, "3840 * 1920 / 2160 rounds to 3413");
        assert!(w >= 1080, "the other axis must not be smaller than the destination");
    }

    #[test]
    fn stretch_texture_rounds_to_nearest_and_handles_odd_sizes() {
        // 1920x1080 into 1000x700: the height limits, the width is 1920 * 700 / 1080 = 1244.44 -> 1244.
        assert_eq!(stretch_size((1920, 1080), (1000, 700)), (1244, 700));
        // Whatever the sizes, a downscale never falls below the destination on either axis and
        // never grows past the source; an upscale keeps the source untouched.
        for (nw, nh) in [(3840, 2160), (1919, 1080), (4096, 2160), (853, 480)] {
            for (dw, dh) in [(1920, 1080), (1366, 768), (1000, 700), (1080, 1920), (640, 360)] {
                let (w, h) = stretch_size((nw, nh), (dw, dh));
                if dw <= nw as i32 && dh <= nh as i32 {
                    assert!(w >= dw as u32 && h >= dh as u32, "{nw}x{nh} -> {dw}x{dh} gave {w}x{h}");
                    assert!(w <= nw && h <= nh, "{nw}x{nh} -> {dw}x{dh} grew to {w}x{h}");
                } else {
                    assert_eq!((w, h), (nw, nh), "an upscale keeps the native texture");
                }
            }
        }
    }

    #[test]
    fn stretch_texture_keeps_the_native_size_for_an_impossible_geometry() {
        // Zero or negative destination and a zero native axis: the previous size, never a 0x0 one.
        assert_eq!(stretch_size((3840, 2160), (0, 1080)), (3840, 2160));
        assert_eq!(stretch_size((3840, 2160), (1920, 0)), (3840, 2160));
        assert_eq!(stretch_size((3840, 2160), (-1920, 1080)), (3840, 2160));
        assert_eq!(stretch_size((0, 2160), (1920, 1080)), (0, 2160));
        assert_eq!(stretch_size((3840, 0), (1920, 1080)), (3840, 0));
    }

    #[test]
    fn repeated_stall_events_are_counted_and_rate_limited() {
        let s = Signals::new();
        // The first arrival is counted by `EventNotify`; seed it here.
        s.counts[EV_WAITING].fetch_add(1, Ordering::Relaxed);
        s.last_ms[EV_WAITING].store(100, Ordering::Relaxed);
        // A spaced repeat is logged and reports the gap.
        assert_eq!(s.note(EV_WAITING, 400, true), Some((2, 300)));
        // An immediate repeat is counted but not logged.
        assert_eq!(s.note(EV_WAITING, 410, true), None);
        assert_eq!(s.counts[EV_WAITING].load(Ordering::Relaxed), 3, "every arrival is counted");
        // A non-stall event is counted but never logged as a repeat.
        assert_eq!(s.note(0, 500, false), None);
        assert_eq!(s.counts[0].load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_event_summary_reports_counts_without_a_path() {
        let s = Signals::new();
        s.counts[EV_WAITING].store(3, Ordering::Relaxed);
        s.counts[EV_STALLED].store(1, Ordering::Relaxed);
        s.last_ms[EV_WAITING].store(1234, Ordering::Relaxed);
        let stats = s.stats();
        let line = stats.summary();
        assert!(line.contains("wait=3"), "{line}");
        assert!(line.contains("stalled=1"), "{line}");
        assert!(line.contains("last_wait=1234 ms"), "{line}");
        assert!(!line.contains(":\\"), "the summary must not contain a path: {line}");
    }
}
