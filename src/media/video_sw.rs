//! No-GPU fallback: Source Reader decodes on the CPU to RGB32; frames are scaled (nearest) into the buffer.
//! Presentation is paced by the Source Reader's 100-ns timestamps, with one look-ahead sample.
//! Catch-up after a stall is bounded: a tick reads only a few samples; a longer stall shows the
//! pending sample and rebases the clock instead of decoding the rest of the file in one call.
use super::fit::{layout, needs_bg, FitOpts};
use crate::gfx::Gfx;
use crate::surface::Surface;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::RECT;
use windows::Win32::Media::MediaFoundation::*;

struct PendingFrame { sample: IMFSample, pts: i64, pts_ok: bool }

pub struct SwPlayer {
    reader: IMFSourceReader,
    size: (u32, u32),
    buf: Vec<u8>,
    pending: Option<PendingFrame>,
    timing: Timing,
}

const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// The most `ReadSample` calls one `tick` may make. Normal playback needs one look-ahead read;
/// the second absorbs a short stall. A longer stall is caught up by showing the sample already
/// decoded and rebasing the clock, never by decoding the rest of the file in one call.
const MAX_READS_PER_TICK: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatchUpStep { Read, Skip, Present, ForcePresent, Wait }

/// One decision of the tick loop. `reads` counts the `ReadSample` calls already made in this
/// tick; the budget only limits *reads*, so a buffered frame that is not late is still shown.
fn catch_up_step(pending: bool, reads: u32, too_late: bool, before_due: bool, max_reads: u32) -> CatchUpStep {
    if !pending {
        return if reads < max_reads { CatchUpStep::Read } else { CatchUpStep::Wait };
    }
    if too_late {
        return if reads < max_reads { CatchUpStep::Skip } else { CatchUpStep::ForcePresent };
    }
    if before_due { CatchUpStep::Wait } else { CatchUpStep::Present }
}

fn hns_duration(hns: i64) -> Duration {
    let ns = (hns.max(0) as u128).saturating_mul(100).min(u64::MAX as u128) as u64;
    Duration::from_nanos(ns)
}

/// The PTS clock shared by the player and its tests. `anchor` maps the first shown PTS to the
/// monotonic instant at which it was shown; later frames keep their source spacing from it.
#[derive(Default)]
struct Timing {
    anchor: Option<(i64, Instant)>,
    last_pts: Option<i64>,
    /// Last positive PTS difference, in 100-ns units. Used only to decide whether a frame is
    /// late by more than one source-frame duration.
    frame_hns: Option<i64>,
    paused: bool,
    paused_at: Option<Instant>,
}

impl Timing {
    fn reset(&mut self) {
        self.anchor = None;
        self.last_pts = None;
        self.frame_hns = None;
    }

    fn note_pts(&mut self, pts: Option<i64>) {
        match pts {
            Some(pts) => {
                if let Some(prev) = self.last_pts {
                    let delta = pts.saturating_sub(prev);
                    if delta > 0 { self.frame_hns = Some(delta); }
                }
                self.last_pts = Some(pts);
            }
            None => self.last_pts = None,
        }
    }

    fn due(&self, pts: i64, pts_ok: bool, now: Instant) -> Instant {
        if !pts_ok { return now; }
        let Some((base_pts, base_at)) = self.anchor else { return now };
        if pts <= base_pts { return now; }
        base_at.checked_add(hns_duration(pts - base_pts)).unwrap_or(now)
    }

    fn too_late(&self, late: Duration) -> bool {
        self.frame_hns.is_some_and(|hns| late > hns_duration(hns))
    }

    fn presented(&mut self, pts: i64, pts_ok: bool, now: Instant) {
        if !pts_ok { self.anchor = None; return; }
        match self.anchor {
            Some((base, _)) if pts > base => {}
            _ => self.anchor = Some((pts, now)),
        }
    }

