//! The library folder as the settings window manages it: listing with sort, one level of real
//! subfolders, renames and moves that never overwrite, and removal through the Recycle Bin.
//! Every path that arrives from the page is checked here (`in_library`); the page is never the guard.
use crate::config::{Config, LibSort, SortKey};
use crate::install::same_path;
use serde_json::{json, Value};
use std::hash::{Hash, Hasher};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileW, MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, MOVE_FILE_FLAGS,
    WIN32_FIND_DATAW,
};
use windows::Win32::UI::Shell::*;

pub struct Entry { pub path: PathBuf, pub name: String, pub folder: String, pub kind: &'static str, pub size: u64, pub modified: u64, pub added: u64 }

fn secs(t: std::io::Result<SystemTime>) -> u64 { t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0) }

/// Every operation that changes the library folder holds this lock. The settings window runs each
/// command on its own thread, so without it two moves could pick the same free name and one would
/// fail, and two renames could race between the "name is free" check and the rename itself.
static OP_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_ops() -> MutexGuard<'static, ()> { OP_LOCK.lock().unwrap_or_else(|e| e.into_inner()) }

const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0xFFFF_0FFF;
/// Known redirecting reparse points: a junction and a symbolic link.
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// One path component as the library boundary sees it. Only `Plain` and a confirmed OneDrive
/// `Cloud` placeholder may be used; `Forbidden` and `Unknown` both refuse the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComponentKind { Plain, Cloud, Forbidden, Unknown }

/// Classify a component from its metadata and, for a reparse point, the attributes/tag that
/// `FindFirstFileW` reported. Pure, so the fail-closed rules are testable without touching disk.
/// `lookup` is `None` when the tag lookup failed; a lookup that no longer shows a reparse point
/// is treated the same way. Anything not positively identified as a supported cloud placeholder
/// is refused.
fn classify_component(reparse: bool, lookup: Option<(bool, u32)>) -> ComponentKind {
    if !reparse { return ComponentKind::Plain; }
    let Some((lookup_reparse, tag)) = lookup else { return ComponentKind::Unknown };
    if !lookup_reparse { return ComponentKind::Unknown; }
    if tag & IO_REPARSE_TAG_CLOUD_MASK == IO_REPARSE_TAG_CLOUD { return ComponentKind::Cloud; }
    if matches!(tag, IO_REPARSE_TAG_MOUNT_POINT | IO_REPARSE_TAG_SYMLINK) { return ComponentKind::Forbidden; }
    ComponentKind::Unknown
}

/// A path may cross only a plain component or a confirmed OneDrive cloud placeholder. A failed
/// lookup or an unrecognized reparse point must deny, never allow.
fn allows_component(kind: ComponentKind) -> bool {
    matches!(kind, ComponentKind::Plain | ComponentKind::Cloud)
}

/// Classify one on-disk component. A metadata error (missing path, denied access) is `Unknown`,
/// not a plain component.
fn component_kind(p: &Path) -> ComponentKind {
    let Ok(m) = std::fs::symlink_metadata(p) else { return ComponentKind::Unknown };
    let reparse = m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    if !reparse { return ComponentKind::Plain; }
    let mut data = WIN32_FIND_DATAW::default();
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let lookup = unsafe {
        match FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data) {
            Ok(h) => {
                let _ = FindClose(h);
                Some((data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0, data.dwReserved0))
            }
            // A Win32 failure cannot prove the component is harmless: leave it unclassified.
            Err(_) => None,
        }
    };
    classify_component(reparse, lookup)
}

/// True when an entry must be skipped: anything that is not a plain component or a confirmed
/// OneDrive cloud placeholder. A lookup error counts as a skip (fail closed).
fn redirects(p: &Path) -> bool {
    !allows_component(component_kind(p))
}

/// The component exists and is not a junction/symlink or any unclassified reparse point.
fn real_component(p: &Path) -> bool {
    allows_component(component_kind(p))
}

/// `p` is `lib` or below it and every component below `lib` is real (see `real_component`).
/// The check walks the path immediately before an operation, so a junction swapped in after the
/// page was read is not trusted just because the lexical path looks right.
fn real_below(lib: &Path, p: &Path) -> bool {
    let mut cur = p;
    loop {
        if same_path(cur, lib) { return true; }
        let Some(parent) = cur.parent() else { return false };
        if same_path(parent, cur) { return false; }
        if !real_component(cur) { return false; }
        cur = parent;
    }
}

/// Media files in the library folder and in its subfolders one level down. Junction/symlink
/// subfolders are not entered: their contents are not part of the library.
pub fn scan(lib: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut one = |dir: &Path, folder: &str| {
        if !folder_ok(lib, dir) { return; }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if redirects(&p) { continue; }
            let Some(kind) = crate::media::kind(&p) else { continue };
            let Ok(m) = e.metadata() else { continue };
            if !m.is_file() { continue; }
            let modified = secs(m.modified());
            let added = match secs(m.created()) { 0 => modified, c => c };
            out.push(Entry { name: e.file_name().to_string_lossy().into_owned(), path: p, folder: folder.to_string(), kind, size: m.len(), modified, added });
        }
    };
    one(lib, "");
    for (name, _) in folders(lib) { one(&lib.join(&name), &name); }
    out
}

