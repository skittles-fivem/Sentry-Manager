//! The lines clips wait in to be sent to the nodes and brought back: at most
//! so many at once per node, and so many over all nodes. An upload reads its
//! clip from the share and a download writes to this server's disk, so with
//! many nodes the total is what a hard disk feels: a few at once keep it
//! reading in order, while a fast disk and network can take many more. The
//! total therefore finds its own size (`Flow`), from the bytes that move.
//!
//! A place that is free goes to one clip, and only that clip is woken.
//!
//! A clip of which no byte moves any more (its node vanished, or its link
//! stalls) holds nobody else up: after a while its place in the total goes to
//! another, and once its node is known to be lost it is cut off.

use super::cancel::Cancel;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// After this long without a byte a clip's place in the total is another's (its own node's number
/// still counts it): a node that vanished would keep it until the connection's time is up.
const STILL: Duration = Duration::from_secs(15);
/// A lost node's clip is cut off only when none of its bytes moved for this long
const NOT_MOVING: Duration = Duration::from_secs(3);

/// Clips sent to one node at once
pub const UPLOADS_AT_ONCE: usize = 2;
/// and brought back from one at once
pub const DOWNLOADS_AT_ONCE: usize = 4;

/// What the total over all nodes begins with, and its limits.
const START: usize = 4;
const LEAST: usize = 2;
const MOST: usize = 256;
/// The bytes are counted for this long before a total is judged, and until as many clips as it
/// allows have gone through (each begins fast, by filling buffers), but
const WINDOW: Duration = Duration::from_millis(1500);
/// no longer than this.
const WINDOW_MOST: Duration = Duration::from_secs(8);
/// The first moments after it changed do not count.
const SETTLE: Duration = Duration::from_millis(500);
/// A larger total stays when it moves this much more (and is not watched for long when it moves
/// that much),
const MORE: f64 = 1.10;
const MUCH_MORE: f64 = 1.5;
/// a smaller one when it moves this much more than the larger did.
const BETTER: f64 = 1.05;
/// A total found is kept this long before others are tried again, twice as long each time it is
/// found again,
const REST: Duration = Duration::from_secs(10);
/// up to this.
const REST_MOST: Duration = Duration::from_secs(80);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// `limit` is the total known best: its speed is measured
    Measure,
    /// a larger one is tried
    Up,
    /// a smaller one is tried
    Down,
}

/// How many at once over all nodes: doubled while that moves more bytes a second, and halved when
/// that does. A hard disk, which gets slower with more readers, so stays at a few, and a fast
/// store with many nodes behind slow links gets as many as they take.
#[derive(Debug)]
pub struct Flow {
    pub limit: usize,
    step: Step,
    /// the best total so far, and its bytes a second
    best: (usize, f64),
    /// a smaller one is known to be slower
    lowered: bool,
    /// it rests at `limit` until then; the total it rested at before, and for how long
    rest_until: Option<Instant>,
    rested: (usize, Duration),
    /// the window: when it began (or begins, once the total has settled), the bytes in it, and
    /// whether the total held clips back all along
    began: Instant,
    settles: bool,
    bytes: u64,
    ended: usize,
    full: bool,
}

impl Flow {
    pub fn new(now: Instant) -> Flow {
        Flow { limit: START, step: Step::Measure, best: (START, 0.0), lowered: false, rest_until: None, rested: (0, REST), began: now, settles: true, bytes: 0, ended: 0, full: true }
    }

