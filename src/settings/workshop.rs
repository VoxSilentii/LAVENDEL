//! Wallpaper Engine Steam Workshop items already downloaded by Steam: a read-only listing, and a
//! manual import that copies one revalidated video into the local library. Nothing here executes
//! Workshop content, and importing never assigns a wallpaper.
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::HSTRING;
use windows::Win32::Globalization::{NormalizationC, NormalizeString};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

const APP_ID: &str = "431960";
const MAX_PROJECT: u64 = 1024 * 1024;
const MAX_VIDEO: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PREVIEW: u64 = 8 * 1024 * 1024;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Card previews are scaled with WIC to fit this box: about 2× the smallest card width, so a
/// picture still looks sharp on a high-DPI screen without carrying the full original.
const PREVIEW_W: u32 = 384;
const PREVIEW_H: u32 = 216;
/// Total bytes of card previews kept in memory. The oldest entries are dropped first and are
/// regenerated from disk if they are needed again.
const PREVIEW_BUDGET: usize = 32 * 1024 * 1024;

pub struct Item {
    pub id: u64,
    pub title: String,
    /// Normalized project type: video / scene / web / application / unknown.
    pub kind: &'static str,
    pub supported: bool,
    /// Localized reason key for an unsupported item.
    pub reason: Option<&'static str>,
    /// Safe video file, only for a supported video item.
    pub file: Option<PathBuf>,
    pub preview: Option<PathBuf>,
    pub preview_data: Option<Arc<str>>,
    /// True when this scan decided to include `preview_data` (first scan or the item changed).
    /// A periodic scan leaves it false, so the page keeps the picture it already has.
    pub preview_sent: bool,
    pub size: Option<u64>,
    pub format: Option<&'static str>,
    /// When Steam created the item folder (Unix seconds); used by the page's date-added sort.
    pub added: u64,
    /// Changes when any card-visible metadata or the preview file changes.
    pub sig: String,
}

pub struct Scan {
    pub steam: bool,
    pub workshop: bool,
    pub error: Option<&'static str>,
    pub items: Vec<Item>,
}

/// Cached decoded previews: item id -> (preview path/size/mtime key, data URL). The sum of data
/// URLs is capped; entries above the budget lose just the data and are rebuilt on demand.
struct PreviewEntry {
    key: String,
    data: Option<Arc<str>>,
    used: u64,
}

struct PreviewCache {
    items: HashMap<u64, PreviewEntry>,
    tick: u64,
    bytes: usize,
    limit: usize,
}

impl Default for PreviewCache {
    fn default() -> Self {
        Self { items: HashMap::new(), tick: 0, bytes: 0, limit: PREVIEW_BUDGET }
    }
}

impl PreviewCache {
    #[cfg(test)]
    fn new() -> Self { Self::default() }

    #[cfg(test)]
    fn with_limit(limit: usize) -> Self {
        Self { limit, ..Self::default() }
    }

    /// The cached URL for `id`, decoding `bytes` only when the entry is missing, belongs to an
    /// older file stamp, or was dropped by the budget.
    fn get(&mut self, id: u64, key: String, read: impl FnOnce() -> Option<String>) -> Option<Arc<str>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.items.entry(id).or_insert_with(|| PreviewEntry { key: key.clone(), data: None, used: tick });
        if entry.key != key || entry.data.is_none() {
            if let Some(old) = entry.data.take() {
                self.bytes = self.bytes.saturating_sub(old.len());
            }
            entry.key = key;
            entry.data = read().map(Arc::from);
            if let Some(new) = entry.data.as_ref() {
                self.bytes += new.len();
            }
        }
        entry.used = tick;
        let data = entry.data.clone();
        self.trim();
        data
    }

    fn retain_ids(&mut self, ids: &HashSet<u64>) {
        let mut bytes = self.bytes;
        self.items.retain(|id, e| {
            if ids.contains(id) {
                true
            } else {
                bytes = bytes.saturating_sub(e.data.as_ref().map_or(0, |d| d.len()));
                false
            }
        });
        self.bytes = bytes;
    }

    fn trim(&mut self) {
        while self.bytes > self.limit {
            let Some(oldest) = self
                .items
                .iter()
                .filter(|(_, e)| e.data.is_some())
                .min_by_key(|(_, e)| e.used)
                .map(|(&id, _)| id)
            else {
                break;
            };
            if let Some(e) = self.items.get_mut(&oldest) {
                if let Some(old) = e.data.take() {
                    self.bytes = self.bytes.saturating_sub(old.len());
                }
            }
        }
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize { self.bytes }
}

#[derive(Default)]
struct ScanCache {
    previews: PreviewCache,
    /// Item id -> the signature whose preview was last sent to the page.
    sent: HashMap<u64, String>,
}

fn cache() -> &'static Mutex<ScanCache> {
    static CACHE: OnceLock<Mutex<ScanCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ScanCache::default()))
}

fn scan_busy() -> &'static AtomicBool {
    static BUSY: AtomicBool = AtomicBool::new(false);
    &BUSY
}

/// One scan at a time; a tick that arrives while a scan is running is skipped.
struct ScanGuard;

impl ScanGuard {
    fn claim() -> Option<Self> {
        if scan_busy().swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        scan_busy().store(false, Ordering::Release);
    }
}

