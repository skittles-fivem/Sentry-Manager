//! /api/telemetry (server/telemetry.js Telemetry.forFile): a clip's records
//! for the dashboard, [timestamp ms, base64 record] per frame, read with
//! telemetry.rs and cached under DATA_PATH/telemetry by file, size and
//! modification time (the Node server's names: sha1 of "t2|path|size|mtime"),
//! so a converted clip (new size and time) is read again. At most
//! `telemetryReads` clips are read at once; the cache keeps the newest 4,000.

use super::js;
use bytes::Bytes;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_FILE: u64 = 1024 * 1024 * 1024;
const MAX_CACHE_FILES: usize = 4000;

/// scanner.js limiter: at most max() at once, read each time. Background readers (the speed
/// index's full reads) leave the way to someone waiting for a clip in the Viewer: a Viewer read
/// may take one slot over max() while background reads hold them all, and background reads
/// wait while a Viewer read waits.
pub struct Limiter {
    max: Box<dyn Fn() -> usize + Send + Sync>,
    busy: Mutex<Busy>,
    freed: Condvar,
}

#[derive(Default)]
struct Busy {
    now: usize,
    background: usize,
    waiting: usize,
    /// background reads waiting for a slot
    background_waiting: usize,
}

pub struct Slot<'a>(&'a Limiter, bool);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut b = self.0.busy.lock().unwrap();
        b.now -= 1;
        if self.1 {
            b.background -= 1;
        }
        drop(b);
        self.0.freed.notify_all();
    }
}

impl Limiter {
    pub fn new(max: impl Fn() -> usize + Send + Sync + 'static) -> Arc<Limiter> {
        Arc::new(Limiter { max: Box::new(max), busy: Mutex::new(Busy::default()), freed: Condvar::new() })
    }
    /// Wait for a free slot; it is given back when the slot is dropped.
    pub fn take(&self) -> Slot<'_> {
        self.take_by(None).expect("waits until there is one")
    }
    /// take(), but None when no slot came free by `until` (one free now is given even after it).
    pub fn take_until(&self, until: Instant) -> Option<Slot<'_>> {
        self.take_by(Some(until))
    }
    fn take_by(&self, until: Option<Instant>) -> Option<Slot<'_>> {
        let mut b = self.busy.lock().unwrap();
        b.waiting += 1;
        let got = loop {
            let max = (self.max)().max(1);
            let foreground = b.now - b.background;
            if b.now < max || (foreground < max && b.now < max + 1) {
                break true;
            }
            b = match until {
                None => self.freed.wait(b).unwrap(),
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break false;
                    }
                    self.freed.wait_timeout(b, left).unwrap().0
                }
            };
        };
        b.waiting -= 1;
        if got {
            b.now += 1;
        }
        let last = b.waiting == 0;
        drop(b);
        if last {
            // (background readers wait for nobody to be waiting: a slot left free goes to them)
            self.freed.notify_all();
        }
        got.then(|| Slot(self, false))
    }
    /// A slot for background reading: only while nobody waits for one with take().
    pub fn take_background(&self) -> Slot<'_> {
        let mut b = self.busy.lock().unwrap();
        b.background_waiting += 1;
        while b.now >= (self.max)().max(1) || b.waiting > 0 {
            b = self.freed.wait(b).unwrap();
        }
        b.background_waiting -= 1;
        b.now += 1;
        b.background += 1;
        Slot(self, true)
    }
}

/// Requests that may wait for their turn at once, in all and for one caller. Each one waiting
/// holds a server thread, and the same threads check sessions and sign people in: past this a
/// request is told to try again instead.
pub const WAITING_MOST: usize = 100;
pub const WAITING_EACH: usize = 60;
/// How long a request waits in line before it is told to try again.
pub const LINE_WAIT: Duration = Duration::from_secs(30);

/// The places of requests that wait (see WAITING_MOST).
pub struct Places {
    most: usize,
    each: usize,
    held: Mutex<HashMap<String, usize>>,
}

/// A caller's place; given back when it is dropped.
pub struct Place<'a>(&'a Places, String);