    /// A forced present after the catch-up budget is exhausted. Unlike `presented`, this always
    /// restarts the clock at the shown frame, so the next frame is planned from now instead of
    /// from the stale anchor and cannot immediately count as late again.
    fn rebased(&mut self, pts: i64, pts_ok: bool, now: Instant) {
        if pts_ok { self.anchor = Some((pts, now)); } else { self.anchor = None; }
    }

    fn set_paused(&mut self, paused: bool, now: Instant) {
        if paused {
            if !self.paused {
                self.paused = true;
                self.paused_at = Some(now);
            }
        } else if self.paused {
            let elapsed = self.paused_at.take().map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
            if let Some((_, at)) = self.anchor.as_mut() {
                if let Some(shifted) = at.checked_add(elapsed) { *at = shifted; }
            }
            self.paused = false;
        }
    }
}

impl SwPlayer {
    pub fn new(path: &Path) -> Result<SwPlayer> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs: IMFAttributes = attrs.unwrap();
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)?;
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(VIDEO_STREAM, None, &mt)?;
            let cur = reader.GetCurrentMediaType(VIDEO_STREAM)?;
            let packed = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
            Ok(SwPlayer {
                reader,
                size: ((packed >> 32) as u32, packed as u32),
                buf: Vec::new(),
                pending: None,
                timing: Timing::default(),
            })
        }
    }

    /// Paused screens are skipped by the app; this only freezes the PTS clock for resume.
    pub fn set_paused(&mut self, paused: bool, _stop: bool) {
        self.timing.set_paused(paused, Instant::now());
    }

    /// The software player applies a pause immediately: it has no sound to fade.
    pub fn is_paused(&self) -> bool { self.timing.paused }

    /// The next pending frame's deadline, only when it is still in the future.
    pub fn next_wake(&self) -> Option<Instant> {
        if self.timing.paused { return None; }
        let p = self.pending.as_ref()?;
        let now = Instant::now();
        let due = self.timing.due(p.pts, p.pts_ok, now);
        (due > now).then_some(due)
    }

    unsafe fn read_one(&mut self) -> bool {
        let (mut flags, mut sample, mut pts) = (0u32, None, 0i64);
        if self.reader.ReadSample(VIDEO_STREAM, 0, None, Some(&mut flags), Some(&mut pts), Some(&mut sample)).is_err() { return false; }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            let zero = PROPVARIANT::from(0i64);
            let _ = self.reader.SetCurrentPosition(&GUID::zeroed(), &zero);
            self.pending = None;
            self.timing.reset();
            return false;
        }
        let Some(sample) = sample else { return false };
        let pts_ok = pts >= 0;
        self.timing.note_pts(pts_ok.then_some(pts));
        self.pending = Some(PendingFrame { sample, pts, pts_ok });
        true
    }

    unsafe fn draw(&mut self, sample: &IMFSample, gfx: &Gfx, s: &Surface, o: &FitOpts) -> bool {
        let Ok(mb) = sample.ConvertToContiguousBuffer() else { return false };
        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
        if mb.Lock(&mut p, None, Some(&mut len)).is_err() { return false; }
        let src = std::slice::from_raw_parts(p, len as usize);
        compose(src, self.size, s.size, o, &mut self.buf);
        let _ = mb.Unlock();
        s.blit(gfx, RECT { left: 0, top: 0, right: s.size.0, bottom: s.size.1 }, &self.buf, (s.size.0 * 4) as u32).is_ok()
    }

    // shortcut: no blur here (no GPU, no shader): a letterbox gets the chosen colour; upgrade with a box blur if the fallback matters.
    pub fn tick(&mut self, gfx: &Gfx, s: &Surface, o: &FitOpts) -> bool {
        unsafe {
            if self.timing.paused { return false; }
            let mut reads = 0u32;
            loop {
                if self.pending.is_none() {
                    match catch_up_step(false, reads, false, false, MAX_READS_PER_TICK) {
                        CatchUpStep::Read => {
                            if !self.read_one() { return false; }
                            reads += 1;
                            continue;
                        }
                        _ => return false,
                    }
                }
                let now = Instant::now();
                let Some((pts, pts_ok)) = self.pending.as_ref().map(|p| (p.pts, p.pts_ok)) else { return false; };
                let due = self.timing.due(pts, pts_ok, now);
                let late = now.saturating_duration_since(due);
                let too_late = pts_ok && self.timing.too_late(late);
                let step = catch_up_step(true, reads, too_late, now < due, MAX_READS_PER_TICK);
                match step {
                    // Drop a stale frame and fetch the next one while the tick has budget.
                    CatchUpStep::Skip => { self.pending = None; continue; }
                    CatchUpStep::Present | CatchUpStep::ForcePresent => {
                        let PendingFrame { sample, pts, pts_ok } = self.pending.take().unwrap();
                        if !self.draw(&sample, gfx, s, o) { return false; }
                        let shown_at = Instant::now();
                        if step == CatchUpStep::ForcePresent {
                            // Show the sample we already have and restart the clock from it. The
                            // next tick then plans from this instant, not from the stale anchor.
                            self.timing.rebased(pts, pts_ok, shown_at);
                        } else {
                            self.timing.presented(pts, pts_ok, shown_at);
                        }
                        return true;
                    }
                    // Keep the buffered frame for the next tick; no read happens now.
                    CatchUpStep::Wait => return false,
                    CatchUpStep::Read => return false,
                }
            }
        }
    }
}

