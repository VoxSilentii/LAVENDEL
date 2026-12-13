//! A single startup frame per video + geometry, saved from the previous run.
//!
//! Two on-disk forms share the `.lwf` name and a 64-byte header:
//! - `LWF1` (version 1): raw tightly packed BGRA. Still read so an update keeps the cache the
//!   previous version wrote.
//! - `LWF2` (version 2): one WIC JPEG payload. It is decoded by the background preload worker into
//!   the same tightly packed BGRA the raw form stored; the header still describes the decoded
//!   width, height, stride and key. JPEG keeps a 2560x1440 frame near 1 MB instead of 14 MB.
//!
//! The cache is only ever shown while Media Foundation is still creating its engine; the first
//! real frame replaces it. It is never a replacement for the media pipeline.
//!
//! Everything that can make the saved pixels wrong is part of the key: schema version, canonical
//! path, size, mtime, Windows file identity, buffer size, monitor and the full fit description.
//! A changed file, a changed fit, a moved monitor or a corrupted/partial file therefore misses.
//! Every failure is a silent fallback to the normal startup path.
use crate::media::fit::FitOpts;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use windows::core::{GUID, PWSTR, VARIANT};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, IPropertyBag2, PROPBAG2};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    STATFLAG_NONAME, STREAM_SEEK_SET, STGC_DEFAULT,
};
use windows::Win32::System::Variant::VT_R4;

const MAGIC_RAW: &[u8; 4] = b"LWF1";
const MAGIC_JPEG: &[u8; 4] = b"LWF2";
const VERSION_RAW: u32 = 1;
const VERSION_JPEG: u32 = 2;
const HEADER_LEN: u32 = 64;
/// Bump when the key layout or the pixel interpretation changes.
const SCHEMA: u32 = 1;
const MAX_DIM: u32 = 16_384;
/// One frame's upper bound (4K BGRA is ~33 MiB; this leaves room for 8K).
pub const MAX_FRAME_BYTES: u64 = 256 * 1024 * 1024;
/// A written JPEG is expected to stay far below this. It only bounds what a reader may allocate
/// for compressed input, so a damaged header cannot turn into a huge allocation.
const MAX_COMPRESSED_BYTES: u64 = 16 * 1024 * 1024;
/// WIC JPEG quality (0..1). Good for a temporary first image, small enough for a fast read.
const JPEG_QUALITY: f32 = 0.8;
const MAX_CACHE_FILES: usize = 24;
const MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;
/// The dedicated first-frame entries are pruned under their own limits, so their presence never
/// shortens the ordinary rolling cache's history.
const MAX_FIRST_FILES: usize = 24;
const MAX_FIRST_BYTES: u64 = 128 * 1024 * 1024;

/// Which startup preview an entry belongs to. The discriminator is part of the key, and each kind
/// also has its own file prefix, so the first-frame entry can never overwrite or be read as the
/// ordinary rolling frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheKind {
    Rolling,
    First,
}

/// Metadata read once before the player exists. `volume` + `index` come from the Windows file
/// identity, which is stronger than a path + timestamp alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceMeta {
    pub size: u64,
    pub mtime_ns: u128,
    pub volume: u32,
    pub index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load {
    Hit(Frame),
    Miss,
    Invalid(&'static str),
}

fn enabled() -> bool {
    std::env::var_os("NJW_NO_FRAME_CACHE").is_none()
}

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("NJW_CACHE_DIR") {
        return PathBuf::from(d);
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("NJ-Wallpaper")
        .join("frame-cache")
}

/// Read path metadata and the Windows file identity. A missing or unreadable file is `None`, so
/// a deleted wallpaper can never show its old cache.
pub fn source_meta(path: &Path) -> Option<SourceMeta> {
    let md = fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?;
    let mtime_ns = mtime.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    let (volume, index) = file_identity(path).unwrap_or((0, 0));
    Some(SourceMeta { size: md.len(), mtime_ns, volume, index })
}

#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let f = fs::File::open(path).ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        let h = HANDLE(f.as_raw_handle() as *mut std::ffi::c_void);
        GetFileInformationByHandle(h, &mut info).ok()?;
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some((info.dwVolumeSerialNumber, index))
}