/// Scan and send only the previews the page does not already have. `full` is used on the first
/// open (or after a page reload); periodic scans send a preview only when its item changed.
pub fn scan_json(full: bool) -> Option<Value> {
    let _guard = ScanGuard::claim()?;
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    let s = scan_with(&mut cache, full);
    let ids: HashSet<u64> = s.items.iter().map(|i| i.id).collect();
    cache.sent.retain(|id, _| ids.contains(id));
    cache.previews.retain_ids(&ids);
    let items = s
        .items
        .iter()
        .map(|i| {
            json!({
                "id": i.id,
                "title": i.title,
                "kind": i.kind,
                "supported": i.supported,
                "reason": i.reason,
                "file": i.file.as_ref().map(|p| p.to_string_lossy()),
                "preview": i.preview.as_ref().map(|p| p.to_string_lossy()),
                "preview_data": if i.preview_sent { i.preview_data.as_deref() } else { None },
                "preview_sent": i.preview_sent,
                "size": i.size,
                "format": i.format,
                "added": i.added,
                "sig": i.sig,
            })
        })
        .collect::<Vec<_>>();
    Some(json!({
        "type": "workshop",
        "steam": s.steam,
        "workshop": s.workshop,
        "error": s.error,
        "items": items,
    }))
}

/// Steam and every downloaded Wallpaper Engine item, in item-id order.
fn scan_with(cache: &mut ScanCache, full: bool) -> Scan {
    let Ok(steam) = steamlocate::locate() else {
        return Scan {
            steam: false,
            workshop: false,
            error: None,
            items: Vec::new(),
        };
    };
    let mut workshop = false;
    let mut error = None;
    let mut items = std::collections::BTreeMap::new();
    match steam.libraries() {
        Ok(libs) => {
            for lib in libs.flatten() {
                let root = lib
                    .path()
                    .join("steamapps")
                    .join("workshop")
                    .join("content")
                    .join(APP_ID);
                if !root.is_dir() {
                    continue;
                }
                workshop = true;
                match scan_root(&root, cache, full) {
                    Ok(found) => {
                        for item in found {
                            items.entry(item.id).or_insert(item);
                        }
                    }
                    Err(e) => error = Some(e),
                }
            }
        }
        Err(_) => error = Some("ws_err_access"),
    }
    Scan {
        steam: true,
        workshop,
        error,
        items: items.into_values().collect(),
    }
}

// ---- manual import: one revalidated video file, copied into the local library ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Import {
    New(PathBuf),
    Existing(PathBuf),
}

/// Copy the video of Workshop item `id` into `lib`. The item is found again and fully revalidated
/// right before the copy; `existing` and `record` keep the id -> local file link in the config.
/// The Workshop original is left untouched and nothing is assigned.
pub fn import(
    id: u64,
    lib: &Path,
    existing: impl Fn(u64) -> Option<PathBuf>,
    record: impl FnOnce(u64, &Path) -> Result<Option<PathBuf>, ()>,
) -> Result<Import, &'static str> {
    let dir = find_item(id).ok_or("ws_err_invalid")?;
    import_dir_with(&dir, id, lib, existing, record)
}

/// Steam may keep the item in any library, so look for it again instead of trusting a page path.
fn find_item(id: u64) -> Option<PathBuf> {
    let steam = steamlocate::locate().ok()?;
    for lib in steam.libraries().ok()?.flatten() {
        let dir = lib
            .path()
            .join("steamapps")
            .join("workshop")
            .join("content")
            .join(APP_ID)
            .join(id.to_string());
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

/// The plain copy path used by the low-level tests; the app uses `import` with the config link.
#[cfg(test)]
fn import_dir(dir: &Path, id: u64, lib: &Path) -> Result<PathBuf, &'static str> {
    match import_dir_with(dir, id, lib, |_| None, |_, _| Ok(None))? {
        Import::New(path) | Import::Existing(path) => Ok(path),
    }
}

fn import_dir_with(
    dir: &Path,
    id: u64,
    lib: &Path,
    existing: impl Fn(u64) -> Option<PathBuf>,
    record: impl FnOnce(u64, &Path) -> Result<Option<PathBuf>, ()>,
) -> Result<Import, &'static str> {
    let _busy = Busy::claim(id)?;
    let md = fs::symlink_metadata(dir).map_err(|_| "ws_err_invalid")?;
    if md.file_type().is_symlink() || is_reparse(&md) {
        return Err("ws_err_invalid");
    }
    let base = dir.canonicalize().map_err(|_| "ws_err_invalid")?;
    let item = read_item(&base, id, &mut ScanCache::default(), false).ok_or("ws_err_invalid")?;
    if !item.supported || item.kind != "video" {
        return Err(item.reason.unwrap_or("ws_err_unsupported"));
    }
    let Some(file) = item.file.clone() else {
        return Err(item.reason.unwrap_or("ws_err_unsupported"));
    };
    let Some(size) = item.size else {
        return Err(item.reason.unwrap_or("ws_err_unsupported"));
    };
    if let Some(path) = existing(id) {
        return Ok(Import::Existing(path));
    }
    // re-check the chain, the file and the signature immediately before copying
    if !safe_chain(&base, &file) || !file.starts_with(&base) {
        return Err(item.reason.unwrap_or("ws_err_invalid"));
    }
    let md = fs::symlink_metadata(&file).map_err(|_| "ws_err_invalid")?;
    if md.file_type().is_symlink() || is_reparse(&md) {
        return Err("ws_err_invalid");
    }
    if !md.is_file() || md.len() != size || size == 0 || size > MAX_VIDEO {
        return Err(item.reason.unwrap_or("ws_err_invalid"));
    }
    let need = size.saturating_add(8 * 1024 * 1024);
    if free_space(lib).is_some_and(|free| free < need) {
        return Err("ws_err_space");
    }
    // the signature and size are checked on the exact handle that is copied
    let dest = super::copy_one_checked(&file, lib, |src| {
        let Ok(md) = src.metadata() else {
            return false;
        };
        if !md.is_file() || md.len() != size || size == 0 || size > MAX_VIDEO {
            return false;
        }
        let mut b = [0u8; 16];
        let Ok(n) = src.read(&mut b) else {
            return false;
        };
        video_magic(&b[..n]).is_some()
    })
    .ok_or("ws_err_copy")?;
    if fs::metadata(&dest).map(|m| m.len()).ok() != Some(size) {
        let _ = fs::remove_file(&dest);
        return Err("ws_err_copy");
    }
    match record(id, &dest) {
        Ok(None) => Ok(Import::New(dest)),
        Ok(Some(other)) => {
            if !crate::install::same_path(&dest, &other) {
                let _ = fs::remove_file(&dest);
            }
            Ok(Import::Existing(other))
        }
        Err(()) => {
            let _ = fs::remove_file(&dest);
            Err("ws_err_config")
        }
    }
}

