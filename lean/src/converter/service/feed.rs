//! Whose clip is prepared next. A job with nodes has many more clips in hand than it encodes at
//! once (each node is sent some ahead), and each is probed and read in full here before its encode.
//! Without an order the clips that would only wait on a node went before the one an idle GPU was
//! waiting for. Now a few are prepared at a time, and the lane with the fewest clips ready for its
//! number at once goes first.

use super::room::Disk;
use super::*;

/// Clips prepared at once (probed, and read in turn: SOURCE_READS_AT_ONCE), for the whole service
pub const CLIPS_PREPARED_AT_ONCE: usize = 6;

/// A job's lane (None: the default one).
type Key = (String, Option<String>);

/// A clip in line: `yes` once it is its turn, told to its own thread alone.
#[derive(Default)]
struct Turn {
    yes: AtomicBool,
    cv: Condvar,
}

#[derive(Default)]
struct LaneLine {
    /// its clips prepared or being prepared whose encode has not ended
    ready: usize,
    /// its number at once (0: not known yet)
    at_once: usize,
    /// its clips in line, as they came
    waiting: VecDeque<(u64, Arc<Turn>)>,
}

#[derive(Default)]
struct Line {
    busy: usize,
    tickets: u64,
    lanes: HashMap<Key, LaneLine>,
    /// a clip found no room on the temp disk: no other tries before then, or before room comes free
    full: Option<Instant>,
    /// jobs whose clip found no room beside its original on another disk, by that disk: no other clip
    /// of theirs tries before then, or before a clip of that disk ended
    held_back: HashMap<String, (Disk, Instant)>,
}

impl Line {
    /// Gives the free places away: each to the lane with the fewest clips ready for its number at
    /// once, and there to the one that came first (of lanes alike, to the clip that came first). It
    /// is chosen here, once for each place, among the lanes alone: with thousands of clips in line
    /// each of them looking for itself took all the time there was.
    fn give(&mut self) {
        if self.full.is_some_and(|until| Instant::now() < until) {
            return;
        }
        self.full = None;
        self.held_back.retain(|_, (_, until)| Instant::now() < *until);
        while self.busy < CLIPS_PREPARED_AT_ONCE {
            let held = &self.held_back;
            // (a/b < c/d as a*d < c*b)
            let next = self.lanes.iter_mut().filter(|((job, _), l)| !l.waiting.is_empty() && !held.contains_key(job)).map(|(_, l)| l).min_by(|x, y| {
                (x.ready * y.at_once.max(1)).cmp(&(y.ready * x.at_once.max(1))).then_with(|| x.waiting[0].0.cmp(&y.waiting[0].0))
            });
            let Some(lane) = next else { return };
            let Some((_, turn)) = lane.waiting.pop_front() else { return };
            lane.ready += 1;
            self.busy += 1;
            turn.yes.store(true, Ordering::SeqCst);
            turn.cv.notify_one();
        }
    }

    /// Forgets a lane nothing is known of any more.
    fn tidy(&mut self, key: &Key) {
        if self.lanes.get(key).is_some_and(|l| l.ready == 0 && l.waiting.is_empty()) {
            self.lanes.remove(key);
        }
    }

    #[cfg(test)]
    fn in_line(&self) -> usize {
        self.lanes.values().map(|l| l.waiting.len()).sum()
    }
}

#[derive(Default)]
pub struct Feed(Mutex<Line>);

/// A place among the clips being prepared.
pub struct Place(Arc<Feed>);
impl Drop for Place {
    fn drop(&mut self) {
        let mut l = self.0.lock();
        l.busy -= 1;
        l.give();
    }
}

/// A clip its lane has ready, until its encode ended.
pub struct Ready(Arc<Feed>, Key);
impl Drop for Ready {
    fn drop(&mut self) {
        let mut l = self.0.lock();
        if let Some(n) = l.lanes.get_mut(&self.1) {
            n.ready -= 1;
        }
        l.tidy(&self.1);
        // (no place came free with it, only the order of those in line may have changed)
    }
}

/// How long a clip in line waits before it looks by itself whether it still waits: what changes
/// that wakes it (`look_again`), so this is only for a change that did not.
const LOOK_EVERY: Duration = Duration::from_secs(1);

impl Feed {
    fn lock(&self) -> std::sync::MutexGuard<'_, Line> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Every clip in line looks again whether it still waits (a job was paused, cancelled or
    /// stopped, or its lanes changed).
    pub fn look_again(&self) {
        for lane in self.lock().lanes.values() {
            for (_, turn) in &lane.waiting {
                turn.cv.notify_one();
            }
        }
    }

