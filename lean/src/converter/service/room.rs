//! What every clip in hand takes a share of, of which a job on many nodes has thousands at once: the
//! temp disk (`Space`), and this server's memory and CPUs for checking what the nodes send back
//! (`Checks`). Both are counted for the whole service, over all jobs, and given back when their guard
//! is dropped, whichever way the clip ends. And the threads this process can have (`most_workers`).

use super::*;

const MB: u64 = 1 << 20;

/// Left free on the temp disk whatever the clips take: the job file and the database are on the same
/// one, and a job whose file cannot be written ends.
const KEPT_FREE: u64 = 256 * MB;

/// The bytes on the temp disk promised to clips in hand and not written yet. What is written already
/// is missing from the disk's free space by itself.
#[derive(Default)]
struct Promised {
    bytes: u64,
    clips: usize,
    /// the clips in hand whose replacement goes beside an original, by the disk that is on, and how
    /// many of them wait for room there
    beside: HashMap<Disk, (usize, usize)>,
}

/// The disk an original is on, for a job that replaces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Disk {
    /// the temp folder's as well
    Temp,
    Other(u64),
}

/// Two folders with the same free space (nearly: it is read twice while clips are written) are taken
/// to be on one disk: two datasets of a ZFS pool share its room, and have a device number each.
const SAME_FREE: u64 = 64 * MB;

/// The disk of an original in `folder`, with the free bytes of both disks.
pub fn disk_of(folder: &Path, temp: &Path, free: Result<u64, ()>, free_temp: Result<u64, ()>) -> Disk {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
    let (theirs, ours) = (dev(folder), dev(temp));
    let alike = matches!((free, free_temp), (Ok(a), Ok(b)) if a.abs_diff(b) < SAME_FREE);
    if theirs == ours || alike { Disk::Temp } else { Disk::Other(theirs.unwrap_or(0)) }
}

pub struct Space {
    st: Mutex<Promised>,
    /// the line of those that wait for room
    feed: Arc<feed::Feed>,
    /// those that wait for room beside their original, their encode done
    freed: Condvar,
}

/// How a clip's original is read ("staging": copied to the temp disk first), with its room there.
pub enum Fits {
    Yes(&'static str, Hold),
    /// other clips have the room: it waits for them
    Later,
}

/// A clip's room on the temp disk, until this is dropped.
pub struct Hold {
    of: Arc<Space>,
    size: u64,
    /// what is still to be written: its original's copy, its encode
    copy: AtomicU64,
    encode: AtomicU64,
    /// the replacement beside the original, where that is the same disk
    replacement: AtomicU64,
    disk: Option<Disk>,
}

impl Hold {
    fn set(&self, part: &AtomicU64, to: u64) {
        let mut s = self.of.lock();
        let was = part.swap(to, Ordering::SeqCst);
        s.bytes = (s.bytes + to).saturating_sub(was);
    }
    /// The copy of the original is there (or none is made).
    pub fn copied(&self) {
        self.set(&self.copy, 0);
    }
    /// An encode begins: its file is still to come (again, for another try).
    pub fn encodes(&self) {
        self.set(&self.encode, self.size);
    }
    /// The encode's file is there (or nothing came of it).
    pub fn encoded(&self) {
        self.set(&self.encode, 0);
    }
    /// Its replacement is there beside the original.
    pub fn beside(&self) {
        self.set(&self.replacement, 0);
    }