impl Places {
    pub fn new(most: usize, each: usize) -> Places {
        Places { most, each, held: Mutex::new(HashMap::new()) }
    }
    /// A place for `who`; None when all are taken, or this caller has its share.
    pub fn take(&self, who: &str) -> Option<Place<'_>> {
        let mut held = self.held.lock().unwrap();
        if held.values().sum::<usize>() >= self.most || held.get(who).is_some_and(|n| *n >= self.each) {
            return None;
        }
        *held.entry(who.to_string()).or_insert(0) += 1;
        Some(Place(self, who.to_string()))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut held = self.0.held.lock().unwrap();
        if let Some(n) = held.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                held.remove(&self.1);
            }
        }
    }
}

/// The answer to a request that found no place, or waited too long: never kept, and not "this
/// clip has none".
pub fn busy() -> Refused {
    Refused(503, "The server is busy reading other clips. Try again in a moment.".into())
}

pub fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Why there is no answer: (HTTP status, message)
#[derive(Debug, Clone)]
pub struct Refused(pub u16, pub String);

type Pending = Arc<(Mutex<Option<Result<Bytes, Refused>>>, Condvar)>;

pub struct Telemetry {
    pub dir: PathBuf,
    pub limit: Arc<Limiter>,
    pending: Mutex<HashMap<String, Pending>>,
    since_sweep: Mutex<usize>,
    /// the requests waiting for a clip that is not cached
    pub waiting: Places,
    /// how long one waits in line (LINE_WAIT)
    pub line_wait: Duration,
}

/// The records as the dashboard takes them: {"v":1,"frames":[[ms, base64], …]}
pub fn body_of(frames: &[(f64, Vec<u8>)]) -> String {
    let mut s = String::from("{\"v\":1,\"frames\":[");
    for (i, (t, rec)) in frames.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push('[');
        s.push_str(&js::num(*t).to_string());
        s.push_str(",\"");
        s.push_str(&base64(rec));
        s.push_str("\"]");
    }
    s.push_str("]}");
    s
}

/// A body with every 8th frame and the last, for a line on a map. `"every":8` in it says so: a
/// page asks for this of any server, and thins the whole answer of an older one itself. None for
/// a body without frames (or not as body_of writes it): that one is answered as it is.
pub fn every_8th(body: &[u8]) -> Option<String> {
    let frames = std::str::from_utf8(body).ok()?.strip_prefix("{\"v\":1,\"frames\":[[")?.strip_suffix("]]}")?;
    // (a frame is a number and base64 text: neither holds a bracket)
    let frames: Vec<&str> = frames.split("],[").collect();
    let last = frames.len() - 1;
    let kept: Vec<&str> = frames.into_iter().enumerate().filter(|(i, _)| i % 8 == 0 || *i == last).map(|(_, f)| f).collect();
    Some(format!("{{\"v\":1,\"every\":8,\"frames\":[[{}]]}}", kept.join("],[")))
}

impl Telemetry {
    pub fn new(dir: PathBuf, limit: Arc<Limiter>) -> Telemetry {
        Telemetry { dir, limit, pending: Mutex::new(HashMap::new()), since_sweep: Mutex::new(0), waiting: Places::new(WAITING_MOST, WAITING_EACH), line_wait: LINE_WAIT }
    }

    /// Telemetry.key: the cache key of a file as it is now
    pub fn key(real: &Path, md: &std::fs::Metadata) -> String {
        let m = js::js_round(crate::scanner::ms_of(md.mtime(), md.mtime_nsec()));
        js::sha1_hex(format!("t2|{}|{}|{}", real.to_string_lossy(), md.size(), js::num(m)).as_bytes())
    }

