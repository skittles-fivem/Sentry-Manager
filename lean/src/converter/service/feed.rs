//! Whose clip is prepared next. A job with nodes has many more clips in hand than it encodes at
//! once (each node is sent some ahead), and each is probed and read in full here before its encode.
//! Without an order the clips that would only wait on a node went before the one an idle GPU was
//! waiting for. Now a few are prepared at a time, and the lane with the fewest clips ready for its
//! number at once goes first.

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
}

impl Line {
    /// Gives the free places away: each to the lane with the fewest clips ready for its number at
    /// once, and there to the one that came first (of lanes alike, to the clip that came first). It
    /// is chosen here, once for each place, among the lanes alone: with thousands of clips in line
    /// each of them looking for itself took all the time there was.
    fn give(&mut self) {
        while self.busy < CLIPS_PREPARED_AT_ONCE {
            // (a/b < c/d as a*d < c*b)
            let next = self.lanes.values_mut().filter(|l| !l.waiting.is_empty()).min_by(|x, y| {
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

    /// Waits for a place for a clip of lane `key`. `look`: the lane's number at once now, or why
    /// it waits no longer.
    fn take(self: &Arc<Feed>, key: Key, mut look: impl FnMut() -> SResult<usize>) -> SResult<(Place, Ready)> {
        let mut at_once = look()?;
        let turn = Arc::new(Turn::default());
        let mut l = self.lock();
        l.tickets += 1;
        let mine = l.tickets;
        l.lanes.entry(key.clone()).or_default().waiting.push_back((mine, turn.clone()));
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
    /// A place to prepare a clip of `lane` in, and that lane's clip that is then ready.
    pub fn take_place(&self, rt: &Runtime, lane: Option<&lanes::Lane>) -> SResult<(Place, Ready)> {
        let id = lane.map(|l| l.id.clone());
        let key = (rt.lock().manifest.id().to_string(), id.clone());
        self.0.feed.take(key, || {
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
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(key("node"), || Ok(2)).unwrap()).collect();
        let order = Arc::new(Mutex::new(vec![]));
        let wait = |lane: &'static str, at_once: usize| {
            let (f, o, before) = (feed.clone(), order.clone(), feed.lock().in_line());
            let h = std::thread::spawn(move || {
                let (place, ready) = f.take(("job".into(), Some(lane.into())), || Ok(at_once)).unwrap();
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
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(key("a"), || Ok(1)).unwrap()).collect();
        let mut looks = 0;
        let r = feed.take(key("b"), || {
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
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(("job".into(), None), || Ok(1)).unwrap()).collect();
        let (lanes, each) = (20usize, 10usize);
        let order = Arc::new(Mutex::new(vec![]));
        let hands: Vec<_> = (0..lanes * each).map(|n| {
            let (f, o, k) = (feed.clone(), order.clone(), looks.clone());
            let h = std::thread::spawn(move || {
                let lane = n / each;
                let (place, ready) = f.take(("job".into(), Some(lane.to_string())), || { k.fetch_add(1, Ordering::SeqCst); Ok(1) }).unwrap();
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
        let held: Vec<_> = (0..CLIPS_PREPARED_AT_ONCE).map(|_| feed.take(("job".into(), None), || Ok(1)).unwrap()).collect();
        let paused = Arc::new(AtomicBool::new(false));
        let hands: Vec<_> = (0..50).map(|n| {
            let (f, p) = (feed.clone(), paused.clone());
            std::thread::spawn(move || f.take(("job".into(), Some(format!("{}", n % 7))), || if p.load(Ordering::SeqCst) { Err(service_error(GIVEN_BACK)) } else { Ok(1) }).err())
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
}