/// Real subfolders of the library with their media counts, by name. A junction/symlink is not a
/// real subfolder and is left out, together with anything it points at.
pub fn folders(lib: &Path) -> Vec<(String, usize)> {
    let mut v: Vec<(String, usize)> = std::fs::read_dir(lib).into_iter().flatten().flatten()
        .filter(|e| !redirects(&e.path()) && e.path().is_dir())
        .map(|e| {
            let n = std::fs::read_dir(e.path()).into_iter().flatten().flatten()
                .filter(|f| !redirects(&f.path()) && crate::media::kind(&f.path()).is_some()).count();
            (e.file_name().to_string_lossy().into_owned(), n)
        })
        .filter(|(n, _)| !n.starts_with('.') && !n.starts_with('$'))
        .collect();
    v.sort_by_key(|(n, _)| n.to_lowercase());
    v
}

/// Order the list. Random is a fixed shuffle for `seed`, so the grid does not reshuffle on every repaint.
pub fn sort(v: &mut [Entry], s: LibSort, seed: u64) {
    let name = |e: &Entry| e.name.to_lowercase();
    match s.key {
        SortKey::Name => v.sort_by_key(name),
        SortKey::Added => v.sort_by_key(|e| (e.added, name(e))),
        SortKey::Modified => v.sort_by_key(|e| (e.modified, name(e))),
        SortKey::Size => v.sort_by_key(|e| (e.size, name(e))),
        SortKey::Type => v.sort_by_key(|e| (e.kind, name(e))),
        SortKey::Random => v.sort_by_key(|e| { let mut h = std::collections::hash_map::DefaultHasher::new(); (e.path.to_string_lossy().to_lowercase(), seed).hash(&mut h); h.finish() }),
    }
    if s.desc && s.key != SortKey::Random { v.reverse(); }
}

pub fn list(lib: &Path, s: LibSort, seed: u64) -> Vec<Entry> { let mut v = scan(lib); sort(&mut v, s, seed); v }

/// What the page gets: the files in order (with the data to sort and filter by) and the folders.
pub fn payload(c: &Config, seed: u64) -> (Value, Value) {
    let files = list(&c.library, c.lib_sort, seed).into_iter().map(|e| json!({
        "path": e.path, "name": e.name, "kind": e.kind, "folder": e.folder,
        "size": e.size, "modified": e.modified, "added": e.added })).collect();
    let folders = folders(&c.library).into_iter().map(|(name, n)| json!({"name": name, "n": n})).collect();
    (Value::Array(files), Value::Array(folders))
}

// ---- names and paths ----

/// A file or folder name the user typed: one path component Windows accepts.
pub fn valid_name(n: &str) -> bool {
    let t = n.trim();
    if t.is_empty() || t.chars().count() > 100 || t != n || n.ends_with('.') || n == "." || n == ".." { return false; }
    if n.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c)) { return false; }
    let stem = n.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| ('1'..='9').contains(&c)));
    !reserved
}

/// `p` is a file directly in the library folder or in one of its subfolders; no `..`, no other
/// place, and no junction/symlink component below the library root.
pub fn in_library(lib: &Path, p: &Path) -> bool {
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) { return false; }
    let Some(dir) = p.parent() else { return false };
    let lexical = same_path(dir, lib) || dir.parent().is_some_and(|d| same_path(d, lib));
    lexical && real_below(lib, p)
}

/// `dir` is the library folder itself or a real (not junction/symlink) direct subfolder of it.
fn folder_ok(lib: &Path, dir: &Path) -> bool {
    same_path(dir, lib) || (dir.parent().is_some_and(|d| same_path(d, lib)) && dir.is_dir() && real_component(dir))
}

/// `stem.ext`, or `stem (2).ext`, `stem (3).ext` … until the name is free in `dir`. The caller
/// holds `OP_LOCK`; the later rename is still no-replace, so an outside process cannot make it
/// overwrite a file that appeared in the meantime.
pub fn free_name(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let make = |s: String| if ext.is_empty() { dir.join(s) } else { dir.join(format!("{s}.{ext}")) };
    let mut dest = make(stem.to_string());
    let mut i = 2;
    while dest.exists() { dest = make(format!("{stem} ({i})")); i += 1; }
    dest
}

fn stem_ext(p: &Path) -> (String, String) {
    (p.file_stem().unwrap_or_default().to_string_lossy().into_owned(), p.extension().unwrap_or_default().to_string_lossy().into_owned())
}

/// Windows rename that never replaces an existing destination: `MoveFileExW` without
/// `MOVEFILE_REPLACE_EXISTING`. `std::fs::rename` is not used because on Windows it replaces.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    let f: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let t: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { MoveFileExW(PCWSTR(f.as_ptr()), PCWSTR(t.as_ptr()), MOVE_FILE_FLAGS(0)) }
        .map_err(|e| std::io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32))
}