#[cfg(not(windows))]
fn file_identity(_path: &Path) -> Option<(u32, u64)> {
    None
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Stable description of everything that changes the composed pixels. `Debug` is used for the
/// plain enums; it is deterministic for the same binary and the schema version guards a change.
fn fit_descriptor(o: &FitOpts) -> String {
    let span = o
        .span
        .map(|s| format!("{}x{}@{},{}", s.virt.0, s.virt.1, s.off.0, s.off.1))
        .unwrap_or_else(|| "none".into());
    format!(
        "{:?};{:?};{};{:02x}{:02x}{:02x};{};{:.6};{}",
        o.fit, o.anchor, o.zoom, o.bg[0], o.bg[1], o.bg[2], o.blur, o.scale, span
    )
}

/// The cache key. It is a hash, not a file name, so no path or personal text is stored in a name.
/// The rolling form is byte-for-byte the pre-P3 key, so caches written by older versions keep
/// hitting; the first-frame form adds a discriminator line before the same description.
pub fn key(
    path: &Path,
    meta: &SourceMeta,
    width: u32,
    height: u32,
    monitor: &str,
    fit: &FitOpts,
) -> u64 {
    key_with(CacheKind::Rolling, path, meta, width, height, monitor, fit)
}

/// The dedicated first-frame key: same inputs, distinct discriminator.
pub fn first_key(
    path: &Path,
    meta: &SourceMeta,
    width: u32,
    height: u32,
    monitor: &str,
    fit: &FitOpts,
) -> u64 {
    key_with(CacheKind::First, path, meta, width, height, monitor, fit)
}

fn key_with(
    kind: CacheKind,
    path: &Path,
    meta: &SourceMeta,
    width: u32,
    height: u32,
    monitor: &str,
    fit: &FitOpts,
) -> u64 {
    let path = path.to_string_lossy().replace('/', "\\").to_lowercase();
    let desc = format!(
        "schema={SCHEMA}\npath={path}\nsize={}\nmtime={}\nvolume={}\nindex={}\nwidth={width}\nheight={height}\nmonitor={monitor}\nfit={}\n",
        meta.size,
        meta.mtime_ns,
        meta.volume,
        meta.index,
        fit_descriptor(fit)
    );
    match kind {
        CacheKind::Rolling => fnv1a(desc.as_bytes()),
        CacheKind::First => fnv1a(format!("kind=first\n{desc}").as_bytes()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Raw,
    Jpeg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    version: u32,
    width: u32,
    height: u32,
    stride: u32,
    key: u64,
    payload_len: u64,
    checksum: u64,
}

fn encode_header(kind: Kind, h: &Header) -> [u8; HEADER_LEN as usize] {
    let mut b = [0u8; HEADER_LEN as usize];
    let magic = match kind {
        Kind::Raw => MAGIC_RAW,
        Kind::Jpeg => MAGIC_JPEG,
    };
    b[0..4].copy_from_slice(magic);
    b[4..8].copy_from_slice(&h.version.to_le_bytes());
    b[8..12].copy_from_slice(&HEADER_LEN.to_le_bytes());
    b[12..16].copy_from_slice(&h.width.to_le_bytes());
    b[16..20].copy_from_slice(&h.height.to_le_bytes());
    b[20..24].copy_from_slice(&h.stride.to_le_bytes());
    b[24..32].copy_from_slice(&h.key.to_le_bytes());
    b[32..40].copy_from_slice(&h.payload_len.to_le_bytes());
    b[40..48].copy_from_slice(&h.checksum.to_le_bytes());
    b
}

fn parse_header(b: &[u8]) -> Option<(Kind, Header)> {
    if b.len() < HEADER_LEN as usize {
        return None;
    }
    let kind = if &b[0..4] == MAGIC_RAW {
        Kind::Raw
    } else if &b[0..4] == MAGIC_JPEG {
        Kind::Jpeg
    } else {
        return None;
    };
    let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let u64_at = |o: usize| {
        u64::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7]])
    };
    if u32_at(8) != HEADER_LEN {
        return None;
    }
    let header = Header {
        version: u32_at(4),
        width: u32_at(12),
        height: u32_at(16),
        stride: u32_at(20),
        key: u64_at(24),
        payload_len: u64_at(32),
        checksum: u64_at(40),
    };
    Some((kind, header))
}

fn entry_path(dir: &Path, kind: CacheKind, key: u64) -> PathBuf {
    let prefix = match kind {
        CacheKind::Rolling => "frame",
        CacheKind::First => "first",
    };
    dir.join(format!("{prefix}-{key:016x}.lwf"))
}

#[cfg(test)]
fn frame_path(dir: &Path, key: u64) -> PathBuf {
    entry_path(dir, CacheKind::Rolling, key)
}

/// COM is required by WIC on every thread that decodes or encodes. The guard releases only the
/// reference this call took; no COM object is passed between threads.
struct ComGuard(bool);

impl ComGuard {
    fn new() -> Self {
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Decode the single JPEG payload into tightly packed BGRA. Runs on the preload worker (or a
/// synchronous fallback) and returns plain bytes to the UI thread.
fn decode_jpeg(payload: &[u8], width: u32, height: u32) -> Result<Vec<u8>, &'static str> {
    let _com = ComGuard::new();
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|_| "decode")?;
        let stream = wic.CreateStream().map_err(|_| "decode")?;
        stream.InitializeFromMemory(payload).map_err(|_| "decode")?;
        let decoder = wic
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|_| "decode")?;
        let frame = decoder.GetFrame(0).map_err(|_| "decode")?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).map_err(|_| "decode")?;
        if (w, h) != (width, height) {
            return Err("decode");
        }
        let conv = wic.CreateFormatConverter().map_err(|_| "decode")?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
            .map_err(|_| "decode")?;
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        conv.CopyPixels(std::ptr::null(), width * 4, &mut pixels).map_err(|_| "decode")?;
        // JPEG has no alpha channel; keep every cached pixel opaque like the raw form.
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Ok(pixels)
    }
}

