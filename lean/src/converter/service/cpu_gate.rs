//! CPU encodes and the server's memory.
//!
//! - An encode Linux killed for lack of memory (the OOM killer's SIGKILL) is told apart from a
//!   Cancel: the kernel's OOM-kill counters ([`oom_kills`]) rise before it sends the signal, so a
//!   SIGKILL seen with a rise is "out-of-memory" ([`classify_exit`]); the clip is retried.
//! - CPU encoders whose memory grows with the CPUs (SVT-AV1 sizes itself from every online CPU,
//!   not from a cgroup or the affinity; x265 less so) run at most as many at once as fit the
//!   container's memory and leave each at least [`CPUS_PER_ENCODE`] CPUs ([`limit`]); the
//!   "Clips at once" setting stays the upper bound (its workers), GPU encodes are not gated.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const GIB: u64 = 1 << 30;
/// kept free for the app itself and the reading, checking and saving of other clips
pub const RESERVE_BYTES: u64 = GIB;
/// of the container's memory (or the machine's), the share CPU encodes may plan on
pub const MEMORY_SHARE: f64 = 0.8;
/// CPUs each CPU encode gets at least (its decode alone runs 2 threads)
pub const CPUS_PER_ENCODE: usize = 2;
/// the highest "Clips at once" setting (contracts::is_valid_concurrency)
pub const MAX_AT_ONCE: usize = 64;
/// times one clip is encoded again after its encode was killed for lack of memory
pub const OOM_RETRIES: u32 = 3;
/// pixels of a camera other than the front one (1448x938), against the front's (2896x1876),
/// as a share of an encode's memory (more than the pixels alone: buffers per thread stay)
pub const SIDE_CAMERA_SHARE: f64 = 0.35;

/// The CPU encoders that are gated, by how their memory grows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CpuClass {
    /// libsvtav1, libaom-av1, librav1e
    Av1,
    /// libx265
    H265,
}

impl CpuClass {
    pub fn of(encoder: &str) -> Option<CpuClass> {
        match encoder {
            "libsvtav1" | "libaom-av1" | "librav1e" => Some(CpuClass::Av1),
            "libx265" => Some(CpuClass::H265),
            _ => None,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            CpuClass::Av1 => "av1",
            CpuClass::H265 => "h265",
        }
    }
}

/// What the server has, as the cap reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Host {
    /// the cgroup's memory limit (None: no limit)
    pub limit: Option<u64>,
    /// MemTotal (0: not known)
    pub total: u64,
    /// what can still be used now: MemAvailable, and the cgroup's limit less its use (its
    /// inactive file cache counted free), whichever is smaller
    pub available: u64,
    /// this app's own resident memory
    pub app_rss: u64,
    /// the CPUs online (what SVT-AV1 sizes itself by)
    pub online_cpus: usize,
    /// the CPUs this process may use (affinity and cgroup limit)
    pub usable_cpus: usize,
}

impl Host {
    /// the memory to plan on: the cgroup's limit or the machine's, whichever is smaller
    pub fn memory(&self) -> u64 {
        match (self.limit, self.total) {
            (Some(l), 0) => l,
            (Some(l), t) => l.min(t),
            (None, t) => t,
        }
    }
}

/// An encode's memory before one was measured here: for SVT-AV1 about 0.45 GB plus 0.13 GB
/// per online CPU for a 2896x1876 front camera (4.6 GB at 32, 1 GB at 4); for x265 about
/// 0.35 GB plus 25 MB per CPU (1.15 GB at 32). Another camera takes SIDE_CAMERA_SHARE.
pub fn seed_per_encode(class: CpuClass, online_cpus: usize, front: bool) -> u64 {
    let cpus = online_cpus.max(1) as f64;
    let gb = GIB as f64;
    let full = match class {
        CpuClass::Av1 => 0.45 * gb + 0.13 * gb * cpus,
        CpuClass::H265 => 0.35 * gb + 0.025 * gb * cpus,
    };
    (if front { full } else { full * SIDE_CAMERA_SHARE }) as u64
}

/// How many of one class may encode at once here, and why no more.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub at_once: usize,
    /// "memory", "after-out-of-memory", "cpus", or "none" (the setting governs)
    pub reason: &'static str,
    pub per_encode: u64,
    pub memory: u64,
    pub cpus: usize,
}