/// Win32 error from a destination that already exists (file or directory).
fn exists_error(e: &std::io::Error) -> bool { matches!(e.raw_os_error(), Some(80) | Some(183)) }

/// Rename retried while a playing video still holds the file (sharing violation); anything else fails at once.
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = Ok(());
    for _ in 0..16 {
        last = rename_noreplace(from, to);
        match &last { Err(e) if matches!(e.raw_os_error(), Some(32) | Some(33)) => std::thread::sleep(Duration::from_millis(150)), _ => break }
    }
    last
}

// ---- operations; each returns what changed so the caller can repoint the config ----

/// Move files into `folder` ("" = the library folder). A name taken there gets a free one; nothing
/// is overwritten, and the whole batch is serialized with every other library change.
pub fn move_files(lib: &Path, files: &[PathBuf], folder: &str) -> (Vec<(PathBuf, PathBuf)>, usize) {
    let _g = lock_ops();
    let dir = if folder.is_empty() { lib.to_path_buf() } else if valid_name(folder) { lib.join(folder) } else { return (vec![], files.len()) };
    if !folder_ok(lib, &dir) { return (vec![], files.len()); }
    let (mut done, mut failed) = (vec![], 0);
    for f in files {
        if !in_library(lib, f) || !f.is_file() || crate::media::kind(f).is_none() { failed += 1; continue; }
        if f.parent().is_some_and(|d| same_path(d, &dir)) { continue; }
        let (stem, ext) = stem_ext(f);
        let mut moved = None;
        // The free name was chosen under the lock; if an outside process created it anyway, the
        // no-replace rename fails and the next free name is tried instead of replacing that file.
        for _ in 0..8 {
            let dest = free_name(&dir, &stem, &ext);
            match rename_retry(f, &dest) {
                Ok(()) => { moved = Some(dest); break; }
                Err(e) if exists_error(&e) => continue,
                Err(_) => break,
            }
        }
        match moved { Some(dest) => done.push((f.clone(), dest)), None => failed += 1 }
    }
    (done, failed)
}

/// Give a file a new name (the extension stays). A name that exists is refused, never replaced.
pub fn rename_file(lib: &Path, f: &Path, stem: &str) -> Result<PathBuf, &'static str> {
    let _g = lock_ops();
    if !in_library(lib, f) || !f.is_file() || crate::media::kind(f).is_none() { return Err("lib_err_path"); }
    if !valid_name(stem) { return Err("lib_err_name"); }
    let (_, ext) = stem_ext(f);
    let dest = f.with_file_name(if ext.is_empty() { stem.to_string() } else { format!("{stem}.{ext}") });
    if dest.exists() && !same_path(&dest, f) { return Err("lib_err_exists"); }
    match rename_retry(f, &dest) {
        Ok(()) => Ok(dest),
        Err(e) if exists_error(&e) => Err("lib_err_exists"),
        Err(_) => Err("lib_err_busy"),
    }
}

pub fn make_folder(lib: &Path, name: &str) -> Result<PathBuf, &'static str> {
    let _g = lock_ops();
    if !valid_name(name) { return Err("lib_err_name"); }
    let d = lib.join(name);
    if d.exists() { return Err("lib_err_exists"); }
    match std::fs::create_dir(&d) {
        Ok(()) => Ok(d),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err("lib_err_exists"),
        Err(_) => Err("lib_err_busy"),
    }
}

pub fn rename_folder(lib: &Path, from: &str, to: &str) -> Result<(PathBuf, PathBuf), &'static str> {
    let _g = lock_ops();
    if !valid_name(from) || !valid_name(to) { return Err("lib_err_name"); }
    let (a, b) = (lib.join(from), lib.join(to));
    if !a.is_dir() || !real_component(&a) { return Err("lib_err_path"); }
    if std::fs::symlink_metadata(&b).is_ok() && !same_path(&a, &b) { return Err("lib_err_exists"); }
    match rename_retry(&a, &b) {
        Ok(()) => Ok((a, b)),
        Err(e) if exists_error(&e) => Err("lib_err_exists"),
        Err(_) => Err("lib_err_busy"),
    }
}

/// Only an empty real folder goes; a folder with anything in it is refused.
pub fn remove_folder(lib: &Path, name: &str) -> Result<(), &'static str> {
    let _g = lock_ops();
    if !valid_name(name) { return Err("lib_err_name"); }
    let d = lib.join(name);
    if !d.is_dir() || !real_component(&d) { return Err("lib_err_path"); }
    std::fs::remove_dir(&d).map_err(|_| "lib_err_not_empty")
}

/// The paths from the page that may be removed: real library media files that exist, nothing else.
pub fn removable(lib: &Path, paths: &[PathBuf]) -> Vec<PathBuf> {
    let _g = lock_ops();
    paths.iter().filter(|p| in_library(lib, p) && p.is_file() && crate::media::kind(p).is_some()).cloned().collect()
}

