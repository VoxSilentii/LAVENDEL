//! A bounded, prefix-pinned read cache exposed as an `IMFByteStream`.
//!
//! The file is read through one dedicated worker thread per stream. The first `CAP` bytes are kept
//! in 1 MiB blocks and served from memory on every later pass; anything past `CAP` is served from a
//! small sliding read-ahead window that the worker replenishes. The prefix stays small on purpose:
//! with the asynchronous worker and a 4 MiB read-ahead, re-reading the start of a looping file costs
//! well under a millisecond per block even while the disk is busy, so pinning tens of megabytes buys
//! no smoothness and only inflates the process working set.
//!
//! Media Foundation never performs file I/O on its callback threads. `BeginRead` reserves the range,
//! creates the async result and hands the request to the worker; the worker reads (or reuses) the
//! blocks, copies the staged bytes into the caller's buffer and only then calls `MFInvokeCallback`.
//! A slow disk therefore delays one stream's completion instead of the shared MF IO queue, and the
//! read-ahead window lets playback continue out of already prepared data.
//!
//! Cancellation is a generation counter. `Seek` with `MFBYTESTREAM_SEEK_FLAG_CANCEL_PENDING_IO` and
//! `Close` bump it; every accepted read remembers the generation it was started in and is completed
//! with an error instead of touching the caller's buffer once the generation moved. The final check,
//! the copy into the caller's buffer and the position update happen under the same stream mutex, so
//! a cancel can only take effect before or after a read, never in the middle of one. The file handle
//! lives on the worker thread and is never held behind that mutex.
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::{BOOL, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, S_OK};
use windows::Win32::Media::MediaFoundation::*;

/// One cache block. 1 MiB balances the number of syscalls against a wasted tail read.
const BLOCK: usize = 1 << 20;
/// Hard upper bound on the pinned prefix. Measured behaviour: the previous 32 MiB prefix was 89%
/// of the cache and ~17% of private working set, yet every miss still completed in under 0.4 ms
/// (2 ms worst-case wait) even with a large file copy running. Eight blocks keep the warm-start
/// benefit for pause/stop/resume without paying for half the file.
const CAP: u64 = 8 << 20;
const BLOCKS: usize = (CAP as usize) / BLOCK;

/// Blocks prefetched after each read. Pinned blocks extend the cache; blocks past `CAP` occupy the
/// transient window instead. Four blocks (4 MiB) cover a typical decoder burst without letting the
/// stream grow with the file.
const READAHEAD_BLOCKS: usize = 4;
/// Upper bound on the transient (past `CAP`) read-ahead window. Old blocks are dropped front-first.
const AHEAD_BLOCKS: usize = 4;
/// Largest staging buffer kept between reads. Measured media reads are 256 KiB and the retained
/// buffer is ~0.2 MiB, so 1 MiB is already four times the working size; a bigger request still
/// works, its temporary buffer is simply not retained.
const SCRATCH_MAX: usize = 1 << 20;
/// Upper bound on queued reads. Each accepted `BeginRead` is one entry, so this caps a runaway caller
/// without limiting ordinary playback (audio and video together use a handful).
const MAX_PENDING_READS: usize = 64;
/// Upper bound on the whole queue, prefetches included. A new read evicts an old prefetch instead of
/// failing when only prefetches are in the way.
const MAX_QUEUE: usize = 96;

/// Attribute carried by the per-read result object: the byte count of a finished read. An
/// `IMFAsyncResult` only carries a status, so the worker parks the count here for `EndRead`.
const READ_LEN: GUID = GUID::from_u128(0x2b7a4f61_9c3d_4e58_a1b6_7d0e5f2c8a94);

/// TEMPORARY startup diagnostics: a read that takes at least this long is logged even after the
/// first one. The threshold is far above a warm memory copy and well below the cold-start stalls
/// this is meant to reveal.
const SLOW_READ: Duration = Duration::from_millis(8);

/// TEMPORARY diagnostics: one part of a read that takes at least this long is logged even when the
/// total stays below `SLOW_READ`. This keeps a short stall at the start of a file operation visible
/// instead of averaging it away in a 60 s aggregate.
const SLOW_PART: Duration = Duration::from_millis(2);

/// TEMPORARY diagnostics: at most one part-threshold line per this interval, so one long I/O stall
/// cannot flood the log with a line per read. `total >= SLOW_READ` keeps its existing behaviour.
const PART_LOG_INTERVAL_MS: u64 = 200;

/// TEMPORARY diagnostics: one aggregate line per this interval.
const AGG_INTERVAL_MS: u64 = 5_000;

/// What one read cost, separated into the parts that can block independently. Accumulated by the
/// worker while it serves the request and published under the stream mutex at the end.
#[derive(Clone, Copy, Default)]
struct ReadWork {
    seek: Duration,
    file_read: Duration,
    file_calls: u32,
    file_bytes: u64,
    block_hits: u32,
    block_misses: u32,
    /// Hits served by the transient window past `CAP` rather than by the pinned prefix.
    ahead_hits: u32,
}

impl ReadWork {
    /// True when the read had to touch the file instead of being served by cached blocks alone.
    fn touched_file(&self) -> bool { self.file_calls > 0 }
}

/// One completed read, as seen by the diagnostics. `wait` is BeginRead -> worker starts the read,
/// `io` is the worker's read/copy work, `total` is BeginRead -> completion. The parts separate the
/// final lock acquisition, the protected publish, the seek and the actual file read.
struct ReadSample {
    start: u64,
    requested: u32,
    file_len: u64,
    waiting: Duration,
    io: Duration,
    lock_wait: Duration,
    hold: Duration,
    total: Duration,
    work: ReadWork,
}

/// Process-wide read statistics. Written from the stream workers with relaxed ordering: these are
/// counters for diagnosis, never synchronization. Every value is an aggregate or a maximum, so
/// nothing here is logged per ordinary read.
struct Diag {
    reads: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
    stale: AtomicU64,
    file_bytes: AtomicU64,
    prefetch_blocks: AtomicU64,
    prefetch_bytes: AtomicU64,
    queue_max: AtomicU64,
    wait_max_us: AtomicU64,
    lock_wait_max_us: AtomicU64,
    hold_max_us: AtomicU64,
    seek_max_us: AtomicU64,
    file_max_us: AtomicU64,
    total_max_us: AtomicU64,
    last_part_log_ms: AtomicU64,
    last_agg_ms: AtomicU64,
    /// Resident bytes of the pinned prefix and of the transient window across all live caches.
    pinned_bytes: AtomicU64,
    ahead_bytes: AtomicU64,
    cache_bytes: AtomicU64,
    cache_peak_bytes: AtomicU64,
    /// Capacity of the staging buffer each worker currently keeps between reads.
    scratch_bytes: AtomicU64,
    /// Live caches, worker threads and `CachedStream` COM objects.
    sources: AtomicU64,
    workers: AtomicU64,
    streams: AtomicU64,
    /// Current depth of all job queues, and the current read/sync jobs queued or being served.
    queue_live: AtomicU64,
    reads_pending: AtomicU64,
    reads_active: AtomicU64,
    reads_live_max: AtomicU64,
}

impl Diag {
    const fn new() -> Diag {
        Diag {
            reads: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            stale: AtomicU64::new(0),
            file_bytes: AtomicU64::new(0),
            prefetch_blocks: AtomicU64::new(0),
            prefetch_bytes: AtomicU64::new(0),
            queue_max: AtomicU64::new(0),
            wait_max_us: AtomicU64::new(0),
            lock_wait_max_us: AtomicU64::new(0),
            hold_max_us: AtomicU64::new(0),
            seek_max_us: AtomicU64::new(0),
            file_max_us: AtomicU64::new(0),
            total_max_us: AtomicU64::new(0),
            last_part_log_ms: AtomicU64::new(0),
            last_agg_ms: AtomicU64::new(0),
            pinned_bytes: AtomicU64::new(0),
            ahead_bytes: AtomicU64::new(0),
            cache_bytes: AtomicU64::new(0),
            cache_peak_bytes: AtomicU64::new(0),
            scratch_bytes: AtomicU64::new(0),
            sources: AtomicU64::new(0),
            workers: AtomicU64::new(0),
            streams: AtomicU64::new(0),
            queue_live: AtomicU64::new(0),
            reads_pending: AtomicU64::new(0),
            reads_active: AtomicU64::new(0),
            reads_live_max: AtomicU64::new(0),
        }
    }