/// A buffer-sized BGRA image of one RGB32 frame: the background colour, then every placement (nearest sampling).
pub fn compose(frame: &[u8], size: (u32, u32), dst: (i32, i32), o: &FitOpts, out: &mut Vec<u8>) {
    let (bw, bh) = (dst.0.max(1) as usize, dst.1.max(1) as usize);
    out.resize(bw * bh * 4, 0);
    let (sw, sh) = (size.0 as usize, size.1 as usize);
    let places = layout(size, dst, o);
    // Fit/Center leave parts uncovered and need the colour. A covering mode (Fill, Stretch,
    // Tile, Span) overwrites every pixel, so the full-buffer background fill is wasted there.
    // Keep the fill as a fallback for a torn sample or a degenerate layout.
    let fill = needs_bg(o) || places.is_empty() || frame.len() < sw * sh * 4;
    if fill {
        for px in out.chunks_exact_mut(4) { px.copy_from_slice(&[o.bg[2], o.bg[1], o.bg[0], 255]); }
    }
    if places.is_empty() || frame.len() < sw * sh * 4 { return; }
    for p in places {
        let (fw, fh) = ((p.full.right - p.full.left) as usize, (p.full.bottom - p.full.top) as usize);
        for y in p.dst.top..p.dst.bottom {
            let sy = (((y - p.full.top) as usize) * sh / fh).min(sh - 1);
            for x in p.dst.left..p.dst.right {
                let sx = (((x - p.full.left) as usize) * sw / fw).min(sw - 1);
                let (si, di) = ((sy * sw + sx) * 4, (y as usize * bw + x as usize) * 4);
                out[di..di + 3].copy_from_slice(&frame[si..si + 3]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Anchor, Fit};

    /// 4 x 2 frame in RGB32 byte order (B, G, R, x): left half red, right half blue.
    fn frame() -> Vec<u8> { (0..8).flat_map(|i| if i % 4 < 2 { [0, 0, 255, 0] } else { [255, 0, 0, 0] }).collect() }
    fn px(b: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] { let i = (y * w + x) * 4; [b[i + 2], b[i + 1], b[i]] }

    #[test]
    fn one_tick_reads_at_most_the_budget() {
        let max = MAX_READS_PER_TICK;
        let mut reads = 0;
        while catch_up_step(false, reads, false, false, max) == CatchUpStep::Read {
            reads += 1;
            assert!(reads <= max, "the read budget was exceeded");
        }
        assert_eq!(reads, max);
        assert_eq!(catch_up_step(false, reads, false, false, max), CatchUpStep::Wait);
    }

    #[test]
    fn a_stale_frame_is_skipped_only_until_the_budget_is_exhausted() {
        let max = MAX_READS_PER_TICK;
        let mut reads = 0;
        loop {
            match catch_up_step(true, reads, true, false, max) {
                CatchUpStep::Skip => {
                    reads += 1;
                    assert!(reads <= max, "the skip/read budget was exceeded");
                }
                CatchUpStep::ForcePresent => break,
                other => panic!("unexpected step {other:?}"),
            }
        }
        assert_eq!(reads, max);
    }

    #[test]
    fn an_exhausted_budget_shows_the_pending_frame_instead_of_skipping() {
        let max = MAX_READS_PER_TICK;
        assert_eq!(catch_up_step(true, max - 1, true, false, max), CatchUpStep::Skip);
        assert_eq!(catch_up_step(true, max, true, false, max), CatchUpStep::ForcePresent);
        // A frame that is not late is still shown normally; the budget only stops catch-up reads.
        assert_eq!(catch_up_step(true, max, false, false, max), CatchUpStep::Present);
        // A pending frame that is not due yet is kept, never dropped.
        assert_eq!(catch_up_step(true, max, false, true, max), CatchUpStep::Wait);
    }

    #[test]
    fn a_forced_present_rebases_the_anchor() {
        let t0 = Instant::now();
        let mut timing = Timing::default();
        timing.note_pts(Some(0));
        timing.note_pts(Some(330_000));
        timing.presented(0, true, t0);
        let stalled = t0 + Duration::from_secs(1);
        timing.rebased(330_000, true, stalled);
        assert_eq!(timing.anchor, Some((330_000, stalled)));
        assert_eq!(timing.due(660_000, true, stalled), stalled + Duration::from_millis(33));
        assert_eq!(timing.due(990_000, true, stalled), stalled + Duration::from_millis(66));
    }

    #[test]
    fn a_forced_frame_does_not_trigger_another_catch_up() {
        let t0 = Instant::now();
        let mut timing = Timing::default();
        timing.note_pts(Some(0));
        timing.note_pts(Some(330_000));
        timing.presented(0, true, t0);
        let stalled = t0 + Duration::from_secs(1);
        timing.rebased(330_000, true, stalled);
        let due = timing.due(660_000, true, stalled);
        assert!(due > stalled, "the next frame must be planned after the forced present");
        assert!(!timing.too_late(stalled.saturating_duration_since(due)));
        assert!(!timing.too_late((stalled + Duration::from_millis(10)).saturating_duration_since(due)));
    }

    #[test]
    fn pts_deltas_become_deadlines_without_changing_speed() {
        let t0 = Instant::now();
        let mut timing = Timing::default();
        timing.presented(0, true, t0);
        assert_eq!(timing.due(0, true, t0 + Duration::from_secs(1)), t0 + Duration::from_secs(1));
        assert_eq!(timing.due(1_000_000, true, t0), t0 + Duration::from_millis(100));
        assert_eq!(timing.due(330_000, true, t0), t0 + Duration::from_millis(33));
        assert_eq!(timing.due(2_000_000, true, t0), t0 + Duration::from_millis(200));
    }

    #[test]
    fn pausing_shifts_the_remaining_pts_deadline() {
        let t0 = Instant::now();
        let mut timing = Timing::default();
        timing.presented(0, true, t0);
        timing.set_paused(true, t0 + Duration::from_millis(10));
        assert!(timing.paused);
        assert_eq!(timing.due(1_000_000, true, t0 + Duration::from_secs(1)), t0 + Duration::from_millis(100));
        timing.set_paused(false, t0 + Duration::from_millis(110));
        assert!(!timing.paused);
        assert_eq!(timing.due(1_000_000, true, t0 + Duration::from_millis(110)), t0 + Duration::from_millis(200));
    }

    #[test]
    fn nonmonotonic_pts_present_now_and_rebase() {
        let t0 = Instant::now();
        let now = t0 + Duration::from_millis(500);
        let mut timing = Timing::default();
        timing.presented(1_000_000, true, t0);
        assert_eq!(timing.due(1_000_000, true, now), now, "a repeated PTS is also non-advancing");
        assert_eq!(timing.due(500_000, true, now), now);
        timing.presented(500_000, true, now);
        assert_eq!(timing.due(1_000_000, true, now), now + Duration::from_millis(50));
    }

    #[test]
    fn only_a_full_source_frame_of_lateness_skips() {
        let mut timing = Timing::default();
        timing.note_pts(Some(0));
        timing.note_pts(Some(330_000));
        assert!(!timing.too_late(Duration::from_millis(33)));
        assert!(timing.too_late(Duration::from_millis(33) + Duration::from_nanos(1)));
        timing.note_pts(Some(330_000));
        timing.note_pts(Some(100_000));
        assert_eq!(timing.frame_hns, Some(330_000), "only positive differences count");
    }

    #[test]
    fn invalid_pts_disable_pacing_until_a_valid_frame() {
        let t0 = Instant::now();
        let now = t0 + Duration::from_millis(500);
        let mut timing = Timing::default();
        timing.presented(100, true, t0);
        timing.presented(200, false, now);
        assert!(timing.anchor.is_none());
        assert_eq!(timing.due(300, true, now), now);
    }

    #[test]
    fn every_mode_lands_where_the_layout_says() {
        let mut b = Vec::new();
        compose(&frame(), (4, 2), (8, 8), &FitOpts { bg: [0, 200, 0], ..FitOpts::plain(Fit::Fit) }, &mut b);
        assert_eq!((px(&b, 8, 4, 0), px(&b, 8, 1, 4), px(&b, 8, 6, 4)), ([0, 200, 0], [255, 0, 0], [0, 0, 255]));
        compose(&frame(), (4, 2), (8, 8), &FitOpts::plain(Fit::Stretch), &mut b);
        assert_eq!((px(&b, 8, 1, 0), px(&b, 8, 6, 7)), ([255, 0, 0], [0, 0, 255]));
        compose(&frame(), (4, 2), (8, 8), &FitOpts { anchor: Anchor::TopLeft, ..FitOpts::plain(Fit::Tile) }, &mut b);
        assert_eq!((px(&b, 8, 0, 0), px(&b, 8, 3, 1), px(&b, 8, 4, 2), px(&b, 8, 7, 7)), ([255, 0, 0], [0, 0, 255], [255, 0, 0], [0, 0, 255]));
        compose(&frame(), (4, 2), (8, 8), &FitOpts { zoom: 300, anchor: Anchor::Left, ..FitOpts::plain(Fit::Fill) }, &mut b);
        assert_eq!((px(&b, 8, 0, 0), px(&b, 8, 7, 7)), ([255, 0, 0], [255, 0, 0]));
        // a frame that is shorter than its size says (a torn sample) draws the background, not garbage or a panic
        compose(&frame()[..10], (4, 2), (8, 8), &FitOpts { bg: [1, 2, 3], ..FitOpts::plain(Fit::Fill) }, &mut b);
        assert_eq!(px(&b, 8, 3, 3), [1, 2, 3]);
    }

    #[test]
    fn covering_modes_overwrite_the_whole_buffer() {
        for fit in [Fit::Fill, Fit::Stretch, Fit::Tile, Fit::Span] {
            let mut b = vec![0u8; 8 * 8 * 4];
            for p in b.chunks_exact_mut(4) { p.copy_from_slice(&[0, 200, 0, 255]); }
            compose(&frame(), (4, 2), (8, 8), &FitOpts { bg: [0, 200, 0], ..FitOpts::plain(fit) }, &mut b);
            assert!(b.chunks_exact(4).all(|p| !(p[0] == 0 && p[1] == 200 && p[2] == 0)), "{fit:?} left background pixels");
        }
    }

    #[test]
    fn fit_and_center_keep_their_background() {
        for fit in [Fit::Fit, Fit::Center] {
            let mut b = Vec::new();
            compose(&frame(), (4, 2), (8, 8), &FitOpts { bg: [1, 2, 3], ..FitOpts::plain(fit) }, &mut b);
            assert_eq!(px(&b, 8, 0, 0), [1, 2, 3], "{fit:?}");
        }
    }
}