/// Send one file to the Recycle Bin (never a permanent delete). WANTNUKEWARNING makes Windows ask
/// instead of silently destroying a file the bin cannot hold.
pub fn recycle(p: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    // SHFileOperation deletes for good (no bin) when the path is not fully qualified
    if !p.is_absolute() { return Err("not an absolute path".into()); }
    let mut from: Vec<u16> = p.as_os_str().encode_wide().collect();
    from.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE, pFrom: windows::core::PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 { return Err(format!("0x{r:x}")); }
    if op.fAnyOperationsAborted.as_bool() { return Err("aborted".into()); }
    Ok(())
}

/// Recycle with a short retry (a playing video may still hold the file for a moment after the config changed).
#[cfg(test)]
pub fn recycle_retry(p: &Path) -> Result<(), String> { recycle_loop(p, || true) }

/// Shared retry loop; `ok` is checked before every attempt. `recycle_checked` uses it to stop as
/// soon as the path stops being a real library media file.
fn recycle_loop(p: &Path, ok: impl Fn() -> bool) -> Result<(), String> {
    let mut last = Ok(());
    for i in 0..10 {
        if !ok() { return Err("lib_err_path".into()); }
        last = recycle(p);
        if last.is_ok() || !p.exists() { return Ok(()); }
        if last.as_ref().is_err_and(|e| e == "aborted") || i == 9 { break; }
        std::thread::sleep(Duration::from_millis(200));
    }
    last
}

/// Recycle a file only after rechecking, under the operation lock and immediately before every
/// shell call, that it is still a real library media file. `removable` already filtered the list,
/// but the user can wait (and the folder can change) between that check and the Recycle Bin call;
/// the retries below therefore recheck instead of keeping the first answer.
pub fn recycle_checked(lib: &Path, p: &Path) -> Result<(), String> {
    let _g = lock_ops();
    recycle_loop(p, || in_library(lib, p) && p.is_file() && crate::media::kind(p).is_some())
}

// ---- keeping config.toml pointing at files that moved or went ----

/// Repoint every screen whose file `f` maps to a new path (also screens of unplugged monitors).
pub fn remap(c: &mut Config, f: impl Fn(&Path) -> Option<PathBuf>) {
    for s in c.screens.values_mut() { if let Some(n) = s.file.as_deref().and_then(&f) { s.file = Some(n); } }
    for w in &mut c.workshop_imports { if let Some(n) = f(&w.file) { w.file = n; } }
}