    /// Saturating subtraction for a counter that must never wrap even if a future caller
    /// double-releases. Accounting bugs are then visible as a zero rather than an absurd value.
    fn sub(atom: &AtomicU64, bytes: u64) {
        if bytes == 0 { return; }
        let _ = atom.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(bytes)));
    }

    fn cache_add(&self, pinned: bool, bytes: u64) {
        if bytes == 0 { return; }
        if pinned { self.pinned_bytes.fetch_add(bytes, Ordering::Relaxed); }
        else { self.ahead_bytes.fetch_add(bytes, Ordering::Relaxed); }
        let now = self.cache_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.cache_peak_bytes.fetch_max(now, Ordering::Relaxed);
    }

    fn cache_remove(&self, pinned: bool, bytes: u64) {
        if bytes == 0 { return; }
        if pinned { Self::sub(&self.pinned_bytes, bytes); }
        else { Self::sub(&self.ahead_bytes, bytes); }
        Self::sub(&self.cache_bytes, bytes);
    }

    fn note_source(&self) { self.sources.fetch_add(1, Ordering::Relaxed); }
    fn drop_source(&self) { Self::sub(&self.sources, 1); }
    fn note_worker(&self) { self.workers.fetch_add(1, Ordering::Relaxed); }
    fn drop_worker(&self) { Self::sub(&self.workers, 1); }
    fn note_stream(&self) { self.streams.fetch_add(1, Ordering::Relaxed); }
    fn drop_stream(&self) { Self::sub(&self.streams, 1); }

    fn note_scratch(&self, bytes: usize) { self.scratch_bytes.fetch_add(bytes as u64, Ordering::Relaxed); }
    fn drop_scratch(&self, bytes: usize) { Self::sub(&self.scratch_bytes, bytes as u64); }

    fn queue_push(&self, read: bool) {
        let depth = self.queue_live.fetch_add(1, Ordering::Relaxed) + 1;
        self.queue_max.fetch_max(depth, Ordering::Relaxed);
        if read {
            let live = self.reads_pending.fetch_add(1, Ordering::Relaxed)
                + self.reads_active.load(Ordering::Relaxed) + 1;
            self.reads_live_max.fetch_max(live, Ordering::Relaxed);
        }
    }

    fn queue_pop(&self, read: bool) {
        Self::sub(&self.queue_live, 1);
        if read {
            Self::sub(&self.reads_pending, 1);
            self.reads_active.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn read_finished(&self) { Self::sub(&self.reads_active, 1); }

    /// Raise one running maximum.
    fn max(atom: &AtomicU64, d: Duration) {
        let us = d.as_micros().min(u64::MAX as u128) as u64;
        atom.fetch_max(us, Ordering::Relaxed);
    }

    fn note_prefetch(&self, bytes: u64) {
        self.prefetch_blocks.fetch_add(1, Ordering::Relaxed);
        self.prefetch_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn note_stale(&self) {
        self.stale.fetch_add(1, Ordering::Relaxed);
    }

    fn note(&self, done: &Completion, s: &ReadSample) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Self::max(&self.wait_max_us, s.waiting);
        Self::max(&self.lock_wait_max_us, s.lock_wait);
        Self::max(&self.hold_max_us, s.hold);
        Self::max(&self.seek_max_us, s.work.seek);
        Self::max(&self.file_max_us, s.work.file_read);
        Self::max(&self.total_max_us, s.total);
        match done {
            Completion::Done(_) => {
                self.file_bytes.fetch_add(s.work.file_bytes, Ordering::Relaxed);
                if s.work.touched_file() { self.cache_misses.fetch_add(1, Ordering::Relaxed); }
                else { self.cache_hits.fetch_add(1, Ordering::Relaxed); }
            }
            Completion::Failed(_) => { self.failed.fetch_add(1, Ordering::Relaxed); }
            Completion::Cancelled => { self.cancelled.fetch_add(1, Ordering::Relaxed); }
            Completion::Closed => {}
        }
    }

    /// True at most once per `PART_LOG_INTERVAL_MS`. `false` before `bootdiag::start` and in tests.
    fn part_log_due(&self) -> bool {
        let now = crate::bootdiag::ms() as u64;
        if now == 0 { return false; }
        let last = self.last_part_log_ms.load(Ordering::Relaxed);
        // The first threshold event is always kept, even within the first interval of startup.
        if last != 0 && now.saturating_sub(last) < PART_LOG_INTERVAL_MS { return false; }
        self.last_part_log_ms.store(now, Ordering::Relaxed);
        true
    }

    /// Emit the aggregate line at most once per `AGG_INTERVAL_MS`. Called after a read; the single
    /// `bootdiag::mark` stays rare and goes through the existing asynchronous log writer.
    fn maybe_log_aggregate(&self) {
        let now = crate::bootdiag::ms() as u64;
        if now == 0 { return; }
        let last = self.last_agg_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < AGG_INTERVAL_MS { return; }
        if self.last_agg_ms.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() { return; }
        crate::bootdiag::mark(&full_summary(&self.stats()));
    }

    fn stats(&self) -> StreamStats {
        StreamStats {
            reads: self.reads.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            cancelled: self.cancelled.load(Ordering::Relaxed),
            stale: self.stale.load(Ordering::Relaxed),
            file_bytes: self.file_bytes.load(Ordering::Relaxed),
            prefetch_blocks: self.prefetch_blocks.load(Ordering::Relaxed),
            prefetch_bytes: self.prefetch_bytes.load(Ordering::Relaxed),
            queue_max: self.queue_max.load(Ordering::Relaxed),
            wait_max_us: self.wait_max_us.load(Ordering::Relaxed),
            lock_wait_max_us: self.lock_wait_max_us.load(Ordering::Relaxed),
            hold_max_us: self.hold_max_us.load(Ordering::Relaxed),
            seek_max_us: self.seek_max_us.load(Ordering::Relaxed),
            file_max_us: self.file_max_us.load(Ordering::Relaxed),
            total_max_us: self.total_max_us.load(Ordering::Relaxed),
        }
    }
}

static DIAG: Diag = Diag::new();

/// A snapshot of the read diagnostics. Maxima are lifetimes of the process, not a window.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub reads: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub stale: u64,
    pub file_bytes: u64,
    pub prefetch_blocks: u64,
    pub prefetch_bytes: u64,
    pub queue_max: u64,
    pub wait_max_us: u64,
    pub lock_wait_max_us: u64,
    pub hold_max_us: u64,
    pub seek_max_us: u64,
    pub file_max_us: u64,
    pub total_max_us: u64,
}

/// Live cache memory and ownership, as seen at the last aggregate. Every byte value is currently
/// resident in the caches/workers, not a cumulative read counter.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CacheStats {
    pinned_bytes: u64,
    ahead_bytes: u64,
    cache_bytes: u64,
    cache_peak_bytes: u64,
    scratch_bytes: u64,
    sources: u64,
    workers: u64,
    streams: u64,
    queue_live: u64,
    queue_max: u64,
    reads_pending: u64,
    reads_active: u64,
    reads_live_max: u64,
}

impl Diag {
    fn cache(&self) -> CacheStats {
        CacheStats {
            pinned_bytes: self.pinned_bytes.load(Ordering::Relaxed),
            ahead_bytes: self.ahead_bytes.load(Ordering::Relaxed),
            cache_bytes: self.cache_bytes.load(Ordering::Relaxed),
            cache_peak_bytes: self.cache_peak_bytes.load(Ordering::Relaxed),
            scratch_bytes: self.scratch_bytes.load(Ordering::Relaxed),
            sources: self.sources.load(Ordering::Relaxed),
            workers: self.workers.load(Ordering::Relaxed),
            streams: self.streams.load(Ordering::Relaxed),
            queue_live: self.queue_live.load(Ordering::Relaxed),
            queue_max: self.queue_max.load(Ordering::Relaxed),
            reads_pending: self.reads_pending.load(Ordering::Relaxed),
            reads_active: self.reads_active.load(Ordering::Relaxed),
            reads_live_max: self.reads_live_max.load(Ordering::Relaxed),
        }
    }
}

fn mib(bytes: u64) -> f64 { bytes as f64 / (1024.0 * 1024.0) }

fn format_cache(c: &CacheStats) -> String {
    format!(
        "cache={:.1}MiB pin={:.1}MiB ahead={:.1}MiB peak={:.1}MiB scratch={:.1}MiB \
         src={} wrk={} streams={} q={} qmax={} rd_pending={} rd_active={} rd_max={}",
        mib(c.cache_bytes),
        mib(c.pinned_bytes),
        mib(c.ahead_bytes),
        mib(c.cache_peak_bytes),
        mib(c.scratch_bytes),
        c.sources,
        c.workers,
        c.streams,
        c.queue_live,
        c.queue_max,
        c.reads_pending,
        c.reads_active,
        c.reads_live_max,
    )
}

fn format_proc() -> String {
    match crate::bootdiag::memory() {
        Some(m) => format!(
            "proc ws={:.1}MiB priv_ws={:.1}MiB private={:.1}MiB commit={:.1}MiB \
             peak_ws={:.1}MiB peak_commit={:.1}MiB",
            mib(m.working_set as u64),
            mib(m.private_working_set as u64),
            mib(m.private_bytes as u64),
            mib(m.commit as u64),
            mib(m.peak_working_set as u64),
            mib(m.peak_commit as u64),
        ),
        None => "proc unavailable".to_string(),
    }
}

/// The short correlation summary used by `PACE` and `PACE_STALL` lines. No path, no per-read line.
pub fn summary() -> String { full_summary(&DIAG.stats()) }

fn full_summary(s: &StreamStats) -> String {
    format!("{} | {} | {}", format_summary(s), format_cache(&DIAG.cache()), format_proc())
}

fn us_ms(us: u64) -> f64 { us as f64 / 1000.0 }

fn format_summary(s: &StreamStats) -> String {
    if s.reads == 0 { return "stream reads=0".to_string(); }
    format!(
        "stream reads={} hit={} miss={} fail={} cancel={} stale={} file={:.1}MiB prefetch={:.1}MiB qmax={} \
         | max wait={:.2} lock={:.2} hold={:.2} seek={:.2} read={:.2} total={:.2} ms",
        s.reads,
        s.cache_hits,
        s.cache_misses,
        s.failed,
        s.cancelled,
        s.stale,
        s.file_bytes as f64 / (1024.0 * 1024.0),
        s.prefetch_bytes as f64 / (1024.0 * 1024.0),
        s.queue_max,
        us_ms(s.wait_max_us),
        us_ms(s.lock_wait_max_us),
        us_ms(s.hold_max_us),
        us_ms(s.seek_max_us),
        us_ms(s.file_max_us),
        us_ms(s.total_max_us),
    )
}

