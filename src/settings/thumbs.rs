//! Thumbnails from the Windows shell (so videos need no decoder here), cached as PNG, sent to the page as data URLs.
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use windows::core::*;
use windows::Win32::Foundation::{E_FAIL, GENERIC_WRITE, HWND, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

pub fn cache_dir() -> PathBuf { crate::install::dir().join("thumbs") }

/// How many thumbnail requests may wait at once. A fast scroll can outrun the worker; the queue
/// keeps the newest work instead of letting a backlog grow without bound.
pub const QUEUE_CAP: usize = 128;

/// Requests from the page to the one thumbnail worker. Visible cards go before prefetch,
/// duplicates collapse (including a picture the worker is already generating), and a card that
/// scrolled away is dropped before it costs a shell round-trip.
pub struct Queue {
    cap: usize,
    cv: Condvar,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    visible: VecDeque<PathBuf>,
    prefetch: VecDeque<PathBuf>,
    queued: HashMap<PathBuf, bool>,
    /// The picture the single worker is generating right now. It has left `queued`, so without
    /// this a scroll-back would enqueue the same path a second time while the first is in flight.
    active: Option<PathBuf>,
}

impl State {
    fn pop(&mut self) -> Option<PathBuf> {
        let p = self.visible.pop_front().or_else(|| self.prefetch.pop_front())?;
        self.queued.remove(&p);
        self.active = Some(p.clone());
        Some(p)
    }
}

impl Queue {
    pub fn new(cap: usize) -> Self {
        Self { cap, cv: Condvar::new(), state: Mutex::new(State::default()) }
    }

    /// `visible` marks a card on screen right now; the rest are prefetch.
    ///
    /// Overflow policy, explicit on purpose:
    /// - a duplicate of waiting *or currently generating* work is ignored;
    /// - a visible request never gets lost: if the cap is full of prefetch, the oldest prefetch is
    ///   dropped to make room; if every queued request is visible, the new visible one is accepted
    ///   above the cap. Visible work is bounded in practice by the mounted grid (one screen plus
    ///   one spare row), so going over the cap here is cheap and safe;
    /// - a prefetch request when the cap is full is dropped, because prefetch is speculative.
    pub fn request(&self, path: PathBuf, visible: bool) {
        let mut st = self.state.lock().unwrap();
        if st.active.as_ref() == Some(&path) {   // the worker already has this picture
            return;
        }
        if let Some(&was_visible) = st.queued.get(&path) {
            if visible && !was_visible {           // still waiting: move it ahead of prefetch
                st.prefetch.retain(|p| p != &path);
                st.visible.push_back(path.clone());
                st.queued.insert(path, true);
            }
            return;
        }
        if st.queued.len() >= self.cap {
            if !visible { return; }                 // speculative work never displaces anything
            match st.prefetch.pop_front() {
                Some(old) => { st.queued.remove(&old); }   // oldest invisible card goes first
                None => {}                          // all slots are visible: keep every one
            }
        }
        if visible { st.visible.push_back(path.clone()); } else { st.prefetch.push_back(path.clone()); }
        st.queued.insert(path, visible);
        drop(st);
        self.cv.notify_one();
    }

    /// The page no longer needs this picture (the card left the viewport or the list changed).
    /// A request the worker already took is not "waiting": it finishes, its result is delivered,
    /// and `finish` releases the duplicate guard. Waiting work is removed at once and can be
    /// requested again immediately (scrolling back).
    pub fn cancel(&self, path: &Path) {
        let mut st = self.state.lock().unwrap();
        if st.queued.remove(path).is_some() {
            st.visible.retain(|p| p != path);
            st.prefetch.retain(|p| p != path);
        }
    }

    /// Worker: the picture is generated and sent; the same path may be queued again from now on.
    pub fn finish(&self, path: &Path) {
        let mut st = self.state.lock().unwrap();
        if st.active.as_deref() == Some(path) {
            st.active = None;
        }
    }

    /// Worker: block until a request arrives. The worker lives as long as the process.
    pub fn next(&self) -> Option<PathBuf> {
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(p) = st.pop() { return Some(p); }
            st = self.cv.wait(st).unwrap();
        }
    }

    /// Take the next request without blocking (the worker's step, used by tests).
    #[cfg(test)]
    fn try_next(&self) -> Option<PathBuf> { self.state.lock().unwrap().pop() }

    /// Waiting and active counts, so tests can assert the duplicate guard without popping.
    #[cfg(test)]
    fn snapshot(&self) -> (usize, usize, Option<PathBuf>) {
        let st = self.state.lock().unwrap();
        (st.visible.len(), st.prefetch.len(), st.active.clone())
    }
}