/// Encode one BGRA frame as a JPEG payload in memory. Returns `Err` so the caller can store the
/// raw form instead; a cache write must never be lost because WIC refused an encode.
fn encode_jpeg(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, &'static str> {
    let _com = ComGuard::new();
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|_| "encode")?;
        let stride = width * 4;
        let bitmap = wic
            .CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppBGRA, stride, pixels)
            .map_err(|_| "encode")?;
        let stream = CreateStreamOnHGlobal(None, true).map_err(|_| "encode")?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).map_err(|_| "encode")?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache).map_err(|_| "encode")?;

        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut options: Option<IPropertyBag2> = None;
        encoder.CreateNewFrame(&mut frame, &mut options).map_err(|_| "encode")?;
        let frame = frame.ok_or("encode")?;
        if let Some(options) = &options {
            // The JPEG encoder exposes quality as "ImageQuality" in its option bag.
            let mut name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
            let bag = PROPBAG2 {
                dwType: 0,
                vt: VT_R4,
                cfType: 0,
                dwHint: 0,
                pstrName: PWSTR(name.as_mut_ptr()),
                clsid: GUID::zeroed(),
            };
            let value = VARIANT::from(JPEG_QUALITY);
            options.Write(1, &bag, &value).map_err(|_| "encode")?;
        }
        frame.Initialize(options.as_ref()).map_err(|_| "encode")?;
        frame.SetSize(width, height).map_err(|_| "encode")?;
        frame.SetResolution(96.0, 96.0).map_err(|_| "encode")?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format).map_err(|_| "encode")?;
        frame.WriteSource(&bitmap, std::ptr::null()).map_err(|_| "encode")?;
        frame.Commit().map_err(|_| "encode")?;
        encoder.Commit().map_err(|_| "encode")?;
        let _ = stream.Commit(STGC_DEFAULT);

        let mut stat = Default::default();
        stream.Stat(&mut stat, STATFLAG_NONAME).map_err(|_| "encode")?;
        let len = stat.cbSize;
        if len == 0 || len > MAX_COMPRESSED_BYTES || len > u32::MAX as u64 {
            return Err("encode");
        }
        stream.Seek(0, STREAM_SEEK_SET, None).map_err(|_| "encode")?;
        let mut out = vec![0u8; len as usize];
        let mut read = 0u32;
        stream.Read(out.as_mut_ptr() as *mut _, len as u32, Some(&mut read)).ok().map_err(|_| "encode")?;
        if read as u64 != len {
            return Err("encode");
        }
        Ok(out)
    }
}

/// Load and fully validate one frame. `expected_*` is the live surface size; a mismatch is an
/// invalidation, not a resize. The header is validated before any payload buffer is allocated.
#[cfg(test)]
pub fn load_from(dir: &Path, key: u64, expected_w: u32, expected_h: u32) -> Load {
    load_entry(dir, CacheKind::Rolling, key, expected_w, expected_h)
}

/// Load one dedicated first-frame entry. Same validation as the rolling form; the file name and
/// the key discriminator keep the two entry kinds apart.
#[cfg(test)]
pub fn load_first_from(dir: &Path, key: u64, expected_w: u32, expected_h: u32) -> Load {
    load_entry(dir, CacheKind::First, key, expected_w, expected_h)
}

