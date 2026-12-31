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

#[derive(Default)]
struct Line {
    busy: usize,
    tickets: u64,
    waiting: Vec<(u64, Key)>,
    /// each lane's clips prepared or being prepared whose encode has not ended, and its number at once
    lanes: HashMap<Key, (usize, usize)>,
}

impl Line {
    /// The ticket that goes next: of the lane with the fewest clips for its number at once, and
    /// there the one that came first.
    fn next(&self) -> Option<u64> {
        let share = |k: &Key| self.lanes.get(k).copied().unwrap_or((0, 1));
        // (a/b < c/d as a*d < c*b)
        self.waiting.iter().min_by(|(t, k), (u, l)| {
            let ((a, b), (c, d)) = (share(k), share(l));
            (a * d).cmp(&(c * b)).then(t.cmp(u))
        }).map(|(t, _)| *t)
    }
}

#[derive(Default)]
pub struct Feed(Mutex<Line>, Condvar);

/// A place among the clips being prepared.
pub struct Place(Arc<Feed>);
impl Drop for Place {
    fn drop(&mut self) {
        self.0.lock().busy -= 1;
        self.0 .1.notify_all();
    }
}

/// A clip its lane has ready, until its encode ended.
pub struct Ready(Arc<Feed>, Key);
impl Drop for Ready {
    fn drop(&mut self) {
        {
            let mut l = self.0.lock();
            if let Some(n) = l.lanes.get_mut(&self.1) {
                n.0 -= 1;
                if n.0 == 0 {
                    l.lanes.remove(&self.1);
                }
            }
        }
        self.0 .1.notify_all();
    }
}

impl Feed {
    fn lock(&self) -> std::sync::MutexGuard<'_, Line> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits for a place for a clip of lane `key`. `look`: the lane's number at once now, or why
    /// it waits no longer.
    fn take(self: &Arc<Feed>, key: Key, mut look: impl FnMut() -> SResult<usize>) -> SResult<(Place, Ready)> {
        let mut at_once = look()?;
        let mut l = self.lock();
        l.tickets += 1;
        let mine = l.tickets;
        l.waiting.push((mine, key.clone()));
        loop {
            l.lanes.entry(key.clone()).or_default().1 = at_once.max(1);
            if l.busy < CLIPS_PREPARED_AT_ONCE && l.next() == Some(mine) {
                l.waiting.retain(|(t, _)| *t != mine);
                l.busy += 1;
                l.lanes.entry(key.clone()).or_default().0 += 1;
                drop(l);
                // (there may be a place for the next one too)
                self.1.notify_all();
                return Ok((Place(self.clone()), Ready(self.clone(), key)));
            }
            drop(self.1.wait_timeout(l, Duration::from_millis(100)).unwrap_or_else(|p| p.into_inner()));
            // (the job's lock is never taken with this one held)
            let now = look();
            l = self.lock();
            match now {
                Ok(n) => at_once = n,
                Err(e) => {
                    l.waiting.retain(|(t, _)| *t != mine);
                    if l.lanes.get(&key).is_some_and(|n| n.0 == 0) && !l.waiting.iter().any(|(_, k)| *k == key) {
                        l.lanes.remove(&key);
                    }
                    drop(l);
                    self.1.notify_all();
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
            let (f, o, before) = (feed.clone(), order.clone(), feed.lock().waiting.len());
            let h = std::thread::spawn(move || {
                let (place, ready) = f.take(("job".into(), Some(lane.into())), || Ok(at_once)).unwrap();
                o.lock().unwrap().push(lane);
                drop(place);
                ready
            });
            while feed.lock().waiting.len() == before {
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
        assert_eq!((l.busy, l.waiting.len(), l.lanes.len()), (0, 0, 0));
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
        assert_eq!(feed.lock().waiting.len(), 0);
        assert_eq!(feed.lock().lanes.len(), 1);
        drop(held);
        assert!(feed.lock().lanes.is_empty());
    }
}