/// at_once = min(memory budget / per encode, usable CPUs / CPUS_PER_ENCODE, the ceiling an
/// out-of-memory kill set), never below 1; the budget is MEMORY_SHARE of the memory less the
/// app's own and RESERVE_BYTES.
pub fn limit(host: &Host, per_encode: u64, ceiling: Option<usize>) -> Limit {
    let memory = host.memory();
    let mem_cap = if memory == 0 || per_encode == 0 {
        MAX_AT_ONCE
    } else {
        let budget = ((memory as f64 * MEMORY_SHARE) as u64).saturating_sub(host.app_rss + RESERVE_BYTES);
        ((budget / per_encode) as usize).max(1)
    };
    let usable = if host.usable_cpus > 0 { host.usable_cpus } else { host.online_cpus };
    let cpu_cap = if usable == 0 { MAX_AT_ONCE } else { (usable / CPUS_PER_ENCODE).max(1) };
    let mut at_once = MAX_AT_ONCE;
    let mut reason = "none";
    for (cap, why) in [(mem_cap, "memory"), (cpu_cap, "cpus"), (ceiling.unwrap_or(MAX_AT_ONCE), "after-out-of-memory")] {
        if cap < at_once {
            at_once = cap;
            reason = why;
        }
    }
    Limit { at_once: at_once.max(1), reason, per_encode, memory, cpus: host.online_cpus }
}

// ---- out-of-memory kills -----------------------------------------------------------

fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut p = l.split_whitespace();
        (p.next() == Some(name)).then(|| p.next().and_then(|v| v.parse().ok())).flatten()
    })
}

/// `base` + this process's cgroup path and each folder above it, up to `base` itself (a limit
/// set on a parent holds too)
fn dirs_up(base: &str, own: Option<&str>) -> Vec<String> {
    let mut out = vec![];
    if let Some(mut p) = own.filter(|p| p.starts_with('/') && !p.contains(char::is_whitespace) && !p.contains("/..")) {
        while p.len() > 1 {
            out.push(format!("{base}{p}"));
            p = &p[..p.rfind('/').unwrap_or(0)];
        }
    }
    out.push(base.to_string());
    out
}

/// cgroup v2: this process's cgroup (/proc/self/cgroup "0::") and those above it
fn v2_dirs(read: &dyn Fn(&str) -> String) -> Vec<String> {
    let cg = read("/proc/self/cgroup");
    dirs_up("/sys/fs/cgroup", cg.lines().find_map(|l| l.strip_prefix("0::")))
}

/// cgroup v1: this process's memory cgroup ("N:memory:/path", or memory among others) and
/// those above it
fn v1_dirs(read: &dyn Fn(&str) -> String) -> Vec<String> {
    let cg = read("/proc/self/cgroup");
    let own = cg.lines().find_map(|l| {
        let mut parts = l.splitn(3, ':');
        let (_, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
        controllers.split(',').any(|c| c == "memory").then_some(path)
    });
    dirs_up("/sys/fs/cgroup/memory", own)
}

/// The OOM kills the kernel counted, summed over what can be read: cgroup v2 memory.events
/// (this process's cgroup and the root of the cgroup namespace), cgroup v1 memory.oom_control,
/// and the machine's /proc/vmstat (Docker Desktop's VM). Only a rise matters. None when none
/// can be read.
pub fn oom_kills_from(read: &dyn Fn(&str) -> String) -> Option<u64> {
    let mut sum = None::<u64>;
    let mut add = |v: Option<u64>| {
        if let Some(v) = v {
            sum = Some(sum.unwrap_or(0) + v);
        }
    };
    for dir in v2_dirs(read) {
        add(field(&read(&format!("{dir}/memory.events")), "oom_kill"));
    }
    for dir in v1_dirs(read) {
        add(field(&read(&format!("{dir}/memory.oom_control")), "oom_kill"));
    }
    add(field(&read("/proc/vmstat"), "oom_kill"));
    sum
}

fn read_file(p: &str) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

pub fn oom_kills() -> Option<u64> {
    oom_kills_from(&read_file)
}

/// How an encode's ffmpeg ended, as runChild reports it. In this order: a Cancel, Stop or
/// recovery, or this server ending it (a stall, a cancel's signal), is "cancelled"; a SIGKILL
/// (or a shell's 137) while the OOM-kill counters rose is "out-of-memory"; another SIGKILL is
/// "encoder-killed"; any other signal or exit code is "encoder-failed".
pub fn classify_exit(controlled: bool, termination_requested: bool, code: Option<i32>, signal: Option<i32>, oom_before: Option<u64>, oom_after: Option<u64>) -> Result<(), &'static str> {
    if controlled || termination_requested {
        return Err("cancelled");
    }
    let killed = signal == Some(libc::SIGKILL) || (signal.is_none() && code == Some(128 + libc::SIGKILL));
    if killed {
        let rose = matches!((oom_before, oom_after), (Some(b), Some(a)) if a > b);
        return Err(if rose { "out-of-memory" } else { "encoder-killed" });
    }
    if signal.is_some() {
        return Err("encoder-failed");
    }
    if code == Some(0) {
        Ok(())
    } else {
        Err("encoder-failed")
    }
}