fn inflight() -> &'static Mutex<HashSet<u64>> {
    static INFLIGHT: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// One import per item at a time; a second click while the first copy runs is refused.
struct Busy(u64);

impl Busy {
    fn claim(id: u64) -> Result<Self, &'static str> {
        let mut set = inflight().lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(id) {
            return Err("ws_err_busy");
        }
        Ok(Self(id))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut set = inflight().lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.0);
    }
}

fn free_space(dir: &Path) -> Option<u64> {
    let mut d = dir;
    while !d.exists() {
        d = d.parent()?;
    }
    let mut free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(d.to_string_lossy().as_ref()),
            None,
            None,
            Some(&mut free),
        )
        .ok()?;
    }
    Some(free)
}

fn scan_root(root: &Path, cache: &mut ScanCache, full: bool) -> Result<Vec<Item>, &'static str> {
    let rd = fs::read_dir(root).map_err(|_| "ws_err_access")?;
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        let Some(id) = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if let Some(item) = read_item(&dir, id, cache, full) {
            out.push(item);
        }
    }
    Ok(out)
}

fn read_item(dir: &Path, id: u64, cache: &mut ScanCache, full: bool) -> Option<Item> {
    let md = fs::symlink_metadata(dir).ok()?;
    if md.file_type().is_symlink() || is_reparse(&md) {
        return None;
    }
    // Steam creates the item folder when the item is downloaded. Creation time is the closest
    // available "date added"; fall back to the modification time on filesystems without it.
    let added = md
        .created()
        .or_else(|_| md.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base = dir.canonicalize().ok()?;
    let project = base.join("project.json");
    if !safe_chain(&base, &project) {
        return None;
    }
    let md = fs::metadata(&project).ok()?;
    if !md.is_file() || md.len() > MAX_PROJECT {
        return None;
    }
    let text = fs::read_to_string(&project).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let v: Value = serde_json::from_str(text).ok()?;
    let kind = match v["type"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "video" => "video",
        "scene" => "scene",
        "web" => "web",
        "application" => "application",
        _ => "unknown",
    };
    let title = v["title"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("#{id}"));
    let (preview, preview_key) = v["preview"]
        .as_str()
        .and_then(|p| safe_file(&base, p))
        .and_then(|p| {
            image_mime_file(&p)?;         // an unknown picture type is not shown at all
            let (len, modified) = stamp(&p)?;
            let key = format!("{}|{len}|{modified}", p.to_string_lossy());
            Some((Some(p), key))
        })
        .unwrap_or((None, String::new()));
    let (supported, reason, file, size, format) = match kind {
        "video" => match v["file"].as_str().and_then(|p| safe_file(&base, p)) {
            Some(path) => match video_probe(&path) {
                Ok((mime, len)) => (true, None, Some(path), Some(len), Some(video_format(mime))),
                Err(reason) => (
                    false,
                    Some(reason),
                    None,
                    fs::metadata(&path).ok().map(|m| m.len()),
                    None,
                ),
            },
            None => (false, Some("ws_reason_video_missing"), None, None, None),
        },
        "scene" => (false, Some("ws_reason_scene"), None, None, None),
        "web" => (false, Some("ws_reason_web"), None, None, None),
        "application" => (false, Some("ws_reason_application"), None, None, None),
        _ => (false, Some("ws_reason_unknown"), None, None, None),
    };
    let sig = format!(
        "{id}|{title}|{kind}|{supported}|{reason:?}|{file:?}|{size:?}|{format:?}|{preview_key}|{added}"
    );
    // Decode the preview only when it is going to be sent: a periodic scan of an unchanged
    // Workshop must not re-encode pictures that the page already holds (and the memory budget
    // may have dropped). One picture serves both the card and the details dialog.
    let send = full || cache.sent.get(&id) != Some(&sig);
    let preview_data = if send {
        cache.sent.insert(id, sig.clone());
        preview.as_ref().and_then(|p| {
            cache.previews.get(id, preview_key.clone(), || {
                let bytes = fs::read(p).ok()?;
                let mime = image_mime_file(p)?;
                if mime == "image/gif" {
                    // An animated GIF *is* the animation: WIC would keep frame 0 and the card
                    // would freeze. Its bytes are sent unchanged (bounded by MAX_PREVIEW and the
                    // 32 MiB cache) and the browser animates the same data URL in the card and
                    // in the details dialog.
                    return Some(format!("data:{mime};base64,{}", super::thumbs::base64(&bytes)));
                }
                // A still picture is always the small JPEG. If WIC cannot decode it, there is no
                // card picture: the full-size original is deliberately never sent instead.
                let small = super::thumbs::scaled_preview(&bytes, PREVIEW_W, PREVIEW_H)?;
                Some(format!("data:image/jpeg;base64,{}", super::thumbs::base64(&small)))
            })
        })
    } else {
        None
    };
    Some(Item {
        id,
        title,
        kind,
        supported,
        reason,
        file,
        preview,
        preview_data,
        preview_sent: send,
        size,
        format,
        added,
        sig,
    })
}

fn video_probe(path: &Path) -> Result<(&'static str, u64), &'static str> {
    let md = fs::metadata(path).map_err(|_| "ws_reason_video_missing")?;
    if !md.is_file() || md.len() == 0 {
        return Err("ws_reason_video_missing");
    }
    if md.len() > MAX_VIDEO {
        return Err("ws_reason_video_too_large");
    }
    if crate::media::kind(path) != Some("video") {
        return Err("ws_reason_video_format");
    }
    let b = head(path, 16).ok_or("ws_reason_video_missing")?;
    let mime = video_magic(&b).ok_or("ws_reason_video_format")?;
    Ok((mime, md.len()))
}

fn normalize_unicode(s: &str) -> Option<String> {
    let src: Vec<u16> = s.encode_utf16().collect();
    let need = unsafe { NormalizeString(NormalizationC, &src, None) };
    if need <= 0 {
        return None;
    }
    let mut dst = vec![0u16; need as usize];
    let got = unsafe { NormalizeString(NormalizationC, &src, Some(&mut dst)) };
    if got <= 0 || got as usize > dst.len() {
        return None;
    }
    let mut got = got as usize;
    if got > 0 && dst[got - 1] == 0 {
        got -= 1;
    }
    String::from_utf16(&dst[..got]).ok()
}

fn stamp(path: &Path) -> Option<(u64, u64)> {
    let md = fs::metadata(path).ok()?;
    let modified = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((md.len(), modified))
}

/// Full-name Unicode-normalized matches in `dir`; never partial. `None` when the directory or an
/// entry cannot be read, so callers fail closed.
fn normalized_matches(dir: &Path, part: &OsStr) -> Option<Vec<std::ffi::OsString>> {
    let want = normalize_unicode(part.to_str()?)?;
    let mut matches = Vec::new();
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        if normalize_unicode(text).as_deref() == Some(want.as_str()) {
            matches.push(name);
        }
    }
    Some(matches)
}

/// A relative path inside `base`, with no `.`/`..`/absolute component and no symlink or reparse
/// point anywhere between `base` and the file. A missing component is retried only as one exact
/// Unicode-normalized name match; zero or multiple matches are refused.
fn safe_file(base: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    if rel.is_absolute() {
        return None;
    }
    let mut parts: Vec<&OsStr> = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s),
            _ => return None,
        }
    }
    let mut cur = base.to_path_buf();
    for part in parts {
        let exact = cur.join(part);
        match fs::symlink_metadata(&exact) {
            Ok(md) => {
                if md.file_type().is_symlink() || is_reparse(&md) {
                    return None;
                }
                cur = exact;
            }
            Err(_) => {
                let matches = normalized_matches(&cur, part)?;
                if matches.len() != 1 {
                    return None;
                }
                let matched = cur.join(&matches[0]);
                let md = fs::symlink_metadata(&matched).ok()?;
                if md.file_type().is_symlink() || is_reparse(&md) {
                    return None;
                }
                cur = matched;
            }
        }
    }
    if !safe_chain(base, &cur) {
        return None;
    }
    let canon = cur.canonicalize().ok()?;
    if canon == base || !canon.starts_with(base) {
        return None;
    }
    fs::metadata(&canon)
        .ok()
        .filter(|m| m.is_file())
        .map(|_| canon)
}