/// The detailed threshold line. Keeps the old `wait`/`io`/`total` columns and adds the parts that
/// separate the final lock, the protected publish, the seek and the actual file read.
fn format_read(s: &ReadSample, got: &str) -> String {
    format!(
        "stream read offset={} requested={} size={} result={} wait={} ms io={} ms total={} ms | \
         lock_wait={:.2} hold={:.2} seek={:.2} file_read={:.2} ms | hits={} misses={} ahead={} file_reads={} file_bytes={}",
        s.start, s.requested, s.file_len, got,
        s.waiting.as_millis(), s.io.as_millis(), s.total.as_millis(),
        us_ms(s.lock_wait.as_micros() as u64), us_ms(s.hold.as_micros() as u64),
        us_ms(s.work.seek.as_micros() as u64), us_ms(s.work.file_read.as_micros() as u64),
        s.work.block_hits, s.work.block_misses, s.work.ahead_hits, s.work.file_calls, s.work.file_bytes,
    )
}

/// What one accepted read reserved and which cancel generation it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadMeta { start: u64, reserved_end: u64, epoch: u64 }

/// How a read ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Completion {
    Done(u32),
    Cancelled,
    Closed,
    Failed(i32),
}

/// One transient read-ahead block past `CAP`.
struct Ahead { index: u64, data: Arc<[u8]> }

/// The mutable cache state shared by the stream object and its worker. Every field here is memory
/// state only: the file handle is owned by `Worker`, so this mutex is never held across real I/O.
struct Inner {
    path: PathBuf,
    len: u64,
    pos: u64,
    /// Index = offset / BLOCK. Only the first `BLOCKS` entries (the pinned prefix) are filled here.
    blocks: Vec<Option<Arc<[u8]>>>,
    /// Sliding window for offsets at or past `CAP`, newest last, bounded by `AHEAD_BLOCKS`.
    ahead: VecDeque<Ahead>,
    /// Bumped by every cancel request; reads started in an older generation are discarded.
    epoch: u64,
    closed: bool,
    /// TEMPORARY diagnostics: the breakdown of the read most recently served for this stream.
    diag: ReadWork,
}

struct Blocks {
    inner: Mutex<Inner>,
}