fn cache_file(dir: &Path, src: &Path) -> Option<PathBuf> {
    let m = std::fs::metadata(src).ok()?;
    let secs = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (src.to_string_lossy().to_lowercase(), secs, m.len()).hash(&mut h);
    Some(dir.join(format!("{:016x}.png", h.finish())))
}

/// PNG data URL of `src`'s thumbnail, from the cache when present. None = no thumbnail available.
pub fn data_url(dir: &Path, src: &Path) -> Option<String> {
    let cf = cache_file(dir, src)?;
    if !cf.is_file() {
        let _ = std::fs::create_dir_all(dir);
        let tmp = cf.with_extension("tmp");
        let ok = unsafe { shell_bitmap(src).and_then(|b| { let r = save_png(b, &tmp); let _ = DeleteObject(b); r }) };
        if ok.is_err() || std::fs::rename(&tmp, &cf).is_err() { let _ = std::fs::remove_file(&tmp); return None; }
    }
    Some(format!("data:image/png;base64,{}", base64(&std::fs::read(cf).ok()?)))
}

unsafe fn shell_bitmap(src: &Path) -> Result<HBITMAP> {
    let f: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(src.as_os_str()), None)?;
    f.GetImage(SIZE { cx: 256, cy: 144 }, SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY)
}

unsafe fn save_png(bmp: HBITMAP, dest: &Path) -> Result<()> {
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let src = wic.CreateBitmapFromHBITMAP(bmp, None, WICBitmapIgnoreAlpha)?;
    let src: IWICBitmapSource = src.cast()?;
    encode_png(&wic, &src, dest)
}

/// Aspect-preserving fit inside the box, capped at the source size (a small preview is not
/// blurred by enlargement).
fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let fit = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    (((w as f64 * fit).round() as u32).max(1), ((h as f64 * fit).round() as u32).max(1))
}

/// A still image from memory, scaled down to fit `max_w`×`max_h` (aspect kept, never enlarged)
/// and encoded as JPEG. Used for Workshop card previews so the page never holds a full-size
/// picture; the same small data URL also serves the details dialog.
pub fn scaled_preview(bytes: &[u8], max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let (sw, sh) = fit_size(w, h, max_w, max_h);
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeFant).ok()?;
        let src: IWICBitmapSource = scaler.cast().ok()?;
        let dest = std::env::temp_dir().join(format!(
            "njw-ws-preview-{}-{}.jpg",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let ok = encode_image(&wic, &src, &dest, &GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR);
        let out = if ok.is_ok() { std::fs::read(&dest).ok() } else { None };
        let _ = std::fs::remove_file(&dest);
        out
    }
}

unsafe fn encode_png(wic: &IWICImagingFactory, src: &IWICBitmapSource, dest: &Path) -> Result<()> {
    encode_image(wic, src, dest, &GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGR)
}

unsafe fn encode_image(wic: &IWICImagingFactory, src: &IWICBitmapSource, dest: &Path, container: &GUID, format: GUID) -> Result<()> {
    let (mut w, mut h) = (0u32, 0u32);
    src.GetSize(&mut w, &mut h)?;
    let stream = wic.CreateStream()?;
    stream.InitializeFromFilename(&HSTRING::from(dest.as_os_str()), GENERIC_WRITE.0)?;
    let enc = wic.CreateEncoder(container, std::ptr::null())?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
    let (mut frame, mut props) = (None, None);
    enc.CreateNewFrame(&mut frame, &mut props)?;
    let frame = frame.ok_or_else(|| Error::from(E_FAIL))?;
    frame.Initialize(props.as_ref())?;
    frame.SetSize(w, h)?;
    let mut pf = format;
    frame.SetPixelFormat(&mut pf)?;
    frame.WriteSource(src, std::ptr::null())?;
    frame.Commit()?;
    enc.Commit()
}

