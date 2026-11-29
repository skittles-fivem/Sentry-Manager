//! Low memory (crate::low_memory): the clips this process encodes and verifies at once, over
//! every job and lane together (and the leftover tidy's checks). Each clip holds a `Slot` from
//! when its worker takes it from the queue to when it is finished with it; a slot is only
//! waited for while the setting is on and `low_memory::CONVERSIONS` are held. Off, taking one
//! never waits, so the work goes as it always did. Slots taken while it was off count too:
//! turned on mid-job, the next clip waits for the clips already running to finish.

use crate::low_memory;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

static HELD: Mutex<usize> = Mutex::new(0);
static FREED: Condvar = Condvar::new();
/// how often a waiting worker looks at its job (cancel, stop, pause) and the setting again
const RECHECK: Duration = Duration::from_millis(50);

fn held() -> MutexGuard<'static, usize> {
    HELD.lock().unwrap_or_else(|p| p.into_inner())
}

/// One clip's (or one check's) place; given back when dropped, however its work ended.
pub struct Slot(());

impl Drop for Slot {
    fn drop(&mut self) {
        let mut n = held();
        *n = n.saturating_sub(1);
        drop(n);
        FREED.notify_all();
    }
}

/// A slot, once one is free while the setting is on (at once while it is off). None: `stop`
/// said to stop while it waited (asked again every RECHECK).
pub fn take(mut stop: impl FnMut() -> bool) -> Option<Slot> {
    loop {
        {
            let mut n = held();
            if !low_memory::on() || *n < low_memory::CONVERSIONS {
                *n += 1;
                return Some(Slot(()));
            }
            drop(FREED.wait_timeout(n, RECHECK).unwrap_or_else(|p| p.into_inner()));
        }
        if stop() {
            return None;
        }
    }
}

