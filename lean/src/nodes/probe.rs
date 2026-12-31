//! What the load simulator (`scale_tests`) measures with: the time spent per stage, and the caps
//! looked past, so more nodes and clips at once can be measured than the app allows. Outside the
//! tests there is nothing here: a mark holds nothing, and a cap is the cap.

/// The moment a stage began.
pub struct Mark(#[cfg(test)] std::time::Instant);

#[inline(always)]
pub fn mark() -> Mark {
    Mark(
        #[cfg(test)]
        std::time::Instant::now(),
    )
}

impl Mark {
    /// Adds the time since the mark to a stage.
    #[inline(always)]
    pub fn add(&self, _stage: &'static str) {
        #[cfg(test)]
        on::add(_stage, self.0);
    }
}

/// `n`, a cap of the app's
#[inline(always)]
pub fn cap(n: i64) -> i64 {
    #[cfg(test)]
    if on::NO_CAPS.load(std::sync::atomic::Ordering::Relaxed) {
        return 1_000_000;
    }
    n
}

#[cfg(test)]
pub mod on {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;

    static ON: AtomicBool = AtomicBool::new(false);
    pub static NO_CAPS: AtomicBool = AtomicBool::new(false);
    /// per stage: how many, and their total and longest time in microseconds
    static STAGES: Mutex<BTreeMap<&'static str, (u64, u64, u64)>> = Mutex::new(BTreeMap::new());

    pub fn turn_on() {
        ON.store(true, Ordering::SeqCst);
    }

    pub fn add(stage: &'static str, from: Instant) {
        if !ON.load(Ordering::Relaxed) {
            return;
        }
        let us = from.elapsed().as_micros() as u64;
        let mut g = STAGES.lock().unwrap_or_else(|p| p.into_inner());
        let e = g.entry(stage).or_default();
        *e = (e.0 + 1, e.1 + us, e.2.max(us));
    }

    pub fn print() {
        for (stage, (n, us, max)) in STAGES.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            println!("  {stage:<36} {n:>8} times, {:>9.1} s in all, mean {:>9.2} ms, longest {:>7.0} ms", *us as f64 / 1e6, *us as f64 / *n as f64 / 1000.0, *max as f64 / 1000.0);
        }
    }
}