/// Dev/test only: save a picture of a window (used for the measurement screenshots).
pub fn shot_window(hwnd: HWND, dest: &Path) -> Result<()> {
    unsafe {
        let mut r = Default::default();
        GetWindowRect(hwnd, &mut r)?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(dc, bmp);
        let _ = PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(2)); // 2 = PW_RENDERFULLCONTENT (captures WebView2)
        SelectObject(dc, old);
        let res = save_png(bmp, dest);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        res
    }
}

pub fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(b.len() / 3 * 4 + 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn queue_serves_visible_cards_before_prefetch() {
        let q = Queue::new(8);
        q.request(PathBuf::from("a.jpg"), false);
        q.request(PathBuf::from("b.jpg"), false);
        q.request(PathBuf::from("c.jpg"), true);
        assert_eq!(q.try_next(), Some(PathBuf::from("c.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("b.jpg")));
        assert_eq!(q.try_next(), None);
    }

    #[test]
    fn duplicate_request_is_queued_once_and_can_be_promoted() {
        let q = Queue::new(8);
        q.request(PathBuf::from("a.jpg"), false);
        q.request(PathBuf::from("b.jpg"), false);
        q.request(PathBuf::from("a.jpg"), false);  // already waiting: no second copy
        q.request(PathBuf::from("a.jpg"), true);   // scrolled into view: run it first
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("b.jpg")));
        assert_eq!(q.try_next(), None);
    }

    #[test]
    fn full_queue_keeps_visible_cards_and_drops_prefetch() {
        let q = Queue::new(2);
        q.request(PathBuf::from("v1.jpg"), true);
        q.request(PathBuf::from("p1.jpg"), false);
        q.request(PathBuf::from("p2.jpg"), false); // no room: a prefetch request is skipped
        q.request(PathBuf::from("v2.jpg"), true);  // makes room by dropping the oldest prefetch
        assert_eq!(q.try_next(), Some(PathBuf::from("v1.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("v2.jpg")));
        assert_eq!(q.try_next(), None);
    }

    #[test]
    fn cancel_removes_a_waiting_request_and_allows_it_again() {
        let q = Queue::new(4);
        q.request(PathBuf::from("a.jpg"), true);
        q.request(PathBuf::from("b.jpg"), false);
        q.cancel(Path::new("a.jpg"));
        assert_eq!(q.try_next(), Some(PathBuf::from("b.jpg")));
        assert_eq!(q.try_next(), None);
        q.request(PathBuf::from("a.jpg"), true);   // scrolling back asks again after a cancel
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));
    }

    #[test]
    fn a_picture_the_worker_is_generating_is_not_queued_twice() {
        let q = Queue::new(8);
        q.request(PathBuf::from("a.jpg"), true);
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));   // now active
        q.request(PathBuf::from("a.jpg"), true);                  // scroll back while in flight
        q.request(PathBuf::from("a.jpg"), false);
        assert_eq!(q.try_next(), None, "one active request, no duplicate behind it");
        q.finish(Path::new("a.jpg"));
        q.request(PathBuf::from("a.jpg"), true);                  // after the result, ask again is fine
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));
        assert_eq!(q.try_next(), None);
    }

    #[test]
    fn finishing_a_different_path_keeps_the_active_guard() {
        let q = Queue::new(8);
        q.request(PathBuf::from("a.jpg"), true);
        q.request(PathBuf::from("b.jpg"), true);
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));
        q.finish(Path::new("b.jpg"));                            // not the active one
        assert_eq!(q.snapshot().2, Some(PathBuf::from("a.jpg")));
        q.request(PathBuf::from("a.jpg"), true);                 // still suppressed
        assert_eq!(q.snapshot(), (1, 0, Some(PathBuf::from("a.jpg"))));
        q.finish(Path::new("a.jpg"));
        q.request(PathBuf::from("a.jpg"), true);
        assert_eq!(q.try_next(), Some(PathBuf::from("b.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("a.jpg")));
        assert_eq!(q.try_next(), None);
    }

    #[test]
    fn a_canceled_prefetch_request_is_not_left_waiting() {
        let q = Queue::new(4);
        q.request(PathBuf::from("p1.jpg"), false);
        q.request(PathBuf::from("p2.jpg"), false);
        q.cancel(Path::new("p1.jpg"));
        q.request(PathBuf::from("p2.jpg"), false);                // duplicate of the survivor
        assert_eq!(q.try_next(), Some(PathBuf::from("p2.jpg")));
        assert_eq!(q.try_next(), None);
        q.request(PathBuf::from("p1.jpg"), true);                 // canceled work can come back
        assert_eq!(q.try_next(), Some(PathBuf::from("p1.jpg")));
    }

    #[test]
    fn overflow_drops_prefetch_but_never_a_visible_card() {
        let q = Queue::new(4);
        q.request(PathBuf::from("p1.jpg"), false);
        q.request(PathBuf::from("p2.jpg"), false);
        q.request(PathBuf::from("v1.jpg"), true);
        q.request(PathBuf::from("v2.jpg"), true);
        q.request(PathBuf::from("p3.jpg"), false);                // full: speculative work is skipped
        q.request(PathBuf::from("v3.jpg"), true);                 // makes room from the oldest prefetch
        q.request(PathBuf::from("v4.jpg"), true);                 // one more visible: never dropped
        assert_eq!(q.snapshot(), (4, 0, None), "five visible requests, four slots, none lost");
        assert_eq!(q.try_next(), Some(PathBuf::from("v1.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("v2.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("v3.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("v4.jpg")));
        assert_eq!(q.try_next(), None, "p1 and p2 made room for visible cards; p3 was skipped");
    }

    #[test]
    fn a_visible_request_promoted_from_prefetch_keeps_one_copy() {
        let q = Queue::new(4);
        q.request(PathBuf::from("p1.jpg"), false);
        q.request(PathBuf::from("p2.jpg"), false);
        q.request(PathBuf::from("p1.jpg"), true);                 // promote, not a second copy
        q.request(PathBuf::from("p1.jpg"), true);                 // repeated visible ask is a no-op
        assert_eq!(q.try_next(), Some(PathBuf::from("p1.jpg")));
        assert_eq!(q.try_next(), Some(PathBuf::from("p2.jpg")));
        assert_eq!(q.try_next(), None);
    }

    #[test]
    fn preview_fit_keeps_aspect_and_never_upscales() {
        assert_eq!(fit_size(1920, 1080, 384, 216), (384, 216));
        assert_eq!(fit_size(400, 400, 384, 216), (216, 216));
        assert_eq!(fit_size(100, 50, 384, 216), (100, 50));
        assert_eq!(fit_size(1, 1, 384, 216), (1, 1));
    }

    #[test]
    fn a_card_preview_is_scaled_and_encoded_as_jpeg() {
        let (w, h) = (8u32, 8u32);
        let row = (w * 3 + 3) & !3;
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(54 + row * h).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&(w as i32).to_le_bytes());
        bmp.extend_from_slice(&(h as i32).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&(row * h).to_le_bytes());
        bmp.extend_from_slice(&2835i32.to_le_bytes());
        bmp.extend_from_slice(&2835i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        for y in 0..h {
            for x in 0..w {
                bmp.extend_from_slice(&[(x * 30) as u8, (y * 30) as u8, 180]);
            }
            bmp.extend(std::iter::repeat(0).take((row - w * 3) as usize));
        }
        unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
        let jpg = scaled_preview(&bmp, 4, 4).expect("WIC decodes the bitmap");
        assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]), "a JPEG, not the original bitmap");
        assert!(jpg.len() > 100);
    }

    /// Real shell thumbnail of a real library picture, then served from the cache.
    #[test]
    fn thumbnail_of_a_picture_is_cached() {
        let pics = PathBuf::from(std::env::var_os("USERPROFILE").unwrap()).join("Pictures").join("NJ-Wallpaper").join("Meadow.jpg");
        if !pics.is_file() { return; } // machine without the sample library
        unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
        let dir = std::env::temp_dir().join(format!("njw-thumbs-{}", std::process::id()));
        let a = data_url(&dir, &pics).expect("thumbnail");
        assert!(a.starts_with("data:image/png;base64,iVBOR") && a.len() > 2000);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(data_url(&dir, &pics).unwrap(), a);
    }
}