impl Blocks {
    fn new(path: &Path, len: u64) -> Blocks {
        Blocks {
            inner: Mutex::new(Inner {
                path: path.to_path_buf(),
                len,
                pos: 0,
                blocks: vec![None; BLOCKS],
                ahead: VecDeque::new(),
                epoch: 0,
                closed: false,
                diag: ReadWork::default(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }
}

impl Inner {
    /// Reserves the range a `BeginRead` will read. Per the interface contract the position moves
    /// by the requested length at `BeginRead`; a short read is corrected when it completes.
    fn begin_read(&mut self, cb: u32) -> Result<ReadMeta> {
        if self.closed { return Err(MF_E_SHUTDOWN.into()); }
        let start = self.pos;
        let reserved_end = start.saturating_add(cb as u64).min(self.len);
        self.pos = reserved_end;
        Ok(ReadMeta { start, reserved_end, epoch: self.epoch })
    }

    /// Undoes a reservation when the work item could not be queued at all.
    fn abort_begin(&mut self, meta: ReadMeta) {
        if self.pos == meta.reserved_end { self.pos = meta.start; }
    }

    /// `origin`: 0 = msoBegin, 1 = msoCurrent. Media Foundation has no msoEnd.
    fn seek(&mut self, origin: i32, offset: i64, cancel: bool) -> Result<u64> {
        if self.closed { return Err(MF_E_SHUTDOWN.into()); }
        let base = match origin {
            0 => 0i64,
            1 => self.pos as i64,
            _ => return Err(E_INVALIDARG.into()),
        };
        let target = base.saturating_add(offset);
        if target < 0 { return Err(E_INVALIDARG.into()); }
        if cancel {
            self.epoch += 1;
            // Drop the transient window: a worker still reading an old generation will refuse to
            // insert, and the memory is better returned than kept for a position we left.
            self.clear_ahead();
        }
        self.pos = (target as u64).min(self.len);
        Ok(self.pos)
    }

    /// Marks the stream closed and invalidates every pending read. Returns whether this call changed
    /// anything, so a repeated `Close` does not grow the generation again.
    fn close(&mut self) -> bool {
        if self.closed { return false; }
        self.closed = true;
        self.epoch += 1;
        self.clear_ahead();
        true
    }

    /// Frees the transient window and removes its bytes from the process-wide accounting.
    fn clear_ahead(&mut self) {
        for a in self.ahead.drain(..) {
            DIAG.cache_remove(false, a.data.len() as u64);
        }
    }

    /// Frees the pinned prefix, used when the file behind the cache was replaced.
    fn clear_pinned(&mut self) {
        for b in self.blocks.iter_mut() {
            if let Some(data) = b.take() {
                DIAG.cache_remove(true, data.len() as u64);
            }
        }
    }

    /// Resident bytes held by this cache, split into the pinned prefix and the transient window.
    /// Used by the teardown line and by tests; never a hot path.
    fn resident(&self) -> (u64, u64) {
        let pinned = self.blocks.iter().flatten().map(|b| b.len() as u64).sum();
        let ahead = self.ahead.iter().map(|a| a.data.len() as u64).sum();
        (pinned, ahead)
    }

    /// A cached block by its index, from the pinned prefix or from the transient window.
    fn cached(&self, index: u64) -> Option<Arc<[u8]>> {
        if index < BLOCKS as u64 {
            self.blocks[index as usize].clone()
        } else {
            self.ahead.iter().find(|a| a.index == index).map(|a| a.data.clone())
        }
    }

    /// Pins a prefix block or pushes a transient one, evicting the oldest transient block when the
    /// window is full.
    fn insert(&mut self, index: u64, data: Arc<[u8]>) {
        if index < BLOCKS as u64 {
            let slot = &mut self.blocks[index as usize];
            if let Some(old) = slot.take() {
                DIAG.cache_remove(true, old.len() as u64);
            }
            DIAG.cache_add(true, data.len() as u64);
            *slot = Some(data);
            return;
        }
        if let Some(a) = self.ahead.iter_mut().find(|a| a.index == index) {
            if a.data.len() != data.len() {
                DIAG.cache_remove(false, a.data.len() as u64);
                DIAG.cache_add(false, data.len() as u64);
            }
            a.data = data;
            return;
        }
        if self.ahead.len() >= AHEAD_BLOCKS {
            if let Some(old) = self.ahead.pop_front() {
                DIAG.cache_remove(false, old.data.len() as u64);
            }
        }
        DIAG.cache_add(false, data.len() as u64);
        self.ahead.push_back(Ahead { index, data });
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The cache is gone (source change, player teardown, process exit): remove every block from
        // the process-wide accounting so the next aggregate reports the real resident set.
        for data in self.blocks.drain(..).flatten() {
            DIAG.cache_remove(true, data.len() as u64);
        }
        for a in self.ahead.drain(..) {
            DIAG.cache_remove(false, a.data.len() as u64);
        }
    }
}

/// Everything the stream shares with its worker and with pending asynchronous reads.
struct Shared {
    blocks: Arc<Blocks>,
    io: Io,
    /// TEMPORARY startup diagnostics: whether the first completed read has been logged.
    first_read: Arc<AtomicBool>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> { self.blocks.lock() }

    /// The synchronous `Read` path. The caller may block; the worker never does. The position is
    /// reserved exactly like `BeginRead`, so an overlapping asynchronous read sees the same order.
    fn read_sync(&self, buf: &mut [u8]) -> Result<u32> {
        let cb = u32::try_from(buf.len()).map_err(|_| Error::from(E_INVALIDARG))?;
        let meta = self.lock().begin_read(cb)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let job = SyncJob {
            blocks: self.blocks.clone(),
            buf: SendPtr(if buf.is_empty() { std::ptr::null_mut() } else { buf.as_mut_ptr() }),
            len: cb,
            meta,
            reply: tx,
        };
        if !self.io.post(Job::Sync(job)) {
            self.lock().abort_begin(meta);
            return Err(E_OUTOFMEMORY.into());
        }
        match rx.recv() {
            Ok(Ok(n)) => Ok(n),
            Ok(Err(code)) => {
                self.lock().abort_begin(meta);
                Err(Error::from(HRESULT(code)))
            }
            Err(_) => {
                self.lock().abort_begin(meta);
                Err(E_FAIL.into())
            }
        }
    }

    /// Releases the file handle on the worker; the pinned blocks and the transient window survive
    /// so a later `attach` can reuse them.
    fn close(&self) {
        if self.lock().close() { let _ = self.io.post(Job::Close); }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Last owner: report the bytes that are about to disappear. Blocks are accounted out by
        // `Inner::drop`; this line ties a memory step in the log to the exact teardown moment.
        DIAG.drop_source();
        let (pinned, ahead) = self.blocks.lock().resident();
        crate::bootdiag::mark(&format!(
            "stream cache drop pin={:.1}MiB ahead={:.1}MiB",
            mib(pinned),
            mib(ahead),
        ));
    }
}

/// Keeps the cache alive in the player between a pause and the next resume.
#[derive(Clone)]
pub struct CacheHandle { shared: Arc<Shared> }

/// Opens `path` with an empty cache and starts its read-ahead worker.
pub fn open(path: &Path) -> Result<(IMFByteStream, CacheHandle)> {
    let file = File::open(path).map_err(io_err)?;
    let len = file.metadata().map_err(io_err)?.len();
    let blocks = Arc::new(Blocks::new(path, len));
    let io = Io::spawn(file, len)?;
    // TEMPORARY diagnostics: file length only, never the caller's path.
    crate::bootdiag::mark(&format!("stream open file={len} bytes"));
    let shared = Arc::new(Shared { blocks, io, first_read: Arc::new(AtomicBool::new(false)) });
    DIAG.note_source();
    let stream: IMFByteStream = CachedStream { shared: shared.clone(), _mark: StreamMark::new() }.into();
    Ok((stream, CacheHandle { shared }))
}

/// Opens `path` again while keeping the blocks of an existing cache. This is how a resume keeps its
/// warm cache without relying on `Close` being a no-op: the old stream is closed and gone, the new
/// one starts from position 0 over the same pinned blocks and a fresh handle on the worker.
pub fn attach(path: &Path, cache: Option<&CacheHandle>) -> Result<(IMFByteStream, CacheHandle)> {
    let Some(cache) = cache else { return open(path) };
    let shared = cache.shared.clone();
    let file = File::open(path).map_err(io_err)?;
    let new_len = file.metadata().map_err(io_err)?.len();
    let (len, cached) = {
        let mut g = shared.lock();
        if g.path != path {
            drop(g);
            drop(file);
            return open(path);
        }
        g.pos = 0;
        g.closed = false;
        // Any read still outstanding belongs to the engine that is being replaced.
        g.epoch += 1;
        g.clear_ahead();
        if g.len != new_len {
            // The file was replaced behind our back; a stale prefix would be wrong, not just old.
            g.len = new_len;
            g.clear_pinned();
        }
        (g.len, g.blocks.iter().filter(|b| b.is_some()).count())
    };
    if !shared.io.post(Job::Install(file, new_len)) {
        return Err(E_FAIL.into());
    }
    // TEMPORARY diagnostics: file length only, never the caller's path. Marked with no lock held.
    crate::bootdiag::mark(&format!("stream attach file={len} bytes cached_blocks={cached}"));
    let stream: IMFByteStream = CachedStream { shared: shared.clone(), _mark: StreamMark::new() }.into();
    Ok((stream, CacheHandle { shared }))
}

fn io_err(e: std::io::Error) -> Error {
    // FACILITY_WIN32 with the plain error code, the same mapping HRESULT_FROM_WIN32 produces.
    match e.raw_os_error() {
        Some(code) if code > 0 => Error::from(HRESULT(0x8007_0000u32.wrapping_add(code as u32) as i32)),
        _ => Error::from(E_FAIL),
    }
}

/// Counts one live COM stream object. Dropping the wrapper (and therefore `CachedStream`) removes
/// it from the diagnostic count, which makes a leaked or doubly-attached stream visible.
struct StreamMark;

impl StreamMark {
    fn new() -> StreamMark {
        DIAG.note_stream();
        StreamMark
    }
}

impl Drop for StreamMark {
    fn drop(&mut self) { DIAG.drop_stream(); }
}

#[implement(IMFByteStream)]
struct CachedStream {
    shared: Arc<Shared>,
    _mark: StreamMark,
}

impl IMFByteStream_Impl for CachedStream_Impl {
    fn GetCapabilities(&self) -> Result<u32> {
        Ok(MFBYTESTREAM_IS_READABLE | MFBYTESTREAM_IS_SEEKABLE | MFBYTESTREAM_DOES_NOT_USE_NETWORK)
    }

    fn GetLength(&self) -> Result<u64> { Ok(self.shared.lock().len) }

    fn SetLength(&self, _qwlength: u64) -> Result<()> { Err(E_NOTIMPL.into()) }

    fn GetCurrentPosition(&self) -> Result<u64> { Ok(self.shared.lock().pos) }

    fn SetCurrentPosition(&self, qwposition: u64) -> Result<()> {
        let mut g = self.shared.lock();
        if g.closed { return Err(MF_E_SHUTDOWN.into()); }
        g.pos = qwposition.min(g.len);
        Ok(())
    }

    fn IsEndOfStream(&self) -> Result<BOOL> {
        let g = self.shared.lock();
        Ok(BOOL::from(g.pos >= g.len))
    }

    fn Read(&self, pb: *mut u8, cb: u32, pcbread: *mut u32) -> Result<()> {
        if pcbread.is_null() { return Err(E_INVALIDARG.into()); }
        if cb > 0 && pb.is_null() { return Err(E_INVALIDARG.into()); }
        let n = if cb == 0 {
            // A zero-length read never touches the pointer; a null one is not a slice.
            0
        } else {
            // SAFETY: the caller owns the buffer for `cb` bytes until this synchronous call returns.
            let out = unsafe { std::slice::from_raw_parts_mut(pb, cb as usize) };
            self.shared.read_sync(out)?
        };
        // SAFETY: `pcbread` was checked non-null and the caller guarantees it is writable.
        unsafe { *pcbread = n };
        Ok(())
    }

    fn BeginRead(&self, pb: *mut u8, cb: u32, pcallback: Option<&IMFAsyncCallback>, punkstate: Option<&IUnknown>) -> Result<()> {
        let Some(pcallback) = pcallback else { return Err(E_INVALIDARG.into()) };
        if cb > 0 && pb.is_null() { return Err(E_INVALIDARG.into()); }
        let meta = self.shared.lock().begin_read(cb)?;
        // TEMPORARY startup diagnostics: `waiting` includes this queue time, so a read that blocks
        // the decoder can be attributed to the queue or to real file I/O.
        let since = Instant::now();
        match self.queue_read(meta, since, pb, cb, pcallback, punkstate) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Nothing was queued, so no callback will ever come: undo the reservation and
                // report the failure, which tells Media Foundation exactly that.
                self.shared.lock().abort_begin(meta);
                Err(e)
            }
        }
    }

    fn EndRead(&self, presult: Option<&IMFAsyncResult>) -> Result<u32> {
        let Some(presult) = presult else { return Err(E_INVALIDARG.into()) };
        // A failed or cancelled read is reported through the result status and must not be masked.
        unsafe { presult.GetStatus()? };
        let obj = unsafe { presult.GetObject() }?;
        let attrs: IMFAttributes = obj.cast()?;
        // SAFETY: the attributes object was created for this result and only read here.
        unsafe { attrs.GetUINT32(&READ_LEN) }
    }

    fn Write(&self, _pb: *const u8, _cb: u32) -> Result<u32> { Err(E_NOTIMPL.into()) }

    fn BeginWrite(&self, _pb: *const u8, _cb: u32, _pcallback: Option<&IMFAsyncCallback>, _punkstate: Option<&IUnknown>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EndWrite(&self, _presult: Option<&IMFAsyncResult>) -> Result<u32> { Err(E_NOTIMPL.into()) }

    fn Seek(&self, seekorigin: MFBYTESTREAM_SEEK_ORIGIN, llseekoffset: i64, dwseekflags: u32) -> Result<u64> {
        let cancel = dwseekflags & MFBYTESTREAM_SEEK_FLAG_CANCEL_PENDING_IO != 0;
        self.shared.lock().seek(seekorigin.0, llseekoffset, cancel)
    }

    fn Flush(&self) -> Result<()> {
        // Read-only stream: there is no buffered write data to discard. Pending reads are only
        // invalidated by a cancelling Seek or by Close, exactly as before.
        Ok(())
    }

    fn Close(&self) -> Result<()> {
        self.shared.close();
        Ok(())
    }
}

impl CachedStream_Impl {
    /// Creates the result and hands exactly one job to the worker. Every error path here means
    /// nothing was queued, so `BeginRead` can report the failure instead of leaving a hole.
    fn queue_read(&self, meta: ReadMeta, since: Instant, pb: *mut u8, cb: u32, pcallback: &IMFAsyncCallback, punkstate: Option<&IUnknown>) -> Result<()> {
        let mut attrs = None;
        unsafe { MFCreateAttributes(&mut attrs, 1)? };
        let attrs = attrs.unwrap();
        let obj: IUnknown = attrs.cast()?;
        let result = unsafe { MFCreateAsyncResult(&obj, pcallback, punkstate) }?;
        let job = ReadJob {
            blocks: self.shared.blocks.clone(),
            buf: SendPtr(if cb == 0 { std::ptr::null_mut() } else { pb }),
            len: cb,
            meta,
            since,
            attrs: SendCom(attrs),
            result: SendCom(result),
            first_read: self.shared.first_read.clone(),
        };
        if !self.shared.io.post(Job::Read(job)) {
            return Err(E_OUTOFMEMORY.into());
        }
        Ok(())
    }
}

/// A raw buffer pointer the caller owns until `EndRead`; the worker completes the request on its own
/// thread, so the pointer has to cross threads. Media Foundation promises not to touch the buffer
/// until the callback completes.
struct SendPtr(*mut u8);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

/// A COM interface moved to the worker. `IMFAsyncResult` and `IMFAttributes` are free-threaded Media
/// Foundation objects; the wrapper only states that fact to the Rust type system.
struct SendCom<T>(T);
unsafe impl<T> Send for SendCom<T> {}

/// One asynchronous read handed to the worker, including everything needed to complete it.
struct ReadJob {
    blocks: Arc<Blocks>,
    buf: SendPtr,
    len: u32,
    meta: ReadMeta,
    since: Instant,
    attrs: SendCom<IMFAttributes>,
    result: SendCom<IMFAsyncResult>,
    /// Set on the first completed read of this stream only.
    first_read: Arc<AtomicBool>,
}

/// One synchronous read. The caller waits on `reply`; the worker never blocks on the caller.
struct SyncJob {
    blocks: Arc<Blocks>,
    buf: SendPtr,
    len: u32,
    meta: ReadMeta,
    reply: SyncSender<std::result::Result<u32, i32>>,
}

/// A low-priority request to prepare the blocks just past the last completed read.
struct PrefetchJob {
    blocks: Arc<Blocks>,
    from: u64,
    count: usize,
    epoch: u64,
    len: u64,
}

enum Job {
    Read(ReadJob),
    Sync(SyncJob),
    Prefetch(PrefetchJob),
    /// Replace the worker's file handle (used by `attach`).
    Install(File, u64),
    /// Drop the worker's file handle while keeping the cache blocks.
    Close,
}

impl Job {
    fn is_prefetch(&self) -> bool { matches!(self, Job::Prefetch(_)) }
    fn is_read(&self) -> bool { matches!(self, Job::Read(_) | Job::Sync(_)) }
}

/// Bounded job queue shared by the stream object and its worker. Control and real reads are picked
/// before prefetches, so a disk hiccup on read-ahead cannot delay a request Media Foundation is
/// already waiting for.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    cv: Condvar,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    /// Once set, no new job is accepted; jobs already queued still run, so pending callbacks are
    /// never abandoned.
    stopped: bool,
}

impl Queue {
    fn stop(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
        self.cv.notify_all();
    }

    fn post(&self, job: Job) -> bool {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped { return false; }
        if job.is_prefetch() {
            if g.jobs.len() >= MAX_QUEUE { return false; }
        } else {
            if g.jobs.iter().filter(|j| j.is_read()).count() >= MAX_PENDING_READS { return false; }
            if g.jobs.len() >= MAX_QUEUE {
                // Make room by dropping old read-ahead, never by rejecting the real request.
                if let Some(i) = g.jobs.iter().position(|j| j.is_prefetch()) { g.jobs.remove(i); }
                else { return false; }
            }
        }
        let read = job.is_read();
        g.jobs.push_back(job);
        DIAG.queue_push(read);
        drop(g);
        self.cv.notify_one();
        true
    }

    fn has_priority(&self) -> bool {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.jobs.iter().any(|j| !j.is_prefetch())
    }

    /// Pop the first control/read job; prefetches only run when nothing more important waits.
    fn next(&self) -> Option<Job> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(i) = g.jobs.iter().position(|j| !j.is_prefetch()) {
                if let Some(job) = g.jobs.remove(i) {
                    DIAG.queue_pop(job.is_read());
                    return Some(job);
                }
            }
            if let Some(job) = g.jobs.pop_front() {
                DIAG.queue_pop(job.is_read());
                return Some(job);
            }
            if g.stopped { return None; }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Owns the file. Everything that can block for seconds happens here, never on an MF callback and
/// never while the stream mutex is held.
struct Worker {
    file: Option<File>,
    len: u64,
    /// Where the handle currently points, to skip redundant seeks.
    cursor: u64,
    /// Reused staging buffer, so a cancel can discard the result without writing a partial read
    /// into the caller's buffer.
    scratch: Vec<u8>,
}

/// What one staged read produced, under the stream lock so the caller's buffer is only touched when
/// the generation still matches.
struct Staged {
    completion: Completion,
    work: ReadWork,
    lock_wait: Duration,
    hold: Duration,
    file_len: u64,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // A detached worker can exit without a Close job; its staging bytes must still leave the
        // accounting or the aggregate would over-report forever.
        self.drop_scratch();
    }
}

impl Worker {
    fn new(file: Option<File>, len: u64) -> Worker {
        Worker { file, len, cursor: u64::MAX, scratch: Vec::new() }
    }

    /// Releases the retained staging allocation and removes its capacity from the accounting.
    fn drop_scratch(&mut self) {
        DIAG.drop_scratch(self.scratch.capacity());
        self.scratch = Vec::new();
    }

    fn run(mut self, queue: Arc<Queue>) {
        while let Some(job) = queue.next() {
            match job {
                Job::Read(j) => self.serve_read(j, &queue),
                Job::Sync(j) => self.serve_sync(j),
                Job::Prefetch(j) => self.serve_prefetch(j, &queue),
                Job::Install(file, len) => {
                    self.file = Some(file);
                    self.len = len;
                    self.cursor = u64::MAX;
                    self.drop_scratch();
                }
                Job::Close => {
                    self.file = None;
                    self.cursor = u64::MAX;
                    // A paused stream must not keep a large staging allocation alive.
                    self.drop_scratch();
                }
            }
        }
    }

    /// One seek plus one read at `off`, measured separately. Returns the HRESULT code on failure.
    fn read_file_at(&mut self, off: u64, out: &mut [u8]) -> std::result::Result<(Duration, Duration), i32> {
        let Some(file) = self.file.as_mut() else { return Err(MF_E_SHUTDOWN.0) };
        let mut seek = Duration::ZERO;
        if self.cursor != off {
            let at = Instant::now();
            file.seek(SeekFrom::Start(off)).map_err(|e| io_err(e).code().0)?;
            seek = at.elapsed();
        }
        let at = Instant::now();
        file.read_exact(out).map_err(|e| io_err(e).code().0)?;
        let read = at.elapsed();
        self.cursor = off + out.len() as u64;
        Ok((seek, read))
    }

    /// Returns `index` from the pinned prefix or the transient window, reading it from the file and
    /// caching it when absent. Checks the generation before reading and again before publishing, so
    /// a read that raced with Seek/Close can never fill a block for the wrong position.
    fn fetch_block(&mut self, blocks: &Blocks, index: u64, epoch: u64, prefetch: bool, work: &mut ReadWork)
        -> std::result::Result<Arc<[u8]>, Completion>
    {
        {
            let g = blocks.lock();
            if g.closed { return Err(Completion::Closed); }
            if g.epoch != epoch { return Err(Completion::Cancelled); }
            if let Some(data) = g.cached(index) {
                if !prefetch {
                    work.block_hits += 1;
                    if index >= BLOCKS as u64 { work.ahead_hits += 1; }
                }
                return Ok(data);
            }
        }
        if !prefetch { work.block_misses += 1; }
        if self.file.is_none() { return Err(Completion::Closed); }
        let start = index.saturating_mul(BLOCK as u64);
        if start >= self.len { return Ok(Arc::from(Vec::new().into_boxed_slice())); }
        let want = ((self.len - start) as usize).min(BLOCK);
        let mut buf = vec![0u8; want];
        let (seek, read) = self.read_file_at(start, &mut buf).map_err(Completion::Failed)?;
        if prefetch {
            DIAG.note_prefetch(want as u64);
        } else {
            work.seek += seek;
            work.file_read += read;
            work.file_calls += 1;
            work.file_bytes += want as u64;
        }
        let data: Arc<[u8]> = Arc::from(buf.into_boxed_slice());
        {
            let mut g = blocks.lock();
            if g.closed { return Err(Completion::Closed); }
            if g.epoch != epoch { return Err(Completion::Cancelled); }
            g.insert(index, data.clone());
        }
        Ok(data)
    }

    /// Fills `out` from the cache, reading only what is missing. No stream lock is held across a
    /// file read; the lock is taken briefly to read the length, check the generation and publish.
    fn read_into(&mut self, blocks: &Blocks, start: u64, out: &mut [u8], epoch: u64, work: &mut ReadWork) -> Completion {
        let mut done = 0usize;
        let mut off = start;
        while done < out.len() {
            let len = {
                let g = blocks.lock();
                if g.closed { return Completion::Closed; }
                if g.epoch != epoch { return Completion::Cancelled; }
                g.len
            };
            if off >= len { break; }
            let index = off / BLOCK as u64;
            let within = (off % BLOCK as u64) as usize;
            let data = match self.fetch_block(blocks, index, epoch, false, work) {
                Ok(d) => d,
                Err(c) => return c,
            };
            let n = (out.len() - done).min(data.len().saturating_sub(within));
            if n == 0 { break; }
            out[done..done + n].copy_from_slice(&data[within..within + n]);
            done += n;
            off += n as u64;
        }
        Completion::Done(done as u32)
    }

    /// Reads into the reused staging buffer, then publishes into `out` only if the generation is
    /// still current. The final check, copy and position update happen under the stream lock, which
    /// is what keeps a cancelled read from writing a partial result.
    fn read_staged(&mut self, blocks: &Blocks, meta: ReadMeta, out: &mut [u8]) -> Staged {
        let want = out.len();
        let early = {
            let g = blocks.lock();
            if g.closed { Some(Completion::Closed) }
            else if g.epoch != meta.epoch { Some(Completion::Cancelled) }
            else { None }
        };
        if let Some(completion) = early {
            if completion == Completion::Cancelled { DIAG.note_stale(); }
            let mut g = blocks.lock();
            g.diag = ReadWork::default();
            return Staged {
                completion,
                work: ReadWork::default(),
                lock_wait: Duration::ZERO,
                hold: Duration::ZERO,
                file_len: g.len,
            };
        }

        let retained = want <= SCRATCH_MAX;
        let mut scratch = if retained {
            let mut s = std::mem::take(&mut self.scratch);
            DIAG.drop_scratch(s.capacity());
            s.clear();
            s.resize(want, 0);
            s
        } else {
            vec![0u8; want]
        };
        let mut work = ReadWork::default();
        let mut completion = self.read_into(blocks, meta.start, &mut scratch, meta.epoch, &mut work);

        let lock_at = Instant::now();
        let mut g = blocks.lock();
        let lock_wait = lock_at.elapsed();
        let hold_at = Instant::now();
        let file_len = g.len;
        if g.closed { completion = Completion::Closed; }
        else if g.epoch != meta.epoch { completion = Completion::Cancelled; }
        if let Completion::Done(n) = completion {
            let n = n as usize;
            out[..n].copy_from_slice(&scratch[..n]);
            // Only the newest reservation owns the position; an older read must not pull it back
            // over a range a later BeginRead has already reserved.
            if g.pos == meta.reserved_end {
                g.pos = (meta.start + n as u64).min(g.len);
            }
        }
        g.diag = work;
        let hold = hold_at.elapsed();
        drop(g);

        if retained {
            DIAG.note_scratch(scratch.capacity());
            self.scratch = scratch;
        }
        Staged { completion, work, lock_wait, hold, file_len }
    }

    fn serve_read(&mut self, job: ReadJob, queue: &Queue) {
        let waiting = job.since.elapsed();
        let io_at = Instant::now();
        // SAFETY: the caller promised not to touch the buffer until it calls `EndRead`.
        let out: &mut [u8] = if job.len == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(job.buf.0, job.len as usize) }
        };
        let staged = self.read_staged(&job.blocks, job.meta, out);
        let io = io_at.elapsed();
        let total = job.since.elapsed();
        let sample = ReadSample {
            start: job.meta.start,
            requested: job.len,
            file_len: staged.file_len,
            waiting,
            io,
            lock_wait: staged.lock_wait,
            hold: staged.hold,
            total,
            work: staged.work,
        };
        DIAG.note(&staged.completion, &sample);
        // TEMPORARY diagnostics: logged with no stream lock held. The first completed read and
        // every read slower than SLOW_READ keep the old detailed line. A shorter read is logged
        // only when one of its parts exceeded SLOW_PART, rate-limited so a single stall cannot
        // fill the log; this is what preserves a brief delay at the start of a file operation.
        let slow_part = waiting >= SLOW_PART
            || staged.lock_wait >= SLOW_PART
            || staged.hold >= SLOW_PART
            || staged.work.seek >= SLOW_PART
            || staged.work.file_read >= SLOW_PART;
        if job.first_read.swap(true, Ordering::Relaxed) || total >= SLOW_READ || (slow_part && DIAG.part_log_due()) {
            let got = match staged.completion { Completion::Done(n) => n.to_string(), other => format!("{other:?}") };
            crate::bootdiag::mark(&format_read(&sample, &got));
        }
        DIAG.maybe_log_aggregate();

        if let Completion::Done(n) = staged.completion {
            let end = job.meta.start + n as u64;
            let next = (end + BLOCK as u64 - 1) / BLOCK as u64;
            if next.saturating_mul(BLOCK as u64) < staged.file_len {
                let _ = queue.post(Job::Prefetch(PrefetchJob {
                    blocks: job.blocks.clone(),
                    from: next,
                    count: READAHEAD_BLOCKS,
                    epoch: job.meta.epoch,
                    len: staged.file_len,
                }));
            }
        }

        // No lock is held while Media Foundation is called back into. Completion itself is queued
        // to the MF IO queue so a callback that re-enters the stream (even a synchronous `Read`)
        // can never wait on the worker thread that is invoking it.
        let op = FinishOp { attrs: job.attrs, result: job.result, completion: staged.completion };
        let callback: IMFAsyncCallback = op.into();
        if unsafe { MFPutWorkItem(MFASYNC_CALLBACK_QUEUE_IO, &callback, None) }.is_err() {
            // If MF is already shutting down, still complete exactly once rather than leave the
            // caller waiting forever.
            let _ = unsafe { callback.Invoke(None) };
        }
        DIAG.read_finished();
    }