fn load_entry(dir: &Path, kind: CacheKind, key: u64, expected_w: u32, expected_h: u32) -> Load {
    let path = entry_path(dir, kind, key);
    let mut file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Load::Miss,
        Err(_) => return Load::Invalid("metadata"),
    };
    let md = match file.metadata() {
        Ok(m) => m,
        Err(_) => return Load::Invalid("metadata"),
    };
    // The largest legal file of either form. This guard runs before the header is read.
    if md.len() > HEADER_LEN as u64 + MAX_FRAME_BYTES.max(MAX_COMPRESSED_BYTES) {
        return Load::Invalid("too large");
    }
    if md.len() < HEADER_LEN as u64 {
        return Load::Invalid("truncated");
    }
    let mut header_bytes = [0u8; HEADER_LEN as usize];
    if file.read_exact(&mut header_bytes).is_err() {
        return Load::Invalid("truncated");
    }
    let Some((kind, h)) = parse_header(&header_bytes) else {
        return Load::Invalid("header");
    };
    let expected_version = match kind {
        Kind::Raw => VERSION_RAW,
        Kind::Jpeg => VERSION_JPEG,
    };
    if h.version != expected_version {
        return Load::Invalid("version");
    }
    if h.key != key {
        return Load::Invalid("key");
    }
    if h.width == 0 || h.height == 0 || h.width > MAX_DIM || h.height > MAX_DIM {
        return Load::Invalid("dimensions");
    }
    if h.width != expected_w || h.height != expected_h {
        return Load::Invalid("geometry");
    }
    let Some(stride) = h.width.checked_mul(4) else {
        return Load::Invalid("stride");
    };
    if h.stride != stride {
        return Load::Invalid("stride");
    }
    let Some(frame_len) = (stride as u64).checked_mul(h.height as u64) else {
        return Load::Invalid("length");
    };
    if frame_len > MAX_FRAME_BYTES {
        return Load::Invalid("dimensions");
    }
    let payload_len = match kind {
        Kind::Raw => {
            if h.payload_len != frame_len {
                return Load::Invalid("length");
            }
            frame_len
        }
        Kind::Jpeg => {
            if h.payload_len == 0 || h.payload_len > MAX_COMPRESSED_BYTES {
                return Load::Invalid("length");
            }
            h.payload_len
        }
    };
    // The exact file length check keeps a short/long payload from being read at all.
    if md.len() != HEADER_LEN as u64 + payload_len {
        return Load::Invalid("length");
    }
    let mut payload = vec![0u8; payload_len as usize];
    if file.read_exact(&mut payload).is_err() {
        return Load::Invalid("read");
    }
    if fnv1a(&payload) != h.checksum {
        return Load::Invalid("checksum");
    }
    match kind {
        Kind::Raw => Load::Hit(Frame { width: h.width, height: h.height, pixels: payload }),
        Kind::Jpeg => {
            let diag = std::time::Instant::now();
            let decoded = decode_jpeg(&payload, h.width, h.height);
            match &decoded {
                Ok(_) => crate::bootdiag::mark(&format!(
                    "cache decode {}x{} ({} ms)",
                    h.width,
                    h.height,
                    diag.elapsed().as_millis()
                )),
                Err(why) => crate::bootdiag::mark(&format!("cache decode failed ({why})")),
            }
            match decoded {
                Ok(pixels) => Load::Hit(Frame { width: h.width, height: h.height, pixels }),
                Err(why) => Load::Invalid(why),
            }
        }
    }
}

/// Write one payload atomically: a unique temp file in the same directory, then a rename over the
/// final name. A reader never sees a partial file; a failed run leaves the previous cache intact.
fn store(
    dir: &Path,
    entry: CacheKind,
    key: u64,
    width: u32,
    height: u32,
    kind: Kind,
    payload: &[u8],
) -> Result<(), String> {
    let stride = width.checked_mul(4).ok_or("invalid frame stride")?;
    let version = match kind {
        Kind::Raw => VERSION_RAW,
        Kind::Jpeg => VERSION_JPEG,
    };
    let header = Header {
        version,
        width,
        height,
        stride,
        key,
        payload_len: payload.len() as u64,
        checksum: fnv1a(payload),
    };
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let prefix = match entry {
        CacheKind::Rolling => "frame",
        CacheKind::First => "first",
    };
    let tmp = dir.join(format!(".{prefix}-{key:016x}-{}-{seq}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&encode_header(kind, &header))?;
        f.write_all(payload)?;
        f.sync_all()?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write frame cache: {e}"));
    }
    if let Err(e) = fs::rename(&tmp, entry_path(dir, entry, key)) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("replace frame cache: {e}"));
    }
    prune(dir, entry);
    Ok(())
}

/// Write one frame: compact JPEG when WIC can encode it, otherwise the old raw form. The fallback
/// keeps every existing behaviour intact on a machine where the encoder is unavailable.
pub fn save_to(dir: &Path, key: u64, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
    save_entry(dir, CacheKind::Rolling, key, width, height, pixels)
}

/// Write one dedicated first-frame entry with the same serialization and validation as the
/// rolling form.
pub fn save_first_to(dir: &Path, key: u64, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
    save_entry(dir, CacheKind::First, key, width, height, pixels)
}

fn save_entry(
    dir: &Path,
    entry: CacheKind,
    key: u64,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<(), String> {
    if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
        return Err("invalid frame dimensions".into());
    }
    let stride = width.checked_mul(4).ok_or("invalid frame stride")?;
    let expected = (stride as u64)
        .checked_mul(height as u64)
        .ok_or("invalid frame size")?;
    if expected > MAX_FRAME_BYTES {
        return Err("frame exceeds the cache limit".into());
    }
    if pixels.len() as u64 != expected {
        return Err("pixel buffer does not match the dimensions".into());
    }
    fs::create_dir_all(dir).map_err(|e| format!("create cache dir: {e}"))?;
    match encode_jpeg(width, height, pixels) {
        Ok(payload) if payload.len() as u64 <= MAX_COMPRESSED_BYTES => {
            crate::bootdiag::mark(&format!("cache encode {width}x{height}: jpeg {} bytes", payload.len()));
            store(dir, entry, key, width, height, Kind::Jpeg, &payload)
        }
        _ => {
            crate::bootdiag::mark("cache encode: jpeg unavailable; storing raw");
            store(dir, entry, key, width, height, Kind::Raw, pixels)
        }
    }
}