/// Where a screen goes when its file is removed: the next file in the list that stays, else the one before it, else nothing.
pub fn fallback(order: &[PathBuf], removed: &[PathBuf], cur: &Path) -> Option<PathBuf> {
    let gone = |p: &PathBuf| removed.iter().any(|r| same_path(r, p));
    let i = order.iter().position(|p| same_path(p, cur))?;
    order[i + 1..].iter().find(|p| !gone(p)).or_else(|| order[..i].iter().rev().find(|p| !gone(p))).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScreenCfg;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("njw-libtest-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    /// A directory junction; unlike a symlink it needs no developer mode or elevation.
    fn junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .is_ok_and(|s| s.success())
    }
    fn drop_dir(d: &Path) { let _ = std::fs::remove_dir_all(d); }
    fn entry(name: &str, kind: &'static str, size: u64, modified: u64, added: u64) -> Entry {
        Entry { path: PathBuf::from(format!(r"C:\lib\{name}")), name: name.into(), folder: String::new(), kind, size, modified, added }
    }
    fn names(v: &[Entry]) -> Vec<&str> { v.iter().map(|e| e.name.as_str()).collect() }

    #[test]
    fn sort_orders() {
        let mut v = vec![entry("b.mp4", "video", 50, 3, 1), entry("A.jpg", "still", 900, 1, 3), entry("c.png", "still", 10, 2, 2)];
        let s = |key, desc| LibSort { key, desc };
        sort(&mut v, s(SortKey::Name, false), 0);
        assert_eq!(names(&v), ["A.jpg", "b.mp4", "c.png"]);
        sort(&mut v, s(SortKey::Name, true), 0);
        assert_eq!(names(&v), ["c.png", "b.mp4", "A.jpg"]);
        sort(&mut v, s(SortKey::Size, false), 0);
        assert_eq!(names(&v), ["c.png", "b.mp4", "A.jpg"]);
        sort(&mut v, s(SortKey::Added, true), 0);
        assert_eq!(names(&v), ["A.jpg", "c.png", "b.mp4"]);
        sort(&mut v, s(SortKey::Modified, false), 0);
        assert_eq!(names(&v), ["A.jpg", "c.png", "b.mp4"]);
        sort(&mut v, s(SortKey::Type, false), 0);
        assert_eq!(names(&v), ["A.jpg", "c.png", "b.mp4"]);
        sort(&mut v, s(SortKey::Type, true), 0);
        assert_eq!(names(&v), ["b.mp4", "c.png", "A.jpg"]);
    }

    #[test]
    fn random_is_stable_for_a_seed_and_changes_with_it() {
        let make = || (0..40).map(|i| entry(&format!("f{i}.jpg"), "still", 1, 1, 1)).collect::<Vec<_>>();
        let r = LibSort { key: SortKey::Random, desc: false };
        let (mut a, mut b, mut c) = (make(), make(), make());
        sort(&mut a, r, 7);
        sort(&mut b, r, 7);
        sort(&mut c, r, 8);
        assert_eq!(names(&a), names(&b));
        assert_ne!(names(&a), names(&c));
        assert_ne!(names(&a), names(&make()), "a shuffle that leaves the order alone is not one");
    }

    #[test]
    fn folders_and_listing() {
        let lib = tmp("list");
        std::fs::create_dir_all(lib.join("Cars")).unwrap();
        std::fs::create_dir_all(lib.join("Empty")).unwrap();
        std::fs::create_dir_all(lib.join(".hidden")).unwrap();
        std::fs::create_dir_all(lib.join("Cars").join("deep")).unwrap();
        std::fs::write(lib.join("a.jpg"), b"x").unwrap();
        std::fs::write(lib.join("Cars").join("z.mp4"), b"xx").unwrap();
        std::fs::write(lib.join("Cars").join("n.txt"), b"x").unwrap();
        std::fs::write(lib.join("Cars").join("deep").join("lost.jpg"), b"x").unwrap();
        assert_eq!(folders(&lib), [("Cars".to_string(), 1), ("Empty".to_string(), 0)]);
        let v = list(&lib, LibSort::default(), 0);
        assert_eq!(names(&v), ["a.jpg", "z.mp4"]);
        assert_eq!((v[0].folder.as_str(), v[1].folder.as_str(), v[1].kind, v[1].size), ("", "Cars", "video", 2));
        assert!(v[0].added > 0 && v[0].modified > 0);
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn move_never_overwrites_and_stays_inside() {
        let d = tmp("move");
        let lib = d.join("lib");
        std::fs::create_dir_all(lib.join("Cars")).unwrap();
        std::fs::write(lib.join("a.jpg"), b"root").unwrap();
        std::fs::write(lib.join("Cars").join("a.jpg"), b"cars").unwrap();
        let outside = d.join("out.jpg");
        std::fs::write(&outside, b"o").unwrap();
        let (done, failed) = move_files(&lib, &[lib.join("a.jpg"), outside.clone()], "Cars");
        assert_eq!(failed, 1, "a file outside the library is refused");
        assert_eq!(done, [(lib.join("a.jpg"), lib.join("Cars").join("a (2).jpg"))]);
        assert_eq!(std::fs::read(lib.join("Cars").join("a.jpg")).unwrap(), b"cars");
        assert_eq!(std::fs::read(lib.join("Cars").join("a (2).jpg")).unwrap(), b"root");
        assert!(outside.is_file());
        // back to the root; a file already there is a no-op, a missing folder or a bad name fails
        let (done, _) = move_files(&lib, &[lib.join("Cars").join("a.jpg")], "");
        assert_eq!(done[0].1, lib.join("a.jpg"));
        assert_eq!(move_files(&lib, &[lib.join("a.jpg")], "").0.len(), 0);
        assert_eq!(move_files(&lib, &[lib.join("a.jpg")], "Nope").1, 1);
        assert_eq!(move_files(&lib, &[lib.join("a.jpg")], "..").1, 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reparse_classification_is_fail_closed() {
        assert_eq!(classify_component(false, None), ComponentKind::Plain, "a normal component needs no tag");
        assert!(allows_component(ComponentKind::Plain));
        assert_eq!(classify_component(true, Some((true, IO_REPARSE_TAG_CLOUD))), ComponentKind::Cloud);
        assert!(allows_component(ComponentKind::Cloud));
        assert_eq!(classify_component(true, Some((true, IO_REPARSE_TAG_CLOUD | 0xF000))), ComponentKind::Cloud, "cloud variants share the masked tag");
        assert_eq!(classify_component(true, Some((true, IO_REPARSE_TAG_MOUNT_POINT))), ComponentKind::Forbidden);
        assert_eq!(classify_component(true, Some((true, IO_REPARSE_TAG_SYMLINK))), ComponentKind::Forbidden);
        assert!(!allows_component(ComponentKind::Forbidden));
        assert_eq!(classify_component(true, Some((true, 0x1234_5678))), ComponentKind::Unknown, "an unknown tag is not trusted");
        assert!(!allows_component(ComponentKind::Unknown));
    }

    #[test]
    fn a_failed_tag_lookup_never_allows_the_path() {
        assert_eq!(classify_component(true, None), ComponentKind::Unknown, "a FindFirstFileW error is not a plain component");
        assert!(!allows_component(classify_component(true, None)));
        assert_eq!(classify_component(true, Some((false, IO_REPARSE_TAG_CLOUD))), ComponentKind::Unknown, "an inconsistent lookup is refused");
        assert!(!allows_component(classify_component(true, Some((false, IO_REPARSE_TAG_CLOUD)))));
    }

    #[test]
    fn on_disk_classification_of_plain_and_missing_components() {
        let lib = tmp("classify");
        std::fs::write(lib.join("a.jpg"), b"x").unwrap();
        assert_eq!(component_kind(&lib.join("a.jpg")), ComponentKind::Plain);
        assert_eq!(component_kind(&lib.join("missing.jpg")), ComponentKind::Unknown);
        assert!(real_component(&lib.join("a.jpg")));
        assert!(!real_component(&lib.join("missing.jpg")), "a missing component is not trusted");
        assert!(!redirects(&lib.join("a.jpg")));
        assert!(redirects(&lib.join("missing.jpg")), "a metadata error is skipped, not allowed");
        drop_dir(&lib);
    }

    #[test]
    fn paths_must_be_inside_the_library() {
        let d = tmp("paths");
        let lib = d.join("lib");
        std::fs::create_dir_all(lib.join("Sub").join("deep")).unwrap();
        for f in [lib.join("a.jpg"), lib.join("Sub").join("a.jpg"), lib.join("Sub").join("deep").join("c.jpg"), d.join("outside.jpg")] {
            std::fs::write(f, b"x").unwrap();
        }
        assert!(in_library(&lib, &lib.join("a.jpg")) && in_library(&lib, &lib.join("Sub").join("a.jpg")));
        let upper = PathBuf::from(lib.to_string_lossy().to_uppercase());
        assert!(in_library(&lib, &upper.join("Sub").join("a.jpg")), "Windows paths are case-insensitive");
        assert!(!in_library(&lib, &lib.join("Sub").join("deep").join("c.jpg")));
        assert!(!in_library(&lib, &d.join("outside.jpg")));
        assert!(!in_library(&lib, &lib.join("..").join("outside.jpg")));
        assert!(!in_library(&lib, &lib.join("Sub").join("..").join("..").join("outside.jpg")));
        assert!(!in_library(&lib, &PathBuf::from(format!("{}2\\a.jpg", lib.display()))));
        assert!(!in_library(&lib, &lib.join("missing.jpg")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_library_media_can_be_removed() {
        let d = tmp("rm");
        let lib = d.join("lib");
        std::fs::create_dir_all(lib.join("Sub").join("deep")).unwrap();
        for f in [lib.join("a.jpg"), lib.join("Sub").join("b.mp4"), lib.join("Sub").join("deep").join("c.jpg"), lib.join("notes.txt"), d.join("outside.jpg")] { std::fs::write(f, b"x").unwrap(); }
        let ask = [lib.join("a.jpg"), lib.join("Sub").join("b.mp4"), lib.join("Sub").join("deep").join("c.jpg"), lib.join("notes.txt"), d.join("outside.jpg"),
            lib.join("..").join("outside.jpg"), lib.join("missing.jpg"), lib.join("Sub")];
        assert_eq!(removable(&lib, &ask), [lib.join("a.jpg"), lib.join("Sub").join("b.mp4")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names_are_checked() {
        for ok in ["Cars", "my pics", "a.b", "نادر"] { assert!(valid_name(ok), "{ok}"); }
        for bad in ["", " ", " x", "x ", "x.", ".", "..", "a/b", "a\\b", "a:b", "a?", "CON", "nul.txt", "COM3", "LPT9", "a\"b", &"x".repeat(101)] { assert!(!valid_name(bad), "{bad:?}"); }
    }

    #[test]
    fn rename_keeps_extension_and_refuses_taken_names() {
        let lib = tmp("ren");
        std::fs::write(lib.join("a.jpg"), b"a").unwrap();
        std::fs::write(lib.join("b.jpg"), b"b").unwrap();
        assert_eq!(rename_file(&lib, &lib.join("a.jpg"), "sea").unwrap(), lib.join("sea.jpg"));
        assert_eq!(rename_file(&lib, &lib.join("sea.jpg"), "b"), Err("lib_err_exists"));
        assert_eq!(rename_file(&lib, &lib.join("sea.jpg"), "a/b"), Err("lib_err_name"));
        assert_eq!(rename_file(&lib, &lib.join("sea.jpg"), "SEA").unwrap(), lib.join("SEA.jpg"));
        assert_eq!(std::fs::read(lib.join("b.jpg")).unwrap(), b"b");
        assert_eq!(rename_file(&lib, &std::env::temp_dir().join("x.jpg"), "q"), Err("lib_err_path"));
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn folder_create_rename_delete_empty() {
        let lib = tmp("fold");
        make_folder(&lib, "Cars").unwrap();
        assert_eq!(make_folder(&lib, "cars"), Err("lib_err_exists"));
        assert_eq!(make_folder(&lib, "a\\b"), Err("lib_err_name"));
        make_folder(&lib, "Other").unwrap();
        assert_eq!(rename_folder(&lib, "Cars", "Other"), Err("lib_err_exists"));
        rename_folder(&lib, "Cars", "Vehicles").unwrap();
        std::fs::write(lib.join("Vehicles").join("a.jpg"), b"x").unwrap();
        assert_eq!(remove_folder(&lib, "Vehicles"), Err("lib_err_not_empty"));
        assert!(lib.join("Vehicles").join("a.jpg").is_file());
        remove_folder(&lib, "Other").unwrap();
        assert!(!lib.join("Other").exists());
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn concurrent_moves_to_the_same_name_keep_both_files() {
        let d = tmp("conc-move");
        let lib = d.join("lib");
        for (sub, body) in [("One", b"one".as_slice()), ("Two", b"two".as_slice())] {
            std::fs::create_dir_all(lib.join(sub)).unwrap();
            std::fs::write(lib.join(sub).join("a.jpg"), body).unwrap();
        }
        std::fs::create_dir_all(lib.join("Cars")).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run = |sub: &'static str| {
            let (lib, barrier) = (lib.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                move_files(&lib, &[lib.join(sub).join("a.jpg")], "Cars")
            })
        };
        let (a, b) = (run("One"), run("Two"));
        let (ra, rb) = (a.join().unwrap(), b.join().unwrap());
        assert_eq!((ra.1, rb.1), (0, 0), "both moves succeed under the operation lock");
        let mut got = vec![
            std::fs::read(lib.join("Cars").join("a.jpg")).unwrap(),
            std::fs::read(lib.join("Cars").join("a (2).jpg")).unwrap(),
        ];
        got.sort();
        assert_eq!(got, [b"one".to_vec(), b"two".to_vec()], "neither file replaced the other");
        drop_dir(&d);
    }

    #[test]
    fn concurrent_renames_to_the_same_name_keep_one_file() {
        let d = tmp("conc-ren");
        let lib = d.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("a.jpg"), b"a").unwrap();
        std::fs::write(lib.join("b.jpg"), b"b").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run = |name: &'static str| {
            let (lib, barrier) = (lib.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                rename_file(&lib, &lib.join(name), "x")
            })
        };
        let (a, b) = (run("a.jpg"), run("b.jpg"));
        let (ra, rb) = (a.join().unwrap(), b.join().unwrap());
        assert_ne!(ra.is_ok(), rb.is_ok(), "exactly one rename wins");
        assert_eq!([ra.err(), rb.err()].into_iter().flatten().collect::<Vec<_>>(), ["lib_err_exists"]);
        let x = std::fs::read(lib.join("x.jpg")).unwrap();
        assert!(x == b"a" || x == b"b", "the winner's bytes are intact");
        assert_eq!(lib.join("a.jpg").exists() as u8 + lib.join("b.jpg").exists() as u8, 1, "the loser was not overwritten");
        drop_dir(&d);
    }

    #[test]
    fn no_replace_rename_refuses_an_existing_destination() {
        let d = tmp("no-replace");
        let (from, to) = (d.join("from.jpg"), d.join("to.jpg"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"old").unwrap();
        assert!(rename_noreplace(&from, &to).is_err());
        assert_eq!(std::fs::read(&to).unwrap(), b"old", "the destination was not replaced");
        assert_eq!(std::fs::read(&from).unwrap(), b"new", "the source is untouched");
        drop_dir(&d);
    }

    #[test]
    fn scanning_skips_a_junction_subfolder() {
        let d = tmp("junction-scan");
        let (lib, outside) = (d.join("lib"), d.join("outside"));
        std::fs::create_dir_all(lib.join("Cars")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(lib.join("real.jpg"), b"x").unwrap();
        std::fs::write(lib.join("Cars").join("car.jpg"), b"x").unwrap();
        std::fs::write(outside.join("secret.jpg"), b"x").unwrap();
        let link = lib.join("linked");
        if !junction(&link, &outside) { drop_dir(&d); return; }
        assert_eq!(folders(&lib), [("Cars".to_string(), 1)], "the junction is not listed as a folder");
        assert_eq!(names(&list(&lib, LibSort::default(), 0)), ["car.jpg", "real.jpg"]);
        assert!(!in_library(&lib, &link.join("secret.jpg")), "a file reached through the junction is outside");
        let _ = std::fs::remove_dir(&link);
        drop_dir(&d);
    }

    #[test]
    fn files_behind_a_junction_cannot_be_moved_renamed_or_removed() {
        let d = tmp("junction-ops");
        let (lib, outside) = (d.join("lib"), d.join("outside"));
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(lib.join("real.jpg"), b"x").unwrap();
        std::fs::write(outside.join("secret.jpg"), b"x").unwrap();
        let link = lib.join("linked");
        if !junction(&link, &outside) { drop_dir(&d); return; }
        let through = link.join("secret.jpg");
        assert!(removable(&lib, std::slice::from_ref(&through)).is_empty());
        assert_eq!(rename_file(&lib, &through, "other"), Err("lib_err_path"));
        assert_eq!(move_files(&lib, std::slice::from_ref(&through), "").1, 1);
        assert_eq!(move_files(&lib, &[lib.join("real.jpg")], "linked").1, 1, "a junction is not a move target");
        assert!(recycle_checked(&lib, &through).is_err(), "the Recycle Bin path is rechecked");
        assert!(through.is_file() && lib.join("real.jpg").is_file(), "nothing outside or inside was touched");
        let _ = std::fs::remove_dir(&link);
        drop_dir(&d);
    }

    #[test]
    fn ordinary_nested_folders_still_work() {
        let d = tmp("nested");
        let lib = d.join("lib");
        std::fs::create_dir_all(lib.join("Cars").join("deep")).unwrap();
        std::fs::write(lib.join("root.jpg"), b"r").unwrap();
        std::fs::write(lib.join("Cars").join("car.jpg"), b"c").unwrap();
        std::fs::write(lib.join("Cars").join("deep").join("ignored.jpg"), b"i").unwrap();
        assert_eq!(folders(&lib), [("Cars".to_string(), 1)], "one level is listed, as before");
        assert_eq!(names(&list(&lib, LibSort::default(), 0)), ["car.jpg", "root.jpg"]);
        let (done, failed) = move_files(&lib, &[lib.join("root.jpg")], "Cars");
        assert_eq!((done.len(), failed), (1, 0));
        assert!(lib.join("Cars").join("root.jpg").is_file());
        assert_eq!(rename_file(&lib, &lib.join("Cars").join("car.jpg"), "car2").unwrap(), lib.join("Cars").join("car2.jpg"));
        rename_folder(&lib, "Cars", "Vehicles").unwrap();
        assert!(lib.join("Vehicles").join("car2.jpg").is_file());
        drop_dir(&d);
    }

    #[test]
    fn recycle_sends_the_file_to_the_bin() {
        let lib = tmp("bin");
        let f = lib.join(format!("njw-recycle-test-{}.jpg", std::process::id()));
        std::fs::write(&f, b"x").unwrap();
        let count = || unsafe {
            let mut i = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
            SHQueryRecycleBinW(windows::core::PCWSTR::null(), &mut i).unwrap();
            i.i64NumItems
        };
        let before = count();
        recycle(&f).unwrap();
        assert!(!f.exists(), "the file is gone from the folder");
        assert!(count() > before, "and it is in the Recycle Bin (a permanent delete would not add an item)");
        assert!(recycle_retry(&f).is_ok(), "a file that is already gone is not an error");
        // a relative path would be deleted for good by the shell: it is refused before anything happens
        std::fs::write(lib.join("rel.jpg"), b"x").unwrap();
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(&lib).unwrap();
        let r = recycle(Path::new("rel.jpg"));
        std::env::set_current_dir(old).unwrap();
        assert!(r.is_err() && lib.join("rel.jpg").is_file());
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn config_follows_moves_and_removals() {
        let mut c = Config::default();
        let s = |f: &str| ScreenCfg { file: Some(PathBuf::from(f)), ..Default::default() };
        c.screens.insert("A".into(), s(r"C:\lib\a.mp4"));
        c.screens.insert("B".into(), s(r"C:\lib\b.jpg"));
        c.screens.insert("C".into(), ScreenCfg::default());
        c.workshop_imports.push(crate::config::WorkshopImport { id: 7, file: PathBuf::from(r"C:\lib\w.mp4") });
        remap(&mut c, |p| {
            if same_path(p, Path::new(r"C:\LIB\A.mp4")) { Some(PathBuf::from(r"C:\lib\Cars\a.mp4")) }
            else if same_path(p, Path::new(r"C:\lib\w.mp4")) { Some(PathBuf::from(r"C:\lib\Cars\w.mp4")) }
            else { None }
        });
        assert_eq!(c.screens["A"].file.as_deref(), Some(Path::new(r"C:\lib\Cars\a.mp4")));
        assert_eq!(c.screens["B"].file.as_deref(), Some(Path::new(r"C:\lib\b.jpg")));
        assert_eq!(c.workshop_imports[0].file, Path::new(r"C:\lib\Cars\w.mp4"));

        let order: Vec<PathBuf> = ["a", "b", "c", "d"].iter().map(|n| PathBuf::from(format!(r"C:\lib\{n}.jpg"))).collect();
        let p = |n: &str| PathBuf::from(format!(r"C:\lib\{n}.jpg"));
        assert_eq!(fallback(&order, &[p("b")], &p("b")), Some(p("c")));
        assert_eq!(fallback(&order, &[p("b"), p("c")], &p("b")), Some(p("d")));
        assert_eq!(fallback(&order, &[p("c"), p("d")], &p("c")), Some(p("b")));
        assert_eq!(fallback(&order, &order, &p("a")), None);
        assert_eq!(fallback(&order, &[p("zz")], &p("zz")), None);
    }
}