fn safe_chain(base: &Path, path: &Path) -> bool {
    let mut cur = path;
    loop {
        let Ok(md) = fs::symlink_metadata(cur) else {
            return false;
        };
        if md.file_type().is_symlink() || is_reparse(&md) {
            return false;
        }
        if cur == base {
            return true;
        }
        let Some(parent) = cur.parent() else {
            return false;
        };
        if !parent.starts_with(base) {
            return false;
        }
        cur = parent;
    }
}

fn is_reparse(md: &fs::Metadata) -> bool {
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn head(path: &Path, n: usize) -> Option<Vec<u8>> {
    let mut b = vec![0u8; n];
    let mut f = File::open(path).ok()?;
    let got = f.read(&mut b).ok()?;
    b.truncate(got);
    Some(b)
}

/// The format comes from the signature, not the extension.
fn video_magic(b: &[u8]) -> Option<&'static str> {
    if b.len() >= 8 && &b[4..8] == b"ftyp" {
        Some("video/mp4")
    } else if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        Some("video/webm")
    } else if b.len() >= 16
        && b[..16]
            == [
                0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62,
                0xCE, 0x6C,
            ]
    {
        Some("video/x-ms-wmv")
    } else {
        None
    }
}

/// The short label shown in the page; the format comes from the signature, not the extension.
fn video_format(mime: &str) -> &'static str {
    match mime {
        "video/mp4" => "MP4",
        "video/webm" => "WebM",
        _ => "WMV",
    }
}

