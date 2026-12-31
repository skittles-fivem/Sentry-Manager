//! src/main/converter/scanner.js (scanTeslaFootage, compareScanPaths) and
//! src/shared/teslaFilename.mjs parseTeslaFilename: the clips and event
//! files of a footage folder, in the order Node finds them (the sequential
//! walk; Node's look-ahead variant makes the same decisions in the same order).

use super::error::{CError, CResult};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtOrd};

pub const GROUPS: [&str; 3] = ["RecentClips", "SavedClips", "SentryClips"];
pub const DEFAULT_GROUP_ORDER: [&str; 3] = ["SavedClips", "SentryClips", "RecentClips"];

pub fn canonical_group(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    GROUPS.iter().copied().find(|g| g.to_lowercase() == lower)
}

/// String comparison as JS `<` does it (UTF-16 code units).
pub fn js_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// parseTeslaFilename: /^(\d{4}-\d{2}-\d{2})_(\d{2}-\d{2}-\d{2})-(.+)\.mp4$/i
pub fn parse_tesla_filename(name: &str) -> Option<(String, String)> {
    let b = name.as_bytes();
    let d = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_digit());
    let at = |i: usize, c: u8| b.get(i) == Some(&c);
    let date_ok = (0..4).all(d) && at(4, b'-') && d(5) && d(6) && at(7, b'-') && d(8) && d(9);
    let time_ok = at(10, b'_') && d(11) && d(12) && at(13, b'-') && d(14) && d(15) && at(16, b'-') && d(17) && d(18) && at(19, b'-');
    if !date_ok || !time_ok || b.len() < 25 || !b[b.len() - 4..].eq_ignore_ascii_case(b".mp4") || !name.is_char_boundary(b.len() - 4) {
        return None;
    }
    let camera_raw = &name[20..b.len() - 4];
    if camera_raw.is_empty() || camera_raw.contains('\n') || camera_raw.contains('\r') || camera_raw.contains('\u{2028}') || camera_raw.contains('\u{2029}') {
        return None;
    }
    let camera = camera_raw.to_lowercase();
    let camera = match camera.as_str() {
        "left" => "left_repeater".to_string(),
        "right" => "right_repeater".to_string(),
        _ => camera,
    };
    Some((format!("{}_{}", &name[0..10], &name[11..19]), camera))
}

fn starts_ci(name: &str, prefix: &str) -> bool {
    name.len() >= prefix.len() && name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn is_replacement_artifact(name: &str) -> bool {
    starts_ci(name, "TEMP-H265-") || starts_ci(name, "TEMP-AV1-") || starts_ci(name, "BACKUP-")
}

fn classify_event_asset(name: &str, group: Option<&str>, group_rel: &[String]) -> Option<&'static str> {
    if !matches!(group, Some("SavedClips") | Some("SentryClips")) || group_rel.is_empty() {
        return None;
    }
    let lower = name.to_lowercase();
    if lower == "event.json" {
        return Some("event-json");
    }
    if lower == "event.mp4" {
        return Some("event-video");
    }
    let image = |stem: &str| ["png", "jpg", "jpeg", "webp"].iter().any(|e| name.eq_ignore_ascii_case(&format!("{stem}.{e}")));
    if image("event") || image("thumb") || image("thumbnail") {
        return Some("thumbnail");
    }
    None
}

/// path.resolve (lexical)
pub fn resolve(p: &Path) -> PathBuf {
    super::owned::resolve(p)
}

fn same_or_descendant(root: &Path, candidate: &Path) -> bool {
    resolve(candidate).starts_with(resolve(root))
}

/// normalizeGroupOrder
pub fn group_order(v: Option<&Value>) -> CResult<Vec<&'static str>> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(DEFAULT_GROUP_ORDER.to_vec()) };
    let bad = || CError::type_error("groupOrder must contain each Tesla clip group exactly once");
    let a = v.as_array().ok_or_else(bad)?;
    let mut out = Vec::new();
    for g in a {
        let s = g.as_str().ok_or_else(bad)?;
        let Some(found) = GROUPS.iter().copied().find(|x| *x == s) else { return Err(bad()) };
        if out.contains(&found) {
            return Err(bad());
        }
        out.push(found);
    }
    if out.len() != 3 {
        return Err(bad());
    }
    Ok(out)
}

/// compareScanPaths(left, right, groupOrder)
pub fn compare_scan_paths(left: &str, right: &str, order: &[&str]) -> Ordering {
    let rank = |g: &str| order.iter().position(|x| *x == g).unwrap_or(0) as i64;
    let a: Vec<&str> = left.split('/').collect();
    let b: Vec<&str> = right.split('/').collect();
    for i in 0..a.len().min(b.len()) {
        if a[i] == b[i] {
            continue;
        }
        match (canonical_group(a[i]), canonical_group(b[i])) {
            (Some(l), Some(r)) => {
                let d = rank(l) - rank(r);
                return if d != 0 { d.cmp(&0) } else { js_cmp(a[i], b[i]) };
            }
            (Some(_), None) => return Ordering::Less,
            (None, Some(_)) => return Ordering::Greater,
            _ => return js_cmp(a[i], b[i]),
        }
    }
    a.len().cmp(&b.len())
}

/// A clip or event file the scan found (ino 0: not looked at, see [`Light`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Discovered {
    pub value: Value,
    pub ino: u64,
}

/// What the scan asks before each listing (retryOperation): the job waits
/// out an outage there.
pub type Retry<'a> = &'a dyn Fn(&Path, &mut dyn FnMut() -> std::io::Result<Vec<fs::DirEntry>>) -> std::io::Result<Vec<fs::DirEntry>>;

fn cancelled() -> CError {
    CError::new("CANCELLED", "cancelled")
}

