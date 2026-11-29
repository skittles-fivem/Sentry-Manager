//! Settings > System > Background work > Low memory (the `low-memory` setting,
//! admins only): when on, the ffmpeg work the app starts runs at the smallest
//! counts that still work, and decodes with one thread. A decoder's frames do
//! not depend on its thread count, so nothing it makes changes; it is slower.
//! Off (the default) leaves every count and option as it always was.
//!
//! Read where the work starts (each new scrub preview, thumbnail, and each
//! conversion clip), so a change takes effect at the next one; work already
//! running finishes as it started.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

/// The setting's key in manager.db (true when on; missing or anything else is off).
pub const SETTING: &str = "low-memory";
/// Viewer timeline previews made at once while on (else the `scrubPreviews` work limit).
pub const SCRUB_PREVIEWS: u32 = 1;
/// Recording card pictures and Studio clip strips made at once while on (else `thumbnails`).
pub const THUMBNAILS: u32 = 1;
/// Clips a conversion encodes and verifies at once while on, over every job and lane together.
pub const CONVERSIONS: usize = 1;

/// Held by every test that turns it on (and off again before it lets go), and by tests whose
/// answers would change while another has it on.
#[cfg(test)]
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn on() -> bool {
    #[cfg(test)]
    if let Some(v) = test_scope::get() {
        return v;
    }
    ON.load(Ordering::Relaxed)
}

/// Tests that call `set(true)` hold this, and set it off again before they let it go.
#[cfg(test)]
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What a thread the converter starts carries over from the thread that starts it: in tests,
/// the setting a test gave its own threads (`test_scope::setting`); nothing in a build.
#[derive(Clone, Default)]
pub struct Inherit(#[cfg(test)] Option<std::sync::Arc<std::sync::atomic::AtomicU8>>);

pub fn inherit() -> Inherit {
    #[cfg(test)]
    return Inherit(test_scope::current());
    #[cfg(not(test))]
    Inherit()
}

impl Inherit {
    /// (on the new thread, first)
    pub fn enter(self) {
        #[cfg(test)]
        test_scope::enter(self.0);
    }
}

/// Tests only: a setting of a test's own, seen by its thread and every converter thread started
/// from it (`inherit`), never by another test; `on()` reads it before the shared one.
#[cfg(test)]
pub mod test_scope {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::Arc;

    thread_local! {
        static SCOPE: RefCell<Option<Arc<AtomicU8>>> = const { RefCell::new(None) };
    }

    pub(super) fn get() -> Option<bool> {
        SCOPE.with(|s| s.borrow().as_ref().map(|a| a.load(Ordering::SeqCst) == 2))
    }

    pub(super) fn current() -> Option<Arc<AtomicU8>> {
        SCOPE.with(|s| s.borrow().clone())
    }

    pub(super) fn enter(a: Option<Arc<AtomicU8>>) {
        SCOPE.with(|s| *s.borrow_mut() = a);
    }

    /// This test's setting (and its threads'), until dropped.
    pub struct Setting(Arc<AtomicU8>);

    pub fn setting(on: bool) -> Setting {
        let a = Arc::new(AtomicU8::new(if on { 2 } else { 1 }));
        enter(Some(a.clone()));
        Setting(a)
    }

    impl Setting {
        pub fn set(&self, on: bool) {
            self.0.store(if on { 2 } else { 1 }, Ordering::SeqCst);
        }
    }

    impl Drop for Setting {
        fn drop(&mut self) {
            enter(None);
        }
    }
}

pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// What the saved setting means: on only for `true`.
pub fn from_setting(v: Option<&Value>) -> bool {
    v == Some(&Value::Bool(true))
}

/// The decoder threads of an ffmpeg input: one while on, else `normal` (as it always was).
pub fn decode_threads(normal: &'static str) -> &'static str {
    if on() {
        "1"
    } else {
        normal
    }
}

/// Memory in use now: this process, and every process it started (ffmpeg, ffprobe and the
/// rest) with how many of them are ffmpeg or ffprobe. Each process counts its proportional
/// share of memory shared with others (Pss), so a library mapped by many is not counted many
/// times; its resident size when that cannot be read.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub app_bytes: u64,
    pub children_bytes: u64,
    pub children: u32,
    pub ffmpeg: u32,
}

impl Usage {
    pub fn view(&self) -> Value {
        json!({ "appBytes": self.app_bytes, "childrenBytes": self.children_bytes, "children": self.children, "ffmpeg": self.ffmpeg })
    }
}

fn page_size() -> u64 {
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        n as u64
    } else {
        4096
    }
}

/// A process's memory in bytes: Pss from smaps_rollup, else resident pages from statm.
fn process_bytes(dir: &str) -> Option<u64> {
    if let Ok(s) = std::fs::read_to_string(format!("{dir}/smaps_rollup")) {
        if let Some(kb) = s.lines().find_map(|l| l.strip_prefix("Pss:")).and_then(|r| r.trim().trim_end_matches("kB").trim().parse::<u64>().ok()) {
            return Some(kb * 1024);
        }
    }
    let statm = std::fs::read_to_string(format!("{dir}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * page_size())
}

/// (pid, parent pid, command name) of /proc/<pid>/stat
fn stat_of(pid: u32) -> Option<(u32, u32, String)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (open, close) = (s.find('(')?, s.rfind(')')?);
    let name = s.get(open + 1..close)?.to_string();
    let ppid = s.get(close + 2..)?.split_whitespace().nth(1)?.parse().ok()?;
    Some((pid, ppid, name))
}

pub fn usage() -> Usage {
    let me = std::process::id();
    let mut out = Usage { app_bytes: process_bytes("/proc/self").unwrap_or(0), ..Usage::default() };
    let all: Vec<(u32, u32, String)> = std::fs::read_dir("/proc")
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()).filter_map(stat_of).collect())
        .unwrap_or_default();
    // every descendant of this process, not only its children (a shell's ffmpeg)
    let mut ours = vec![me];
    let mut i = 0;
    while i < ours.len() {
        let parent = ours[i];
        for (pid, ppid, _) in &all {
            if *ppid == parent && !ours.contains(pid) {
                ours.push(*pid);
            }
        }
        i += 1;
    }
    for (pid, _, name) in all.iter().filter(|(p, _, _)| *p != me && ours.contains(p)) {
        let Some(b) = process_bytes(&format!("/proc/{pid}")) else { continue };
        out.children_bytes += b;
        out.children += 1;
        if name == "ffmpeg" || name == "ffprobe" {
            out.ffmpeg += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_true_turns_it_on() {
        assert!(from_setting(Some(&json!(true))));
        for v in [json!(false), json!("true"), json!(1), json!(null), json!({})] {
            assert!(!from_setting(Some(&v)), "{v}");
        }
        assert!(!from_setting(None));
    }

    #[test]
    fn the_memory_of_this_process_and_a_child() {
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let u = usage();
        let _ = child.kill();
        let _ = child.wait();
        assert!(u.app_bytes > 1024 * 1024, "{u:?}");
        assert!(u.children >= 1 && u.children_bytes > 0, "{u:?}");
    }
}