    /// There is no room for its replacement beside the original: waits until a clip in hand gave
    /// some back, or for a second. False: every clip in hand that would be saved on that disk waits
    /// as well, so nothing comes free. `over`: why it waits no longer.
    pub fn wait_beside(&self, over: &dyn Fn() -> SResult<()>) -> SResult<bool> {
        let Some(disk) = self.disk else { return Ok(false) };
        {
            let mut s = self.of.lock();
            let n = s.beside.entry(disk).or_default();
            if n.1 + 1 >= n.0 {
                return Ok(false);
            }
            n.1 += 1;
            let mut s = self.of.freed.wait_timeout(s, Duration::from_secs(1)).unwrap_or_else(|p| p.into_inner()).0;
            s.beside.entry(disk).or_default().1 -= 1;
        }
        over().map(|_| true)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.copied();
        self.encoded();
        self.beside();
        {
            let mut s = self.of.lock();
            s.clips -= 1;
            if let Some(n) = self.disk.and_then(|d| s.beside.get_mut(&d)) {
                n.0 -= 1;
            }
            s.beside.retain(|_, n| n.0 > 0);
        }
        self.of.feed.room_again(self.disk);
        self.of.freed.notify_all();
    }
}

impl Space {
    pub fn new(feed: Arc<feed::Feed>) -> Arc<Space> {
        Arc::new(Space { st: Default::default(), feed, freed: Condvar::new() })
    }

    fn lock(&self) -> MutexGuard<'_, Promised> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(test)]
    pub fn promised(&self) -> (u64, usize) {
        let s = self.lock();
        (s.bytes, s.clips)
    }

    /// Whether other clips in hand will be saved on this disk, and give room back there.
    pub fn others(&self, disk: Disk) -> bool {
        self.lock().beside.contains_key(&disk)
    }

    /// Room for a clip of `size` bytes, its encode taken to be as large as it at most. `disk`: where
    /// its original is replaced (None: it is not). On the temp disk its replacement counts as well,
    /// and as much stays free as writing that asks for. `mode`: the
    /// job's networkMode; `network`: the original is on a share. With `auto` it is copied to the temp
    /// disk where that fits, else read where it is, as with one clip at a time. `goes_on`: a clip
    /// that others wait for never waits for them; nor does the only one there is.
    pub fn take(self: &Arc<Space>, size: u64, mode: &str, network: &staging::Classification, goes_on: bool, disk: Option<Disk>, free: Result<u64, ()>) -> SResult<Fits> {
        let mut s = self.lock();
        let alone = goes_on || s.clips == 0;
        let (replacement, kept) = if disk == Some(Disk::Temp) { (size, staging::REPLACEMENT_KEPT_FREE) } else { (0, KEPT_FREE) };
        let left = free.map(|f| f.saturating_sub(s.bytes).saturating_sub(replacement));
        let sp = |free: Result<u64, ()>| staging::check_staging_space(size, Some(size), None, free).map_err(Fail::from);
        let how = match mode {
            "direct" => "direct",
            "staging" if !sp(left)?.sufficient && !alone => return Ok(Fits::Later),
            _ => staging::choose_staging_mode(mode, network, Some(&sp(if mode == "staging" && alone { free } else { left })?)).map_err(Fail::from)?.0,
        };
        // (free space that cannot be read stops nothing here)
        if how == "direct" && !alone && left.is_ok_and(|l| l < size.saturating_add(kept)) {
            return Ok(Fits::Later);
        }
        let copy = if how == "staging" { size } else { 0 };
        s.bytes += copy + size + replacement;
        s.clips += 1;
        if let Some(d) = disk {
            s.beside.entry(d).or_default().0 += 1;
        }
        Ok(Fits::Yes(how, Hold { of: self.clone(), size, copy: AtomicU64::new(copy), encode: AtomicU64::new(size), replacement: AtomicU64::new(replacement), disk }))
    }
}

// ---- threads

/// The memory of a clip in hand, most of them waiting at a node: its threads, what is known of it
/// and its packed timeline. Measured with a front camera's minutes: 0.61 MB for each of 1,472 and of
/// 2,944 clips (0.27 without telemetry).
const CLIP_BYTES: u64 = 700 * 1024;

/// The workers this process can have at once. Each has a clip in hand, and with it two threads (its
/// own and its encode's) of four memory mappings each: a stack and a small one for signals, both with
/// a guard page. Past the kernel's limit of mappings (65,530 unless the host raised it) a thread that
/// starts ends the whole server, so a quarter of them is left for everything else. The container's
/// limit of threads, where it has one, counts as well. With the usual limit that is 5,957: about 256
/// nodes with 8 clips at once and 15 waiting there each. And all clips in hand have at most half of
/// the memory there is.
pub fn most_workers() -> usize {
    let read = |f: &str| std::fs::read_to_string(f).ok().and_then(|t| t.trim().parse::<usize>().ok());
    let mappings = read("/proc/sys/vm/max_map_count").unwrap_or(65_530);
    let threads = ["/sys/fs/cgroup/pids.max", "/sys/fs/cgroup/pids/pids.max"].iter().find_map(|f| read(f));
    workers_for(mappings, threads, cpu_gate::read_host().memory())
}

/// `memory`: 0 when it is not known.
fn workers_for(mappings: usize, threads: Option<usize>, memory: u64) -> usize {
    let fit = if memory == 0 { usize::MAX } else { (memory / 2 / CLIP_BYTES) as usize };
    (mappings / 11).min(threads.map_or(usize::MAX, |n| n / 3)).min(fit).max(super::super::contracts::CONCURRENCY_MAX as usize)
}

/// How many workers a lane may have so that lanes with these limits take `budget` together: the lanes
/// with more give up theirs, down to one each.
pub fn fair_share<I: Iterator<Item = usize>>(limits: impl Fn() -> I, budget: usize) -> usize {
    let most = limits().max().unwrap_or(0);
    (2..=most).rev().find(|t| limits().map(|n| n.min(*t)).sum::<usize>() <= budget).unwrap_or(1)
}

// ---- checks

/// The memory planned for checking one encode of a node: both files are read into memory, and
const CHECK_BYTES: u64 = 256 * MB;
/// the pictures of three moments of each are decoded at the same time (measured: 830 MB for a front
/// camera's clip).
const PICTURES_BYTES: u64 = 1024 * MB;

struct Checking {
    busy: usize,
    planned: u64,
    line: VecDeque<Arc<Condvar>>,
}

/// The checks of what the nodes sent back, over all nodes and jobs: this server's own work for each
/// clip of a fleet. As many at once as its CPUs and memory are good for, first come, first served.
/// Only the first in line looks whether there is room; one that has its place never waits for
/// anything another check has.
pub struct Checks {
    st: Mutex<Checking>,
}

pub struct Check(Arc<Checks>, u64);

impl Drop for Check {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.busy -= 1;
        s.planned -= self.1;
        if let Some(first) = s.line.front() {
            first.notify_one();
        }
    }
}