/// Keep the directory bounded. Errors are ignored: a cache that cannot be pruned must not break
/// playback, and the next successful save tries again. Each entry kind has its own prefix and
/// limits, so pruning one never removes the other.
fn prune(dir: &Path, entry: CacheKind) {
    let prefix = match entry {
        CacheKind::Rolling => "frame-",
        CacheKind::First => "first-",
    };
    let (max_files, max_bytes) = match entry {
        CacheKind::Rolling => (MAX_CACHE_FILES, MAX_CACHE_BYTES),
        CacheKind::First => (MAX_FIRST_FILES, MAX_FIRST_BYTES),
    };
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with(prefix) && name.ends_with(".lwf")) {
                return None;
            }
            let md = e.metadata().ok()?;
            Some((e.path(), md.len(), md.modified().ok()?))
        })
        .collect();
    if files.len() <= max_files && files.iter().map(|(_, n, _)| *n).sum::<u64>() <= max_bytes {
        return;
    }
    // Oldest first; remove until both limits hold.
    files.sort_by_key(|(_, _, m)| *m);
    let mut total: u64 = files.iter().map(|(_, n, _)| *n).sum();
    let mut count = files.len();
    for (path, size, _) in files {
        if count <= max_files && total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            count -= 1;
            total = total.saturating_sub(size);
        }
    }
}

/// The startup preview selection: the dedicated first frame when it is valid, otherwise the
/// ordinary rolling frame. `true` means the returned frame came from the first-frame entry.
/// A missing, corrupt or mismatched first entry is a silent fallback, never a blank startup.
pub fn load_startup(first: u64, rolling: u64, width: u32, height: u32) -> (Load, bool) {
    if !enabled() {
        return (Load::Miss, false);
    }
    load_startup_from(&dir(), first, rolling, width, height)
}

/// Directory-scoped form of `load_startup`, shared by the public entry point and the tests.
fn load_startup_from(dir: &Path, first: u64, rolling: u64, width: u32, height: u32) -> (Load, bool) {
    match load_entry(dir, CacheKind::First, first, width, height) {
        Load::Hit(frame) => (Load::Hit(frame), true),
        _ => (load_entry(dir, CacheKind::Rolling, rolling, width, height), false),
    }
}

/// Public save used by the `frame-cache` worker thread. Never called on the render thread.
pub fn save(key: u64, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
    if !enabled() {
        return Ok(());
    }
    save_to(&dir(), key, width, height, pixels)
}

