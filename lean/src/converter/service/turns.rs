//! The two lines the clips of a job stand in to be saved.
//!
//! One clip at a time replaces its original (`SaveLine`). What the job file says of a replace that
//! was cut off (its step, `replacementPhase`, and whose it is, `activeItemId`) is said once for the
//! whole job, and the recovery after a restart finishes or undoes that one clip: a second original
//! set aside at the same moment would be a backup nobody puts back by itself. So the swap stays one
//! at a time, and everything that is not the swap (the copy beside the original before it, the
//! clean-up after it) is done outside its turn.
//!
//! One change of the job file at a time (`Turns`), those of the clip being saved before the others:
//! while it waits, every other finished clip waits with it.

use super::*;

/// A lock with two lines: the first goes before the rest.
#[derive(Default)]
pub struct Turns {
    st: Mutex<Waiting>,
    first: Condvar,
    rest: Condvar,
}

#[derive(Default)]
struct Waiting {
    taken: bool,
    first: usize,
    rest: usize,
}

pub struct Turn<'a>(&'a Turns);

impl Turns {
    fn st(&self) -> MutexGuard<'_, Waiting> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn take(&self, first: bool) -> Turn<'_> {
        let mut s = self.st();
        if first {
            s.first += 1;
            while s.taken {
                s = self.first.wait(s).unwrap_or_else(|p| p.into_inner());
            }
            s.first -= 1;
        } else {
            s.rest += 1;
            while s.taken || s.first > 0 {
                s = self.rest.wait(s).unwrap_or_else(|p| p.into_inner());
            }
            s.rest -= 1;
        }
        s.taken = true;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut s = self.0.st();
        s.taken = false;
        if s.first > 0 {
            self.0.first.notify_one();
        } else if s.rest > 0 {
            self.0.rest.notify_one();
        }
    }
}

/// Whose turn it is to be saved, and the clips in line for it as they came, each with a wake of
/// its own (with hundreds in line all of them woke for every one that was saved).
#[derive(Default)]
pub struct SaveLine {
    pub holder: Option<String>,
    line: VecDeque<(String, Arc<Condvar>)>,
}

impl SaveLine {
    pub fn is(&self, id: &str) -> bool {
        self.holder.as_deref() == Some(id)
    }

    /// The turn, if it is free or has been this clip's; else a place in the line and its wake.
    fn join(&mut self, id: &str) -> Option<Arc<Condvar>> {
        if self.holder.is_none() {
            self.holder = Some(id.to_string());
        }
        if self.is(id) {
            return None;
        }
        let wake = Arc::new(Condvar::new());
        self.line.push_back((id.to_string(), wake.clone()));
        Some(wake)
    }

    /// It has the next turn.
    fn is_next(&self, id: &str) -> bool {
        self.line.front().is_some_and(|(i, _)| i == id)
    }

    /// The clip's turn is over (or its place in the line): the next one's begins, and the one after
    /// it gets ready.
    pub fn leave(&mut self, id: &str) {
        if self.is(id) {
            self.holder = self.line.pop_front().map(|(next, wake)| {
                wake.notify_one();
                next
            });
        } else {
            self.line.retain(|(i, _)| i != id);
        }
        if let Some((_, wake)) = self.line.front() {
            wake.notify_one();
        }
    }

    /// Everyone in line looks whether it still waits.
    pub fn look_again(&self) {
        for (_, wake) in &self.line {
            wake.notify_one();
        }
    }
}

impl Service {
    /// Waits for the turn to save clip `id`. One that waited gives up once the job is stopped.
    pub(super) fn acquire_commit(&self, rt: &Runtime, id: &str) -> SResult<()> {
        self.acquire_commit_with(rt, id, || {})
    }

    /// `gets_ready` runs once the clip is next, while the one before it is being saved (not at all when
    /// the turn is free as it comes).
    pub(super) fn acquire_commit_with(&self, rt: &Runtime, id: &str, gets_ready: impl FnOnce()) -> SResult<()> {
        let mut gets_ready = Some(gets_ready);
        let mut s = rt.lock();
        let wake = s.saves.join(id);
        if let Some(wake) = &wake {
            let over = |s: &RtState| s.stopped() || (s.recovery_required && s.recovery_item_id.as_deref() != Some(id));
            while !s.saves.is(id) && !over(&s) {
                if s.saves.is_next(id) {
                    if let Some(f) = gets_ready.take() {
                        drop(s);
                        f();
                        s = rt.lock();
                        continue;
                    }
                }
                s = wake.wait(s).unwrap_or_else(|p| p.into_inner());
            }
        }
        if (s.recovery_required && s.recovery_item_id.as_deref() != Some(id)) || (wake.is_some() && s.stopped()) {
            s.saves.leave(id);
            return Err(service_error("CANCELLED"));
        }
        Ok(())
    }

    pub(super) fn release_commit(rt: &Runtime, id: &str) {
        let mut s = rt.lock();
        if s.saves.is(id) {
            s.saves.leave(id);
        }
        drop(s);
        rt.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_go_before_the_rest_and_each_is_alone() {
        let turns = Arc::new(Turns::default());
        let order = Arc::new(Mutex::new(vec![]));
        let held = turns.take(false);
        let hands: Vec<_> = [false, false, true, false, true].into_iter().enumerate().map(|(n, first)| {
            let (t, o) = (turns.clone(), order.clone());
            let h = std::thread::spawn(move || {
                let _turn = t.take(first);
                assert!(t.st().taken);
                o.lock().unwrap().push(first);
            });
            while { let s = turns.st(); s.first + s.rest <= n } {
                std::thread::yield_now();
            }
            h
        }).collect();
        drop(held);
        for h in hands {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [true, true, false, false, false]);
        assert!(!turns.st().taken);
    }

    #[test]
    fn a_turn_ends_with_a_panic_too() {
        let turns = Turns::default();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _turn = turns.take(true);
            panic!("in its turn");
        }));
        drop(turns.take(false));
    }

    #[test]
    fn clips_are_saved_in_the_order_they_came() {
        let mut l = SaveLine::default();
        assert!(l.join("a").is_none());
        assert!(l.join("a").is_none(), "its turn already");
        assert!(l.join("b").is_some() && l.join("c").is_some() && l.join("d").is_some());
        l.leave("c");
        l.leave("a");
        assert_eq!(l.holder.as_deref(), Some("b"));
        l.leave("b");
        assert_eq!(l.holder.as_deref(), Some("d"));
        l.leave("d");
        assert!(l.holder.is_none() && l.line.is_empty());
    }

    /// The clip that is next gets ready while the one before it is saved: one at a time, each once,
    /// and none that has its turn at once.
    #[test]
    fn the_next_clip_gets_ready_during_the_turn_before_its_own() {
        let l = Arc::new(Mutex::new(SaveLine::default()));
        assert!(l.lock().unwrap().join("a").is_none());
        let wakes: Vec<_> = ["b", "c", "d"].map(|id| l.lock().unwrap().join(id).unwrap()).into();
        let next = |id: &str| l.lock().unwrap().is_next(id);
        assert!(next("b") && !next("c") && !next("a"));
        // the one next is told so when it becomes that
        let l2 = l.clone();
        let wake = wakes[1].clone();
        let c = std::thread::spawn(move || {
            let mut g = l2.lock().unwrap();
            while !g.is_next("c") {
                g = wake.wait_timeout(g, Duration::from_secs(20)).unwrap().0;
            }
        });
        let t = Instant::now();
        l.lock().unwrap().leave("a");
        c.join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(5));
        l.lock().unwrap().leave("c");
        assert!(l.lock().unwrap().is("b") && next("d"));
    }
}