    /// A place whether one is free or not.
    fn take_now(self: &Arc<Feed>, key: Key) -> (Place, Ready) {
        let mut l = self.lock();
        l.busy += 1;
        l.lanes.entry(key.clone()).or_default().ready += 1;
        drop(l);
        (Place(self.clone()), Ready(self.clone(), key))
    }

    /// A clip of `job` that had a place found no room on this disk: it goes back in line (`again`), and
    /// those in line are given places once a clip gives its room back. The temp disk is every job's;
    /// another one, full beside the originals, holds back that job alone.
    pub fn no_room(&self, job: &str, disk: Disk) {
        let until = Instant::now() + LOOK_EVERY;
        let mut l = self.lock();
        match disk {
            Disk::Temp => l.full = Some(until),
            Disk::Other(_) => {
                l.held_back.insert(job.to_string(), (disk, until));
            }
        }
    }

    /// A clip ended and gave its room back, on the temp disk and on `disk`, where its original is
    /// replaced. (Not for a job held back for another disk: with every clip of the other jobs that
    /// ends it would read some of its own again for nothing.)
    pub fn room_again(&self, disk: Option<Disk>) {
        let mut l = self.lock();
        let held = l.held_back.len();
        l.held_back.retain(|_, (d, _)| Some(*d) != disk);
        if l.full.take().is_some() || l.held_back.len() < held {
            l.give();
        }
    }

    /// Waits for a place for a clip of lane `key`. `look`: the lane's number at once now, or why
    /// it waits no longer. `again`: it had one before, and is its lane's next.
    fn take(self: &Arc<Feed>, key: Key, again: bool, mut look: impl FnMut() -> SResult<usize>) -> SResult<(Place, Ready)> {
        let mut at_once = look()?;
        let turn = Arc::new(Turn::default());
        let mut l = self.lock();
        l.tickets += 1;
        let mine = l.tickets;
        let line = &mut l.lanes.entry(key.clone()).or_default().waiting;
        if again {
            line.push_front((mine, turn.clone()));
        } else {
            line.push_back((mine, turn.clone()));
        }
        let mut waited = false;
        loop {
            if let Some(n) = l.lanes.get_mut(&key) {
                n.at_once = at_once.max(1);
            }
            l.give();
            if turn.yes.load(Ordering::SeqCst) {
                drop(l);
                // (both are given back when it waits no longer)
                let taken = (Place(self.clone()), Ready(self.clone(), key));
                if waited {
                    look()?;
                }
                return Ok(taken);
            }
            l = turn.cv.wait_timeout(l, LOOK_EVERY).unwrap_or_else(|p| p.into_inner()).0;
            waited = true;
            if turn.yes.load(Ordering::SeqCst) {
                continue;
            }
            drop(l);
            // (the job's lock is never taken with this one held)
            let now = look();
            l = self.lock();
            match now {
                Ok(n) => at_once = n,
                // (its turn came meanwhile: given back above)
                Err(_) if turn.yes.load(Ordering::SeqCst) => {}
                Err(e) => {
                    if let Some(n) = l.lanes.get_mut(&key) {
                        n.waiting.retain(|(t, _)| *t != mine);
                    }
                    l.tidy(&key);
                    return Err(e);
                }
            }
        }
    }
}

/// A clip that came back to the queue before anything was done with it (its lane was set to Off, or
/// the job is to pause).
pub const GIVEN_BACK: &str = "CLIP_GIVEN_BACK";