// ---- the host ---------------------------------------------------------------------

fn kib_field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(name)).and_then(|r| r.split_whitespace().next()).and_then(|v| v.parse::<u64>().ok()).map(|k| k * 1024)
}

fn num(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok().filter(|n| *n > 0 && *n < (1u64 << 60))
}

/// The host as `read` shows it (tests: fake files), with the online CPUs given.
pub fn host_from(read: &dyn Fn(&str) -> String, online_cpus: usize) -> Host {
    let meminfo = read("/proc/meminfo");
    let total = kib_field(&meminfo, "MemTotal:").unwrap_or(0);
    let mut available = kib_field(&meminfo, "MemAvailable:").unwrap_or(total);
    let mut limit: Option<u64> = None;
    let mut room = |max: Option<u64>, used: Option<u64>, inactive: Option<u64>| {
        if let Some(max) = max {
            limit = Some(limit.map_or(max, |l| l.min(max)));
            if let Some(used) = used {
                let free = max.saturating_sub(used.saturating_sub(inactive.unwrap_or(0)));
                available = available.min(free);
            }
        }
    };
    for dir in v2_dirs(read) {
        room(num(&read(&format!("{dir}/memory.max"))), num(&read(&format!("{dir}/memory.current"))), field(&read(&format!("{dir}/memory.stat")), "inactive_file"));
    }
    for dir in v1_dirs(read) {
        room(num(&read(&format!("{dir}/memory.limit_in_bytes"))), num(&read(&format!("{dir}/memory.usage_in_bytes"))), field(&read(&format!("{dir}/memory.stat")), "total_inactive_file"));
    }
    let app_rss = kib_field(&read("/proc/self/status"), "VmRSS:").unwrap_or(0);
    let usable = super::super::planner::usable_cpus(&|p: &str| read(p).trim().to_string());
    Host { limit, total, available, app_rss, online_cpus, usable_cpus: if usable > 0 { usable } else { online_cpus } }
}

pub fn online_cpus() -> usize {
    // SAFETY: a plain query
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if n > 0 {
        n as usize
    } else {
        1
    }
}

pub fn read_host() -> Host {
    host_from(&read_file, online_cpus())
}

/// VmHWM of a running process (a reaped one has none)
pub fn peak_of(pid: i32) -> Option<u64> {
    kib_field(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?, "VmHWM:")
}

/// A server with room for every CPU encode at once (64 CPUs, 1 TB): tests whose clips must
/// run at once as set, whatever machine runs them.
#[cfg(test)]
pub fn roomy_host() -> Host {
    Host { limit: None, total: 1 << 40, available: 1 << 40, app_rss: 0, online_cpus: 64, usable_cpus: 1 << 10 }
}

// ---- the gate ---------------------------------------------------------------------

struct Entry {
    class: CpuClass,
    per: u64,
    rss: u64,
}

#[derive(Default)]
struct GateState {
    next: u64,
    running: HashMap<u64, Entry>,
    /// the highest peak measured here, per class and front camera or not
    learned: HashMap<(CpuClass, bool), u64>,
    /// set by an out-of-memory kill: at most this many at once until the server restarts
    ceiling: HashMap<CpuClass, usize>,
    oom_kills: u64,
}

/// Every job's (and automatic conversion's) CPU encodes, one gate per server.
#[derive(Default)]
pub struct CpuGate {
    st: Mutex<GateState>,
    cv: Condvar,
}

/// Why an encode waits at the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    Memory,
    Cpus,
}