    /// Bytes moved until now. `held_back`: the total is taken and a clip waits only for it.
    pub fn note(&mut self, now: Instant, bytes: u64, held_back: bool) {
        if self.settles {
            if now >= self.began {
                (self.settles, self.began, self.bytes, self.ended, self.full) = (false, now, 0, 0, held_back);
            }
            return;
        }
        self.bytes += bytes;
        self.full &= held_back;
        let took = now.saturating_duration_since(self.began);
        if took < WINDOW {
            return;
        }
        let (rate, full, trial) = (self.bytes as f64 / took.as_secs_f64(), self.full, self.step != Step::Measure);
        let plain = self.step == Step::Up && rate >= self.best.1 * MUCH_MORE;
        if (full || trial) && !plain && self.ended < self.limit && took < WINDOW_MOST {
            return;
        }
        (self.began, self.bytes, self.ended, self.full) = (now, 0, 0, held_back);
        if !full {
            // the total did not hold any clip back. A larger one on trial that did more is so large
            // that only each node's own number counts; else there were fewer clips than places, and
            // nothing to learn
            if self.step == Step::Up && rate >= self.best.1 * MORE {
                self.best = (self.limit, rate);
            }
            if trial {
                self.set(self.best.0, Step::Measure, now);
            }
            return;
        }
        if self.rest_until.is_some_and(|t| now < t) {
            return;
        }
        if self.rest_until.take().is_some() {
            // (what it does now is what the others are compared with)
            self.step = Step::Measure;
            self.lowered = false;
        }
        match self.step {
            Step::Measure => {
                self.best = (self.limit, rate);
                self.up(now);
            }
            Step::Up if rate >= self.best.1 * MORE => {
                self.best = (self.limit, rate);
                self.lowered = true;
                self.up(now);
            }
            Step::Up => self.down(now),
            Step::Down if rate >= self.best.1 * BETTER => {
                self.best = (self.limit, rate);
                self.down(now);
            }
            Step::Down => self.rest(now),
        }
    }

    fn set(&mut self, limit: usize, step: Step, now: Instant) {
        if self.limit != limit {
            (self.settles, self.began) = (true, now + SETTLE);
        }
        (self.limit, self.step) = (limit, step);
    }

    fn up(&mut self, now: Instant) {
        if self.limit >= MOST {
            return self.rest(now);
        }
        self.set((self.limit * 2).min(MOST), Step::Up, now);
    }

    fn down(&mut self, now: Instant) {
        if self.lowered || self.best.0 <= LEAST {
            return self.rest(now);
        }
        self.set((self.best.0 / 2).max(LEAST), Step::Down, now);
    }

    fn rest(&mut self, now: Instant) {
        self.set(self.best.0, Step::Measure, now);
        self.rested = (self.best.0, if self.rested.0 == self.best.0 { (self.rested.1 * 2).min(REST_MOST) } else { REST });
        self.rest_until = Some(now + self.rested.1);
    }
}

struct Waiter {
    n: u64,
    given: Arc<AtomicBool>,
    wake: Arc<Condvar>,
}

#[derive(Default)]
struct OfNode {
    busy: usize,
    /// clips the node has or gets now: the node with the fewest is served first
    has: usize,
    line: VecDeque<Waiter>,
}

struct State {
    nodes: HashMap<String, OfNode>,
    /// the places taken, without those that stand still
    busy: usize,
    next: u64,
    flow: Flow,
    going: Vec<Arc<Going>>,
    /// a thread looks for those that stand still (there is none while nobody waits)
    watched: bool,
}

/// A clip on its way.
struct Going {
    node: String,
    /// when a byte of it last moved (ms since `epoch`)
    last: AtomicU64,
    /// it stands still: not counted in the total (changed under the line's lock)
    still: AtomicBool,
    stop: Cancel,
    cut: AtomicBool,
}

pub struct Line {
    per_node: usize,
    still: Duration,
    m: Mutex<State>,
    /// bytes moved and not told to the flow yet, and when it is next told (ms since `epoch`)
    moved: AtomicU64,
    due: AtomicU64,
    epoch: Instant,
}

/// The clips sent to the nodes.
pub fn uploads() -> &'static Line {
    static L: OnceLock<Line> = OnceLock::new();
    L.get_or_init(|| Line::new(UPLOADS_AT_ONCE))
}

/// The encoded clips brought back.
pub fn downloads() -> &'static Line {
    static L: OnceLock<Line> = OnceLock::new();
    L.get_or_init(|| Line::new(DOWNLOADS_AT_ONCE))
}

/// A place taken; dropped, the next in line has it.
pub struct Place {
    line: &'static Line,
    going: Arc<Going>,
}

impl Place {
    /// Ends the transfer this place is for: raised when its node is lost (`Line::cut`), or by the
    /// one that has the place.
    pub fn stop(&self) -> &Cancel {
        &self.going.stop
    }