fn io_err(e: std::io::Error) -> CError {
    CError::from(e)
}

/// A folder with BACKUP- names (any case), shown to the replace job's tidy before any of
/// its entries is yielded: the folder as walked, the same folder below the share's real
/// root, its path below the source root, and the names. True: it changed (listed again).
pub struct TidyDir<'a> {
    pub dir: &'a Path,
    pub real_root: &'a Path,
    pub real_dir: PathBuf,
    pub rel: String,
    pub found: Vec<super::leftovers::Found>,
}
pub type Tidy<'a> = &'a dyn Fn(&TidyDir) -> bool;

/// What automatic conversion's check already knows (scan_light): in a folder whose modified time
/// is the one of the last check, a clip that `known` answers for is not looked at.
pub struct Light<'a> {
    /// the folders' times at the last whole check, by their path below the source root; None:
    /// every file is looked at
    pub times: Option<&'a HashMap<String, f64>>,
    /// a clip's (sourceBytes, mtimeMs) by its path below the source root; None: look at it
    pub known: &'a dyn Fn(&str) -> Option<(Value, Value)>,
    /// the folders' times now, each read before its folder was listed
    pub now: std::cell::RefCell<HashMap<String, f64>>,
}

struct Walk<'a> {
    included: Vec<&'static str>,
    order: Vec<&'static str>,
    source_root: PathBuf,
    source_real: PathBuf,
    destination: Option<(PathBuf, PathBuf)>,
    dest_abs_inside: bool,
    dest_real_inside: bool,
    cancel: Option<&'a AtomicBool>,
    retry: Option<Retry<'a>>,
    tidy: Option<Tidy<'a>>,
    light: Option<&'a Light<'a>>,
}

fn vanished(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// A folder this server may not open (not the source root): left out, as the footage scan
/// does, and said once in the log.
fn denied(e: &std::io::Error, dir: &Path) -> bool {
    static SAID: std::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> = std::sync::Mutex::new(None);
    if e.kind() != std::io::ErrorKind::PermissionDenied {
        return false;
    }
    let new = {
        let mut g = SAID.lock().unwrap_or_else(|p| p.into_inner());
        let said = g.get_or_insert_with(Default::default);
        said.len() < 4096 && said.insert(dir.to_path_buf())
    };
    if new {
        super::say::warn_each("unread-folder", format!("[CONVERTER] {dir:?} may not be read by this server, so it is left out ({e})"));
    }
    true
}

/// Whether a clip's path below the source root goes through a folder the scans leave out
/// (a NAS recycle bin or snapshot).
pub fn in_system_folder(rel: &str) -> bool {
    rel.rsplit_once('/').is_some_and(|(dirs, _)| dirs.split('/').any(crate::footage::should_skip_dir))
}

/// The files of a folder, looked at some ahead and several at once (each may wait for a disk).
struct Looked<'a> {
    dir: &'a Path,
    files: Vec<String>,
    next: usize,
    found: HashMap<String, std::io::Result<fs::Metadata>>,
}

impl Looked<'_> {
    const AHEAD: usize = 128;
    const AT_ONCE: usize = 4;

    /// fs::symlink_metadata of a file of the folder, asked for in the folder's order.
    fn at(&mut self, name: &str) -> std::io::Result<fs::Metadata> {
        if let Some(st) = self.found.remove(name) {
            return st;
        }
        while self.next < self.files.len() && self.files[self.next] != name {
            self.next += 1;
        }
        let some = &self.files[self.next..(self.next + Self::AHEAD).min(self.files.len())];
        self.next += some.len();
        if some.len() < 2 * Self::AT_ONCE {
            return fs::symlink_metadata(self.dir.join(name));
        }
        let dir = self.dir;
        self.found = std::thread::scope(|threads| {
            let parts: Vec<_> = some.chunks(some.len().div_ceil(Self::AT_ONCE)).map(|part| threads.spawn(move || part.iter().map(|n| (n.clone(), fs::symlink_metadata(dir.join(n)))).collect::<Vec<_>>())).collect();
            parts.into_iter().flat_map(|p| p.join().unwrap_or_default()).collect()
        });
        self.found.remove(name).unwrap_or_else(|| fs::symlink_metadata(dir.join(name)))
    }
}

