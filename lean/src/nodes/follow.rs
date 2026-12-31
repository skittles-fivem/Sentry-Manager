//! How a node's clips are doing: one thread per node that has any asks for all
//! of them at once, once a second, and hands each clip its own answer
//! (`GET /node/v1/jobs` with their ids in X-Node-Jobs). A node of an older
//! version does not know that request: it is asked clip by clip, and for the
//! clips that only wait there no more often than needed to see one begin.
//!
//! So a node that is gone is found out once, for all of its clips at the same
//! moment.

use super::cancel::Cancel;
use super::client::{request, Answer, Options, Target};
use super::main_side::Nodes;
use super::transfers::UPLOADS_AT_ONCE;
use super::{peer_text, NodeError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The request for a node's clips names them here, a comma between.
pub const JOBS_HEADER: &str = "X-Node-Jobs";
/// Clips named in one request: also when each says at length why it failed, the answer stays within
/// the 64 KiB a main reads
const JOBS_AT_ONCE: usize = 50;
/// The most a node answers for in one request (a main of a later version may name more)
pub const JOBS_ANSWERED: usize = 1000;
/// Questions in a row that may fail (the node busy or the link dropping for a moment)...
const TRIES: u32 = 5;
/// ...or fewer, when it has been silent for this long, before its clips count as lost.
const TRIES_LATE: u32 = 3;
const LOST_AFTER: Duration = Duration::from_secs(30);
/// A node that does not know the request for all clips is asked it again after this (it may have
/// been updated)
const ASK_AGAIN: Duration = Duration::from_secs(10 * 60);
/// A clip that waits on such a node, behind others that wait, is asked for this seldom
const SELDOM: Duration = Duration::from_secs(10);
/// The thread waits this long for another clip before it ends
const LINGER: Duration = Duration::from_secs(5);
const TIMEOUT_MS: u64 = 15_000;

/// What was last heard of a clip.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Heard {
    Nothing,
    Waits,
    Encodes,
    /// done or failed there: it is not asked for any more, only kept there
    Ended,
}

struct News {
    /// not taken by the clip's thread yet (a newer one replaces it)
    answer: Option<Result<Answer, NodeError>>,
    heard: Heard,
    asked: Option<Instant>,
}

/// One clip a node has.
pub struct Clip {
    id: String,
    device: Option<String>,
    m: Mutex<News>,
    cv: Condvar,
}