/// How many checks at once: one picture check decodes with all the CPUs of a small server; the second
/// is for the time one waits for the share.
fn at_once(host: &cpu_gate::Host) -> usize {
    (host.usable_cpus / 2).max(2)
}

impl Default for Checks {
    fn default() -> Checks {
        Checks { st: Mutex::new(Checking { busy: 0, planned: 0, line: VecDeque::new() }) }
    }
}

impl Checks {
    fn lock(&self) -> MutexGuard<'_, Checking> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn room(s: &Checking, need: u64, host: &cpu_gate::Host) -> bool {
        if s.busy == 0 {
            return true;
        }
        // (memory not known: the CPUs alone)
        let memory = host.memory() == 0 || s.planned + need <= host.memory() / 2;
        let free = host.available == 0 || host.available >= need;
        s.busy < at_once(host) && memory && free
    }

    /// Waits for a place. `host`: this server as it is now; `over`: why it waits no longer (looked at
    /// with nothing locked).
    pub fn take(self: &Arc<Checks>, pictures: bool, host: &dyn Fn() -> cpu_gate::Host, over: &dyn Fn() -> SResult<()>) -> SResult<Check> {
        let need = if pictures { PICTURES_BYTES } else { CHECK_BYTES };
        let mut mine: Option<Arc<Condvar>> = None;
        loop {
            over()?;
            let now = host();
            let mut s = self.lock();
            let first = match &mine {
                None => s.line.is_empty(),
                Some(m) => s.line.front().is_some_and(|f| Arc::ptr_eq(f, m)),
            };
            if first && Self::room(&s, need, &now) {
                if mine.is_some() {
                    s.line.pop_front();
                    // (there may be room for the next one too)
                    if let Some(next) = s.line.front() {
                        next.notify_one();
                    }
                }
                s.busy += 1;
                s.planned += need;
                return Ok(Check(self.clone(), need));
            }
            let me = mine.get_or_insert_with(|| {
                let me = Arc::new(Condvar::new());
                s.line.push_back(me.clone());
                me
            }).clone();
            // (the first also sees memory come free that no check had; the others see a cancel)
            let first = s.line.front().is_some_and(|f| Arc::ptr_eq(f, &me));
            s = me.wait_timeout(s, Duration::from_secs(if first { 1 } else { 5 })).unwrap_or_else(|p| p.into_inner()).0;
            drop(s);
            if let Err(e) = over() {
                let mut s = self.lock();
                s.line.retain(|w| !Arc::ptr_eq(w, &me));
                if let Some(next) = s.line.front() {
                    next.notify_one();
                }
                return Err(e);
            }
        }
    }

    /// Everyone in line looks whether it still waits.
    pub fn look_again(&self) {
        for w in &self.lock().line {
            w.notify_one();
        }
    }

    #[cfg(test)]
    pub fn now(&self) -> (usize, usize) {
        let s = self.lock();
        (s.busy, s.line.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: u64 = 40 * MB;

    fn space() -> Arc<Space> {
        Space::new(Default::default())
    }

    #[test]
    fn workers_stay_within_the_systems_threads_and_are_shared_evenly() {
        // 256 nodes with 8 at once and 15 waiting each fit the usual limit
        assert!(workers_for(65_530, None, 8192 * MB) >= 5857);
        assert_eq!((workers_for(65_530, Some(2048), 0), workers_for(65_530, Some(100), 0), workers_for(262_144, None, 0)), (682, 64, 23_831));
        // and the memory: 4 GB take about 128 nodes, and the most one device does is always there
        assert_eq!([4096, 1024, 64].map(|mb| workers_for(65_530, None, mb * MB)), [2995, 748, 64]);
        let share = |limits: &[usize], budget| fair_share(|| limits.iter().copied(), budget);
        assert_eq!(share(&[23; 128], 5957), 23);
        assert_eq!(share(&[23; 1024], 5957), 5);
        assert_eq!(share(&[2, 23, 23, 0], 22), 10, "the small lane keeps its own");
        assert_eq!((share(&[8; 10], 3), share(&[], 3)), (1, 1), "never none");
    }

    fn share() -> staging::Classification {
        staging::Classification { kind: "network", reason: "mapped-remote" }
    }

    fn how(f: SResult<Fits>) -> Option<(&'static str, Hold)> {
        match f.unwrap() {
            Fits::Yes(how, hold) => Some((how, hold)),
            Fits::Later => None,
        }
    }

    #[test]
    fn the_room_promised_to_other_clips_is_not_there() {
        let sp = space();
        // 512 MB stay free of copies, 256 MB of encodes: room for two copies with their encodes
        let free = Ok(512 * MB + 4 * CLIP + 10 * MB);
        let take = |goes_on| how(sp.take(CLIP, "auto", &share(), goes_on, None, free));
        let (a, b) = (take(false).unwrap(), take(false).unwrap());
        assert_eq!((a.0, b.0, sp.promised()), ("staging", "staging", (4 * CLIP, 2)));
        // the next is read where it is, for as long as its encode fits
        let more: Vec<_> = std::iter::from_fn(|| take(false)).collect();
        assert_eq!((more.len(), more[0].0), (6, "direct"));
        // one that the others wait for goes on
        assert!(take(true).is_some());
        assert_eq!(sp.promised().1, 8);
        // what is written is no longer promised (the disk has less free for it); another try is again
        a.1.copied();
        assert_eq!(sp.promised().0, 4 * CLIP + 6 * CLIP - CLIP);
        a.1.encoded();
        a.1.encodes();
        a.1.encodes();
        assert_eq!(sp.promised().0, 9 * CLIP);
        drop((a, b, more));
        assert_eq!(sp.promised(), (0, 0));
    }

    #[test]
    fn one_clip_always_goes_on_and_a_job_set_to_copy_waits_for_the_others() {
        let sp = space();
        let none = how(sp.take(CLIP, "direct", &share(), false, None, Ok(0))).unwrap();
        assert!(how(sp.take(CLIP, "direct", &share(), false, None, Ok(0))).is_none());
        assert!(how(sp.take(CLIP, "staging", &share(), false, None, Ok(600 * MB))).is_none(), "its copy fits once the other is done");
        drop(none);
        // alone it is copied, or refused as before
        assert_eq!(how(sp.take(CLIP, "staging", &share(), false, None, Ok(600 * MB))).unwrap().0, "staging");
        assert_eq!(sp.take(CLIP, "staging", &share(), false, None, Ok(500 * MB)).err().unwrap().code.as_deref(), Some("INSUFFICIENT_STAGING_SPACE"));
        assert_eq!(how(sp.take(CLIP, "auto", &share(), false, None, Ok(500 * MB))).unwrap().0, "direct");
        // free space that cannot be read is no reason to stop
        assert_eq!(how(sp.take(CLIP, "direct", &share(), false, None, Err(()))).unwrap().0, "direct");
        assert_eq!(sp.promised(), (0, 0));
    }

    #[test]
    fn on_the_disk_of_the_originals_the_replacements_have_their_room_too() {
        let sp = space();
        let free = std::cell::Cell::new(512 * MB + 6 * CLIP + 10 * MB);
        let take = |disk| how(sp.take(CLIP, "direct", &share(), false, Some(disk), Ok(free.get())));
        let held: Vec<_> = std::iter::from_fn(|| take(Disk::Temp)).collect();
        assert_eq!((held.len(), sp.promised()), (3, (6 * CLIP, 3)));
        // all of them encoded and one replacement written: 512 MB are still free for each other one
        for h in &held {
            h.1.encoded();
        }
        held[0].1.beside();
        assert_eq!(sp.promised().0, 2 * CLIP);
        free.set(free.get() - 4 * CLIP);
        assert!(free.get() >= CLIP + staging::REPLACEMENT_KEPT_FREE && take(Disk::Temp).is_none());
        assert_eq!((sp.others(Disk::Temp), sp.others(Disk::Other(7))), (true, false));
        drop(held);
        assert_eq!((sp.promised(), sp.others(Disk::Temp)), ((0, 0), false));
        // originals on another disk: as if they were not replaced
        free.set(256 * MB + 3 * CLIP);
        let held: Vec<_> = std::iter::from_fn(|| take(Disk::Other(7))).collect();
        assert_eq!((held.len(), sp.others(Disk::Other(7)), sp.others(Disk::Temp)), (3, true, false));
    }

    #[test]
    fn a_clip_waits_for_room_beside_its_original_until_all_do() {
        let sp = space();
        let take = || how(sp.take(CLIP, "direct", &share(), true, Some(Disk::Other(7)), Ok(0))).unwrap().1;
        let (a, b) = (take(), take());
        let no = || Ok(());
        std::thread::scope(|s| {
            let waits = s.spawn(|| a.wait_beside(&no).unwrap());
            while sp.lock().beside[&Disk::Other(7)].1 == 0 {
                std::thread::yield_now();
            }
            assert!(!b.wait_beside(&no).unwrap(), "nobody is left to give room back");
            drop(b);
            assert!(waits.join().unwrap(), "it looks again");
        });
        assert!(!a.wait_beside(&no).unwrap(), "the only one");
        let c = take();
        assert_eq!(a.wait_beside(&|| Err(service_error("CANCELLED"))).err().unwrap().code.as_deref(), Some("CANCELLED"));
        drop((a, c));
        assert!(sp.lock().beside.is_empty());
    }

    #[test]
    fn two_folders_are_on_one_disk_by_its_number_or_by_the_same_free_space() {
        let dir = crate::converter::testutil::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        assert_eq!(disk_of(&a, &b, Ok(5), Err(())), Disk::Temp);
        let proc = Path::new("/proc");
        assert_eq!(disk_of(proc, &b, Ok(900 * MB), Ok(901 * MB)), Disk::Temp, "two datasets of one pool");
        assert!(matches!(disk_of(proc, &b, Ok(900 * MB), Ok(9000 * MB)), Disk::Other(_)));
        assert!(matches!(disk_of(proc, &b, Err(()), Err(())), Disk::Other(_)));
    }

    fn host(cpus: usize, memory: u64, available: u64) -> cpu_gate::Host {
        cpu_gate::Host { limit: None, total: memory, available, app_rss: 0, online_cpus: cpus, usable_cpus: cpus }
    }

    #[test]
    fn checks_at_once_are_as_many_as_the_cpus_and_the_memory_allow() {
        for (h, pictures, most) in [
            (host(1, 2048 * MB, 1500 * MB), true, 1),
            (host(2, 8192 * MB, 6000 * MB), true, 2),
            (host(4, 16384 * MB, 12000 * MB), true, 2),
            (host(16, 65536 * MB, 50000 * MB), true, 8),
            (host(32, 16384 * MB, 12000 * MB), true, 8),
            (host(32, 16384 * MB, 12000 * MB), false, 16),
            (host(16, 65536 * MB, 900 * MB), true, 1),
            (host(4, 0, 0), true, 2),
        ] {
            let checks = Arc::new(Checks::default());
            let tries = std::cell::Cell::new(0);
            let one = || checks.take(pictures, &|| h.clone(), &|| {
                tries.set(tries.get() + 1);
                // (over once it has waited)
                if tries.get() > 1 { Err(service_error("CANCELLED")) } else { Ok(()) }
            });
            let mut held = vec![];
            while let Ok(c) = one() {
                held.push(c);
                tries.set(0);
            }
            assert_eq!(held.len(), most, "{h:?}");
            assert_eq!(checks.now(), (most, 0));
            drop(held);
            assert_eq!(checks.now(), (0, 0));
        }
    }

    #[test]
    fn checks_go_on_in_the_order_they_came() {
        let checks = Arc::new(Checks::default());
        let h = || host(4, 0, 0);
        let held = [checks.take(true, &h, &|| Ok(())).unwrap(), checks.take(true, &h, &|| Ok(())).unwrap()];
        let order = Arc::new(Mutex::new(vec![]));
        let stop = Arc::new(AtomicBool::new(false));
        let hands: Vec<_> = (0..20).map(|n| {
            let (c, o, stop) = (checks.clone(), order.clone(), stop.clone());
            let t = std::thread::spawn(move || {
                let over = || if n == 7 && stop.load(Ordering::SeqCst) { Err(service_error("CANCELLED")) } else { Ok(()) };
                let Ok(place) = c.take(true, &|| host(4, 0, 0), &over) else { return };
                o.lock().unwrap().push(n);
                std::thread::sleep(Duration::from_millis(5));
                drop(place);
            });
            while checks.now().1 <= n {
                std::thread::yield_now();
            }
            t
        }).collect();
        // one that waits no longer leaves the line at once
        stop.store(true, Ordering::SeqCst);
        checks.look_again();
        let t = Instant::now();
        while checks.now().1 == 20 {
            assert!(t.elapsed() < Duration::from_secs(4));
            std::thread::yield_now();
        }
        let [a, _b] = held;
        drop(a);
        hands.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(*order.lock().unwrap(), (0..20).filter(|n| *n != 7).collect::<Vec<_>>());
        assert_eq!(checks.now(), (1, 0));
    }
}