/// Public first-frame save, also run on a worker thread after the one verified readback.
pub fn save_first(key: u64, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
    if !enabled() {
        return Ok(());
    }
    save_first_to(&dir(), key, width, height, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Anchor, Fit};
    use crate::media::fit::Span;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "njw-frame-cache-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn fit() -> FitOpts {
        FitOpts { fit: Fit::Fill, anchor: Anchor::Center, zoom: 100, bg: [0, 0, 0], blur: false, scale: 1.0, span: None }
    }

    fn meta(size: u64, mtime_ns: u128) -> SourceMeta {
        SourceMeta { size, mtime_ns, volume: 7, index: 99 }
    }

    fn pixels(w: u32, h: u32) -> Vec<u8> {
        (0..(w * h * 4)).map(|i| (i % 251) as u8).collect()
    }

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take((w * h * 4) as usize).collect()
    }

    #[test]
    fn a_saved_frame_round_trips() {
        let d = temp_dir("roundtrip");
        let (w, h) = (32, 24);
        let px = solid(w, h, [20, 140, 220, 255]);
        save_to(&d, 42, w, h, &px).unwrap();
        let Load::Hit(frame) = load_from(&d, 42, w, h) else { panic!("expected a hit") };
        assert_eq!((frame.width, frame.height), (w, h));
        assert_eq!(frame.pixels.len(), px.len());
        for (got, want) in frame.pixels.chunks_exact(4).zip(px.chunks_exact(4)) {
            for c in 0..3 {
                let delta = (got[c] as i32 - want[c] as i32).abs();
                assert!(delta <= 24, "JPEG channel differs by {delta}: {got:?} vs {want:?}");
            }
            assert_eq!(got[3], 255, "decoded cache frames are opaque");
        }
    }

    #[test]
    fn a_new_cache_file_is_compact_and_versioned() {
        let d = temp_dir("compact");
        let (w, h) = (256, 144);
        let px = pixels(w, h);
        save_to(&d, 43, w, h, &px).unwrap();
        let bytes = fs::read(frame_path(&d, 43)).unwrap();
        assert_eq!(&bytes[0..4], MAGIC_JPEG);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), VERSION_JPEG);
        assert!(bytes.len() < px.len(), "JPEG must be smaller than raw BGRA");
    }

    #[test]
    fn an_old_raw_frame_is_still_read() {
        let d = temp_dir("lwf1");
        let (w, h) = (8, 6);
        let px = pixels(w, h);
        store(&d, CacheKind::Rolling, 44, w, h, Kind::Raw, &px).unwrap();
        let bytes = fs::read(frame_path(&d, 44)).unwrap();
        assert_eq!(&bytes[0..4], MAGIC_RAW);
        assert_eq!(load_from(&d, 44, w, h), Load::Hit(Frame { width: w, height: h, pixels: px }));
    }

    #[test]
    fn a_missing_file_is_a_miss_not_an_error() {
        let d = temp_dir("miss");
        assert_eq!(load_from(&d, 1, 4, 4), Load::Miss);
    }

    #[test]
    fn a_corrupt_payload_is_rejected() {
        let d = temp_dir("checksum");
        let (w, h) = (32, 16);
        save_to(&d, 7, w, h, &pixels(w, h)).unwrap();
        let path = frame_path(&d, 7);
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(&path, bytes).unwrap();
        assert_eq!(load_from(&d, 7, w, h), Load::Invalid("checksum"));
    }

    #[test]
    fn a_truncated_file_is_rejected() {
        let d = temp_dir("truncated");
        fs::write(frame_path(&d, 9), b"short").unwrap();
        assert_eq!(load_from(&d, 9, 4, 2), Load::Invalid("truncated"));
    }

    #[test]
    fn an_unknown_version_is_rejected() {
        let d = temp_dir("version");
        let (w, h) = (32, 16);
        save_to(&d, 11, w, h, &pixels(w, h)).unwrap();
        let path = frame_path(&d, 11);
        let mut bytes = fs::read(&path).unwrap();
        bytes[4..8].copy_from_slice(&999u32.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        assert_eq!(load_from(&d, 11, w, h), Load::Invalid("version"));
    }

    #[test]
    fn a_header_key_that_does_not_match_is_rejected() {
        let d = temp_dir("key");
        let (w, h) = (8, 6);
        save_to(&d, 13, w, h, &pixels(w, h)).unwrap();
        fs::rename(frame_path(&d, 13), frame_path(&d, 14)).unwrap();
        assert_eq!(load_from(&d, 14, w, h), Load::Invalid("key"));
    }

    #[test]
    fn a_different_geometry_is_rejected() {
        let d = temp_dir("geometry");
        let (w, h) = (8, 6);
        save_to(&d, 15, w, h, &pixels(w, h)).unwrap();
        assert_eq!(load_from(&d, 15, 16, 6), Load::Invalid("geometry"));
    }

    #[test]
    fn a_payload_that_does_not_decode_is_rejected() {
        let d = temp_dir("decode");
        let (w, h) = (8, 6);
        store(&d, CacheKind::Rolling, 16, w, h, Kind::Jpeg, b"not a jpeg").unwrap();
        assert_eq!(load_from(&d, 16, w, h), Load::Invalid("decode"));
    }

    #[test]
    fn a_jpeg_with_different_embedded_dimensions_is_rejected() {
        let d = temp_dir("embedded");
        let (w, h) = (16, 16);
        let payload = encode_jpeg(8, 8, &solid(8, 8, [0, 0, 0, 255])).unwrap();
        // Header claims 16x16, the JPEG itself is 8x8: the decoded size must match the header.
        store(&d, CacheKind::Rolling, 18, w, h, Kind::Jpeg, &payload).unwrap();
        assert_eq!(load_from(&d, 18, w, h), Load::Invalid("decode"));
    }

    #[test]
    fn a_header_that_claims_more_than_the_file_does_is_refused_before_reading() {
        let d = temp_dir("short-payload");
        let mut header = Header {
            version: VERSION_JPEG, width: 2560, height: 1440, stride: 2560 * 4,
            key: 19, payload_len: MAX_COMPRESSED_BYTES, checksum: 0,
        };
        header.checksum = fnv1a(b"tiny");
        fs::write(frame_path(&d, 19), encode_header(Kind::Jpeg, &header)).unwrap();
        assert_eq!(load_from(&d, 19, 2560, 1440), Load::Invalid("length"));
    }

    #[test]
    fn old_raw_checksum_corruption_is_rejected() {
        let d = temp_dir("raw-checksum");
        let (w, h) = (8, 6);
        store(&d, CacheKind::Rolling, 20, w, h, Kind::Raw, &pixels(w, h)).unwrap();
        let path = frame_path(&d, 20);
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(&path, bytes).unwrap();
        assert_eq!(load_from(&d, 20, w, h), Load::Invalid("checksum"));
    }

    #[test]
    fn oversized_and_mismatched_buffers_are_refused() {
        let d = temp_dir("bounds");
        assert!(save_to(&d, 17, MAX_DIM + 1, 2, &[]).is_err());
        assert!(save_to(&d, 17, 4, 2, &[0; 8]).is_err());
        assert!(!frame_path(&d, 17).exists());
    }

    #[test]
    fn the_key_depends_on_every_source_fact() {
        let p = Path::new(r"C:\Wallpapers\clip.mp4");
        let f = fit();
        let base = key(p, &meta(10, 100), 1920, 1080, "A", &f);
        assert_eq!(base, key(p, &meta(10, 100), 1920, 1080, "A", &f), "deterministic");
        assert_ne!(base, key(p, &meta(11, 100), 1920, 1080, "A", &f), "size");
        assert_ne!(base, key(p, &meta(10, 101), 1920, 1080, "A", &f), "mtime");
        assert_ne!(base, key(p, &meta(10, 100), 1920, 1081, "A", &f), "height");
        assert_ne!(base, key(p, &meta(10, 100), 1920, 1080, "B", &f), "monitor");
        assert_ne!(base, key(p, &meta(10, 100), 1920, 1080, "A", &FitOpts { fit: Fit::Fit, ..f.clone() }), "fit");
        assert_ne!(base, key(Path::new(r"C:\Wallpapers\other.mp4"), &meta(10, 100), 1920, 1080, "A", &f), "path");
        // Windows paths compare case-insensitively.
        assert_eq!(base, key(Path::new(r"c:\wallpapers\CLIP.mp4"), &meta(10, 100), 1920, 1080, "A", &f));
    }

    #[test]
    fn the_header_round_trips_for_both_forms() {
        for (kind, version) in [(Kind::Raw, VERSION_RAW), (Kind::Jpeg, VERSION_JPEG)] {
            let h = Header { version, width: 4, height: 2, stride: 16, key: 5, payload_len: 32, checksum: 6 };
            let bytes = encode_header(kind, &h);
            assert_eq!(parse_header(&bytes), Some((kind, h)));
        }
        assert_eq!(parse_header(b"LWF1"), None);
        assert_eq!(parse_header(b"NOPE00000000000000000000000000000000000000000000000000000000000000"), None);
    }

    #[test]
    fn first_and_rolling_keys_cannot_collide() {
        let p = Path::new(r"C:\Wallpapers\clip.mp4");
        let f = fit();
        for (w, h, m) in [(1920, 1080, "A"), (2560, 1440, "B")] {
            let rolling = key(p, &meta(10, 100), w, h, m, &f);
            let first = first_key(p, &meta(10, 100), w, h, m, &f);
            assert_ne!(rolling, first, "the discriminator must separate the entry kinds");
            assert_eq!(first, first_key(p, &meta(10, 100), w, h, m, &f), "deterministic");
        }
    }

    #[test]
    fn a_changed_source_identity_invalidates_the_first_frame() {
        let p = Path::new(r"C:\Wallpapers\clip.mp4");
        let f = fit();
        let base = first_key(p, &meta(10, 100), 1920, 1080, "A", &f);
        assert_ne!(base, first_key(p, &meta(11, 100), 1920, 1080, "A", &f), "size");
        assert_ne!(base, first_key(p, &meta(10, 101), 1920, 1080, "A", &f), "mtime");
        assert_ne!(base, first_key(p, &SourceMeta { volume: 8, ..meta(10, 100) }, 1920, 1080, "A", &f), "volume");
        assert_ne!(base, first_key(p, &SourceMeta { index: 100, ..meta(10, 100) }, 1920, 1080, "A", &f), "index");
        assert_ne!(base, first_key(Path::new(r"C:\Wallpapers\other.mp4"), &meta(10, 100), 1920, 1080, "A", &f), "path");
    }

    #[test]
    fn changed_monitor_or_fit_invalidates_the_first_frame() {
        let p = Path::new(r"C:\Wallpapers\clip.mp4");
        let f = fit();
        let base = first_key(p, &meta(10, 100), 1920, 1080, "A", &f);
        assert_ne!(base, first_key(p, &meta(10, 100), 1920, 1081, "A", &f), "height");
        assert_ne!(base, first_key(p, &meta(10, 100), 1920, 1080, "B", &f), "monitor");
        let variants = [
            FitOpts { fit: Fit::Fit, ..f.clone() },
            FitOpts { anchor: Anchor::TopLeft, ..f.clone() },
            FitOpts { zoom: 120, ..f.clone() },
            FitOpts { bg: [1, 2, 3], ..f.clone() },
            FitOpts { blur: true, ..f.clone() },
            FitOpts { scale: 1.5, ..f.clone() },
            FitOpts { span: Some(Span { virt: (3840, 2160), off: (0, 0) }), ..f.clone() },
        ];
        for (i, changed) in variants.iter().enumerate() {
            assert_ne!(base, first_key(p, &meta(10, 100), 1920, 1080, "A", changed), "fit variant {i}");
        }
    }

    #[test]
    fn the_first_entry_uses_its_own_file_and_never_overwrites_rolling() {
        let d = temp_dir("first-file");
        let (w, h) = (8, 6);
        let blue = solid(w, h, [255, 0, 0, 255]);
        let red = solid(w, h, [0, 0, 255, 255]);
        store(&d, CacheKind::Rolling, 21, w, h, Kind::Raw, &blue).unwrap();
        store(&d, CacheKind::First, 22, w, h, Kind::Raw, &red).unwrap();
        assert!(entry_path(&d, CacheKind::Rolling, 21).exists());
        assert!(entry_path(&d, CacheKind::First, 22).exists());
        let Load::Hit(rolling) = load_from(&d, 21, w, h) else { panic!("rolling must survive") };
        assert_eq!(rolling.pixels[0..4], blue[0..4]);
        let Load::Hit(first) = load_first_from(&d, 22, w, h) else { panic!("first must round-trip") };
        assert_eq!(first.pixels[0..4], red[0..4]);
        // The two kinds live in separate files: a lookup under the other prefix is a silent miss,
        // never a cross-read of these pixels. (Key-discriminator collisions are covered by
        // `first_and_rolling_keys_cannot_collide`.)
        assert_eq!(load_first_from(&d, 21, w, h), Load::Miss);
        assert_eq!(load_from(&d, 22, w, h), Load::Miss);
    }

    #[test]
    fn the_startup_preview_prefers_the_first_frame_over_rolling() {
        let d = temp_dir("startup-pick");
        let (w, h) = (8, 6);
        let rolling_px = solid(w, h, [255, 0, 0, 255]);
        let first_px = solid(w, h, [0, 0, 255, 255]);
        store(&d, CacheKind::Rolling, 31, w, h, Kind::Raw, &rolling_px).unwrap();
        // No first entry yet: the rolling frame keeps startup non-black.
        let (load, first) = load_startup_from(&d, 32, 31, w, h);
        let Load::Hit(frame) = load else { panic!("rolling fallback") };
        assert!(!first);
        assert_eq!(frame.pixels[0..4], rolling_px[0..4]);
        // A valid first entry is preferred.
        store(&d, CacheKind::First, 32, w, h, Kind::Raw, &first_px).unwrap();
        let (load, first) = load_startup_from(&d, 32, 31, w, h);
        let Load::Hit(frame) = load else { panic!("first entry") };
        assert!(first);
        assert_eq!(frame.pixels[0..4], first_px[0..4]);
    }

    #[test]
    fn a_corrupt_or_mismatched_first_entry_falls_back_to_rolling() {
        let d = temp_dir("first-fallback");
        let (w, h) = (8, 6);
        let rolling_px = solid(w, h, [255, 0, 0, 255]);
        store(&d, CacheKind::Rolling, 41, w, h, Kind::Raw, &rolling_px).unwrap();
        // Corrupt payload: rejected, rolling still used.
        store(&d, CacheKind::First, 42, w, h, Kind::Raw, &solid(w, h, [0, 0, 255, 255])).unwrap();
        let path = entry_path(&d, CacheKind::First, 42);
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(&path, bytes).unwrap();
        let (load, first) = load_startup_from(&d, 42, 41, w, h);
        let Load::Hit(frame) = load else { panic!("rolling fallback after a corrupt first entry") };
        assert!(!first);
        assert_eq!(frame.pixels[0..4], rolling_px[0..4]);
        // A first entry for a different geometry is a silent fallback too: it is invalid at the
        // new size, so the rolling entry saved for that same geometry is used instead.
        store(&d, CacheKind::First, 43, w, h, Kind::Raw, &solid(w, h, [0, 0, 255, 255])).unwrap();
        store(&d, CacheKind::Rolling, 44, w + 1, h, Kind::Raw, &solid(w + 1, h, [0, 255, 0, 255])).unwrap();        let (load, first) = load_startup_from(&d, 43, 44, w + 1, h);
        let Load::Hit(frame) = load else { panic!("wrong-size first entry must fall back to rolling") };
        assert!(!first, "a first entry saved at another size must not be used");
        assert_eq!(frame.pixels[0..4], [0, 255, 0, 255], "the new-size rolling frame is shown");
    }

    #[test]
    fn a_missing_first_entry_leaves_no_confusion_with_a_missing_rolling_entry() {
        let d = temp_dir("first-empty");
        let (load, first) = load_startup_from(&d, 51, 52, 8, 6);
        assert_eq!(load, Load::Miss);
        assert!(!first);
    }
}