impl Service {
    /// A place to prepare clip `clip` of `lane` in, and that lane's clip that is then ready. `again`:
    /// it had one and found no room on a disk.
    pub fn take_place(&self, rt: &Runtime, clip: &str, lane: Option<&lanes::Lane>, again: bool) -> SResult<(Place, Ready)> {
        let id = lane.map(|l| l.id.clone());
        let (key, saves) = {
            let s = rt.lock();
            ((s.manifest.id().to_string(), id.clone()), s.saves.is(clip))
        };
        if saves {
            // (it has the turn to be saved, and is converted again: what the others in line wait for
            // may be waiting for that turn)
            return Ok(self.0.feed.take_now(key));
        }
        self.0.feed.take(key, again, || {
            if rt.aborted() {
                return Err(service_error("CANCELLED"));
            }
            let s = rt.lock();
            if s.stopped() || s.recovery_required {
                return Err(service_error("CANCELLED"));
            }
            if s.pause_requested || s.lane_limit(&id) == 0 {
                return Err(service_error(GIVEN_BACK));
            }
            Ok(match (&id, &s.lane_plan) {
                (Some(id), Some(p)) => p.base.get(id).copied().unwrap_or(1),
                _ => s.concurrency(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lane_with_the_fewest_clips_ready_goes_first() {
        let feed = Arc::new(Feed::default());
        let key = |l: &str| ("job".to_string(), Some(l.to_string()));
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(key("node"), false, || Ok(2)).unwrap()).collect();
        let order = Arc::new(Mutex::new(vec![]));
        let wait = |lane: &'static str, at_once: usize| {
            let (f, o, before) = (feed.clone(), order.clone(), feed.lock().in_line());
            let h = std::thread::spawn(move || {
                let (place, ready) = f.take(("job".into(), Some(lane.into())), false, || Ok(at_once)).unwrap();
                o.lock().unwrap().push(lane);
                drop(place);
                ready
            });
            while feed.lock().in_line() == before {
                std::thread::sleep(Duration::from_millis(1));
            }
            h
        };
        let waiting = vec![wait("node", 2), wait("node", 2), wait("gpu", 4), wait("other", 1), wait("gpu", 4)];
        // one place comes free: the lanes with nothing ready first (as they came), then by their share
        let (mut places, mut ready) = (vec![], vec![]);
        for (p, r) in held {
            places.push(p);
            ready.push(r);
        }
        places.pop();
        for h in waiting {
            ready.push(h.join().unwrap());
        }
        assert_eq!(*order.lock().unwrap(), ["gpu", "other", "gpu", "node", "node"]);
        drop(ready);
        drop(places);
        let l = feed.lock();
        assert_eq!((l.busy, l.in_line(), l.lanes.len()), (0, 0, 0));
    }

    #[test]
    fn one_that_waits_no_longer_leaves_the_line() {
        let feed = Arc::new(Feed::default());
        let key = |l: &str| ("job".to_string(), Some(l.to_string()));
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(key("a"), false, || Ok(1)).unwrap()).collect();
        let mut looks = 0;
        let r = feed.take(key("b"), false, || {
            looks += 1;
            if looks < 3 { Ok(1) } else { Err(service_error(GIVEN_BACK)) }
        });
        assert!(r.is_err_and(|e| e.is(GIVEN_BACK)));
        assert_eq!(feed.lock().in_line(), 0);
        assert_eq!(feed.lock().lanes.len(), 1);
        drop(held);
        assert!(feed.lock().lanes.is_empty());
    }

    #[test]
    fn a_long_line_is_served_in_turn_and_only_the_one_whose_turn_it_is_wakes() {
        let feed = Arc::new(Feed::default());
        let looks = Arc::new(AtomicU64::new(0));
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(("job".into(), None), false, || Ok(1)).unwrap()).collect();
        let (lanes, each) = (20usize, 10usize);
        let order = Arc::new(Mutex::new(vec![]));
        let hands: Vec<_> = (0..lanes * each).map(|n| {
            let (f, o, k) = (feed.clone(), order.clone(), looks.clone());
            let h = std::thread::spawn(move || {
                let lane = n / each;
                let (place, ready) = f.take(("job".into(), Some(lane.to_string())), false, || { k.fetch_add(1, Ordering::SeqCst); Ok(1) }).unwrap();
                o.lock().unwrap().push(lane);
                drop(place);
                ready
            });
            while feed.lock().in_line() == n {
                std::thread::yield_now();
            }
            h
        }).collect();
        // (one place at a time, so the order they are taken in is the one they are given in)
        let (mut places, held): (Vec<_>, Vec<_>) = held.into_iter().unzip();
        places.pop();
        let ready: Vec<_> = hands.into_iter().map(|h| h.join().unwrap()).collect();
        // each lane once before any twice, the lanes in the order their clips came
        let want: Vec<usize> = (0..each).flat_map(|_| 0..lanes).collect();
        assert_eq!(*order.lock().unwrap(), want);
        // one look on joining and one when its turn came (more only for the timed look)
        assert!(looks.load(Ordering::SeqCst) < 4 * (lanes * each) as u64, "{}", looks.load(Ordering::SeqCst));
        drop((ready, places, held));
        let l = feed.lock();
        assert_eq!((l.busy, l.in_line(), l.lanes.len()), (0, 0, 0));
    }

    #[test]
    fn a_line_that_has_to_look_again_does_so_at_once() {
        let feed = Arc::new(Feed::default());
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(("job".into(), None), false, || Ok(1)).unwrap()).collect();
        let paused = Arc::new(AtomicBool::new(false));
        let hands: Vec<_> = (0..50).map(|n| {
            let (f, p) = (feed.clone(), paused.clone());
            std::thread::spawn(move || f.take(("job".into(), Some(format!("{}", n % 7))), false, || if p.load(Ordering::SeqCst) { Err(service_error(GIVEN_BACK)) } else { Ok(1) }).err())
        }).collect();
        while feed.lock().in_line() < 50 {
            std::thread::yield_now();
        }
        paused.store(true, Ordering::SeqCst);
        let t = Instant::now();
        feed.look_again();
        assert!(hands.into_iter().all(|h| h.join().unwrap().is_some_and(|e| e.is(GIVEN_BACK))));
        assert!(t.elapsed() < LOOK_EVERY, "{:?}", t.elapsed());
        // a place given to one that waits no longer goes on to the next
        drop(held);
        let l = feed.lock();
        assert_eq!((l.busy, l.in_line(), l.lanes.len()), (0, 0, 0));
    }

    /// No room on the temp disk: one tries at a time, the same clip first, and at once when another
    /// clip gave its room back.
    #[test]
    fn a_clip_without_room_keeps_its_turn_and_the_others_do_not_try() {
        let feed = Arc::new(Feed::default());
        let key = ("job".to_string(), Some("a".to_string()));
        let (place, ready) = feed.take(key.clone(), false, || Ok(1)).unwrap();
        let order = Arc::new(Mutex::new(vec![]));
        feed.no_room("job", Disk::Temp);
        let wait = |name: &'static str, again: bool| {
            let (f, o, k, before) = (feed.clone(), order.clone(), key.clone(), feed.lock().in_line());
            let h = std::thread::spawn(move || {
                let (place, ready) = f.take(k, again, || Ok(1)).unwrap();
                o.lock().unwrap().push(name);
                std::thread::sleep(Duration::from_millis(20));
                drop((place, ready));
            });
            while feed.lock().in_line() == before {
                std::thread::sleep(Duration::from_millis(1));
            }
            h
        };
        let mut hands = vec![wait("later", false), wait("first", true)];
        drop((place, ready));
        // (five places are free)
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(feed.lock().in_line(), 2);
        // one that the others wait for has a place all the same
        drop(feed.take_now(key.clone()));
        let t = Instant::now();
        feed.room_again(None);
        hands.drain(..).for_each(|h| h.join().unwrap());
        assert!(t.elapsed() < Duration::from_millis(700), "{:?}", t.elapsed());
        assert_eq!(order.lock().unwrap().len(), 2);
        // without word of it they look again by themselves
        let (place, ready) = feed.take(key.clone(), false, || Ok(1)).unwrap();
        feed.no_room("job", Disk::Temp);
        let h = wait("again", true);
        drop((place, ready));
        h.join().unwrap();
        let l = feed.lock();
        assert_eq!((l.busy, l.in_line(), l.lanes.len()), (0, 0, 0));
    }