    /// The file a clip's records are read from: itself, but for a front camera's file that does
    /// not open (the car lost power while writing it) the first of the same moment's other
    /// cameras that opens and has records, when any does. Err: the server is too busy to tell.
    pub fn source(&self, real: &Path, who: &str) -> Result<PathBuf, Refused> {
        let opens = |p: &Path| std::fs::File::open(p).is_ok_and(|f| crate::mp4::open_tree(&f).is_ok());
        let own = || Ok(real.to_path_buf());
        let Some(stem) = real.to_str().and_then(|p| p.strip_suffix("-front.mp4")) else { return own() };
        let Ok((_, key)) = self.identity(real) else { return own() };
        // (records read from it before: it is fine)
        let none = body_of(&[]).len() as u64;
        if std::fs::metadata(self.dir.join(format!("{key}.json"))).is_ok_and(|m| m.len() > none) || opens(real) {
            return own();
        }
        for cam in ["back", "left_repeater", "right_repeater", "left_pillar", "right_pillar"] {
            let p = PathBuf::from(format!("{stem}-{cam}.mp4"));
            if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) || !opens(&p) {
                continue;
            }
            match self.for_file(&p, who) {
                Ok((_, body)) if body.len() as u64 > none => return Ok(p),
                Err(e) if e.0 == 503 => return Err(e),
                _ => {}
            }
        }
        own()
    }

    /// (key, body) for a clip; real must already be checked.
    pub fn for_file(&self, real: &Path, who: &str) -> Result<(String, Bytes), Refused> {
        let (md, key) = self.identity(real)?;
        self.body(real, &md, &key, who).map(|body| (key, body))
    }

    /// A clip's metadata and key (its ETag) after for_file's checks: what a conditional
    /// request is answered with before anything else is read.
    pub fn identity(&self, real: &Path) -> Result<(std::fs::Metadata, String), Refused> {
        let md = std::fs::metadata(real).map_err(|_| Refused(500, "Internal error".into()))?;
        if !md.is_file() {
            return Err(Refused(404, "Not a file".into()));
        }
        if md.size() > MAX_FILE {
            return Err(Refused(413, "File too large".into()));
        }
        let key = Self::key(real, &md);
        Ok((md, key))
    }

    /// The body of a clip as identity() found it: the cached one, else read once for every
    /// request waiting for it (they share the one body). `who` asks: when too many wait, or the
    /// line does not move, the answer is busy().
    pub fn body(&self, real: &Path, md: &std::fs::Metadata, key: &str, who: &str) -> Result<Bytes, Refused> {
        let key = key.to_string();
        let cached = self.dir.join(format!("{key}.json"));
        if let Ok(body) = std::fs::read_to_string(&cached) {
            if !body.is_empty() {
                return Ok(Bytes::from(body));
            }
        }
        let Some(_place) = self.waiting.take(who) else { return Err(busy()) };
        let asked = Instant::now();
        let (job, mine) = {
            let mut p = self.pending.lock().unwrap();
            match p.get(&key) {
                Some(j) => (j.clone(), false),
                None => {
                    let j: Pending = Arc::new((Mutex::new(None), Condvar::new()));
                    p.insert(key.clone(), j.clone());
                    (j, true)
                }
            }
        };
        if mine {
            let out = match self.limit.take_until(asked + self.line_wait) {
                None => Err(busy()),
                Some(_slot) => match crate::telemetry::read_records(real, md.size()) {
                    Ok(frames) => Ok(Bytes::from(body_of(&frames))),
                    Err(crate::telemetry::Fail::Parse(_)) => Ok(Bytes::from(body_of(&[]))),
                    Err(crate::telemetry::Fail::Io(e)) => {
                        eprintln!("GET /api/telemetry: {e}");
                        Err(Refused(500, "Internal error".into()))
                    }
                },
            };
            if let Ok(body) = &out {
                let _ = std::fs::create_dir_all(&self.dir);
                let tmp = PathBuf::from(format!("{}.{}.tmp", cached.display(), std::process::id()));
                if std::fs::write(&tmp, body).is_ok() {
                    let _ = std::fs::rename(&tmp, &cached);
                }
                let mut n = self.since_sweep.lock().unwrap();
                *n += 1;
                if *n >= 100 {
                    *n = 0;
                    self.sweep();
                }
            }
            // (out of the pending first: whoever asks from now on is not given a busy answer of before)
            self.pending.lock().unwrap().remove(&key);
            *job.0.lock().unwrap() = Some(out);
            job.1.notify_all();
        }
        // (one who shares the job waits for its place in line and for the read)
        let until = asked + self.line_wait * 2;
        let mut r = job.0.lock().unwrap();
        while r.is_none() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(busy());
            }
            r = job.1.wait_timeout(r, left).unwrap().0;
        }
        r.clone().unwrap()
    }

    /// Keep the cache to the newest MAX_CACHE_FILES results.
    pub fn sweep(&self) {
        let Ok(list) = std::fs::read_dir(&self.dir) else { return };
        let mut names: Vec<(f64, PathBuf)> = list
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
            .map(|e| (e.metadata().map(|m| crate::scanner::ms_of(m.mtime(), m.mtime_nsec())).unwrap_or(0.0), e.path()))
            .collect();
        if names.len() <= MAX_CACHE_FILES {
            return;
        }
        names.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let n = names.len() - MAX_CACHE_FILES;
        for (_, p) in names.into_iter().take(n) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn base64_as_buffer_writes_it() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd, 0x00]), "//79AA==");
        assert_eq!(body_of(&[(0.0, vec![8, 1]), (83.33333333333333, vec![1])]), r#"{"v":1,"frames":[[0,"CAE="],[83.33333333333333,"AQ=="]]}"#);
    }
    #[test]
    fn every_8th_frame_and_the_last() {
        let of = |n: usize| body_of(&(0..n).map(|i| (i as f64 * 27.5, vec![24, i as u8])).collect::<Vec<_>>());
        for (n, want) in [(1, vec![0]), (2, vec![0, 1]), (8, vec![0, 7]), (9, vec![0, 8]), (20, vec![0, 8, 16, 19])] {
            let thin = every_8th(of(n).as_bytes()).unwrap();
            let rest = body_of(&want.iter().map(|&i| (i as f64 * 27.5, vec![24, i as u8])).collect::<Vec<_>>());
            assert_eq!(thin.replace("\"every\":8,", ""), rest, "{n} frames");
            assert!(thin.starts_with("{\"v\":1,\"every\":8,\"frames\":[["));
        }
        assert_eq!(every_8th(of(0).as_bytes()), None, "no frames");
        assert_eq!(every_8th(b"{\"other\":1}"), None);
    }
    #[test]
    fn a_damaged_front_files_records_are_read_from_another_camera_that_has_them() {
        use crate::viewer::testkit::{clip, drive, tmp};
        let dir = tmp("telemetry-source");
        let t = Telemetry::new(dir.join("cache"), Limiter::new(|| 2));
        let cam = |c: &str| dir.join(format!("2026-12-12_20-00-00-{c}.mp4"));
        std::fs::write(cam("front"), b"\0\0\0\x18ftypmp42 and nothing more").unwrap();
        // none of the others has any: the front file's own (empty) answer, kept
        clip(&cam("back"), 4, &[None; 8], 4);
        std::fs::write(cam("left_repeater"), b"").unwrap();
        let source = |p: PathBuf| t.source(&p, "a").unwrap();
        assert_eq!(source(cam("front")), cam("front"));
        assert_eq!(&t.for_file(&cam("front"), "a").unwrap().1[..], body_of(&[]).as_bytes());
        // one has: its records, also after the empty answer was kept
        drive(&cam("right_repeater"), &[10.0, 11.0], 41.0, -87.0);
        assert_eq!(source(cam("front")), cam("right_repeater"));
        // only a front file that does not open: never one that opens, nor another camera's
        assert_eq!(source(cam("left_repeater")), cam("left_repeater"));
        clip(&cam("front"), 4, &[None; 8], 4);
        assert_eq!(source(cam("front")), cam("front"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn requests_that_wait_too_long_or_are_too_many_are_told_to_try_again() {
        use crate::viewer::testkit::{drive, tmp};
        let dir = tmp("telemetry-busy");
        let limit = Limiter::new(|| 1);
        let mut t = Telemetry::new(dir.join("cache"), limit.clone());
        t.line_wait = Duration::from_millis(400);
        t.waiting = Places::new(4, 3);
        let t = Arc::new(t);
        let clips: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("2026-12-12_20-0{i}-00-front.mp4"))).collect();
        for c in &clips {
            drive(c, &[10.0, 11.0], 41.0, -87.0);
        }
        let held = limit.take();
        let ask = |i: usize, who: &'static str| {
            let (t, c) = (t.clone(), clips[i].clone());
            std::thread::spawn(move || t.for_file(&c, who).map(|_| ()).map_err(|e| e.0))
        };
        // (two of them share one clip's read)
        let waiting = vec![ask(0, "a"), ask(0, "a"), ask(1, "a")];
        while t.waiting.held.lock().unwrap().values().sum::<usize>() < 3 {
            std::thread::yield_now();
        }
        let began = Instant::now();
        assert_eq!(t.for_file(&clips[2], "a").unwrap_err().0, 503, "this caller has its share");
        assert!(began.elapsed() < Duration::from_millis(300), "told at once");
        assert_eq!(ask(2, "b").join().unwrap(), Err(503), "another caller waits, but not for ever");
        for w in waiting {
            assert_eq!(w.join().unwrap(), Err(503));
        }
        assert!(t.pending.lock().unwrap().is_empty() && t.waiting.held.lock().unwrap().is_empty());
        assert_eq!(limit.busy.lock().unwrap().waiting, 0);
        // nothing was kept of it: the same clips are read once there is room
        drop(held);
        for c in &clips {
            assert!(t.for_file(c, "a").unwrap().1.len() > body_of(&[]).len());
        }
        // a cached clip needs no place
        let _all: Vec<_> = (0..3).map(|_| t.waiting.take("a").unwrap()).collect();
        assert!(t.for_file(&clips[0], "a").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_wait_with_a_time_limit_still_takes_a_free_slot() {
        let l = Limiter::new(|| 1);
        let now = Instant::now();
        let first = l.take_until(now).expect("one is free");
        assert!(l.take_until(now + Duration::from_millis(30)).is_none());
        assert_eq!(l.busy.lock().unwrap().now, 1);
        assert_eq!(l.busy.lock().unwrap().waiting, 0);
        drop(first);
        assert!(l.take_until(now).is_some());
        assert_eq!(l.busy.lock().unwrap().now, 0);
    }
    #[test]
    fn a_limiter_lets_max_at_once() {
        let l = Limiter::new(|| 2);
        let a = l.take();
        let _b = l.take();
        assert_eq!(l.busy.lock().unwrap().now, 2);
        drop(a);
        let _c = l.take();
        assert_eq!(l.busy.lock().unwrap().now, 2);
    }

    #[test]
    fn a_viewer_read_does_not_wait_behind_background_reads() {
        let l = Limiter::new(|| 2);
        let _a = l.take_background();
        let _b = l.take_background();
        let v = l.take();
        assert_eq!(l.busy.lock().unwrap().now, 3, "one over the limit for the Viewer");
        // a second Viewer read waits for a slot, and background reads wait behind it
        let l2 = l.clone();
        let waiter = std::thread::spawn(move || {
            let _s = l2.take();
        });
        while l.busy.lock().unwrap().waiting == 0 {
            std::thread::yield_now();
        }
        drop(v);
        waiter.join().unwrap();
        assert_eq!(l.busy.lock().unwrap().now, 2);
        assert_eq!(l.busy.lock().unwrap().background, 2);
    }

    #[test]
    fn background_reads_wait_while_a_viewer_read_waits() {
        let l = Limiter::new(|| 1);
        let first = l.take();
        let order = Arc::new(Mutex::new(Vec::new()));
        let (l2, o2) = (l.clone(), order.clone());
        let viewer = std::thread::spawn(move || {
            let _s = l2.take();
            o2.lock().unwrap().push("viewer");
        });
        while l.busy.lock().unwrap().waiting == 0 {
            std::thread::yield_now();
        }
        let (l3, o3) = (l.clone(), order.clone());
        let background = std::thread::spawn(move || {
            let _s = l3.take_background();
            o3.lock().unwrap().push("background");
        });
        drop(first);
        viewer.join().unwrap();
        background.join().unwrap();
        // (one slot: the background read gets it only after the Viewer read let it go)
        assert_eq!(*order.lock().unwrap(), vec!["viewer", "background"]);
    }

    #[test]
    fn a_slot_left_free_when_the_last_waiting_viewer_read_gets_in_goes_to_a_background_read() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        use std::time::{Duration, Instant};
        for _ in 0..50 {
            let l = Limiter::new(|| 2);
            let (f1, f2) = (l.take(), l.take());
            let (l2, l3) = (l.clone(), l.clone());
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            // a Viewer read waits for one of the two slots and keeps it until the background read is in
            let viewer = std::thread::spawn(move || {
                let s = l2.take();
                rx.recv().unwrap();
                drop(s);
            });
            while l.busy.lock().unwrap().waiting == 0 {
                std::thread::yield_now();
            }
            let got = Arc::new(AtomicBool::new(false));
            let g2 = got.clone();
            let background = std::thread::spawn(move || {
                let _s = l3.take_background();
                g2.store(true, SeqCst);
            });
            // (the background read waits before the slots are freed: it can only get in by the
            // notification the last waiting Viewer read sends when it gets in)
            while l.busy.lock().unwrap().background_waiting == 0 {
                std::thread::yield_now();
            }
            drop(f1);
            drop(f2);
            let t = Instant::now();
            while !got.load(SeqCst) {
                assert!(t.elapsed() < Duration::from_secs(2), "the background read was left waiting with a slot free");
                std::thread::yield_now();
            }
            tx.send(()).unwrap();
            viewer.join().unwrap();
            background.join().unwrap();
        }
    }
}