    /// It was ended because its node is lost.
    pub fn was_cut(&self) -> bool {
        self.going.cut.load(Ordering::SeqCst)
    }

    /// What tells the line of the bytes that move.
    pub fn moves(&self) -> Moves {
        Moves { line: self.line, going: self.going.clone() }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut g = self.line.state();
        g.going.retain(|x| !Arc::ptr_eq(x, &self.going));
        if !self.going.still.load(Ordering::SeqCst) {
            g.busy -= 1;
        }
        g.flow.ended += 1;
        if let Some(n) = g.nodes.get_mut(&self.going.node) {
            n.busy -= 1;
        }
        self.line.give(&mut g);
        Line::tidy(&mut g, &self.going.node);
    }
}

pub struct Moves {
    line: &'static Line,
    going: Arc<Going>,
}

impl Moves {
    /// Bytes of the clip moved.
    pub fn moved(&self, bytes: u64) {
        self.going.last.store(self.line.ms(), Ordering::Relaxed);
        if self.going.still.load(Ordering::SeqCst) {
            // (it goes on after all: one more than the total for a while)
            let mut g = self.line.state();
            if self.going.still.swap(false, Ordering::SeqCst) {
                g.busy += 1;
            }
        }
        self.line.moved(bytes);
    }
}

/// A clip the node has, counted while this is kept.
pub struct Has {
    line: &'static Line,
    node: String,
}

impl Drop for Has {
    fn drop(&mut self) {
        let mut g = self.line.state();
        if let Some(n) = g.nodes.get_mut(&self.node) {
            n.has -= 1;
        }
        Line::tidy(&mut g, &self.node);
    }
}

/// How a wait in line ended.
pub enum Turn {
    Go(Place),
    Aborted,
    /// `waiting` said it is no use any more
    GivenUp,
    /// it waited as long as it may
    Late,
}