fn image_mime_file(path: &Path) -> Option<&'static str> {
    let md = fs::metadata(path).ok()?;
    if !md.is_file() || md.len() == 0 || md.len() > MAX_PREVIEW {
        return None;
    }
    let b = head(path, 12)?;
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.starts_with(b"BM") {
        Some("image/bmp")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("njw-workshop-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A valid 24-bit BMP so WIC can really decode the card preview. Header-only stubs are used
    /// only where the test expects the picture to be refused or undecodable.
    fn bmp(w: u32, h: u32) -> Vec<u8> {
        let row = (w * 3 + 3) & !3;
        let mut b = Vec::new();
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&(54 + row * h).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&(w as i32).to_le_bytes());
        b.extend_from_slice(&(h as i32).to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&(row * h).to_le_bytes());
        b.extend_from_slice(&2835i32.to_le_bytes());
        b.extend_from_slice(&2835i32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        for y in 0..h {
            for x in 0..w {
                b.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
            }
            b.extend(std::iter::repeat(0).take((row - w * 3) as usize));
        }
        b
    }

    #[test]
    fn rejects_unsafe_paths() {
        let root = temp("paths");
        let item = root.join("123");
        fs::create_dir_all(&item).unwrap();
        fs::write(item.join("ok.mp4"), b"....ftyp").unwrap();
        let base = item.canonicalize().unwrap();
        assert!(safe_file(&base, "ok.mp4").is_some());
        assert!(safe_file(&base, "../ok.mp4").is_none());
        assert!(safe_file(&base, "./ok.mp4").is_none());
        assert!(safe_file(&base, r"C:\ok.mp4").is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unicode_normalization_is_canonical() {
        assert_eq!(normalize_unicode("e\u{301}"), Some("é".to_string()));
        assert_eq!(normalize_unicode("é"), Some("é".to_string()));
    }

    #[test]
    fn unicode_normalization_finds_exactly_one_safe_match() {
        let root = temp("unicode-one");
        let base = root.canonicalize().unwrap();
        let nfd = "cafe\u{301}.mp4";
        fs::write(base.join(nfd), b"....ftypisom").unwrap();
        let matches = normalized_matches(&base, OsStr::new("café.mp4")).unwrap();
        assert_eq!(matches.len(), 1);
        let got = safe_file(&base, "café.mp4").expect("normalized match");
        assert_eq!(got.file_name().unwrap(), OsStr::new(nfd));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unicode_normalization_rejects_ambiguous_matches() {
        let root = temp("unicode-ambiguous");
        let base = root.canonicalize().unwrap();
        let a = "a\u{030A}\u{0327}\u{0323}.mp4";
        let b = "a\u{0323}\u{030A}\u{0327}.mp4";
        let requested = "a\u{0327}\u{0323}\u{030A}.mp4";
        fs::write(base.join(a), b"....ftypisom").unwrap();
        fs::write(base.join(b), b"....ftypisom").unwrap();
        assert_eq!(
            fs::read_dir(&base).unwrap().count(),
            2,
            "two distinct names"
        );
        let matches = normalized_matches(&base, OsStr::new(requested)).unwrap();
        assert_eq!(matches.len(), 2, "two normalized matches are ambiguous");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unicode_normalization_does_not_partial_match() {
        let root = temp("unicode-partial");
        let base = root.canonicalize().unwrap();
        fs::write(base.join("long name.mp4"), b"....ftypisom").unwrap();
        assert!(safe_file(&base, "name.mp4").is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn scans_supported_and_unsupported_items_with_safe_previews() {
        let root = temp("scan");
        let item = root.join("456");
        fs::create_dir_all(&item).unwrap();
        fs::write(
            item.join("project.json"),
            format!(
                "\u{feff}{}",
                r#"{"type":"video","title":"Rain","file":"rain.mp4","preview":"preview.bmp"}"#
            ),
        )
        .unwrap();
        fs::write(item.join("rain.mp4"), b"....ftypisom").unwrap();
        fs::write(item.join("preview.bmp"), bmp(32, 32)).unwrap();
        let scene = root.join("789");
        fs::create_dir_all(&scene).unwrap();
        fs::write(
            scene.join("project.json"),
            r#"{"type":"scene","title":"Scene","file":"scene.pkg","preview":"preview.bmp"}"#,
        )
        .unwrap();
        fs::write(scene.join("preview.bmp"), bmp(32, 32)).unwrap();
        let missing = root.join("999");
        fs::create_dir_all(&missing).unwrap();
        fs::write(
            missing.join("project.json"),
            r#"{"type":"video","title":"Gone","file":"gone.mp4"}"#,
        )
        .unwrap();
        for (id, ty, file) in [
            (790, "web", "index.html"),
            (791, "application", "app.exe"),
            (792, "font", "font.dat"),
        ] {
            let dir = root.join(id.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("project.json"),
                format!(r#"{{"type":"{ty}","title":"Test","file":"{file}"}}"#),
            )
            .unwrap();
        }
        let mut cache = ScanCache::default();
        let items = scan_root(&root, &mut cache, true).unwrap();
        assert_eq!(items.len(), 6);
        let video = items.iter().find(|i| i.id == 456).unwrap();
        assert!(video.supported);
        assert_eq!(video.kind, "video");
        assert_eq!(video.reason, None);
        assert_eq!(video.format, Some("MP4"));
        assert!(video
            .preview_data
            .as_deref()
            .is_some_and(|d| d.starts_with("data:image/jpeg;base64,/9j/")));
        let scene = items.iter().find(|i| i.id == 789).unwrap();
        assert!(!scene.supported);
        assert_eq!(scene.kind, "scene");
        assert_eq!(scene.reason, Some("ws_reason_scene"));
        assert!(
            scene.preview_data.is_some(),
            "a safe preview is still shown"
        );
        let missing = items.iter().find(|i| i.id == 999).unwrap();
        assert!(!missing.supported);
        assert_eq!(missing.kind, "video");
        assert_eq!(missing.reason, Some("ws_reason_video_missing"));
        for (id, kind, reason) in [
            (790, "web", "ws_reason_web"),
            (791, "application", "ws_reason_application"),
            (792, "unknown", "ws_reason_unknown"),
        ] {
            let item = items.iter().find(|i| i.id == id).unwrap();
            assert!(!item.supported);
            assert_eq!((item.kind, item.reason), (kind, Some(reason)));
        }
        // a second scan reuses the decoded preview instead of reading and encoding it again
        let again = scan_root(&root, &mut cache, true).unwrap();
        let video_again = again.iter().find(|i| i.id == 456).unwrap();
        assert!(Arc::ptr_eq(
            video.preview_data.as_ref().unwrap(),
            video_again.preview_data.as_ref().unwrap()
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn scan_root_reports_an_unreadable_root() {
        let root = temp("scan-missing");
        let missing = root.join("nope");
        assert_eq!(
            scan_root(&missing, &mut ScanCache::default(), true).err(),
            Some("ws_err_access")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn preview_cache_keeps_its_total_size_bounded() {
        let mut cache = PreviewCache::with_limit(100);
        let reads = std::cell::Cell::new(0);
        let read = |v: String| {
            reads.set(reads.get() + 1);
            Some(v)
        };
        cache.get(1, "k1".into(), || read("a".repeat(60)));
        cache.get(2, "k2".into(), || read("b".repeat(60)));
        assert!(cache.total_bytes() <= 100, "the oldest entry made room");
        // the dropped entry is rebuilt from disk instead of staying a blank card
        let again = cache.get(1, "k1".into(), || read("a".repeat(60)));
        assert_eq!(again.as_deref(), Some("a".repeat(60).as_str()));
        assert_eq!(reads.get(), 3);
        assert!(cache.total_bytes() <= 100);
    }

    #[test]
    fn preview_cache_rebuilds_only_when_the_file_stamp_changes() {
        let mut cache = PreviewCache::new();
        let reads = std::cell::Cell::new(0);
        let read = |v: &str| {
            reads.set(reads.get() + 1);
            Some(v.to_string())
        };
        let one = cache.get(7, "a".into(), || read("one"));
        let same = cache.get(7, "a".into(), || read("two"));
        assert!(Arc::ptr_eq(one.as_ref().unwrap(), same.as_ref().unwrap()));
        assert_eq!(reads.get(), 1);
        let changed = cache.get(7, "b".into(), || read("three"));
        assert_eq!(changed.as_deref(), Some("three"));
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn a_periodic_scan_does_not_resend_an_unchanged_preview() {
        let root = temp("scan-resend");
        let dir = item(&root, 421, "scene", "scene.pkg");
        fs::write(dir.join("preview.bmp"), bmp(48, 27)).unwrap();
        fs::write(
            dir.join("project.json"),
            r#"{"type":"scene","title":"Test","file":"scene.pkg","preview":"preview.bmp"}"#,
        )
        .unwrap();
        let mut cache = ScanCache::default();
        let first = scan_root(&root, &mut cache, true).unwrap();
        assert!(first[0].preview_sent && first[0].preview_data.is_some());
        // the 10-second scan finds nothing new: the page keeps the picture it already shows
        let again = scan_root(&root, &mut cache, false).unwrap();
        assert!(!again[0].preview_sent);
        assert!(again[0].preview_data.is_none());
        // a full scan asks again and gets the same cached string, not a second decode
        let full = scan_root(&root, &mut cache, true).unwrap();
        assert!(full[0].preview_sent);
        assert!(Arc::ptr_eq(
            first[0].preview_data.as_ref().unwrap(),
            full[0].preview_data.as_ref().unwrap()
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn marks_bad_video_signature_unsupported() {
        let root = temp("magic");
        let item = root.join("111");
        fs::create_dir_all(&item).unwrap();
        fs::write(
            item.join("project.json"),
            r#"{"type":"video","title":"Fake","file":"fake.mp4"}"#,
        )
        .unwrap();
        fs::write(item.join("fake.mp4"), b"MZ not a video").unwrap();
        let items = scan_root(&root, &mut ScanCache::default(), true).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, "video");
        assert!(!items[0].supported);
        assert_eq!(items[0].reason, Some("ws_reason_video_format"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn items_carry_the_folder_creation_time_for_date_sorting() {
        let root = temp("added");
        item(&root, 901, "scene", "scene.pkg");
        let items = scan_root(&root, &mut ScanCache::default(), true).unwrap();
        assert_eq!(items.len(), 1);
        assert!(
            items[0].added > 0,
            "the Workshop folder time is available for sorting"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_static_card_preview_is_a_scaled_jpeg_never_the_original() {
        let root = temp("preview-jpeg");
        let dir = item(&root, 430, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        let original = bmp(640, 360);
        fs::write(dir.join("preview.bmp"), &original).unwrap();
        fs::write(
            dir.join("project.json"),
            r#"{"type":"video","title":"Rain","file":"rain.mp4","preview":"preview.bmp"}"#,
        )
        .unwrap();
        let items = scan_root(&root, &mut ScanCache::default(), true).unwrap();
        let data = items[0].preview_data.as_deref().expect("a card picture");
        let b64 = data
            .strip_prefix("data:image/jpeg;base64,")
            .expect("the card preview keeps the JPEG MIME");
        assert!(b64.starts_with("/9j/"), "base64 of the JPEG SOI, not of a BMP/PNG payload");
        let full = format!("data:image/bmp;base64,{}", super::super::thumbs::base64(&original));
        assert!(data.len() < full.len() / 4, "a scaled picture, not the full-size original");
        assert_ne!(data, full);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_animated_gif_preview_keeps_its_bytes_so_the_card_animates() {
        let root = temp("preview-gif");
        let dir = item(&root, 431, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        // one valid 1x1 GIF; the animated ones take exactly the same branch (see the real-file test)
        const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
        fs::write(dir.join("preview.gif"), GIF).unwrap();
        fs::write(
            dir.join("project.json"),
            r#"{"type":"video","title":"Rain","file":"rain.mp4","preview":"preview.gif"}"#,
        )
        .unwrap();
        let items = scan_root(&root, &mut ScanCache::default(), true).unwrap();
        let data = items[0].preview_data.as_deref().expect("a card picture");
        assert!(data.starts_with("data:image/gif;base64,R0lGOD"), "the GIF stays a GIF");
        assert_eq!(
            data,
            format!("data:image/gif;base64,{}", super::super::thumbs::base64(GIF)),
            "an animated preview is never re-encoded to a still JPEG"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// The machine has real animated Workshop previews; when one is present, prove that its GIF
    /// reaches the page byte for byte (all frames intact) instead of being flattened by WIC.
    #[test]
    fn a_real_animated_workshop_gif_is_preserved_frame_for_frame() {
        let dir = PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\workshop\content\431960\3151551777");
        if !dir.join("preview.gif").is_file() {
            return; // a machine without that Workshop item
        }
        let base = dir.canonicalize().unwrap();
        let gif = fs::read(base.join("preview.gif")).unwrap();
        let frames = gif.windows(2).filter(|w| w[0] == 0x21 && w[1] == 0xF9).count();
        assert!(frames > 1, "the fixture is really animated");
        let item = read_item(&base, 3151551777, &mut ScanCache::default(), true).expect("item");
        assert_eq!(
            item.preview_data.as_deref(),
            Some(format!("data:image/gif;base64,{}", super::super::thumbs::base64(&gif)).as_str())
        );
    }

    #[test]
    fn an_undecodable_preview_does_not_fall_back_to_the_original() {
        let root = temp("preview-broken");
        let dir = item(&root, 432, "scene", "scene.pkg");
        fs::write(dir.join("preview.png"), b"\x89PNG\r\n\x1a\nnot really a png").unwrap();
        fs::write(
            dir.join("project.json"),
            r#"{"type":"scene","title":"Broken","file":"scene.pkg","preview":"preview.png"}"#,
        )
        .unwrap();
        let items = scan_root(&root, &mut ScanCache::default(), true).unwrap();
        assert!(
            items[0].preview_data.is_none(),
            "the full-size original is never sent when scaling fails"
        );
        let _ = fs::remove_dir_all(root);
    }

    // ---- stage 2: manual import ----

    const MP4: &[u8] = b"....ftypisomrain";

    fn item(root: &Path, id: u64, ty: &str, file: &str) -> PathBuf {
        let dir = root.join(id.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("project.json"),
            format!(r#"{{"type":"{ty}","title":"Test","file":"{file}"}}"#),
        )
        .unwrap();
        dir
    }

    #[test]
    fn imports_video_and_repeats_with_a_unique_name() {
        let root = temp("import");
        let dir = item(&root, 801, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        let lib = root.join("lib");

        let a = import_dir(&dir, 801, &lib).unwrap();
        assert_eq!(fs::read(&a).unwrap(), MP4);
        assert_eq!(a.file_name().unwrap(), "rain.mp4");

        // importing the same Workshop file again is allowed and must not overwrite the first copy
        let b = import_dir(&dir, 801, &lib).unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read(&b).unwrap(), MP4);
        assert_eq!(b.file_name().unwrap(), "rain (2).mp4");

        // the Workshop original stays where it was
        assert_eq!(fs::read(dir.join("rain.mp4")).unwrap(), MP4);
        assert!(fs::read_dir(&lib).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("project.json")));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_rejects_bad_signature() {
        let root = temp("import-magic");
        let dir = item(&root, 802, "video", "fake.mp4");
        fs::write(dir.join("fake.mp4"), b"MZ not a video").unwrap();
        let lib = root.join("lib");
        assert_eq!(import_dir(&dir, 802, &lib), Err("ws_reason_video_format"));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_rejects_scene_web_application_and_unknown() {
        let root = temp("import-types");
        let lib = root.join("lib");
        for (id, ty, file, reason) in [
            (803, "scene", "scene.pkg", "ws_reason_scene"),
            (804, "web", "index.html", "ws_reason_web"),
            (805, "application", "app.exe", "ws_reason_application"),
            (818, "font", "font.dat", "ws_reason_unknown"),
        ] {
            let dir = item(&root, id, ty, file);
            // even a valid video signature must not make a non-video project importable
            fs::write(dir.join(file), MP4).unwrap();
            assert_eq!(import_dir(&dir, id, &lib), Err(reason), "{ty}");
        }
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unsupported_type_is_rejected_even_with_an_existing_record() {
        let root = temp("import-existing-unsupported");
        let dir = item(&root, 813, "scene", "scene.pkg");
        let lib = root.join("lib");
        let existing = lib.join("already.mp4");
        let got = import_dir_with(&dir, 813, &lib, |_| Some(existing.clone()), |_, _| Ok(None));
        assert_eq!(got, Err("ws_reason_scene"));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_rejects_parent_escape() {
        let root = temp("import-escape");
        fs::write(root.join("outside.mp4"), MP4).unwrap();
        let dir = item(&root, 806, "video", "../outside.mp4");
        let lib = root.join("lib");
        assert_eq!(import_dir(&dir, 806, &lib), Err("ws_reason_video_missing"));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_rejects_reparse_points() {
        let root = temp("import-reparse");
        let dir = item(&root, 807, "video", "link/evil.mp4");
        // the junction points inside the item folder, so only the reparse check (not the
        // canonical-path escape check) can reject it
        let real = dir.join("real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("evil.mp4"), MP4).unwrap();
        let link = dir.join("link");
        // a directory junction is a reparse point and, unlike a symlink, needs no privilege
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !made {
            eprintln!("junctions are not available here; skipping the reparse test");
            let _ = fs::remove_dir_all(root);
            return;
        }
        let lib = root.join("lib");
        assert_eq!(import_dir(&dir, 807, &lib), Err("ws_reason_video_missing"));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_reports_a_copy_error() {
        let root = temp("import-copy");
        let dir = item(&root, 808, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        // a component that cannot be created: the space check passes on the existing parent,
        // then the copy itself fails and no entry is added
        let lib = root.join("x".repeat(300));
        assert_eq!(import_dir(&dir, 808, &lib), Err("ws_err_copy"));
        assert!(!lib.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_returns_existing_without_copying() {
        let root = temp("import-existing");
        let dir = item(&root, 809, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        let lib = root.join("lib");
        let existing = lib.join("already.mp4");
        let got = import_dir_with(&dir, 809, &lib, |_| Some(existing.clone()), |_, _| Ok(None));
        assert_eq!(got, Ok(Import::Existing(existing)));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_uses_one_safe_normalized_match() {
        let root = temp("import-unicode");
        let dir = item(&root, 814, "video", "café.mp4");
        let nfd = "cafe\u{301}.mp4";
        fs::write(dir.join(nfd), MP4).unwrap();
        let lib = root.join("lib");
        let dest = import_dir(&dir, 814, &lib).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), MP4);
        assert!(dir.join(nfd).is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unsupported_preview_uses_the_same_safe_checks() {
        let root = temp("unsupported-preview");
        let good = item(&root, 816, "scene", "scene.pkg");
        fs::write(good.join("preview.bmp"), bmp(32, 32)).unwrap();
        fs::write(
            good.join("project.json"),
            r#"{"type":"scene","title":"Scene","file":"scene.pkg","preview":"preview.bmp"}"#,
        )
        .unwrap();
        let bad = item(&root, 817, "scene", "scene.pkg");
        fs::write(root.join("outside.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        fs::write(
            bad.join("project.json"),
            r#"{"type":"scene","title":"Scene2","file":"scene.pkg","preview":"../outside.png"}"#,
        )
        .unwrap();
        let items = scan_root(&root, &mut ScanCache::default(), true).unwrap();
        let good = items.iter().find(|i| i.id == 816).unwrap();
        assert!(good.preview_data.is_some());
        assert_eq!(good.reason, Some("ws_reason_scene"));
        let bad = items.iter().find(|i| i.id == 817).unwrap();
        assert!(
            bad.preview_data.is_none(),
            "a preview outside the item is refused"
        );
        assert_eq!(bad.reason, Some("ws_reason_scene"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_records_the_id_once_and_survives_metadata_changes() {
        let root = temp("import-record");
        let dir = item(&root, 810, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        let lib = root.join("lib");
        let saved = std::cell::RefCell::new(Vec::<(u64, PathBuf)>::new());
        let existing = |id: u64| {
            saved
                .borrow()
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, p)| p.clone())
        };
        let record = |id: u64, file: &Path| {
            saved.borrow_mut().push((id, file.to_path_buf()));
            Ok(None)
        };
        let first = import_dir_with(&dir, 810, &lib, &existing, record).unwrap();
        let first_path = match first {
            Import::New(p) => p,
            Import::Existing(_) => panic!("first import must be new"),
        };
        assert_eq!(saved.borrow().len(), 1);
        // Workshop metadata changes do not make the same id importable again
        fs::write(
            dir.join("project.json"),
            r#"{"type":"video","title":"Changed","file":"rain.mp4"}"#,
        )
        .unwrap();
        let second = import_dir_with(&dir, 810, &lib, &existing, |_, _| Ok(None)).unwrap();
        assert_eq!(second, Import::Existing(first_path));
        assert_eq!(fs::read_dir(&lib).unwrap().count(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_concurrent_record_removes_the_new_copy() {
        let root = temp("import-race");
        let dir = item(&root, 811, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        let lib = root.join("lib");
        let other = lib.join("already.mp4");
        let got = import_dir_with(&dir, 811, &lib, |_| None, |_, _| Ok(Some(other.clone())));
        assert_eq!(got, Ok(Import::Existing(other)));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_record_failure_removes_the_new_copy() {
        let root = temp("import-record-fail");
        let dir = item(&root, 812, "video", "rain.mp4");
        fs::write(dir.join("rain.mp4"), MP4).unwrap();
        let lib = root.join("lib");
        let got = import_dir_with(&dir, 812, &lib, |_| None, |_, _| Err(()));
        assert_eq!(got, Err("ws_err_config"));
        assert!(!lib.exists() || fs::read_dir(&lib).unwrap().next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn one_import_per_id_at_a_time() {
        let first = Busy::claim(900).unwrap();
        assert_eq!(Busy::claim(900).err(), Some("ws_err_busy"));
        drop(first);
        assert!(Busy::claim(900).is_ok());
    }
}