/// One CPU encode let through; dropping it lets the next one in.
pub struct Ticket {
    gate: Arc<CpuGate>,
    id: u64,
    pub class: CpuClass,
    pub front: bool,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.gate.st.lock().unwrap_or_else(|p| p.into_inner()).running.remove(&self.id);
        self.gate.cv.notify_all();
    }
}

impl Ticket {
    /// the encode's peak memory so far (sampled while it runs): what it may still take is
    /// what it was planned with less this
    pub fn note_memory(&self, peak: u64) {
        let mut st = self.gate.st.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(e) = st.running.get_mut(&self.id) {
            e.rss = e.rss.max(peak);
        }
    }
    /// an encode that finished: its peak is what the next such encode is planned with
    pub fn learn(&self, peak: u64) {
        if peak == 0 {
            return;
        }
        let mut st = self.gate.st.lock().unwrap_or_else(|p| p.into_inner());
        let e = st.learned.entry((self.class, self.front)).or_insert(0);
        *e = (*e).max(peak);
    }
    /// gated encodes of its class running now, itself included
    pub fn running_now(&self) -> usize {
        self.gate.running(self.class)
    }
}

impl CpuGate {
    pub fn new() -> Arc<CpuGate> {
        Arc::new(CpuGate::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn running(&self, class: CpuClass) -> usize {
        self.lock().running.values().filter(|e| e.class == class).count()
    }

    fn per_of(st: &GateState, class: CpuClass, front: bool, host: &Host) -> u64 {
        seed_per_encode(class, host.online_cpus, front).max(st.learned.get(&(class, front)).copied().unwrap_or(0))
    }

    pub fn per_encode(&self, class: CpuClass, front: bool, host: &Host) -> u64 {
        Self::per_of(&self.lock(), class, front, host)
    }

    pub fn limit_for(&self, class: CpuClass, front: bool, host: &Host) -> Limit {
        let st = self.lock();
        limit(host, Self::per_of(&st, class, front, host), st.ceiling.get(&class).copied())
    }

    /// memory the running gated encodes may still take (each up to what it was planned with)
    fn outstanding(st: &GateState) -> u64 {
        st.running.values().map(|e| e.per.saturating_sub(e.rss)).sum()
    }

    /// Let one encode of `class` in now, or say why it waits: below the class's limit, and
    /// (unless no gated encode runs: the first is always let in) with room for one more.
    pub fn try_take(self: &Arc<Self>, class: CpuClass, front: bool, host: &Host) -> Result<Ticket, Wait> {
        let mut st = self.lock();
        let per = Self::per_of(&st, class, front, host);
        let lim = limit(host, per, st.ceiling.get(&class).copied());
        let n = st.running.values().filter(|e| e.class == class).count();
        if n >= lim.at_once {
            return Err(if lim.reason == "cpus" { Wait::Cpus } else { Wait::Memory });
        }
        if !st.running.is_empty() && host.available.saturating_sub(Self::outstanding(&st)) < per {
            return Err(Wait::Memory);
        }
        st.next += 1;
        let id = st.next;
        st.running.insert(id, Entry { class, per, rss: 0 });
        Ok(Ticket { gate: self.clone(), id, class, front })
    }

    /// Room for one more encode of this class now (or none of them runs)?
    pub fn has_room(&self, class: CpuClass, front: bool, host: &Host) -> bool {
        let st = self.lock();
        st.running.is_empty() || host.available.saturating_sub(Self::outstanding(&st)) >= Self::per_of(&st, class, front, host)
    }

    /// Waits up to `d` for a running encode to end.
    pub fn wait(&self, d: Duration) {
        let st = self.lock();
        let _ = self.cv.wait_timeout(st, d);
    }

    /// An encode of `class` was killed for lack of memory while `running` ran (itself
    /// included): fewer at once from now on.
    pub fn note_oom(&self, class: Option<CpuClass>, running: usize) {
        let mut st = self.lock();
        st.oom_kills += 1;
        if let Some(c) = class {
            let fewer = running.saturating_sub(1).max(1);
            let e = st.ceiling.entry(c).or_insert(fewer);
            *e = (*e).min(fewer);
        }
    }

    pub fn oom_kills(&self) -> u64 {
        self.lock().oom_kills
    }

    /// devices' cpuLimits: per class, how many CPU encodes of a front camera run at once here
    /// and why no more (the pages show it under "Clips at once" when it is below the setting)
    pub fn limits_json(&self, host: &Host) -> Value {
        let mut out = serde_json::Map::new();
        for class in [CpuClass::Av1, CpuClass::H265] {
            let l = self.limit_for(class, true, host);
            out.insert(
                class.key().into(),
                json!({ "atOnce": l.at_once, "reason": l.reason, "perEncodeBytes": l.per_encode, "memoryBytes": l.memory, "cpus": l.cpus, "usableCpus": host.usable_cpus }),
            );
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    fn host(mem: u64, cpus: usize) -> Host {
        Host { limit: Some(mem), total: 64 * GIB, available: mem, app_rss: 200 << 20, online_cpus: cpus, usable_cpus: cpus }
    }

    #[test]
    fn a_sigkill_with_a_rise_in_the_oom_counter_is_out_of_memory() {
        let k = Some(libc::SIGKILL);
        assert_eq!(classify_exit(false, false, None, k, Some(3), Some(4)), Err("out-of-memory"));
        // a shell that ran ffmpeg as its child
        assert_eq!(classify_exit(false, false, Some(137), None, Some(0), Some(1)), Err("out-of-memory"));
        // no rise, or no counter: killed, but never a cancel
        assert_eq!(classify_exit(false, false, None, k, Some(4), Some(4)), Err("encoder-killed"));
        assert_eq!(classify_exit(false, false, None, k, None, None), Err("encoder-killed"));
        assert_eq!(classify_exit(false, false, None, k, Some(4), None), Err("encoder-killed"));
    }

    #[test]
    fn a_users_cancel_stays_cancelled_whatever_the_counters_say() {
        for sig in [Some(libc::SIGKILL), Some(libc::SIGTERM), None] {
            assert_eq!(classify_exit(true, false, Some(255), sig, Some(1), Some(2)), Err("cancelled"));
            assert_eq!(classify_exit(false, true, None, sig, Some(1), Some(2)), Err("cancelled"));
        }
    }

    #[test]
    fn another_signal_or_exit_code_is_an_encoder_failure() {
        assert_eq!(classify_exit(false, false, None, Some(libc::SIGSEGV), Some(1), Some(2)), Err("encoder-failed"));
        assert_eq!(classify_exit(false, false, None, Some(libc::SIGTERM), None, None), Err("encoder-failed"));
        assert_eq!(classify_exit(false, false, Some(1), None, Some(1), Some(2)), Err("encoder-failed"));
        assert_eq!(classify_exit(false, false, Some(0), None, Some(1), Some(2)), Ok(()));
    }

    #[test]
    fn the_counters_are_read_from_cgroup_v2_v1_and_vmstat() {
        let files: HashMap<&str, &str> = [
            ("/proc/self/cgroup", "0::/docker/abc\n"),
            ("/sys/fs/cgroup/docker/abc/memory.events", "low 0\nhigh 0\nmax 4\noom 2\noom_kill 2\noom_group_kill 0\n"),
            ("/proc/vmstat", "nr_free_pages 1\noom_kill 5\n"),
        ]
        .into_iter()
        .collect();
        let read = |p: &str| files.get(p).map(|s| s.to_string()).unwrap_or_default();
        assert_eq!(oom_kills_from(&read), Some(7));
        let v1 = |p: &str| if p == "/sys/fs/cgroup/memory/memory.oom_control" { "oom_kill_disable 0\nunder_oom 0\noom_kill 3\n".to_string() } else { String::new() };
        assert_eq!(oom_kills_from(&v1), Some(3));
        // cgroup v1 with this process in a cgroup of its own (a Docker host's view)
        let nested = |p: &str| match p {
            "/proc/self/cgroup" => "5:devices:/\n4:memory:/docker/abc\n0::/\n".to_string(),
            "/sys/fs/cgroup/memory/docker/abc/memory.oom_control" => "oom_kill_disable 0\noom_kill 2\n".to_string(),
            _ => String::new(),
        };
        assert_eq!(oom_kills_from(&nested), Some(2));
        assert_eq!(oom_kills_from(&|_: &str| String::new()), None);
    }

    #[test]
    fn the_host_is_read_from_the_cgroup_and_meminfo() {
        let files: HashMap<&str, &str> = [
            ("/proc/self/cgroup", "0::/\n"),
            ("/proc/meminfo", "MemTotal:       32000000 kB\nMemFree: 1 kB\nMemAvailable:   30000000 kB\n"),
            ("/sys/fs/cgroup/memory.max", "16106127360\n"),
            ("/sys/fs/cgroup/memory.current", "8589934592\n"),
            ("/sys/fs/cgroup/memory.stat", "anon 1\ninactive_file 1073741824\n"),
            ("/proc/self/status", "Name: x\nVmRSS:\t  204800 kB\nCpus_allowed_list:\t0-31\n"),
        ]
        .into_iter()
        .collect();
        let read = |p: &str| files.get(p).map(|s| s.to_string()).unwrap_or_default();
        let h = host_from(&read, 32);
        assert_eq!(h.limit, Some(15 * GIB));
        assert_eq!(h.total, 32_000_000 * 1024);
        assert_eq!(h.available, 15 * GIB - 7 * GIB);
        assert_eq!(h.app_rss, 200 << 20);
        assert_eq!((h.online_cpus, h.usable_cpus), (32, 32));
        // cgroup v1, this process two levels down, the limit on its parent
        let v1 = |p: &str| match p {
            "/proc/self/cgroup" => "4:memory:/a/b\n".to_string(),
            "/proc/meminfo" => "MemTotal: 16000000 kB\nMemAvailable: 10000000 kB\n".to_string(),
            "/sys/fs/cgroup/memory/memory.limit_in_bytes" => "9223372036854771712\n".to_string(),
            "/sys/fs/cgroup/memory/a/memory.limit_in_bytes" => "8589934592\n".to_string(),
            "/sys/fs/cgroup/memory/a/memory.usage_in_bytes" => "6442450944\n".to_string(),
            "/sys/fs/cgroup/memory/a/memory.stat" => "cache 1\ntotal_inactive_file 0\n".to_string(),
            _ => String::new(),
        };
        let h = host_from(&v1, 4);
        assert_eq!((h.limit, h.available), (Some(8 * GIB), 2 * GIB));
        assert_eq!(dirs_up("/r", Some("/a/b")), ["/r/a/b", "/r/a", "/r"]);
        assert_eq!(dirs_up("/r", Some("/")), ["/r"]);
        // no cgroup limit: the machine's memory
        let plain = |p: &str| if p == "/proc/meminfo" { "MemTotal: 8000000 kB\nMemAvailable: 6000000 kB\n".to_string() } else { String::new() };
        let h = host_from(&plain, 4);
        assert_eq!((h.limit, h.memory(), h.available), (None, 8_000_000 * 1024, 6_000_000 * 1024));
    }

    /// The owner's server: 32 threads, Docker with 15 GB: two front-camera AV1 encodes at once
    /// (their fastest run; five ran out of memory).
    #[test]
    fn av1_on_32_threads_in_15_gb_runs_two_front_camera_clips_at_once() {
        let h = host(15 * GIB, 32);
        let per = seed_per_encode(CpuClass::Av1, 32, true);
        assert!((4 * GB..5 * GB).contains(&per), "{per}");
        let l = limit(&h, per, None);
        assert_eq!((l.at_once, l.reason), (2, "memory"));
        assert_eq!(l.memory, 15 * GIB);
        // x265 there: five (their run at five peaked at 6 GB) fit
        let l = limit(&h, seed_per_encode(CpuClass::H265, 32, true), None);
        assert!(l.at_once >= 5, "{l:?}");
        // the side cameras are smaller
        assert!(limit(&h, seed_per_encode(CpuClass::Av1, 32, false), None).at_once > 2);
    }

    #[test]
    fn the_cap_over_cores_and_memory() {
        // (memory GiB, CPUs, AV1 front at once)
        for (mem, cpus, want) in [(15, 32, 2), (8, 32, 1), (2, 32, 1), (1, 1, 1), (4, 4, 2), (2, 4, 1), (64, 32, 10), (64, 64, 5), (128, 8, 4), (16, 2, 1)] {
            let h = host(mem * GIB, cpus);
            let l = limit(&h, seed_per_encode(CpuClass::Av1, cpus, true), None);
            assert_eq!(l.at_once, want, "{mem} GiB, {cpus} CPUs: {l:?}");
            assert!(l.at_once >= 1);
        }
        // the cores: each CPU encode gets at least two
        let l = limit(&host(128 * GIB, 8), seed_per_encode(CpuClass::H265, 8, true), None);
        assert_eq!((l.at_once, l.reason), (4, "cpus"));
        // a CPU limit in the cgroup counts, not the online CPUs
        let mut h = host(128 * GIB, 32);
        h.usable_cpus = 4;
        assert_eq!(limit(&h, seed_per_encode(CpuClass::H265, 32, true), None).at_once, 2);
    }

    #[test]
    fn no_cgroup_limit_plans_on_the_machines_memory_and_nothing_known_is_not_a_limit() {
        let h = Host { limit: None, total: 15 * GIB, available: 10 * GIB, app_rss: 0, online_cpus: 32, usable_cpus: 32 };
        assert_eq!(limit(&h, seed_per_encode(CpuClass::Av1, 32, true), None).at_once, 2);
        let unknown = Host { online_cpus: 0, ..Default::default() };
        let l = limit(&unknown, seed_per_encode(CpuClass::Av1, 0, true), None);
        assert_eq!((l.at_once, l.reason), (MAX_AT_ONCE, "none"));
    }

    #[test]
    fn an_out_of_memory_kill_lowers_the_ceiling_never_below_one() {
        let g = CpuGate::new();
        let h = host(64 * GIB, 64);
        assert_eq!(g.limit_for(CpuClass::Av1, true, &h).at_once, 5);
        g.note_oom(Some(CpuClass::Av1), 4);
        let l = g.limit_for(CpuClass::Av1, true, &h);
        assert_eq!((l.at_once, l.reason), (3, "after-out-of-memory"));
        g.note_oom(Some(CpuClass::Av1), 1);
        assert_eq!(g.limit_for(CpuClass::Av1, true, &h).at_once, 1);
        // x265 keeps its own
        assert_eq!(g.limit_for(CpuClass::H265, true, &h).reason, "memory");
        g.note_oom(None, 3);
        assert_eq!(g.oom_kills(), 3);
    }

    #[test]
    fn the_gate_lets_the_first_in_always_then_only_with_room() {
        let g = CpuGate::new();
        // a small box: memory for one, and two CPUs
        let mut h = host(2 * GIB, 2);
        h.available = 100 << 20;
        let a = g.try_take(CpuClass::H265, true, &h).expect("the first is always let in");
        assert_eq!(g.try_take(CpuClass::H265, true, &h).err(), Some(Wait::Memory));
        drop(a);
        assert!(g.try_take(CpuClass::H265, true, &h).is_ok());
        // a big box: in up to the cap, while there is room for each
        let g = CpuGate::new();
        let h = host(15 * GIB, 32);
        let one = g.try_take(CpuClass::Av1, true, &h).unwrap();
        let two = g.try_take(CpuClass::Av1, true, &h).unwrap();
        assert_eq!(one.running_now(), 2);
        assert_eq!(g.try_take(CpuClass::Av1, true, &h).err(), Some(Wait::Memory));
        // room left for x265, but not once the AV1 encodes may still take all of it
        let mut tight = h.clone();
        tight.available = 6 * GIB;
        assert!(!g.has_room(CpuClass::H265, true, &tight));
        one.note_memory(4 * GIB);
        two.note_memory(4 * GIB);
        assert!(g.has_room(CpuClass::H265, true, &tight));
        drop((one, two));
        assert_eq!(g.running(CpuClass::Av1), 0);
    }

    #[test]
    fn a_measured_peak_above_the_estimate_is_planned_with() {
        let g = CpuGate::new();
        let h = host(15 * GIB, 32);
        let t = g.try_take(CpuClass::H265, true, &h).unwrap();
        t.learn(3 * GIB);
        drop(t);
        assert_eq!(g.per_encode(CpuClass::H265, true, &h), 3 * GIB);
        assert_eq!(g.limit_for(CpuClass::H265, true, &h).at_once, 3);
        // the side cameras keep their own
        assert!(g.per_encode(CpuClass::H265, false, &h) < GIB);
    }

    #[test]
    fn the_classes() {
        assert_eq!(CpuClass::of("libsvtav1"), Some(CpuClass::Av1));
        assert_eq!(CpuClass::of("libaom-av1"), Some(CpuClass::Av1));
        assert_eq!(CpuClass::of("libx265"), Some(CpuClass::H265));
        assert_eq!(CpuClass::of("hevc_vaapi"), None);
        assert_eq!(CpuClass::of("av1_nvenc"), None);
    }
}