    /// No room beside the originals of one job, on a disk of their own: its clips alone wait, until
    /// room comes free there, or for a second.
    #[test]
    fn a_full_disk_beside_one_jobs_originals_holds_back_that_job_alone() {
        let feed = Arc::new(Feed::default());
        let (full, order) = (Disk::Other(7), Arc::new(Mutex::new(vec![])));
        let wait = |job: &'static str| {
            let (f, o, before) = (feed.clone(), order.clone(), feed.lock().tickets);
            let h = std::thread::spawn(move || {
                let taken = f.take((job.into(), None), false, || Ok(1)).unwrap();
                o.lock().unwrap().push(job);
                drop(taken);
            });
            while feed.lock().tickets == before {
                std::thread::sleep(Duration::from_millis(1));
            }
            h
        };
        let now = || order.lock().unwrap().clone();
        let t = Instant::now();
        feed.no_room("full", full);
        let held = wait("full");
        wait("other").join().unwrap();
        // (what the other job's clips give back is not what this one waits for)
        feed.room_again(Some(Disk::Other(8)));
        feed.room_again(Some(Disk::Temp));
        feed.room_again(None);
        wait("other").join().unwrap();
        assert!(t.elapsed() >= LOOK_EVERY || now() == ["other", "other"], "{:?}", now());
        feed.room_again(Some(full));
        held.join().unwrap();
        assert!(t.elapsed() < LOOK_EVERY, "{:?}", t.elapsed());
        // without word of it, it looks again by itself, and not before
        let t = Instant::now();
        feed.no_room("full", full);
        wait("full").join().unwrap();
        assert!(t.elapsed() >= LOOK_EVERY, "{:?}", t.elapsed());
        // the temp disk is every job's
        let t = Instant::now();
        feed.no_room("full", Disk::Temp);
        wait("other").join().unwrap();
        assert!(t.elapsed() >= LOOK_EVERY, "{:?}", t.elapsed());
        let l = feed.lock();
        assert_eq!((l.busy, l.in_line(), l.lanes.len(), l.held_back.len()), (0, 0, 0, 0));
    }
}