impl Clip {
    fn news(&self) -> MutexGuard<'_, News> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits for news of it: None after `most`, or when it is aborted.
    pub fn next(&self, signal: &Cancel, most: Duration) -> Option<Result<Answer, NodeError>> {
        let until = Instant::now() + most;
        let mut g = self.news();
        loop {
            if signal.aborted() {
                return None;
            }
            if let Some(a) = g.answer.take() {
                return Some(a);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            g = self.cv.wait_timeout(g, left).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// Ends a `next` that waits (it looks at its signal again).
    pub fn wake(&self) {
        let _g = self.news();
        self.cv.notify_all();
    }

    /// The node was lost while this clip was ready there.
    pub fn lost(&self) -> Option<NodeError> {
        match &self.news().answer {
            Some(Err(e)) => Some(e.clone()),
            _ => None,
        }
    }

    fn tell(&self, answer: Result<Answer, NodeError>) {
        let mut g = self.news();
        let was = g.heard;
        g.asked = Some(Instant::now());
        if let Ok(a) = &answer {
            if was == Heard::Ended {
                return;
            }
            g.heard = match a.json["state"].as_str() {
                Some("queued" | "receiving") if a.status == 200 => Heard::Waits,
                Some("encoding") if a.status == 200 => Heard::Encodes,
                _ => Heard::Ended,
            };
            // (that it still waits is no news: its thread is left alone)
            if g.heard == Heard::Waits && was == Heard::Waits {
                return;
            }
        }
        g.answer = Some(answer);
        self.cv.notify_all();
    }
}

struct Clips {
    list: Vec<Arc<Clip>>,
    asking: bool,
    /// it does not know the request for all clips (until then)
    one_by_one: Option<Instant>,
}

/// The clips of one node (at one address, with one token).
pub struct Follow {
    nodes: Nodes,
    node: Value,
    target: Target,
    poll: Duration,
    m: Mutex<Clips>,
    cv: Condvar,
}

/// A clip followed until this is dropped.
pub struct Followed {
    of: Arc<Follow>,
    pub clip: Arc<Clip>,
}

impl Drop for Followed {
    fn drop(&mut self) {
        self.of.clips().list.retain(|c| !Arc::ptr_eq(c, &self.clip));
    }
}

/// Why a round of questions did not get its answers.
enum Failed {
    /// for a moment perhaps
    Now(Result<Answer, NodeError>),
    /// it does not know the request for all clips
    NoList,
}

impl Follow {
    pub fn new(nodes: Nodes, node: Value, target: Target, poll_ms: u64) -> Follow {
        Follow { nodes, node, target, poll: Duration::from_millis(poll_ms), m: Mutex::new(Clips { list: vec![], asking: false, one_by_one: None }), cv: Condvar::new() }
    }

    fn clips(&self) -> MutexGuard<'_, Clips> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn idle(&self) -> bool {
        let g = self.clips();
        g.list.is_empty() && !g.asking
    }

    /// Follows a clip the node took.
    pub fn add(self: &Arc<Self>, id: &str, device: Option<String>) -> Result<Followed, NodeError> {
        let clip = Arc::new(Clip { id: id.into(), device, m: Mutex::new(News { answer: None, heard: Heard::Nothing, asked: None }), cv: Condvar::new() });
        let mut g = self.clips();
        g.list.push(clip.clone());
        if g.asking {
            self.cv.notify_all();
        } else {
            let me = self.clone();
            // (without a thread for it the clip is given back, and its job deleted there)
            if let Err(e) = std::thread::Builder::new().name("node clips".into()).stack_size(512 * 1024).spawn(move || me.ask_on()) {
                g.list.pop();
                return Err(NodeError::new(format!("This server could not follow the clip ({}).", super::client::errno_name(&e)), 500, "NODE_ERROR"));
            }
            g.asking = true;
        }
        drop(g);
        Ok(Followed { of: self.clone(), clip })
    }

    /// The thread: until the node has had no clip for a while.
    fn ask_on(&self) {
        /// (whatever happens in it, the next clip starts another, and those here are told)
        struct Ends<'a>(&'a Follow);
        impl Drop for Ends<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let mut g = self.0.clips();
                    g.asking = false;
                    for c in g.list.drain(..) {
                        c.tell(Err(NodeError::new("The node's clips could not be followed.", 500, "NODE_ERROR")));
                    }
                }
            }
        }
        let _ends = Ends(self);
        let (mut fails, mut last_ok) = (0u32, Instant::now());
        let mut pause = self.poll;
        loop {
            std::thread::sleep(pause);
            pause = self.poll;
            let clips = {
                let mut g = self.clips();
                if g.list.is_empty() {
                    g = self.cv.wait_timeout_while(g, LINGER, |c| c.list.is_empty()).unwrap_or_else(|p| p.into_inner()).0;
                    if g.list.is_empty() {
                        g.asking = false;
                        drop(g);
                        self.nodes.tidy_followed();
                        return;
                    }
                    (fails, last_ok) = (0, Instant::now());
                    continue;
                }
                g.list.clone()
            };
            // (its power at the usual cadence while it converts: the job's energy)
            self.nodes.note_while_converting(&self.node);
            let t = super::probe::mark();
            let round = self.round(&clips);
            t.add("node 3 one round of questions");
            let Err(why) = round else {
                (fails, last_ok) = (0, Instant::now());
                continue;
            };
            fails += 1;
            if fails < TRIES && !(fails >= TRIES_LATE && last_ok.elapsed() > LOST_AFTER) {
                pause = Duration::from_secs(u64::from(fails));
                continue;
            }
            let e = match why {
                Err(e) => {
                    self.nodes.lost(&self.node, &e);
                    e
                }
                // (it answers, and nothing else)
                Ok(a) => {
                    let e = peer_text(&a.json["error"], 160);
                    NodeError::new(if e.is_empty() { format!("The node lost the clip ({}).", a.status) } else { e }, 502, "NODE_ERROR")
                }
            };
            for c in self.clips().list.drain(..) {
                c.tell(Err(e.clone()));
            }
            (fails, last_ok) = (0, Instant::now());
        }
    }

    /// Asks for the clips and tells each what the node says; Err: it did not answer (or only that
    /// it is busy).
    fn round(&self, clips: &[Arc<Clip>]) -> Result<(), Result<Answer, NodeError>> {
        let one_by_one = {
            let mut g = self.clips();
            if g.one_by_one.is_some_and(|t| Instant::now() >= t) {
                g.one_by_one = None;
            }
            g.one_by_one.is_some()
        };
        if !one_by_one {
            match clips.chunks(JOBS_AT_ONCE).try_for_each(|part| self.all_at_once(part)) {
                Ok(()) => return Ok(()),
                Err(Failed::Now(why)) => return Err(why),
                Err(Failed::NoList) => self.clips().one_by_one = Some(Instant::now() + ASK_AGAIN),
            }
        }
        self.each(clips)
    }

    /// One question; Err for an answer that may be another a moment later. An error that will not
    /// change (its certificate) is every clip's.
    fn ask(&self, clips: &[Arc<Clip>], path: &str, headers: Vec<(String, String)>) -> Result<Option<Answer>, Failed> {
        match request(&self.target, Options { headers, ..Options::get(path, TIMEOUT_MS) }) {
            Ok(a) if !matches!(a.status, 502..=504) => Ok(Some(a)),
            Err(e) if !matches!(e.code, "NODE_UNREACHABLE" | "NODE_TIMEOUT") => {
                for c in clips {
                    c.tell(Err(e.clone()));
                }
                Ok(None)
            }
            failed => Err(Failed::Now(failed)),
        }
    }

    fn all_at_once(&self, clips: &[Arc<Clip>]) -> Result<(), Failed> {
        let ids: Vec<&str> = clips.iter().map(|c| c.id.as_str()).collect();
        let Some(a) = self.ask(clips, "/node/v1/jobs", vec![(JOBS_HEADER.into(), ids.join(","))])? else { return Ok(()) };
        if matches!(a.status, 400 | 404 | 405) {
            return Err(Failed::NoList);
        }
        let Some(list) = a.json["jobs"].as_array().filter(|_| a.status == 200) else {
            if a.status == 200 {
                return Err(Failed::NoList);
            }
            // (refused, for this main: the same for each)
            for c in clips {
                c.tell(Ok(a.clone()));
            }
            return Ok(());
        };
        let of: HashMap<&str, &Value> = list.iter().filter_map(|j| Some((j["id"].as_str()?, j))).collect();
        for c in clips {
            c.tell(Ok(match of.get(c.id.as_str()) {
                Some(j) => Answer { json: (*j).clone(), ..a.clone_head() },
                None => Answer { status: 404, json: json!({ "error": "No such job." }), ..a.clone_head() },
            }));
        }
        Ok(())
    }

    /// Clip by clip: those that encode, then those that wait in the order they were sent, up to
    /// the first few on each device that still wait (the node begins them in that order, but for
    /// those that were on their way there side by side).
    fn each(&self, clips: &[Arc<Clip>]) -> Result<(), Result<Answer, NodeError>> {
        let mut still_wait: HashMap<Option<String>, usize> = HashMap::new();
        for waiting in [false, true] {
            for c in clips {
                let (heard, asked) = {
                    let g = c.news();
                    (g.heard, g.asked)
                };
                let waits = matches!(heard, Heard::Waits | Heard::Nothing);
                if heard == Heard::Ended || waits != waiting {
                    continue;
                }
                if still_wait.get(&c.device).is_some_and(|n| *n >= UPLOADS_AT_ONCE) && asked.is_some_and(|t| t.elapsed() < SELDOM) {
                    continue;
                }
                match self.ask(clips, &format!("/node/v1/jobs/{}", c.id), vec![]) {
                    Ok(Some(a)) => c.tell(Ok(a)),
                    Ok(None) => return Ok(()),
                    Err(Failed::Now(why)) => return Err(why),
                    Err(Failed::NoList) => {}
                }
                if c.news().heard == Heard::Waits {
                    *still_wait.entry(c.device.clone()).or_default() += 1;
                }
            }
        }
        Ok(())
    }
}