    fn serve_sync(&mut self, job: SyncJob) {
        let out: &mut [u8] = if job.len == 0 {
            &mut []
        } else {
            // SAFETY: the synchronous caller is blocked until `reply` arrives.
            unsafe { std::slice::from_raw_parts_mut(job.buf.0, job.len as usize) }
        };
        let staged = self.read_staged(&job.blocks, job.meta, out);
        let result = match staged.completion {
            Completion::Done(n) => Ok(n),
            Completion::Cancelled => Err(MF_E_OPERATION_CANCELLED.0),
            Completion::Closed => Err(MF_E_SHUTDOWN.0),
            Completion::Failed(code) => Err(code),
        };
        let _ = job.reply.send(result);
        DIAG.read_finished();
    }

    /// Prepare the next blocks. Stops between blocks as soon as a real read is queued, so the
    /// prefetch can never delay the request that playback is waiting for.
    fn serve_prefetch(&mut self, job: PrefetchJob, queue: &Queue) {
        {
            let g = job.blocks.lock();
            if g.closed || g.epoch != job.epoch {
                DIAG.note_stale();
                return;
            }
        }
        let mut work = ReadWork::default();
        for i in 0..job.count {
            if queue.has_priority() { break; }
            let index = job.from + i as u64;
            if index.saturating_mul(BLOCK as u64) >= job.len { break; }
            match self.fetch_block(&job.blocks, index, job.epoch, true, &mut work) {
                Ok(_) => {}
                Err(Completion::Cancelled) | Err(Completion::Closed) => {
                    DIAG.note_stale();
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

/// Final step of an asynchronous read, run on the Media Foundation IO queue. It only publishes the
/// status and byte count and invokes the caller's callback; no file I/O happens here. Keeping the
/// invoke off the I/O worker means a callback that re-enters the stream cannot deadlock it.
#[implement(IMFAsyncCallback)]
struct FinishOp {
    attrs: SendCom<IMFAttributes>,
    result: SendCom<IMFAsyncResult>,
    completion: Completion,
}

impl IMFAsyncCallback_Impl for FinishOp_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> Result<()> { Err(E_NOTIMPL.into()) }

    fn Invoke(&self, _presult: Option<&IMFAsyncResult>) -> Result<()> {
        let status = match self.completion {
            Completion::Done(n) => {
                let _ = unsafe { self.attrs.0.SetUINT32(&READ_LEN, n) };
                S_OK
            }
            Completion::Cancelled => MF_E_OPERATION_CANCELLED,
            Completion::Closed => MF_E_SHUTDOWN,
            Completion::Failed(code) => HRESULT(code),
        };
        let _ = unsafe { self.result.0.SetStatus(status) };
        let _ = unsafe { MFInvokeCallback(&self.result.0) };
        Ok(())
    }
}

/// Owns the worker thread handle and the queue. Dropping it stops the worker without ever blocking
/// teardown on a stalled disk read.
struct Io {
    queue: Arc<Queue>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Io {
    fn spawn(file: File, len: u64) -> Result<Io> {
        let queue = Arc::new(Queue::default());
        let worker_queue = queue.clone();
        let handle = std::thread::Builder::new()
            .name("njw-stream-io".into())
            .spawn(move || Worker::new(Some(file), len).run(worker_queue))
            .map_err(|_| Error::from(E_FAIL))?;
        DIAG.note_worker();
        Ok(Io { queue, worker: Mutex::new(Some(handle)) })
    }

    fn post(&self, job: Job) -> bool {
        // A panicked worker would otherwise leave the caller waiting forever; fail the request
        // instead. The handle lock is released before touching the queue.
        if let Ok(g) = self.worker.lock() {
            if let Some(h) = g.as_ref() {
                if h.is_finished() { return false; }
            }
        }
        self.queue.post(job)
    }
}

impl Drop for Io {
    fn drop(&mut self) {
        DIAG.drop_worker();
        self.queue.stop();
        // Detach instead of join: queued jobs still complete (they own their blocks and results),
        // but a stalled file read must not hold up shutdown.
        if let Ok(mut g) = self.worker.lock() { let _ = g.take(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A file of `len` bytes filled with 0xA5, removed by the caller.
    fn temp_file(len: usize) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("njw-cache-test-{}-{}.bin", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut f = File::create(&p).unwrap();
        f.write_all(&vec![0xA5u8; len]).unwrap();
        p
    }

    /// A cache and a worker over the same freshly opened handle, without any Media Foundation object.
    fn cluster(path: &Path, len: u64) -> (Blocks, Worker) {
        let blocks = Blocks::new(path, len);
        let worker = Worker::new(Some(File::open(path).unwrap()), len);
        (blocks, worker)
    }

    #[test]
    fn a_cancelled_read_touches_neither_the_buffer_nor_the_position() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let meta = blocks.lock().begin_read(1024).unwrap();
        let after_seek = blocks.lock().seek(0, 0, true).unwrap();
        let mut buf = [0xAAu8; 1024];
        let staged = worker.read_staged(&blocks, meta, &mut buf);
        assert_eq!(staged.completion, Completion::Cancelled);
        assert!(buf.iter().all(|&b| b == 0xAA), "a cancelled read must not write into the caller's buffer");
        assert_eq!(blocks.lock().pos, after_seek, "a cancelled read must not move the position");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_cancel_that_arrives_during_the_read_still_leaves_the_buffer_alone() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let meta = blocks.lock().begin_read(1024).unwrap();
        // Let the worker read into its staging buffer, then cancel before it publishes. Calling
        // read_into directly models the window: read_staged's final lock sees the newer epoch.
        {
            let mut work = ReadWork::default();
            let mut scratch = vec![0u8; 1024];
            assert_eq!(worker.read_into(&blocks, meta.start, &mut scratch, meta.epoch, &mut work), Completion::Done(1024));
            assert!(scratch.iter().all(|&b| b == 0xA5));
            blocks.lock().seek(0, 0, true).unwrap();
        }
        let mut buf = [0xAAu8; 1024];
        let staged = worker.read_staged(&blocks, meta, &mut buf);
        assert_eq!(staged.completion, Completion::Cancelled, "the stale generation must not be published");
        assert!(buf.iter().all(|&b| b == 0xAA));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_seek_without_the_cancel_flag_leaves_pending_reads_alone() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let meta = blocks.lock().begin_read(1024).unwrap();
        blocks.lock().seek(0, 0, false).unwrap();
        let mut buf = [0u8; 1024];
        assert_eq!(worker.read_staged(&blocks, meta, &mut buf).completion, Completion::Done(1024));
        assert!(buf.iter().all(|&b| b == 0xA5));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn close_cancels_pending_reads_and_rejects_new_ones() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let meta = blocks.lock().begin_read(1024).unwrap();
        blocks.lock().insert(BLOCKS as u64, Arc::from(vec![7u8; 8].into_boxed_slice()));
        assert_eq!(blocks.lock().ahead.len(), 1);
        assert!(blocks.lock().close());
        assert!(blocks.lock().ahead.is_empty(), "Close frees the transient window");
        let mut buf = [0xAAu8; 1024];
        assert_eq!(worker.read_staged(&blocks, meta, &mut buf).completion, Completion::Closed);
        assert!(buf.iter().all(|&b| b == 0xAA));
        assert!(blocks.lock().begin_read(16).is_err(), "a closed stream must not accept reads");
        assert!(blocks.lock().seek(0, 0, false).is_err(), "a closed stream must not seek");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn close_is_idempotent() {
        let p = temp_file(64);
        let (blocks, _worker) = cluster(&p, 64);
        assert!(blocks.lock().close());
        let epoch = blocks.lock().epoch;
        assert!(!blocks.lock().close());
        assert_eq!(blocks.lock().epoch, epoch, "a second Close must not cancel anything new");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn two_reads_reserve_disjoint_ranges_and_an_older_one_does_not_pull_the_position_back() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let (a, b) = {
            let mut g = blocks.lock();
            (g.begin_read(1024).unwrap(), g.begin_read(1024).unwrap())
        };
        assert_eq!((a.start, a.reserved_end), (0, 1024));
        assert_eq!((b.start, b.reserved_end), (1024, 2048));
        assert_eq!(blocks.lock().pos, 2048);
        let mut buf = [0u8; 1024];
        assert_eq!(worker.read_staged(&blocks, a, &mut buf).completion, Completion::Done(1024));
        assert_eq!(blocks.lock().pos, 2048, "the older read must not pull the position back");
        assert_eq!(worker.read_staged(&blocks, b, &mut buf).completion, Completion::Done(1024));
        assert_eq!(blocks.lock().pos, 2048);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn completions_may_arrive_out_of_order_without_corrupting_either_buffer() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let (a, b) = {
            let mut g = blocks.lock();
            (g.begin_read(1024).unwrap(), g.begin_read(1024).unwrap())
        };
        let mut second = [0u8; 1024];
        assert_eq!(worker.read_staged(&blocks, b, &mut second).completion, Completion::Done(1024));
        let mut first = [0u8; 1024];
        assert_eq!(worker.read_staged(&blocks, a, &mut first).completion, Completion::Done(1024));
        assert!(first.iter().all(|&x| x == 0xA5));
        assert!(second.iter().all(|&x| x == 0xA5));
        assert_eq!(blocks.lock().pos, 2048, "both reservations stay visible");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_short_read_at_the_end_settles_on_the_real_end() {
        let p = temp_file(300);
        let (blocks, mut worker) = cluster(&p, 300);
        let meta = blocks.lock().begin_read(4096).unwrap();
        assert_eq!(meta.reserved_end, 300);
        assert_eq!(blocks.lock().pos, 300);
        let mut buf = [0u8; 4096];
        assert_eq!(worker.read_staged(&blocks, meta, &mut buf).completion, Completion::Done(300));
        assert_eq!(blocks.lock().pos, 300);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_failed_read_does_not_move_the_position() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        // Shrink the file under the worker's open handle; the cached length is now wrong on purpose.
        File::options().write(true).open(&p).unwrap().set_len(0).unwrap();
        let meta = blocks.lock().begin_read(1024).unwrap();
        let mut buf = [0u8; 1024];
        assert!(matches!(worker.read_staged(&blocks, meta, &mut buf).completion, Completion::Failed(_)));
        assert_eq!(blocks.lock().pos, 1024, "a failed read keeps the reservation; the caller aborts");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_zero_length_read_is_a_success_and_leaves_the_buffer_alone() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let meta = blocks.lock().begin_read(0).unwrap();
        assert_eq!((meta.start, meta.reserved_end), (0, 0));
        assert_eq!(blocks.lock().pos, 0);
        let mut sentinel = [0x5Au8; 1];
        assert_eq!(worker.read_staged(&blocks, meta, &mut sentinel[..0]).completion, Completion::Done(0));
        assert_eq!(sentinel[0], 0x5A);
        assert_eq!(blocks.lock().pos, 0);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_read_that_could_not_be_queued_gives_its_reservation_back() {
        let p = temp_file(4096);
        let (blocks, _worker) = cluster(&p, 4096);
        let meta = blocks.lock().begin_read(1024).unwrap();
        blocks.lock().abort_begin(meta);
        assert_eq!(blocks.lock().pos, 0);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn seek_rejects_negative_targets_and_unknown_origins() {
        let p = temp_file(4096);
        let (blocks, _worker) = cluster(&p, 4096);
        assert!(blocks.lock().seek(1, -1, false).is_err());
        assert!(blocks.lock().seek(2, 0, false).is_err());
        assert!(blocks.lock().seek(0, i64::MAX, false).is_ok());
        assert_eq!(blocks.lock().pos, 4096, "seeking past the end clamps to the length");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn the_read_breakdown_separates_cache_hits_from_file_reads() {
        let p = temp_file(4096);
        let (blocks, mut worker) = cluster(&p, 4096);
        let a = blocks.lock().begin_read(1024).unwrap();
        let mut buf = [0u8; 1024];
        let first = worker.read_staged(&blocks, a, &mut buf);
        assert_eq!(first.completion, Completion::Done(1024));
        assert_eq!(first.work.file_calls, 1, "the first read loads the block from the file");
        assert_eq!(first.work.block_misses, 1);
        assert_eq!(first.work.block_hits, 0);
        assert_eq!(first.work.file_bytes, 4096, "the whole 4 KiB file is one short block");

        let b = blocks.lock().begin_read(1024).unwrap();
        let second = worker.read_staged(&blocks, b, &mut buf);
        assert_eq!(second.completion, Completion::Done(1024));
        assert_eq!(second.work.file_calls, 0, "the pinned block serves the second read");
        assert_eq!(second.work.block_hits, 1);
        assert_eq!(second.work.block_misses, 0);
        assert_eq!(second.work.file_bytes, 0);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_read_in_a_second_block_loads_that_block_from_the_file() {
        // Each cache block is 1 MiB; reading from the second block must load it, not reuse block 0.
        let p = temp_file(BLOCK + 4096);
        let (blocks, mut worker) = cluster(&p, (BLOCK + 4096) as u64);
        blocks.lock().seek(0, BLOCK as i64, false).unwrap();
        let meta = blocks.lock().begin_read(1024).unwrap();
        let mut buf = [0u8; 1024];
        let staged = worker.read_staged(&blocks, meta, &mut buf);
        assert_eq!(staged.completion, Completion::Done(1024));
        assert_eq!(staged.work.block_misses, 1, "block 1 was not cached yet");
        assert_eq!(staged.work.file_calls, 1);
        assert_eq!(staged.work.file_bytes, 4096, "block 1 is the short tail");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn reads_past_the_pinned_prefix_use_the_transient_window() {
        // The worker fills a full block at a time, including past `CAP`; the window keeps it for the
        // next sequential request instead of reading the same disk range twice.
        let base = BLOCKS as u64 * BLOCK as u64;
        let len = base + 2 * BLOCK as u64;
        let p = temp_file(len as usize);
        let (blocks, mut worker) = cluster(&p, len);
        blocks.lock().seek(0, base as i64, false).unwrap();
        let a = blocks.lock().begin_read(1024).unwrap();
        let mut buf = [0u8; 1024];
        let first = worker.read_staged(&blocks, a, &mut buf);
        assert_eq!(first.completion, Completion::Done(1024));
        assert_eq!(first.work.ahead_hits, 0, "the first tail block comes from the file");
        assert_eq!(blocks.lock().ahead.len(), 1);
        let second = blocks.lock().begin_read(1024).unwrap();
        let again = worker.read_staged(&blocks, second, &mut buf);
        assert_eq!(again.completion, Completion::Done(1024));
        assert_eq!(again.work.ahead_hits, 1, "the same tail block is served from the window");
        assert_eq!(again.work.file_calls, 0);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn the_transient_window_evicts_oldest_and_stays_bounded() {
        let p = temp_file(64);
        let blocks = Blocks::new(&p, 64);
        let base = BLOCKS as u64;
        for i in 0..(AHEAD_BLOCKS as u64 + 2) {
            let data: Arc<[u8]> = Arc::from(vec![i as u8; 8].into_boxed_slice());
            blocks.lock().insert(base + i, data);
        }
        let g = blocks.lock();
        assert_eq!(g.ahead.len(), AHEAD_BLOCKS);
        assert!(g.cached(base).is_none(), "the oldest transient block is dropped");
        assert!(g.cached(base + 1).is_none());
        assert_eq!(g.cached(base + AHEAD_BLOCKS as u64 + 1).unwrap()[0], (AHEAD_BLOCKS + 1) as u8);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_cancelling_seek_drops_the_transient_window() {
        let p = temp_file(64);
        let blocks = Blocks::new(&p, 64);
        blocks.lock().insert(BLOCKS as u64, Arc::from(vec![1u8; 8].into_boxed_slice()));
        assert_eq!(blocks.lock().ahead.len(), 1);
        blocks.lock().seek(0, 0, true).unwrap();
        assert!(blocks.lock().ahead.is_empty(), "a cancel frees the read-ahead window");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn attach_keeps_the_blocks_and_reopens_after_close() {
        let p = temp_file(4096);
        let (first, handle) = open(&p).unwrap();
        let mut buf = [0u8; 1024];
        assert_eq!(handle.shared.read_sync(&mut buf).unwrap(), 1024);
        assert!(handle.shared.lock().blocks[0].is_some(), "the first read fills block 0");
        handle.shared.close();
        assert!(handle.shared.read_sync(&mut buf).is_err(), "a closed stream does not read");
        let (second, handle2) = attach(&p, Some(&handle)).unwrap();
        {
            let g = handle2.shared.lock();
            assert!(!g.closed, "attach reopens the stream");
            assert_eq!(g.pos, 0, "a new engine starts from the beginning");
            assert!(g.blocks[0].is_some(), "the cached block survived Close");
        }
        assert_eq!(handle2.shared.read_sync(&mut buf).unwrap(), 1024);
        assert!(buf.iter().all(|&b| b == 0xA5));
        drop(first);
        drop(second);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn queue_priority_and_bounds_prefer_real_work_over_read_ahead() {
        let p = temp_file(1);
        let blocks = Arc::new(Blocks::new(&p, 1));
        let q = Queue::default();
        let prefetch = || Job::Prefetch(PrefetchJob {
            blocks: blocks.clone(), from: 0, count: 1, epoch: 0, len: 1,
        });
        assert!(q.post(prefetch()));
        assert!(q.post(Job::Close));
        assert!(matches!(q.next(), Some(Job::Close)), "control work overtakes read-ahead");
        assert!(matches!(q.next(), Some(Job::Prefetch(_))));
        q.stop();
        assert!(q.next().is_none());
        assert!(!q.post(prefetch()), "a stopped queue accepts nothing");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn queue_rejects_prefetch_overflow_without_losing_a_read_slot() {
        let p = temp_file(1);
        let blocks = Arc::new(Blocks::new(&p, 1));
        let q = Queue::default();
        for _ in 0..MAX_QUEUE {
            assert!(q.post(Job::Prefetch(PrefetchJob {
                blocks: blocks.clone(), from: 0, count: 1, epoch: 0, len: 1,
            })));
        }
        assert!(!q.post(Job::Prefetch(PrefetchJob {
            blocks: blocks.clone(), from: 0, count: 1, epoch: 0, len: 1,
        })), "the queue is bounded");
        q.stop();
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn the_summary_formats_maxima_and_never_a_path() {
        let s = StreamStats {
            reads: 3,
            cache_hits: 2,
            cache_misses: 1,
            failed: 0,
            cancelled: 0,
            stale: 4,
            file_bytes: 1024 * 1024,
            prefetch_blocks: 2,
            prefetch_bytes: 2 * 1024 * 1024,
            queue_max: 5,
            wait_max_us: 1_500,
            lock_wait_max_us: 200,
            hold_max_us: 300,
            seek_max_us: 40,
            file_max_us: 900,
            total_max_us: 1_800,
        };
        let line = format_summary(&s);
        assert!(line.contains("reads=3"));
        assert!(line.contains("hit=2"));
        assert!(line.contains("miss=1"));
        assert!(line.contains("stale=4"));
        assert!(line.contains("prefetch=2.0MiB"));
        assert!(line.contains("qmax=5"));
        assert!(line.contains("max wait=1.50"));
        assert!(line.contains("total=1.80"));
        assert!(!line.contains(":\\"), "a summary must not contain a path: {line}");
    }

    #[test]
    fn the_detailed_line_keeps_the_old_columns_and_adds_the_breakdown() {
        let work = ReadWork {
            seek: Duration::from_millis(1),
            file_read: Duration::from_millis(3),
            file_calls: 1,
            file_bytes: 4096,
            block_hits: 0,
            block_misses: 1,
            ahead_hits: 0,
        };
        let sample = ReadSample {
            start: 1024,
            requested: 4096,
            file_len: 99_999,
            waiting: Duration::from_millis(2),
            io: Duration::from_millis(4),
            lock_wait: Duration::from_millis(1),
            hold: Duration::from_millis(3),
            total: Duration::from_millis(6),
            work,
        };
        let line = format_read(&sample, "4096");
        assert!(line.contains("offset=1024"));
        assert!(line.contains("requested=4096"));
        assert!(line.contains("size=99999"));
        assert!(line.contains("wait=2 ms"));
        assert!(line.contains("io=4 ms"));
        assert!(line.contains("total=6 ms"));
        assert!(line.contains("lock_wait=1.00"));
        assert!(line.contains("file_read=3.00"));
        assert!(line.contains("hits=0"));
        assert!(line.contains("misses=1"));
        assert!(line.contains("ahead=0"));
        assert!(line.contains("file_reads=1"));
    }

    #[test]
    fn a_short_part_is_not_a_slow_read_below_the_thresholds() {
        // The threshold decision is pure so the log policy can be tested without I/O.
        let work = ReadWork { seek: Duration::from_millis(1), file_read: Duration::from_millis(1), ..ReadWork::default() };
        let waiting = Duration::ZERO;
        let lock_wait = Duration::from_millis(1);
        let hold = Duration::from_millis(1);
        let slow_part = waiting >= SLOW_PART
            || lock_wait >= SLOW_PART
            || hold >= SLOW_PART
            || work.seek >= SLOW_PART
            || work.file_read >= SLOW_PART;
        assert!(!slow_part, "parts under SLOW_PART stay out of the log");
        assert!(SLOW_PART < SLOW_READ, "the part threshold catches what the total threshold misses");
    }

    #[test]
    fn resident_bytes_show_the_pinned_prefix_and_shrink_on_clear() {
        let p = temp_file(64);
        let blocks = Blocks::new(&p, 64);
        for i in 0..(BLOCKS as u64 + AHEAD_BLOCKS as u64 + 2) {
            let data: Arc<[u8]> = Arc::from(vec![0u8; 8].into_boxed_slice());
            blocks.lock().insert(i, data);
        }
        {
            let g = blocks.lock();
            assert_eq!(g.blocks.len(), BLOCKS, "the pinned prefix never grows past CAP");
            assert_eq!(g.ahead.len(), AHEAD_BLOCKS, "the transient window stays bounded");
            let (pinned, ahead) = g.resident();
            assert_eq!(pinned, BLOCKS as u64 * 8, "only the pinned prefix counts as pinned");
            assert_eq!(ahead, AHEAD_BLOCKS as u64 * 8, "only live window blocks are resident");
        }
        blocks.lock().clear_ahead();
        assert_eq!(blocks.lock().resident().1, 0, "a clear frees the transient window");
        blocks.lock().clear_pinned();
        assert_eq!(blocks.lock().resident(), (0, 0), "a clear frees the pinned prefix");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn close_and_install_release_the_retained_staging_buffer() {
        let p = temp_file(64);
        let mut worker = Worker::new(Some(File::open(&p).unwrap()), 64);
        worker.scratch = vec![0u8; 4096];
        worker.drop_scratch();
        assert_eq!(worker.scratch.capacity(), 0, "Close/Install must return staging memory");
        // A later small read still works and can retain a fresh, small buffer.
        let blocks = Blocks::new(&p, 64);
        let meta = blocks.lock().begin_read(16).unwrap();
        let mut out = [0u8; 16];
        assert_eq!(worker.read_staged(&blocks, meta, &mut out).completion, Completion::Done(16));
        assert!(worker.scratch.capacity() >= 16);
        assert!(worker.scratch.capacity() <= SCRATCH_MAX);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn reads_larger_than_the_scratch_cap_are_not_retained() {
        let p = temp_file(SCRATCH_MAX + 4096);
        let mut worker = Worker::new(Some(File::open(&p).unwrap()), (SCRATCH_MAX + 4096) as u64);
        let blocks = Blocks::new(&p, (SCRATCH_MAX + 4096) as u64);
        let meta = blocks.lock().begin_read(SCRATCH_MAX as u32 + 1024).unwrap();
        let mut out = vec![0u8; SCRATCH_MAX + 1024];
        assert_eq!(
            worker.read_staged(&blocks, meta, &mut out).completion,
            Completion::Done(SCRATCH_MAX as u32 + 1024)
        );
        assert_eq!(worker.scratch.capacity(), 0, "an oversized read must not pin its temporary buffer");
        let _ = std::fs::remove_file(p);
    }
}