impl<'a> Walk<'a> {
    fn aborted(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(AtOrd::SeqCst))
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
        let mut op = || -> std::io::Result<Vec<fs::DirEntry>> { fs::read_dir(dir)?.collect() };
        match self.retry {
            Some(r) => r(dir, &mut op),
            None => op(),
        }
    }
    /// What was asked of `child`, an entry of `dir`, once more when its share did not answer: waited
    /// for as a listing waits (`first`: the answer it had). One that is gone while its folder is
    /// there, or that may not be read, is that.
    fn waited<T>(&self, dir: &Path, child: &Path, first: std::io::Result<T>, again: impl Fn() -> std::io::Result<T>) -> std::io::Result<T> {
        let Err(e) = first else { return first };
        if self.retry.is_none() || e.kind() == std::io::ErrorKind::PermissionDenied {
            return Err(e);
        }
        // (a share taken off leaves its empty mount point: the job's folder then lists nothing)
        let top = dir == self.source_root;
        let empty = || fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
        if vanished(&e) && fs::symlink_metadata(dir).is_ok() && !(top && empty()) {
            return Err(e);
        }
        match self.list(if top { child } else { dir }) {
            Err(e) if vanished(&e) => Err(e),
            _ => again(),
        }
    }
    fn entry_order(&self, a: &str, b: &str) -> Ordering {
        let rank = |g: &str| self.order.iter().position(|x| *x == g).unwrap_or(0);
        match (canonical_group(a), canonical_group(b)) {
            (Some(l), Some(r)) => rank(l).cmp(&rank(r)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            _ => js_cmp(a, b),
        }
    }
    /// The folder's entries in scan order; None: it vanished (not the source root).
    fn listed(&self, dir: &Path) -> CResult<Option<Vec<(String, fs::FileType)>>> {
        let entries = match self.list(dir) {
            Ok(e) => e,
            Err(e) if dir != self.source_root && (vanished(&e) || denied(&e, dir)) => return Ok(None),
            Err(e) => return Err(io_err(e)),
        };
        let mut named: Vec<(String, fs::FileType)> = Vec::new();
        for e in entries {
            let t = match e.file_type() {
                Ok(t) => t,
                Err(x) if dir != self.source_root && denied(&x, dir) => return Ok(None),
                Err(x) => return Err(io_err(x)),
            };
            named.push((e.file_name().to_string_lossy().to_string(), t));
        }
        // (Array.prototype.sort is stable; equal group ranks keep the listing's order)
        named.sort_by(|a, b| self.entry_order(&a.0, &b.0));
        Ok(Some(named))
    }
    fn walk(&self, dir: &Path, rel: &[String], group: Option<&'static str>, group_rel: &[String], out: &mut dyn FnMut(Discovered) -> bool) -> CResult<bool> {
        if self.aborted() {
            return Err(cancelled());
        }
        // (read before the listing: a clip that comes in between changes the time again)
        let time = self.light.and_then(|_| fs::metadata(dir).ok()).map(|m| super::jobstore::mtime_ms(&m));
        let mut named = match self.listed(dir)? {
            Some(n) => n,
            None => return Ok(true),
        };
        let mut unchanged = None;
        if let (Some(light), Some(time)) = (self.light, time) {
            let key = rel.join("/");
            if light.times.is_some_and(|t| t.get(&key) == Some(&time)) {
                unchanged = Some(light);
            }
            light.now.borrow_mut().insert(key, time);
        }
        if let Some(tidy) = self.tidy {
            let found: Vec<super::leftovers::Found> = named
                .iter()
                .filter(|(n, _)| super::leftovers::is_leftover_name(n))
                .map(|(n, t)| super::leftovers::Found {
                    name: n.clone(),
                    kind: if t.is_symlink() { super::leftovers::Kind::Link } else if t.is_dir() { super::leftovers::Kind::Dir } else if t.is_file() { super::leftovers::Kind::File } else { super::leftovers::Kind::Other },
                })
                .collect();
            if !found.is_empty() {
                let real_dir = rel.iter().fold(self.source_real.clone(), |p, n| p.join(n));
                let changed = tidy(&TidyDir { dir, real_root: &self.source_real, real_dir, rel: rel.join("/"), found });
                if changed {
                    // (an original put back at its name is found in this same run)
                    named = match self.listed(dir)? {
                        Some(n) => n,
                        None => return Ok(true),
                    };
                }
            }
        }
        let mut looked = Looked { dir, files: named.iter().filter(|(n, t)| t.is_file() && !n.starts_with('.') && unchanged.is_none()).map(|(n, _)| n.clone()).collect(), next: 0, found: HashMap::new() };
        for (name, t) in named {
            if self.aborted() {
                return Err(cancelled());
            }
            if t.is_file() && is_replacement_artifact(&name) {
                continue;
            }
            if name.starts_with('.') {
                continue;
            }
            let child = dir.join(&name);
            let mut child_rel = rel.to_vec();
            child_rel.push(name.clone());
            if t.is_symlink() {
                continue;
            }
            if t.is_dir() {
                // (a NAS recycle bin, snapshots, lost+found: the footage scan's own rule)
                if crate::footage::should_skip_dir(&name) {
                    continue;
                }
                let child_group = group.or_else(|| canonical_group(&name));
                if child_group.is_some_and(|g| !self.included.contains(&g)) {
                    continue;
                }
                let real = match self.waited(dir, &child, fs::canonicalize(&child), || fs::canonicalize(&child)) {
                    Ok(r) => r,
                    Err(e) if vanished(&e) || denied(&e, &child) => continue,
                    Err(e) => return Err(io_err(e)),
                };
                if !same_or_descendant(&self.source_real, &real) {
                    continue;
                }
                if let Some((abs, dreal)) = &self.destination {
                    if (self.dest_abs_inside && same_or_descendant(abs, &child)) || (self.dest_real_inside && same_or_descendant(dreal, &real)) {
                        continue;
                    }
                }
                let next_group_rel: Vec<String> = match child_group {
                    Some(_) if group.is_some() => {
                        let mut g = group_rel.to_vec();
                        g.push(name.clone());
                        g
                    }
                    _ => vec![],
                };
                if !self.walk(&child, &child_rel, child_group, &next_group_rel, out)? {
                    return Ok(false);
                }
                continue;
            }
            if !t.is_file() {
                continue;
            }
            let parsed = parse_tesla_filename(&name);
            let asset = classify_event_asset(&name, group, group_rel);
            if parsed.is_none() && asset.is_none() {
                continue;
            }
            let rel_path = child_rel.join("/");
            let (size, mtime, ino) = match unchanged.and_then(|light| (light.known)(&rel_path)) {
                Some((size, mtime)) => (size, mtime, 0),
                None => {
                    // (the folder's real path was checked before it was listed, and a link put in the
                    // clip's place is not followed: the clip is in that folder)
                    let first = looked.at(&name);
                    if first.is_err() {
                        // (the others looked at with it may say the same of a share that was away)
                        looked.found.clear();
                    }
                    let st = match self.waited(dir, &child, first, || fs::symlink_metadata(&child)) {
                        Ok(st) => st,
                        Err(e) if vanished(&e) || (dir != self.source_root && denied(&e, dir)) => continue,
                        Err(e) => return Err(io_err(e)),
                    };
                    if !st.is_file() {
                        continue;
                    }
                    (json!(st.len()), super::jobstore::normalize::num(super::jobstore::mtime_ms(&st)), st.ino())
                }
            };
            let item = item_of(group, group_rel, &rel_path, &child, size, mtime, parsed, asset);
            if !out(Discovered { value: item, ino }) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// A clip or event file as the scan answers it.
#[allow(clippy::too_many_arguments)]
fn item_of(group: Option<&'static str>, group_rel: &[String], rel: &str, path: &Path, size: Value, mtime: Value, parsed: Option<(String, String)>, asset: Option<&'static str>) -> Value {
    let event_id = match group {
        Some("SavedClips") | Some("SentryClips") if !group_rel.is_empty() => Value::from(group_rel[0].clone()),
        _ => Value::Null,
    };
    let mut item = Map::new();
    item.insert("kind".into(), json!(if parsed.is_some() { "video" } else { "asset" }));
    item.insert("group".into(), group.map(Value::from).unwrap_or(Value::Null));
    item.insert("eventId".into(), event_id);
    item.insert("relativePath".into(), json!(rel));
    item.insert("sourcePath".into(), json!(path.to_string_lossy()));
    item.insert("sourceBytes".into(), size);
    item.insert("mtimeMs".into(), mtime);
    if let Some((ts, camera)) = parsed {
        item.insert("timestampKey".into(), json!(ts));
        item.insert("camera".into(), json!(camera));
    } else {
        item.insert("assetType".into(), json!(asset.unwrap_or("")));
    }
    Value::Object(item)
}

/// A file as the footage list has it: its path below the job's folder, its size and time.
#[derive(Debug, Clone)]
pub struct ListedFile {
    pub rel: String,
    pub size: u64,
    pub mtime_ms: f64,
}

/// The clips of an in-place job among `files`, as the scan would answer them and in its order,
/// without looking at the disk. Left out, for the scan to find: the clips of a folder with
/// leftovers of an earlier replace, which are settled first.
pub fn listed_clips(config: &Value, files: &[ListedFile]) -> Vec<Discovered> {
    let Some(root) = config["sourceRoot"].as_str().filter(|s| !s.is_empty()) else { return vec![] };
    let included: Vec<&str> = match config["includedGroups"].as_array() {
        Some(a) => a.iter().filter_map(|g| canonical_group(g.as_str().unwrap_or(""))).collect(),
        None => GROUPS.to_vec(),
    };
    let Ok(order) = group_order(config.get("groupOrder")) else { return vec![] };
    let root = resolve(Path::new(root));
    let root_group = root.file_name().and_then(|n| canonical_group(&n.to_string_lossy()));
    let split = |rel: &str| rel.rsplit_once('/').map_or((String::new(), rel.to_string()), |(d, n)| (d.to_string(), n.to_string()));
    let unsettled: std::collections::HashSet<String> = files.iter().map(|f| split(&f.rel)).filter(|(_, n)| super::leftovers::is_leftover_name(n)).map(|(d, _)| d).collect();
    let mut out: Vec<Discovered> = files
        .iter()
        .filter_map(|f| {
            let (dir, name) = split(&f.rel);
            if name.starts_with('.') || is_replacement_artifact(&name) || unsettled.contains(&dir) {
                return None;
            }
            let parsed = parse_tesla_filename(&name)?;
            let (mut group, mut group_rel) = (root_group, vec![]);
            for d in dir.split('/').filter(|d| !d.is_empty()) {
                if d.starts_with('.') || crate::footage::should_skip_dir(d) {
                    return None;
                }
                match group {
                    Some(_) => group_rel.push(d.to_string()),
                    None => group = canonical_group(d),
                }
            }
            if group.is_some_and(|g| !included.contains(&g)) {
                return None;
            }
            let value = item_of(group, &group_rel, &f.rel, &root.join(&f.rel), json!(f.size), super::jobstore::normalize::num(f.mtime_ms), Some(parsed), None);
            Some(Discovered { value, ino: 0 })
        })
        .collect();
    out.sort_by(|a, b| compare_scan_paths(a.value["relativePath"].as_str().unwrap_or(""), b.value["relativePath"].as_str().unwrap_or(""), &order));
    out
}

/// resolveDestinationRoot: its path, and its real path (the missing part
/// appended to its deepest existing folder's real path).
fn resolve_destination(dest: &str) -> CResult<(PathBuf, PathBuf)> {
    let abs = resolve(Path::new(dest));
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut existing = abs.clone();
    loop {
        match fs::canonicalize(&existing) {
            Ok(real) => {
                let mut r = real;
                for m in &missing {
                    r.push(m);
                }
                return Ok((abs, r));
            }
            Err(e) if vanished(&e) => {
                if fs::symlink_metadata(&existing).is_ok() {
                    return Err(CError::new("UNSAFE_DESTINATION_PATH", format!("Destination path cannot be resolved safely: {}", existing.display())));
                }
                let Some(parent) = existing.parent().map(Path::to_path_buf) else { return Err(io_err(e)) };
                missing.insert(0, existing.file_name().unwrap_or_default().to_os_string());
                existing = parent;
            }
            Err(e) => return Err(io_err(e)),
        }
    }
}

/// scanTeslaFootage(config): calls `out` for each clip in scan order until
/// it returns false.
pub fn scan(config: &Value, cancel: Option<&AtomicBool>, retry: Option<Retry>, out: &mut dyn FnMut(Discovered) -> bool) -> CResult<()> {
    scan_tidy(config, cancel, retry, None, out)
}

/// scan, with `tidy` shown each folder's BACKUP- names first (replace jobs).
pub fn scan_tidy(config: &Value, cancel: Option<&AtomicBool>, retry: Option<Retry>, tidy: Option<Tidy>, out: &mut dyn FnMut(Discovered) -> bool) -> CResult<()> {
    scan_with(config, cancel, retry, tidy, None, out)
}

/// scan, taking what the last check knows of the clips in unchanged folders ([`Light`]). Such a
/// clip has no inode number (0).
pub fn scan_light(config: &Value, cancel: Option<&AtomicBool>, light: &Light, out: &mut dyn FnMut(Discovered) -> bool) -> CResult<()> {
    scan_with(config, cancel, None, None, Some(light), out)
}

fn scan_with(config: &Value, cancel: Option<&AtomicBool>, retry: Option<Retry>, tidy: Option<Tidy>, light: Option<&Light>, out: &mut dyn FnMut(Discovered) -> bool) -> CResult<()> {
    let Some(root) = config.get("sourceRoot").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Err(CError::type_error("sourceRoot is required")) };
    let included: Vec<&'static str> = match config.get("includedGroups") {
        None | Some(Value::Null) => GROUPS.to_vec(),
        Some(Value::Array(a)) => {
            let mut v = Vec::new();
            for g in a {
                let name = g.as_str().unwrap_or("");
                let Some(c) = canonical_group(name) else { return Err(CError::type_error(format!("Unknown Tesla clip group: {name}"))) };
                if !v.contains(&c) {
                    v.push(c);
                }
            }
            v
        }
        _ => return Err(CError::type_error("includedGroups must be an array")),
    };
    let order = group_order(config.get("groupOrder"))?;
    let source_root = resolve(Path::new(root));
    let source_real = fs::canonicalize(&source_root).map_err(io_err)?;
    let destination = match config.get("destinationRoot").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(d) => Some(resolve_destination(d)?),
        None => None,
    };
    let root_group = source_root.file_name().and_then(|n| canonical_group(&n.to_string_lossy()));
    if root_group.is_some_and(|g| !included.contains(&g)) {
        return Ok(());
    }
    if let Some((abs, real)) = &destination {
        if *abs == source_root || *real == source_real {
            return Err(CError::type_error("destinationRoot must differ from sourceRoot"));
        }
    }
    let dest_abs_inside = destination.as_ref().is_some_and(|(a, _)| same_or_descendant(&source_root, a));
    let dest_real_inside = destination.as_ref().is_some_and(|(_, r)| same_or_descendant(&source_real, r));
    let w = Walk { included, order, source_root: source_root.clone(), source_real, destination, dest_abs_inside, dest_real_inside, cancel, retry, tidy, light };
    w.walk(&source_root, &[], root_group, &[], out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_order() {
        assert_eq!(parse_tesla_filename("2026-10-20_07-44-14-front.mp4"), Some(("2026-10-20_07-44-14".into(), "front".into())));
        assert_eq!(parse_tesla_filename("2026-10-20_07-44-14-LEFT.MP4"), Some(("2026-10-20_07-44-14".into(), "left_repeater".into())));
        assert_eq!(parse_tesla_filename("2026-10-20_07-44-14-.mp4"), None);
        assert_eq!(parse_tesla_filename("2026-10-20-07-44-14-front.mp4"), None);
        let order = DEFAULT_GROUP_ORDER;
        assert_eq!(compare_scan_paths("SavedClips/a/x.mp4", "RecentClips/x.mp4", &order), Ordering::Less);
        assert_eq!(compare_scan_paths("SentryClips/a", "SentryClips/a/x.mp4", &order), Ordering::Less);
        assert_eq!(compare_scan_paths("SentryClips/b/x.mp4", "SentryClips/a/x.mp4", &order), Ordering::Greater);
        assert_eq!(compare_scan_paths("x", "x", &order), Ordering::Equal);
    }

    /// The same folder scanned by this scanner answers as Node's scanner
    /// (src/main/converter/scanner.js, through lean/parity/converterScan.js)
    /// answered: tests/fixtures/node-reference/converter-scan.json. Every
    /// file gets a fixed time; the inode numbers are this run's, put into
    /// Node's answer for the same file.
    /// SentryClips and sentryclips are one group, so they are walked in the
    /// order the disk lists them (Node's stable sort does the same): Node's
    /// answer has the recording disk's order. Put in this disk's, and the
    /// pairwise comparisons in the same order; nothing else moves.
    fn listing_order(root: &Path, theirs: &mut Value) {
        let listed: Vec<String> = fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        let tied = ["SentryClips", "sentryclips"];
        let top = |i: &Value| i.get("relativePath").and_then(Value::as_str).map(|p| p.split('/').next().unwrap().to_string());
        let place = |i: &Value| top(i).filter(|t| tied.contains(&t.as_str())).and_then(|t| listed.iter().position(|l| *l == t));
        let paths = |items: &[Value]| -> Vec<String> { items.iter().filter_map(|i| i.get("relativePath").and_then(Value::as_str).map(String::from)).collect() };
        let mut items = theirs["items"].as_array().unwrap().clone();
        let before = paths(&items);
        // the tied folders' items are one run (the same rank): sort that run by the listing, stably
        let Some(start) = items.iter().position(|i| place(i).is_some()) else { return };
        let end = start + items[start..].iter().take_while(|i| place(i).is_some()).count();
        assert!(items[end..].iter().all(|i| place(i).is_none()), "the tied folders' items are together");
        items[start..end].sort_by_key(|i| place(i).unwrap());
        let after = paths(&items);
        if after == before {
            return;
        }
        let n = before.len();
        let compared = theirs["compared"].as_array().unwrap();
        assert_eq!(compared.len(), n * n);
        let at = |p: &String| before.iter().position(|b| b == p).unwrap();
        let reordered: Vec<Value> = after.iter().flat_map(|a| after.iter().map(move |b| (a, b))).map(|(a, b)| compared[at(a) * n + at(b)].clone()).collect();
        theirs["items"] = Value::Array(items);
        theirs["compared"] = Value::Array(reordered);
    }

    #[test]
    fn parity_with_node_scanner() {
        let base = std::env::temp_dir().join(format!("lean-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("TeslaCam");
        let files = [
            "RecentClips/2026-10-20_07-44-14-front.mp4",
            "RecentClips/2026-10-20_07-44-14-LEFT_REPEATER.MP4",
            "RecentClips/2026-10-20_07-44-14-left.mp4",
            "RecentClips/notes.txt",
            "RecentClips/TEMP-H265-2026-10-20_07-44-14-front.mp4",
            "RecentClips/backup-2026-10-20_07-44-14-front.mp4",
            "SentryClips/2026-10-21_08-00-00/2026-10-21_07-59-00-back.mp4",
            "SentryClips/2026-10-21_08-00-00/event.json",
            "SentryClips/2026-10-21_08-00-00/thumb.PNG",
            "SentryClips/2026-10-21_08-00-00/event.mp4",
            "SentryClips/2026-10-21_08-00-00/.sentryusb-partial/2026-10-21_07-58-00-back.mp4",
            "SentryClips/2026-10-21_08-00-00/sub/2026-10-21_07-57-00-front.mp4",
            "SentryClips/2026-10-21_08-00-00/sub/event.json",
            "SentryClips/éclair/2026-10-21_07-56-00-front.mp4",
            "SentryClips/Zed/2026-10-21_07-55-00-front.mp4",
            "SavedClips/2026-10-19_10-00-00/2026-10-19_09-59-00-right.mp4",
            "SavedClips/2026-10-19_10-00-00/event.json",
            "sentryclips/2026-10-18_01-00-00-front.mp4",
            "Other/2026-10-17_01-00-00-front.mp4",
            "Other/event.json",
            "2026-10-16_01-00-00-front.mp4",
            ".hidden/2026-10-16_01-00-00-front.mp4",
        ];
        for (n, f) in files.iter().enumerate() {
            let p = root.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, f.as_bytes()).unwrap();
            // a fixed time, with a fraction of a millisecond
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(1_792_000_000_000_000_000 + n as u64 * 61_000_123_457);
            fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        std::os::unix::fs::symlink(root.join("RecentClips/2026-10-20_07-44-14-front.mp4"), root.join("RecentClips/2026-10-20_07-44-15-front.mp4")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("SavedClips/loop")).unwrap();
        let ino_of = |v: &mut Value| {
            for i in v.as_array_mut().into_iter().flatten() {
                if let (Some(p), Some(_)) = (i.get("sourcePath").and_then(Value::as_str), i.get("ino")) {
                    use std::os::unix::fs::MetadataExt;
                    let ino = fs::metadata(p).unwrap().ino();
                    i["ino"] = json!(ino);
                }
            }
        };
        let configs = [
            json!({ "sourceRoot": root, "destinationRoot": base.join("out") }),
            json!({ "sourceRoot": root, "includedGroups": ["SentryClips", "RecentClips"], "groupOrder": ["RecentClips", "SentryClips", "SavedClips"] }),
            json!({ "sourceRoot": root.join("SentryClips"), "includedGroups": ["SentryClips"] }),
            json!({ "sourceRoot": root.join("SentryClips"), "includedGroups": ["RecentClips"] }),
            json!({ "sourceRoot": root, "destinationRoot": root.join("SentryClips/Zed") }),
            json!({ "sourceRoot": root, "destinationRoot": root }),
        ];
        for (n, config) in configs.iter().enumerate() {
            let places = [("{BASE}", base.to_string_lossy().into_owned())];
            let mut theirs = crate::reference::answer("converter-scan", &places, config);
            ino_of(&mut theirs["items"]);
            listing_order(&root, &mut theirs);
            let mut mine = Vec::new();
            let r = scan(config, None, None, &mut |d| {
                let mut v = d.value.clone();
                v.as_object_mut().unwrap().shift_insert(7, "ino".into(), json!(d.ino));
                mine.push(v);
                true
            });
            if let Err(e) = r {
                mine.push(json!({ "error": if e.code.is_empty() { "TypeError".to_string() } else { e.code } }));
            }
            assert_eq!(Value::Array(mine.clone()), theirs["items"], "config {n}");
            let order = group_order(config.get("groupOrder")).unwrap();
            let paths: Vec<&str> = mine.iter().filter_map(|i| i.get("relativePath").and_then(Value::as_str)).collect();
            let mut compared = Vec::new();
            for a in &paths {
                for b in &paths {
                    compared.push(json!(compare_scan_paths(a, b, &order) as i8));
                }
            }
            assert_eq!(Value::Array(compared), theirs["compared"], "config {n}");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    /// A share that goes away in the middle of a search is waited for, and no clip is left out; one
    /// clip deleted meanwhile is.
    #[test]
    fn a_share_that_goes_away_during_the_search_leaves_no_clip_out() {
        for flat in [true, false] {
            let d = crate::converter::testutil::tempdir().unwrap();
            let base = fs::canonicalize(d.path()).unwrap();
            let (root, away) = (base.join("TeslaCam"), base.join("away"));
            // (a flat folder with more files than are looked at together)
            let (n, gone) = if flat { (Looked::AHEAD + 72, Looked::AHEAD + 22) } else { (40, 20) };
            let name = |i: usize| format!("SentryClips/{}/2026-10-20_{:02}-{:02}-00-front.mp4", if flat { "a".into() } else { format!("e{i:02}") }, i / 60, i % 60);
            for i in 0..n {
                fs::create_dir_all(root.join(name(i)).parent().unwrap()).unwrap();
                fs::write(root.join(name(i)), "x").unwrap();
            }
            let waits = std::cell::Cell::new(0);
            let retry = |_d: &Path, op: &mut dyn FnMut() -> std::io::Result<Vec<fs::DirEntry>>| match op() {
                Err(_) if away.exists() => {
                    waits.set(waits.get() + 1);
                    fs::remove_dir(&root).unwrap();
                    fs::rename(&away, &root).unwrap();
                    op()
                }
                r => r,
            };
            let mut found = vec![];
            scan(&json!({ "sourceRoot": root }), None, Some(&retry), &mut |c| {
                found.push(c.value["relativePath"].as_str().unwrap().to_string());
                if found.len() == 5 {
                    // (its mount point stays, empty)
                    fs::rename(&root, &away).unwrap();
                    fs::create_dir(&root).unwrap();
                    fs::remove_file(away.join(name(gone))).unwrap();
                }
                true
            }).unwrap();
            assert_eq!(waits.get(), 1);
            let want: Vec<String> = (0..n).filter(|i| *i != gone).map(name).collect();
            assert_eq!(found, want, "flat: {flat}");
        }
    }

    /// What the footage list has of a folder gives the clips the scan finds there, as it finds them.
    #[test]
    fn the_listed_clips_are_those_of_the_scan_in_its_order() {
        let d = crate::converter::testutil::tempdir().unwrap();
        let root = fs::canonicalize(d.path()).unwrap().join("car");
        let clip = |t: &str, c: &str| format!("2026-10-20_07-{t}-00-{c}.mp4");
        let files = [
            format!("TeslaCam/RecentClips/2026-10-20/{}", clip("44", "front")),
            format!("TeslaCam/RecentClips/2026-10-20/{}", clip("44", "LEFT")),
            format!("TeslaCam/RecentClips/{}", clip("43", "back")),
            format!("TeslaCam/SentryClips/2026-10-20_07-50-00/{}", clip("49", "front")),
            format!("TeslaCam/SentryClips/2026-10-20_07-50-00/deep/{}", clip("48", "front")),
            format!("TeslaCam/SavedClips/2026-10-20_07-55-00/{}", clip("54", "right")),
            format!("TeslaCam/SavedClips/@Recycle/{}", clip("54", "right")),
            format!("TeslaCam/SavedClips/.hidden/{}", clip("54", "right")),
            format!("TeslaCam/TeslaTrackMode/{}", clip("30", "front")),
            format!("TeslaCam/RecentClips/2026-10-21/{}", clip("10", "front")),
            "TeslaCam/RecentClips/2026-10-21/notes.mp4".to_string(),
            format!("Other/{}", clip("20", "front")),
        ];
        for f in &files {
            fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            fs::write(root.join(f), f).unwrap();
        }
        let listed = |below: &Path| -> Vec<ListedFile> {
            files.iter().rev().filter_map(|f| {
                let p = root.join(f);
                let st = fs::metadata(&p).unwrap();
                Some(ListedFile { rel: p.strip_prefix(below).ok()?.to_string_lossy().into_owned(), size: st.len(), mtime_ms: super::super::jobstore::mtime_ms(&st) })
            }).collect()
        };
        for (at, over) in [("", json!({})), ("TeslaCam", json!({ "groupOrder": ["RecentClips", "SentryClips", "SavedClips"] })), ("TeslaCam", json!({ "includedGroups": ["SentryClips"] })), ("TeslaCam/RecentClips", json!({}))] {
            let below = root.join(at);
            let below = resolve(&below);
            let mut c = json!({ "sourceRoot": below });
            for (k, v) in over.as_object().unwrap() {
                c[k] = v.clone();
            }
            let mut found = vec![];
            scan(&c, None, None, &mut |d| {
                found.push(d.value);
                true
            }).unwrap();
            let list: Vec<Value> = listed_clips(&c, &listed(&below)).into_iter().map(|d| d.value).collect();
            assert!(!found.is_empty());
            assert_eq!(list, found, "{c}");
        }
        // a folder with a leftover of an earlier replace is for the scan
        let mut with = listed(&root);
        with.push(ListedFile { rel: format!("TeslaCam/RecentClips/2026-10-20/BACKUP-{}", clip("44", "front")), size: 1, mtime_ms: 1.0 });
        let list = listed_clips(&json!({ "sourceRoot": root }), &with);
        assert!(!list.is_empty() && list.iter().all(|d| !d.value["relativePath"].as_str().unwrap().contains("RecentClips/2026-10-20/")));
    }

    #[test]
    fn recycle_bins_snapshots_and_folders_that_may_not_be_read_are_left_out() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::converter::testutil::tempdir().unwrap();
        let root = d.path().join("car");
        let clip = "RecentClips/2026-10-20_07-44-14-front.mp4";
        for dir in ["", "#recycle/", "@Recycle/", "#snapshot/daily/", "$RECYCLE.BIN/", "lost+found/", "private/"] {
            let p = root.join(format!("{dir}{clip}"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"x").unwrap();
        }
        let mode = |name: &str, m: u32| fs::set_permissions(root.join(name), fs::Permissions::from_mode(m)).unwrap();
        let found = |root: &Path| {
            let mut out = Vec::new();
            let r = scan(&json!({ "sourceRoot": root }), None, None, &mut |c| {
                out.push(c.value["relativePath"].as_str().unwrap().to_string());
                true
            });
            r.map(|()| out)
        };
        assert_eq!(found(&root).unwrap(), [clip.to_string(), format!("private/{clip}")]);
        // (root reads every folder: the rest only as another user)
        if unsafe { libc::geteuid() } != 0 {
            mode("lost+found", 0o000);
            mode("#recycle", 0o000);
            mode("private", 0o000);
            assert_eq!(found(&root).unwrap(), [clip.to_string()], "one folder that may not be read does not end the scan");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(found(&root).is_err(), "the source folder itself must be readable");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
            for n in ["lost+found", "#recycle", "private"] {
                mode(n, 0o755);
            }
        }
        assert!(in_system_folder(&format!("#recycle/{clip}")) && in_system_folder("#snapshot/daily/SentryClips/a/b.mp4"));
        assert!(!in_system_folder(clip) && !in_system_folder("clip.mp4"));
    }

    #[test]
    fn a_light_scan_looks_only_at_clips_not_known_and_at_every_one_in_a_changed_folder() {
        let d = crate::converter::testutil::tempdir().unwrap();
        let root = d.path().join("car");
        let clip = |ev: &str, n: usize| format!("SentryClips/{ev}/2026-10-20_07-44-1{n}-front.mp4");
        for rel in [clip("a", 0), clip("a", 1), clip("b", 0)] {
            fs::create_dir_all(root.join(&rel).parent().unwrap()).unwrap();
            fs::write(root.join(&rel), b"x").unwrap();
        }
        fn look(root: &Path, times: Option<&HashMap<String, f64>>) -> (Vec<(String, u64)>, HashMap<String, f64>) {
            let known = |rel: &str| (!rel.ends_with("11-front.mp4")).then(|| (json!(77), json!(5)));
            let light = Light { times, known: &known, now: Default::default() };
            let mut sizes = Vec::new();
            scan_light(&json!({ "sourceRoot": root }), None, &light, &mut |c| {
                sizes.push((c.value["relativePath"].as_str().unwrap().to_string(), c.value["sourceBytes"].as_u64().unwrap()));
                true
            })
            .unwrap();
            (sizes, light.now.into_inner())
        }
        let all = |a0: u64, b0: u64| vec![(clip("a", 0), a0), (clip("a", 1), 1), (clip("b", 0), b0)];
        let (found, mut times) = look(&root, None);
        assert_eq!(found, all(1, 1), "every file is looked at");
        let mut dirs: Vec<&str> = times.keys().map(String::as_str).collect();
        dirs.sort();
        assert_eq!(dirs, ["", "SentryClips", "SentryClips/a", "SentryClips/b"]);
        assert_eq!(look(&root, Some(&times)).0, all(77, 77), "the known ones are not");
        times.insert("SentryClips/a".into(), 1.0);
        assert_eq!(look(&root, Some(&times)).0, all(1, 77), "a folder that changed is looked at");
        // a link put in a clip's place is left out, known or not
        fs::remove_file(root.join(clip("b", 0))).unwrap();
        std::os::unix::fs::symlink(root.join(clip("a", 0)), root.join(clip("b", 0))).unwrap();
        assert_eq!(look(&root, Some(&times)).0.len(), 2);
        assert_eq!(look(&root, None).0.len(), 2);
    }

    #[test]
    fn a_folders_leftover_names_are_shown_before_its_clips_and_a_change_lists_it_again() {
        let base = std::env::temp_dir().join(format!("lean-scan-tidy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("TeslaCam");
        let ev = root.join("SentryClips/2026-10-21_08-00-00");
        fs::create_dir_all(&ev).unwrap();
        fs::write(ev.join("2026-10-21_07-59-00-front.mp4"), b"x").unwrap();
        fs::write(ev.join("BACKUP-2026-10-21_07-59-00-back.mp4"), b"y").unwrap();
        fs::write(ev.join("TEMP-H265-2026-10-21_07-59-00-front.mp4"), b"z").unwrap();
        fs::create_dir_all(root.join("RecentClips")).unwrap();
        fs::write(root.join("RecentClips/2026-10-20_07-44-14-front.mp4"), b"r").unwrap();
        let seen: std::cell::RefCell<Vec<String>> = Default::default();
        let tidy = |d: &TidyDir| -> bool {
            let names: Vec<String> = d.found.iter().map(|f| f.name.clone()).collect();
            seen.borrow_mut().push(format!("tidy {} {:?} {}", d.rel, names, d.real_dir == fs::canonicalize(d.dir).unwrap()));
            // an original put back at its name
            fs::rename(d.dir.join("BACKUP-2026-10-21_07-59-00-back.mp4"), d.dir.join("2026-10-21_07-59-00-back.mp4")).is_ok()
        };
        let config = json!({ "sourceRoot": root, "groupOrder": ["SentryClips", "RecentClips", "SavedClips"] });
        scan_tidy(&config, None, None, Some(&tidy), &mut |d| {
            seen.borrow_mut().push(d.value["relativePath"].as_str().unwrap().to_string());
            true
        })
        .unwrap();
        assert_eq!(
            seen.into_inner(),
            vec![
                "tidy SentryClips/2026-10-21_08-00-00 [\"BACKUP-2026-10-21_07-59-00-back.mp4\", \"TEMP-H265-2026-10-21_07-59-00-front.mp4\"] true".to_string(),
                "SentryClips/2026-10-21_08-00-00/2026-10-21_07-59-00-back.mp4".into(),
                "SentryClips/2026-10-21_08-00-00/2026-10-21_07-59-00-front.mp4".into(),
                "RecentClips/2026-10-20_07-44-14-front.mp4".into(),
            ]
        );
        // without a tidy (separate jobs), nothing is shown and the names stay hidden
        let mut n = 0;
        scan(&config, None, None, &mut |_| {
            n += 1;
            true
        })
        .unwrap();
        assert_eq!(n, 3);
        fs::remove_dir_all(&base).unwrap();
    }
}