impl Line {
    pub fn new(per_node: usize) -> Line {
        let now = Instant::now();
        Line { per_node, still: STILL, m: Mutex::new(State { nodes: HashMap::new(), busy: 0, next: 0, flow: Flow::new(now), going: vec![], watched: false }), moved: AtomicU64::new(0), due: AtomicU64::new(0), epoch: now }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// The thread that looks for clips that stand still, for as long as others wait in line.
    fn watch(&'static self) {
        loop {
            std::thread::sleep(self.still / 3);
            let mut g = self.state();
            if g.nodes.values().all(|n| n.line.is_empty()) {
                g.watched = false;
                return;
            }
            let (now, g) = (self.ms(), &mut *g);
            for x in &g.going {
                if now.saturating_sub(x.last.load(Ordering::Relaxed)) >= self.still.as_millis() as u64 && !x.still.swap(true, Ordering::SeqCst) {
                    g.busy -= 1;
                }
            }
            self.give(g);
        }
    }

    /// The node is lost: its clips of which nothing moves any more are ended.
    pub fn cut(&self, node: &str) {
        let now = self.ms();
        let gone: Vec<Arc<Going>> = self.state().going.iter().filter(|x| x.node == node && now.saturating_sub(x.last.load(Ordering::Relaxed)) >= NOT_MOVING.as_millis() as u64).cloned().collect();
        for x in gone {
            x.cut.store(true, Ordering::SeqCst);
            x.stop.abort();
        }
    }

    /// Waits for a place. `waiting` runs on every wake (at least every `beat`) while it is in
    /// line: false ends the wait. Nothing is locked while it runs.
    pub fn take(&'static self, node: &str, signal: &Cancel, beat: Duration, most: Option<Duration>, waiting: &mut dyn FnMut() -> bool) -> Turn {
        if signal.aborted() {
            return Turn::Aborted;
        }
        let (given, wake) = (Arc::new(AtomicBool::new(false)), Arc::new(Condvar::new()));
        let me = {
            let mut g = self.state();
            g.next += 1;
            let n = g.next;
            g.nodes.entry(node.to_string()).or_default().line.push_back(Waiter { n, given: given.clone(), wake: wake.clone() });
            self.give(&mut g);
            if !given.load(Ordering::SeqCst) && !g.watched {
                g.watched = std::thread::Builder::new().name("node transfers".into()).stack_size(128 * 1024).spawn(move || self.watch()).is_ok();
            }
            n
        };
        let until = most.map(|d| Instant::now() + d);
        // (it may run at once, here: nothing is locked now. It takes the line's lock, so it never
        // falls between a look at the signal and the wait after it)
        let listener = {
            let w = wake.clone();
            signal.on_abort(move || {
                let _line = self.state();
                w.notify_all();
            })
        };
        let mut g = self.state();
        let end = loop {
            if given.load(Ordering::SeqCst) {
                break None;
            }
            if signal.aborted() {
                break Some(Turn::Aborted);
            }
            let left = until.map_or(beat, |u| u.saturating_duration_since(Instant::now()).min(beat));
            if left.is_zero() {
                break Some(Turn::Late);
            }
            g = wake.wait_timeout(g, left).unwrap_or_else(|p| p.into_inner()).0;
            if given.load(Ordering::SeqCst) || signal.aborted() {
                continue;
            }
            drop(g);
            let goes_on = waiting();
            g = self.state();
            if !goes_on && !given.load(Ordering::SeqCst) {
                break Some(Turn::GivenUp);
            }
        };
        let turn = match end {
            None => {
                let going = Arc::new(Going { node: node.to_string(), last: AtomicU64::new(self.ms()), still: AtomicBool::new(false), stop: Cancel::new(), cut: AtomicBool::new(false) });
                g.going.push(going.clone());
                Turn::Go(Place { line: self, going })
            }
            Some(t) => {
                if let Some(n) = g.nodes.get_mut(node) {
                    n.line.retain(|w| w.n != me);
                }
                // (it may have been the only one the total held back)
                self.give(&mut g);
                Self::tidy(&mut g, node);
                t
            }
        };
        drop(g);
        signal.remove(listener);
        match turn {
            // (a place that came with the abort is given on)
            Turn::Go(_) if signal.aborted() => Turn::Aborted,
            turn => turn,
        }
    }

    /// Gives what is free: to the node with the fewest on their way now, then the one with the
    /// fewest clips, then the clip that waits longest.
    fn give(&self, g: &mut State) {
        while g.busy < g.flow.limit {
            let per_node = self.per_node;
            let next = g.nodes.iter_mut().filter(|(_, n)| n.busy < per_node && !n.line.is_empty()).min_by_key(|(_, n)| (n.busy, n.has, n.line[0].n));
            let Some((_, n)) = next else {
                // (the total holds nobody back)
                g.flow.full = false;
                return;
            };
            let w = n.line.pop_front().expect("a line that is not empty");
            n.busy += 1;
            g.busy += 1;
            w.given.store(true, Ordering::SeqCst);
            w.wake.notify_all();
        }
    }

    fn tidy(g: &mut State, node: &str) {
        if g.nodes.get(node).is_some_and(|n| n.busy == 0 && n.has == 0 && n.line.is_empty()) {
            g.nodes.remove(node);
        }
    }

    /// Bytes of a clip that has a place here moved.
    pub fn moved(&self, bytes: u64) {
        self.moved.fetch_add(bytes, Ordering::Relaxed);
        let now = Instant::now();
        let ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
        if ms < self.due.load(Ordering::Relaxed) {
            return;
        }
        self.due.store(ms + WINDOW.as_millis() as u64 / 8, Ordering::Relaxed);
        let mut g = self.state();
        let held_back = g.busy >= g.flow.limit && g.nodes.values().any(|n| n.busy < self.per_node && !n.line.is_empty());
        let bytes = self.moved.swap(0, Ordering::Relaxed);
        g.flow.note(now, bytes, held_back);
        self.give(&mut g);
    }

    /// The node has one more clip, until this is dropped.
    pub fn has(&'static self, node: &str) -> Has {
        self.state().nodes.entry(node.to_string()).or_default().has += 1;
        Has { line: self, node: node.to_string() }
    }

    /// Those in line for this node look again whether to go on waiting.
    pub fn wake(&self, node: &str) {
        let g = self.state();
        for w in g.nodes.get(node).into_iter().flat_map(|n| &n.line) {
            w.wake.notify_all();
        }
    }

    pub fn limit(&self) -> usize {
        self.state().flow.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a flow for `seconds` with clips of 40 MB over a store whose speed with n at once is
    /// `speed(n)` MB/s; the total it had each second.
    fn run(seconds: u64, waiting: usize, speed: impl Fn(usize) -> f64) -> Vec<usize> {
        let t0 = Instant::now();
        let mut f = Flow::new(t0);
        let (mut had, mut moved) = (vec![], 0.0);
        for tick in 1..=seconds * 10 {
            let at_once = f.limit.min(waiting);
            let now = speed(at_once) / 10.0;
            f.ended += ((moved + now) / 40.0) as usize - (moved / 40.0) as usize;
            moved += now;
            f.note(t0 + Duration::from_millis(tick * 100), (now * 1e6) as u64, waiting > f.limit);
            if tick % 10 == 0 {
                had.push(f.limit);
            }
        }
        had
    }

    #[test]
    fn a_hard_disk_keeps_a_few_at_once_and_a_fast_store_gets_many() {
        // a hard disk: two or three streams at full speed, then it seeks more and more
        let disk = |n: usize| if n <= 3 { 160.0 } else { 160.0 * (3.0 / n as f64).powf(0.5) };
        let had = run(600, 5000, disk);
        assert!(had[20..].iter().filter(|n| **n <= 2).count() * 10 > had[20..].len() * 9, "{had:?}");
        // what it costs to try the others now and then
        let mean = had.iter().map(|n| disk(*n)).sum::<f64>() / had.len() as f64;
        assert!(mean > 160.0 * 0.97, "{mean}");
        // slow nodes behind a fast store: each one adds its own 10 MB/s, up to 100 of them
        let had = run(600, 5000, |n| (n as f64).min(100.0) * 10.0);
        assert!(had[20] >= 100, "{had:?}");
        assert!(had[20..].iter().all(|n| *n >= 64), "{had:?}");
        // the same with only 64 clips to send at once (two for each of 32 nodes): a total they never
        // reach is not taken for a slower one
        let had = run(600, 64, |n| n as f64 * 10.0);
        assert!(had[20..].iter().all(|n| *n >= 64), "{had:?}");
        // one that is as fast with one as with many
        let had = run(600, 5000, |_| 1000.0);
        assert!(had.iter().all(|n| (2..=8).contains(n)) && had.iter().filter(|n| **n == START).count() * 10 > had.len() * 9, "{had:?}");
        // fewer clips than places: nothing changes
        assert!(run(60, 3, |n| n as f64 * 10.0).iter().all(|n| *n == START));
    }

    /// Whether there was a place; it is kept.
    fn go(l: &'static Line, node: &str) -> bool {
        match l.take(node, &Cancel::new(), Duration::from_secs(30), Some(Duration::from_millis(20)), &mut || true) {
            Turn::Go(p) => {
                std::mem::forget(p);
                true
            }
            _ => false,
        }
    }

    /// A place kept by `go`.
    fn place_of(l: &'static Line, node: &str) -> Place {
        let going = l.state().going.iter().find(|x| x.node == node).unwrap().clone();
        Place { line: l, going }
    }

    #[test]
    fn a_clip_that_stands_still_gives_its_place_to_another_and_a_lost_nodes_clips_are_cut_off() {
        let l: &'static Line = Box::leak(Box::new(Line { still: Duration::from_millis(300), ..Line::new(2) }));
        assert!(go(l, "gone") && go(l, "gone") && go(l, "slow") && go(l, "slow"));
        let places = |node: &str| -> Vec<Arc<Going>> { l.state().going.iter().filter(|x| x.node == node).cloned().collect() };
        // one of them goes on moving bytes all along
        let slow = places("slow");
        let ends = Arc::new(AtomicBool::new(false));
        let (e2, moves) = (ends.clone(), slow.iter().map(|g| Moves { line: l, going: g.clone() }).collect::<Vec<_>>());
        let mover = std::thread::spawn(move || while !e2.load(Ordering::SeqCst) {
            moves.iter().for_each(|m| m.moved(1000));
            std::thread::sleep(Duration::from_millis(20));
        });
        let t = Instant::now();
        let turn = |node: &'static str| std::thread::spawn(move || match l.take(node, &Cancel::new(), Duration::from_secs(30), Some(Duration::from_secs(10)), &mut || true) {
            Turn::Go(p) => {
                std::mem::forget(p);
                true
            }
            _ => false,
        });
        assert!(turn("other").join().unwrap() && turn("other").join().unwrap());
        assert!(t.elapsed() >= Duration::from_millis(250) && t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(places("gone").iter().all(|g| g.still.load(Ordering::SeqCst)) && slow.iter().all(|g| !g.still.load(Ordering::SeqCst)));
        assert_eq!(l.state().nodes["gone"].busy, 2, "its own node's number still counts them");
        // one whose bytes move again counts again
        let one = places("gone").remove(0);
        Moves { line: l, going: one.clone() }.moved(5);
        assert_eq!(l.state().busy, 5);
        // its node is lost: only what stands still is ended
        std::thread::sleep(NOT_MOVING);
        l.cut("gone");
        l.cut("slow");
        assert!(places("gone").iter().all(|g| g.cut.load(Ordering::SeqCst) && g.stop.aborted()));
        assert!(slow.iter().all(|g| !g.cut.load(Ordering::SeqCst) && !g.stop.aborted()));
        ends.store(true, Ordering::SeqCst);
        mover.join().unwrap();
        for node in ["gone", "gone", "slow", "slow", "other", "other"] {
            drop(place_of(l, node));
        }
        let g = l.state();
        assert!(g.busy == 0 && g.nodes.is_empty() && g.going.is_empty());
    }

    #[test]
    fn the_total_and_each_nodes_own_number_both_hold_and_the_node_with_the_fewest_clips_is_first() {
        let l: &'static Line = Box::leak(Box::new(Line::new(2)));
        assert!(go(l, "a") && go(l, "a") && !go(l, "a"), "two of one node");
        assert!(go(l, "b") && go(l, "c") && !go(l, "d"), "four in all");
        // one gives its place back: of those in line, the node with the fewest clips gets it
        let _many: Vec<_> = (0..3).map(|_| l.has("d")).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        for node in ["d", "e"] {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let t = l.take(node, &Cancel::new(), Duration::from_secs(30), None, &mut || true);
                tx.send(node).unwrap();
                std::mem::forget(t);
            });
            while l.state().nodes.get(node).is_none_or(|n| n.line.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        drop(place_of(l, "a"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("e"));
        assert!(rx.try_recv().is_err());
        drop(place_of(l, "a"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("d"));
    }

    #[test]
    fn a_wait_ends_when_it_is_no_use_any_more_and_wakes_nobody_else() {
        let l: &'static Line = Box::leak(Box::new(Line::new(1)));
        assert!(go(l, "a") && go(l, "b"));
        let off = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicU64::new(0));
        let start = |node: &'static str, off: Arc<AtomicBool>, asked: Arc<AtomicU64>| std::thread::spawn(move || {
            matches!(l.take(node, &Cancel::new(), Duration::from_secs(30), Some(Duration::from_secs(3)), &mut || { asked.fetch_add(1, Ordering::SeqCst); !off.load(Ordering::SeqCst) }), Turn::GivenUp)
        });
        let gone: Vec<_> = (0..3).map(|_| start("a", off.clone(), Arc::default())).collect();
        let stays = start("b", Arc::default(), asked.clone());
        std::thread::sleep(Duration::from_millis(100));
        off.store(true, Ordering::SeqCst);
        let t = Instant::now();
        l.wake("a");
        assert!(gone.into_iter().all(|h| h.join().unwrap()));
        assert!(t.elapsed() < Duration::from_millis(900), "at once: {:?}", t.elapsed());
        assert_eq!(asked.load(Ordering::SeqCst), 0, "the other node's clip was not woken");
        assert!(!stays.join().unwrap(), "it waited its time");
        assert!(l.state().nodes["a"].line.is_empty() && l.state().nodes["b"].line.is_empty());
    }
}
