//! An AbortController / AbortSignal for threads: abort() runs every
//! listener once; a listener added after the abort runs at once; a wait
//! ends at the abort.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

type Listener = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Inner {
    aborted: bool,
    next: u64,
    listeners: Vec<(u64, Listener)>,
}

#[derive(Clone, Default)]
pub struct Cancel(Arc<(Mutex<Inner>, Condvar)>);

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    pub fn aborted(&self) -> bool {
        self.0 .0.lock().unwrap().aborted
    }

    pub fn abort(&self) {
        let list = {
            let mut g = self.0 .0.lock().unwrap();
            if g.aborted {
                return;
            }
            g.aborted = true;
            std::mem::take(&mut g.listeners)
        };
        self.0 .1.notify_all();
        for (_, f) in list {
            f();
        }
    }

    /// Sleeps for `d`, or until the abort: whether it is aborted.
    pub fn wait(&self, d: Duration) -> bool {
        let until = Instant::now() + d;
        let mut g = self.0 .0.lock().unwrap();
        while !g.aborted {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = self.0 .1.wait_timeout(g, left).unwrap().0;
        }
        g.aborted
    }

    /// Runs `f` on abort (at once when already aborted); the id removes it.
    pub fn on_abort(&self, f: impl FnOnce() + Send + 'static) -> u64 {
        let mut g = self.0 .0.lock().unwrap();
        if g.aborted {
            drop(g);
            f();
            return 0;
        }
        g.next += 1;
        let id = g.next;
        g.listeners.push((id, Box::new(f)));
        id
    }

    pub fn remove(&self, id: u64) {
        self.0 .0.lock().unwrap().listeners.retain(|(i, _)| *i != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_ends_at_the_abort_and_not_before_its_time() {
        let c = Cancel::new();
        let t = Instant::now();
        assert!(!c.wait(Duration::from_millis(30)));
        assert!(t.elapsed() >= Duration::from_millis(30));
        let c2 = c.clone();
        let waits = std::thread::spawn(move || {
            let t = Instant::now();
            (c2.wait(Duration::from_secs(60)), t.elapsed())
        });
        std::thread::sleep(Duration::from_millis(30));
        c.abort();
        let (aborted, took) = waits.join().unwrap();
        assert!(aborted && took < Duration::from_secs(10), "{took:?}");
        // (and one that begins after it does not wait at all)
        let t = Instant::now();
        assert!(c.wait(Duration::from_secs(60)) && t.elapsed() < Duration::from_secs(10));
    }
}
