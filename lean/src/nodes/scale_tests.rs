//! A load simulator (ignored: run by hand). The real job service (its job store, staging, saving
//! in place) converts clips on N simulated nodes, which speak the real node protocol over TLS on
//! loopback, each at an address of its own (127.0.x.y), paired through `Nodes::add`. A node takes
//! an upload, "encodes" it by waiting (no CPU) and answers with a small file. The nodes run in a
//! process of their own (this test binary again), so the threads, memory and CPU shown are the
//! main server's alone.
//!
//!   NODES=3 AT_ONCE=8 CLIPS=200 ENCODE_MS=5000 CLIP_BYTES=200000 \
//!     cargo test --release --locked --lib nodes::scale_tests::fleet -- --ignored --exact --nocapture
//!
//! MAX_SECONDS (60): a run that takes longer is stopped and reported as unfinished.
//! REAL_CHECKS=1: ffprobe, the telemetry, the verifier and the picture check are the real ones
//! (without it the check of a result is lanes_tests' FakeTools; reading, hashing, the job file and
//! the save are real either way).
//! TELEMETRY=1: each clip has the telemetry of a minute of a front camera in memory while it is in hand.
//! TRUSTED=1: the nodes are marked trusted (no picture check). CLIP_FILE=file.mp4: that clip for all.
//! TRANSPORT_ONLY=1: no job at all, only `Nodes::encode` for as many clips as a job would have in
//! hand (the uploads, polls and downloads): what that part can do alone.
//! OLD_NODES=1: the nodes do not know the request for all of a main's clips.
//! POLL_MS: how often a clip's state is asked of its node.
//! VANISH=10 VANISH_AT=15: that many of the nodes, spread over them, are gone 15 s after the job began
//! (0: before it begins) and do not come back. VANISH_HOW=dead: their connections are refused, as when
//! the program has ended; without it they take connections and never answer, as a machine that hangs.
//! The app's limits are as they are.

use super::ctx::NodesCtx;
use super::main_side::Nodes;
use super::serve::{serve_at, Handler, Server, HANDSHAKES};
use super::worker::{ReplyBody, WorkerReply, WorkerRequest, QUEUE};
use super::*;
use crate::converter::devices::{cpu_device, Discovery};
use crate::converter::error::CResult;
use crate::converter::planner::{Device, Planner, Selected};
use crate::converter::runtime::{Converter, RuntimeOptions};
use crate::converter::service::lanes::FromNodes;
use crate::converter::service::lanes_tests::{desktop_works, FakeProbe, FakeTools};
use crate::converter::service::tools::{Inspected, Tools, VerifyRequest};
use crate::converter::timeline::Timeline;
use crate::converter::verifier::Verdict;
use crate::core::db::Db;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

const GPU: &str = "pci:0000:03:00.0";
const CODE: &str = "ABCDEFGHJKLM";
const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

// ---- the nodes (in the child process)

struct SimJob {
    state: &'static str,
    queued: Instant,
    began: Instant,
    ended: Instant,
}
#[derive(Default)]
struct SimState {
    slots: i64,
    jobs: HashMap<String, SimJob>,
    waiting: VecDeque<String>,
    encoding: Vec<String>,
}
#[derive(Default)]
struct SimNode(Mutex<SimState>);

static ENCODING: AtomicUsize = AtomicUsize::new(0);
static ENCODING_PEAK: AtomicUsize = AtomicUsize::new(0);
/// total microseconds: waited at the node before the encode, encoded, finished until fetched,
/// finished until deleted; and how many
static NODE_TIMES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static REQUESTS: Mutex<Option<HashMap<&'static str, u64>>> = Mutex::new(None);

fn note(what: &'static str) {
    *REQUESTS.lock().unwrap().get_or_insert_with(HashMap::new).entry(what).or_default() += 1;
}

impl SimNode {
    /// Ends the encodes whose time is up and begins the next ones (as the worker's pump).
    fn pump(s: &mut SimState, encode: Duration) {
        let now = Instant::now();
        let mut i = 0;
        while i < s.encoding.len() {
            let over = match s.jobs.get_mut(&s.encoding[i]) {
                Some(j) if now - j.began < encode => false,
                Some(j) => {
                    (j.state, j.ended) = ("done", now);
                    NODE_TIMES[1].fetch_add((now - j.began).as_micros() as u64, Ordering::Relaxed);
                    true
                }
                None => true,
            };
            if over {
                s.encoding.swap_remove(i);
                ENCODING.fetch_sub(1, Ordering::SeqCst);
            } else {
                i += 1;
            }
        }
        while (s.encoding.len() as i64) < s.slots {
            let Some(id) = s.waiting.pop_front() else { break };
            let Some(j) = s.jobs.get_mut(&id) else { continue };
            (j.state, j.began) = ("encoding", now);
            NODE_TIMES[0].fetch_add((now - j.queued).as_micros() as u64, Ordering::Relaxed);
            s.encoding.push(id);
            ENCODING_PEAK.fetch_max(ENCODING.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        }
    }

    fn state_of(id: &str, j: &SimJob, encode: Duration) -> Value {
        let done = match j.state {
            "encoding" => (j.began.elapsed().as_secs_f64() / encode.as_secs_f64().max(0.001)).min(1.0),
            "done" => 1.0,
            _ => return json!({ "id": id, "state": j.state, "outTimeUs": null, "fps": null, "speed": null, "encoder": null, "error": null, "outputBytes": null }),
        };
        json!({ "id": id, "state": j.state, "outTimeUs": (done * 2e6) as i64, "fps": 180.5, "speed": 5.01, "encoder": "hevc_nvenc", "error": null, "outputBytes": null })
    }

    fn handle(&self, r: &mut WorkerRequest, name: &str, encode: Duration, result: &Path) -> WorkerReply {
        if r.path == "/node/v1/pair" {
            note("pair");
            let fp = cert_fingerprint(r.served_cert.unwrap()).unwrap();
            return WorkerReply::json(200, &json!({ "token": TOKEN, "name": name, "proof": hmac_hex(CODE, &pair_text::worker(&fp, TOKEN)) }));
        }
        if r.header("authorization") != Some(&format!("Bearer {TOKEN}")) {
            note("refused");
            return WorkerReply::json(401, &json!({ "error": "Not paired." }));
        }
        let no = |status: u16, e: &str| WorkerReply::json(status, &json!({ "error": e }));
        match (r.method, r.path) {
            ("GET", "/node/v1/info") => {
                note("info");
                let s = self.0.lock().unwrap();
                let running = s.jobs.values().filter(|j| j.state != "done").count();
                let device = |id: &str, kind: &str, name: &str, h265: &str, slots: i64, busy: usize, encoding: usize| json!({ "id": id, "kind": kind, "name": name,
                    "encoders": { "h265": h265, "av1": null }, "slots": slots, "busy": busy, "encoding": encoding, "capacity": slots + QUEUE });
                WorkerReply::json(200, &json!({ "name": name, "encoders": { "h265": "hevc_nvenc", "av1": null }, "slots": s.slots, "use": "gpu-cpu", "busy": running, "encoding": s.encoding.len(), "capacity": s.slots + QUEUE,
                    "power": { "totalW": 120.0, "todayWh": 100.0, "weekWh": 700.0 }, "defaultDevice": GPU, "cpuFallback": true,
                    "hardware": { "cpu": "Simulated CPU", "gpus": ["Simulated GPU"], "devices": [{ "id": GPU, "name": "Simulated GPU" }] },
                    "devices": [device(GPU, "nvidia", "Simulated GPU", "hevc_nvenc", s.slots, running, s.encoding.len()), device("cpu", "cpu", "CPU (software encoder)", "libx265", 1, 0, 0)] }))
            }
            ("POST", "/node/v1/slots") => {
                note("slots");
                let mut text = String::new();
                let _ = r.body.read_to_string(&mut text);
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let Some(n) = v["slots"][GPU].as_i64().or(v["slots"].as_i64()) else { return no(400, "slots") };
                let mut s = self.0.lock().unwrap();
                s.slots = n;
                Self::pump(&mut s, encode);
                WorkerReply::json(200, &json!({ "slots": { GPU: n } }))
            }
            ("POST", "/node/v1/jobs") => {
                note("upload");
                let id = hex(&random_bytes(16));
                let now = Instant::now();
                {
                    let mut s = self.0.lock().unwrap();
                    // (as worker.rs receive)
                    let (running, held) = (s.jobs.values().filter(|j| j.state != "done").count() as i64, s.jobs.len() as i64);
                    if running >= s.slots + QUEUE || held >= 2 * s.slots + QUEUE || held >= 64 {
                        note("upload answered busy");
                        return no(503, "All of this node's slots are busy.");
                    }
                    s.jobs.insert(id.clone(), SimJob { state: "receiving", queued: now, began: now, ended: now });
                }
                let length: u64 = r.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                let got = std::io::copy(&mut r.body, &mut std::io::sink()).unwrap_or(0);
                let mut s = self.0.lock().unwrap();
                if got != length {
                    s.jobs.remove(&id);
                    return no(400, "The clip did not arrive whole.");
                }
                if let Some(j) = s.jobs.get_mut(&id) {
                    (j.state, j.queued) = ("queued", Instant::now());
                }
                s.waiting.push_back(id.clone());
                Self::pump(&mut s, encode);
                WorkerReply::json(200, &json!({ "id": id }))
            }
            ("GET", "/node/v1/jobs") if env("OLD_NODES", 0) == 0 => {
                note("poll of all");
                let s = self.0.lock().unwrap();
                let list: Vec<Value> = r.header(super::follow::JOBS_HEADER).unwrap_or("").split(',').filter_map(|id| s.jobs.get(id).map(|j| Self::state_of(id, j, encode))).collect();
                WorkerReply::json(200, &json!({ "jobs": list }))
            }
            (m, p) => {
                let rest = p.strip_prefix("/node/v1/jobs/").unwrap_or("");
                let (id, output) = rest.strip_suffix("/output").map_or((rest, false), |x| (x, true));
                let mut s = self.0.lock().unwrap();
                let Some(j) = s.jobs.get(id) else { return no(404, "No such job.") };
                let (state, ended) = (j.state, j.ended);
                match (m, output) {
                    ("GET", false) => {
                        note("poll");
                        WorkerReply::json(200, &Self::state_of(id, j, encode))
                    }
                    ("GET", true) if state == "done" => {
                        note("download");
                        NODE_TIMES[2].fetch_add(ended.elapsed().as_micros() as u64, Ordering::Relaxed);
                        let f = std::fs::File::open(result).unwrap();
                        let len = f.metadata().unwrap().len();
                        let mut a = WorkerReply::json(200, &Value::Null);
                        a.headers = vec![("Content-Type".into(), "video/mp4".into()), ("Content-Length".into(), len.to_string()), ("Cache-Control".into(), "no-store".into())];
                        a.body = ReplyBody::File(f, len);
                        a
                    }
                    ("DELETE", false) => {
                        note("delete");
                        if state == "done" {
                            NODE_TIMES[3].fetch_add(ended.elapsed().as_micros() as u64, Ordering::Relaxed);
                            NODE_TIMES[4].fetch_add(1, Ordering::Relaxed);
                        }
                        s.jobs.remove(id);
                        Self::pump(&mut s, encode);
                        WorkerReply::json(200, &json!({ "ok": true }))
                    }
                    _ => no(409, "Not encoded yet."),
                }
            }
        }
    }
}

/// (cpu seconds: user and system) of this process
fn cpu_seconds() -> f64 {
    cpu_of(libc::RUSAGE_SELF)
}
fn cpu_of(who: libc::c_int) -> f64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(who, &mut u) };
    let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    s(u.ru_utime) + s(u.ru_stime)
}

/// CPU seconds the whole machine has used (all but idle and waiting for the disk)
fn machine_seconds() -> f64 {
    let t = std::fs::read_to_string("/proc/stat").unwrap();
    let v: Vec<f64> = t.lines().next().unwrap().split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
    (v[0] + v[1] + v[2] + v[5] + v[6]) / 100.0
}

fn status(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status").unwrap().lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0)
}

/// The nodes' process: started by `fleet`, not by hand.
#[test]
#[ignore]
fn nodes_process() {
    let Ok(dir) = std::env::var("SIM_DIR") else { return };
    let dir = PathBuf::from(dir);
    let encode = Duration::from_millis(env("ENCODE_MS", 5000));
    let (cert, key) = (std::fs::read(dir.join("tls/server.crt")).unwrap(), std::fs::read(dir.join("tls/server.key")).unwrap());
    let nodes: Vec<Arc<SimNode>> = (0..env("SIM_NODES", 1)).map(|_| Arc::new(SimNode(Mutex::new(SimState { slots: 2, ..Default::default() })))).collect();
    let mut servers: Vec<Server> = vec![];
    let mut at = vec![];
    for (i, n) in nodes.iter().enumerate().map(|(i, n)| (i + env("SIM_FIRST", 0) as usize, n)) {
        let (n, name, result) = (n.clone(), format!("node-{}", i + 1), dir.join("result.mp4"));
        let ip = format!("127.0.{}.{}", 1 + i / 250, 1 + i % 250);
        let handler: Handler = Arc::new(move |r| n.handle(r, &name, encode, &result));
        let s = serve_at(&ip, &cert, &key, 0, handler).unwrap();
        at.push(format!("{ip}:{}", s.port));
        servers.push(s);
    }
    std::fs::write(dir.join("nodes.tmp"), json!(at).to_string()).unwrap();
    std::fs::rename(dir.join("nodes.tmp"), dir.join("nodes.json")).unwrap();
    // by sampling: the samples, and summed the clips waiting at nodes, the nodes with a free place, the clips encoding
    let sampled = Arc::new([const { AtomicU64::new(0) }; 4]);
    let (s2, n2) = (sampled.clone(), nodes.clone());
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(10));
        let (mut waiting, mut short, mut encoding) = (0, 0, 0);
        for n in &n2 {
            let mut s = n.0.lock().unwrap();
            SimNode::pump(&mut s, encode);
            waiting += s.waiting.len();
            encoding += s.encoding.len();
            short += (s.encoding.len() < s.slots as usize) as usize;
        }
        s2[0].fetch_add(1, Ordering::Relaxed);
        s2[1].fetch_add(waiting as u64, Ordering::Relaxed);
        s2[2].fetch_add(short as u64, Ordering::Relaxed);
        s2[3].fetch_add(encoding as u64, Ordering::Relaxed);
    });
    let base = cpu_seconds();
    // a line on stdin: the figures now; its end: over
    for _ in std::io::stdin().lock().lines().map_while(Result::ok) {
        let ended = NODE_TIMES[4].load(Ordering::Relaxed).max(1) as f64;
        let mean = |i: usize| NODE_TIMES[i].load(Ordering::Relaxed) as f64 / ended / 1e6;
        let out = json!({ "peak": ENCODING_PEAK.load(Ordering::SeqCst), "samples": sampled.iter().map(|x| x.load(Ordering::Relaxed)).collect::<Vec<_>>(),
            "queueS": mean(0), "untilFetchedS": mean(2), "untilDeletedS": mean(3), "cpu": cpu_seconds() - base,
            "full": HANDSHAKES[0].load(Ordering::Relaxed), "resumed": HANDSHAKES[1].load(Ordering::Relaxed), "requests": REQUESTS.lock().unwrap().clone().unwrap_or_default() });
        std::fs::write(dir.join("stats.tmp"), out.to_string()).unwrap();
        std::fs::rename(dir.join("stats.tmp"), dir.join("stats.json")).unwrap();
    }
    std::process::exit(0);
}

struct NodesProcess {
    child: std::process::Child,
    dir: PathBuf,
}
impl NodesProcess {
    /// A process with `count` nodes, the first of them named by `first`; its files are in `dir`.
    fn start(dir: &Path, first: usize, count: usize) -> NodesProcess {
        let child = Command::new(std::env::current_exe().unwrap()).args(["nodes::scale_tests::nodes_process", "--ignored", "--exact", "--nocapture"])
            .env("SIM_DIR", dir).env("SIM_FIRST", first.to_string()).env("SIM_NODES", count.to_string())
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::inherit()).spawn().unwrap();
        NodesProcess { child, dir: dir.to_path_buf() }
    }
    fn addresses(&self) -> Vec<Value> {
        read_when_there(&self.dir.join("nodes.json")).as_array().unwrap().clone()
    }
    /// All its nodes are gone: they answer nothing any more, or (`dead`) refuse connections.
    fn vanish(&self, dead: bool) {
        unsafe { libc::kill(self.child.id() as i32, if dead { libc::SIGKILL } else { libc::SIGSTOP }) };
    }
    fn stats(&mut self) -> Value {
        let f = self.dir.join("stats.json");
        let _ = std::fs::remove_file(&f);
        self.child.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        read_when_there(&f)
    }
}
impl Drop for NodesProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn read_when_there(f: &Path) -> Value {
    for _ in 0..3000 {
        if let Ok(t) = std::fs::read_to_string(f) {
            return serde_json::from_str(&t).unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{f:?} never came");
}

// ---- the main server

/// The nodes' settings in a real manager.db, as core keeps them.
struct SimCtx(Db, PathBuf, Mutex<HashMap<String, usize>>);
impl NodesCtx for SimCtx {
    fn setting(&self, key: &str) -> Result<Option<Value>, String> {
        self.0.get(key).map_err(|e| e.to_string())
    }
    fn setting_text(&self, key: &str) -> Result<Option<String>, String> {
        self.0.get_text(key).map_err(|e| e.to_string())
    }
    fn set_setting(&self, key: &str, value: &Value) -> Result<(), String> {
        self.0.set(key, value).map_err(|e| e.to_string())
    }
    fn log(&self, _: super::ctx::Level, line: &str) {
        // (what went wrong, counted; the node's name left out)
        *self.2.lock().unwrap().entry(line.split_once(": ").map_or(line, |x| x.1).to_string()).or_default() += 1;
    }
    fn hostname(&self) -> String {
        "main-nas".into()
    }
    fn tls_available(&self) -> bool {
        true
    }
    fn data_path(&self) -> PathBuf {
        self.1.clone()
    }
}

/// lanes_tests' tools, with the original read in full for its timeline as the real ones do.
struct SimTools(FakeTools);
impl Tools for SimTools {
    fn inspect_video(&self, s: &str, c: &Arc<AtomicBool>) -> CResult<Inspected> {
        self.0.inspect_video(s, c)
    }
    fn read_timeline(&self, s: &str, c: &AtomicBool) -> CResult<Timeline> {
        std::fs::read(s)?;
        if env("TELEMETRY", 0) == 1 {
            static MINUTE: OnceLock<Timeline> = OnceLock::new();
            return Ok(MINUTE.get_or_init(|| crate::converter::timeline::tests::with_telemetry(2160)).clone());
        }
        self.0.read_timeline(s, c)
    }
    fn write_telemetry(&self, codec: &str, p: &str, t: &Timeline, c: &AtomicBool) -> CResult<()> {
        self.0.write_telemetry(codec, p, t, c)
    }
    fn verify(&self, r: &VerifyRequest) -> Verdict {
        self.0.verify(r)
    }
    fn select(&self, codec: &str) -> CResult<Selected> {
        self.0.select(codec)
    }
    fn select_cpu_fallback(&self, codec: &str) -> CResult<Selected> {
        self.0.select_cpu_fallback(codec)
    }
    fn select_for(&self, codec: &str, d: &Device) -> CResult<Selected> {
        self.0.select_for(codec, d)
    }
    fn ffmpeg_path(&self) -> &str {
        self.0.ffmpeg_path()
    }
}

fn ffmpeg(args: &[&str]) {
    let o = Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

/// An H.264 clip of `bytes` bytes (a `free` box makes up the rest).
fn a_clip(dir: &Path, bytes: usize) -> Vec<u8> {
    let p = dir.join("clip.mp4");
    ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=12:duration=2", "-c:v", "libx264", "-bf", "0", "-pix_fmt", "yuv420p", "-use_editlist", "0", "-movflags", "+faststart", &p.to_string_lossy()]);
    let mut b = std::fs::read(&p).unwrap();
    let rest = bytes.saturating_sub(b.len());
    if rest >= 8 {
        b.extend((rest as u32).to_be_bytes());
        b.extend(b"free");
        b.extend((8..rest).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
    }
    b
}

fn clip_name(i: usize) -> String {
    let s = i * 10;
    format!("2026-10-{:02}_{:02}-{:02}-{:02}-front.mp4", 1 + s / 86400, s / 3600 % 24, s / 60 % 60, s % 60)
}

/// The clips on their way at once the lines settled on, and the files open now.
fn at_once_now() {
    println!("  on their way at once, over all nodes: to the nodes {}, back {}; open files {}", super::transfers::uploads().limit(), super::transfers::downloads().limit(), std::fs::read_dir("/proc/self/fd").unwrap().count());
}

fn transport_only(dir: &Path, nodes: &Nodes, process: &mut NodesProcess, count: usize, at_once: usize, max_seconds: u64, encode_ms: u64) {
    let ids: Vec<String> = nodes.list().iter().filter(|d| d["deviceId"] == GPU).map(|d| d["id"].as_str().unwrap().to_string()).collect();
    for id in &ids {
        nodes.set_slots(id, &json!({ id.as_str(): at_once })).unwrap();
    }
    let ahead = QUEUE as usize;
    let (done, failed, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let before = process.stats();
    super::probe::on::turn_on();
    let (cpu0, machine0, t0) = (cpu_seconds(), machine_seconds(), Instant::now());
    let mut hands = vec![];
    for (n, id) in ids.iter().enumerate() {
        for h in 0..at_once + ahead {
            let (id, nodes, done, failed, stop, dir) = (id.clone(), nodes.clone(), done.clone(), failed.clone(), stop.clone(), dir.to_path_buf());
            hands.push(std::thread::spawn(move || {
                let target = dir.join(format!("out-{n}-{h}.mp4"));
                while !stop.load(Ordering::SeqCst) {
                    let r = super::main_side::EncodeRequest { device: id.clone(), source: dir.join("clip.mp4"), target: target.clone(), codec: "h265".into(), bitrate: Some(400_000.0), quality: None, hold_frames: 0, duration_us: Some(2e6), benchmark: false, cpu_too: true };
                    let ok = nodes.encode(r).is_ok_and(|c| c.wait().0 == Some(0));
                    let _ = std::fs::remove_file(&target);
                    if ok { done.fetch_add(1, Ordering::SeqCst) } else { failed.fetch_add(1, Ordering::SeqCst) };
                }
            }));
        }
    }
    let (mut threads, mut rss, mut third) = (0, 0, (0.0, 0));
    while t0.elapsed() < Duration::from_secs(max_seconds) {
        std::thread::sleep(Duration::from_millis(100));
        threads = threads.max(status("Threads:"));
        rss = rss.max(status("VmRSS:"));
        if third.0 == 0.0 && t0.elapsed().as_secs() >= max_seconds / 3 {
            third = (t0.elapsed().as_secs_f64(), done.load(Ordering::SeqCst));
        }
    }
    let (seconds, n) = (t0.elapsed().as_secs_f64(), done.load(Ordering::SeqCst));
    let (cpu, machine, after) = (cpu_seconds() - cpu0, machine_seconds() - machine0, process.stats());
    let nodes_cpu = after["cpu"].as_f64().unwrap() - before["cpu"].as_f64().unwrap();
    println!("TRANSPORT ONLY nodes {count} | at once {} | in hand {} | done {n} | failed {} | seconds {seconds:.1} | steady clips/s {:.1} | ideal {:.1} | most encoding {} | peak threads {threads} | peak RSS {} MB | CPU s {cpu:.1} | others' CPU s {:.1}, nodes' CPU s {nodes_cpu:.1} | handshakes full {} resumed {} | requests {}",
        count * at_once, hands.len(), failed.load(Ordering::SeqCst), (n - third.1) as f64 / (seconds - third.0), (count * at_once) as f64 * 1000.0 / encode_ms as f64, after["peak"], rss / 1024, machine - cpu - nodes_cpu, after["full"], after["resumed"], after["requests"]);
    super::probe::on::print();
    at_once_now();
    // (the clips in hand are left: the test's process ends)
    stop.store(true, Ordering::SeqCst);
}

#[test]
#[ignore]
fn fleet() {
    let (count, at_once, clips, encode_ms, clip_bytes) = (env("NODES", 1) as usize, env("AT_ONCE", 8) as usize, env("CLIPS", 100) as usize, env("ENCODE_MS", 5000), env("CLIP_BYTES", 200_000) as usize);
    let (max_seconds, real) = (env("MAX_SECONDS", 60), env("REAL_CHECKS", 0) == 1);
    let tmp = crate::converter::testutil::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    super::tests::certs(&dir, "tls");
    let clip = match std::env::var("CLIP_FILE") {
        Ok(f) => {
            std::fs::copy(&f, dir.join("clip.mp4")).unwrap();
            std::fs::read(f).unwrap()
        }
        Err(_) => a_clip(&dir, clip_bytes),
    };
    if real {
        ffmpeg(&["-i", &dir.join("clip.mp4").to_string_lossy(), "-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=none:bframes=0", "-b:v", if std::env::var("CLIP_FILE").is_ok() { "2500k" } else { "150k" }, "-tag:v", "hvc1", "-an", "-use_editlist", "0", &dir.join("result.mp4").to_string_lossy()]);
    } else {
        std::fs::write(dir.join("result.mp4"), &clip[..clip.len() / 4]).unwrap();
    }
    let result_bytes = std::fs::metadata(dir.join("result.mp4")).unwrap().len();
    // (those that will vanish are a process of their own)
    let gone = (env("VANISH", 0) as usize).min(count);
    let mut nodes_process = NodesProcess::start(&dir, 0, count - gone);
    let mut addresses = nodes_process.addresses();
    let vanishing = (gone > 0).then(|| {
        let d = dir.join("vanishing");
        std::fs::create_dir_all(d.join("tls")).unwrap();
        for f in ["tls/server.crt", "tls/server.key", "result.mp4"] {
            std::fs::copy(dir.join(f), d.join(f)).unwrap();
        }
        let p = NodesProcess::start(&d, count - gone, gone);
        for (i, a) in p.addresses().into_iter().enumerate() {
            addresses.insert(i * count / gone, a);
        }
        p
    });
    let (vanish_at, dead) = (Duration::from_secs(env("VANISH_AT", 15)), std::env::var("VANISH_HOW").is_ok_and(|v| v == "dead"));

    // the clips, an hour old
    let rc = dir.join("footage/RecentClips");
    std::fs::create_dir_all(&rc).unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    for i in 0..clips {
        let mut f = std::fs::File::create(rc.join(clip_name(i))).unwrap();
        f.write_all(&clip).unwrap();
        f.set_modified(old).unwrap();
    }
    // (their writes are not the job's)
    unsafe { libc::sync() };

    // the nodes, paired as the Nodes page does
    let ctx = Arc::new(SimCtx(Db::open(&dir.join("manager.db")).unwrap(), dir.clone(), Default::default()));
    let nodes = Nodes::new(ctx.clone(), Some("main-nas".into()), Some(env("POLL_MS", super::main_side::POLL_MS)));
    let t = Instant::now();
    for a in &addresses {
        nodes.add(a, &json!(CODE)).unwrap();
    }
    let paired = t.elapsed();
    if env("TRUSTED", 0) == 1 {
        for n in nodes.stored().unwrap() {
            nodes.set_trusted(n["id"].as_str().unwrap(), &json!(true)).unwrap();
        }
    }

    if env("TRANSPORT_ONLY", 0) == 1 {
        return transport_only(&dir, &nodes, &mut nodes_process, count, at_once, max_seconds, encode_ms);
    }
    for d in ["data", "temp"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let mut ro = RuntimeOptions::new(dir.join("data"), dir.join("temp"), "ffmpeg", "ffprobe");
    ro.nodes = Some(Arc::new(FromNodes(Arc::new(nodes.clone()))));
    ro.auto_timer = false;
    let mut disc = Discovery::new(None);
    disc.fixed = Some(Arc::new(|| vec![cpu_device()]));
    ro.discovery = Some(disc);
    let mut fake = None;
    if !real {
        let planner = Arc::new(Planner::new(Arc::new(FakeProbe { works: desktop_works(), calls: AtomicUsize::new(0), advertised: None }), "linux", "ffmpeg"));
        let tools = Arc::new(SimTools(FakeTools { planner: planner.clone(), ffmpeg: "ffmpeg".into(), verify_ok: true, registry: OnceLock::new(), verified: Mutex::new(vec![]), timeline: None, header_reads: Default::default(), header_takes: Duration::ZERO, outcome: None, broken_encodes: false }));
        ro.tools = Some(tools.clone());
        ro.encoders = Some(planner);
        ro.tune = Some(Box::new(|so| so.compare_picture = Some(Arc::new(|_: &str, _: &str, _: &Arc<AtomicBool>, _: Option<f64>| json!({ "ok": true })))));
        fake = Some(tools);
    }
    let conv = Converter::open(ro).unwrap();
    if let Some(t) = &fake {
        let _ = t.0.registry.set(conv.registry.clone());
    }
    conv.start().unwrap();
    // each clip's own phases, as the job says them when it is saved
    let done = Arc::new(AtomicUsize::new(0));
    let phases: Arc<Mutex<(HashMap<String, f64>, Vec<f64>)>> = Default::default();
    let (d2, p2) = (done.clone(), phases.clone());
    conv.service.subscribe(Arc::new(move |e: &crate::converter::service::Event| {
        if e["type"] == "item_timing" {
            d2.fetch_add(1, Ordering::SeqCst);
            let mut p = p2.lock().unwrap();
            for (k, v) in e["phases"].as_object().unwrap() {
                *p.0.entry(k.clone()).or_default() += v.as_f64().unwrap_or(0.0);
            }
            p.1.push(e["totalMs"].as_f64().unwrap_or(0.0));
        }
    }));
    let lanes: Vec<Value> = conv.service.0.o.remote_nodes.as_ref().unwrap().list().iter().filter(|d| d["deviceId"] == GPU).map(|d| json!({ "device": d["id"], "concurrency": at_once })).collect();
    assert_eq!(lanes.len(), count, "every node lists its GPU");
    let config = json!({ "sourceRoot": dir.join("footage"), "destinationRoot": null, "codec": "h265", "profileId": "custom", "bitrateKbps": 250, "networkMode": "direct", "outputMode": "replace",
        "includedGroups": ["RecentClips", "SavedClips", "SentryClips"], "groupOrder": ["SavedClips", "SentryClips", "RecentClips"], "replacementConfirmed": true, "concurrency": at_once * count, "lanes": lanes, "verifyMode": "quick" });

    let mut to_vanish = vanishing.as_ref();
    if vanish_at.is_zero() {
        to_vanish.take().into_iter().for_each(|p| p.vanish(dead));
    }
    let load = || std::fs::read_to_string("/proc/loadavg").unwrap().split(' ').next().unwrap().to_string();
    let load_before = load();
    let before = nodes_process.stats();
    super::probe::on::turn_on();
    let (cpu0, tools0, machine0, t0) = (cpu_seconds(), cpu_of(libc::RUSAGE_CHILDREN), machine_seconds(), Instant::now());
    let id = conv.service.start(&config).unwrap();
    let (mut threads, mut rss, mut finished) = (0, 0, false);
    // (memory mappings: the system has a limit of 65,530, and each thread's stack is one or two)
    let mut maps = 0;
    // clips done at the end of each second
    let mut each_second = vec![0usize];
    let over = |s: &Value| ["completed", "failed", "cancelled"].contains(&s["state"].as_str().unwrap_or(""));
    while t0.elapsed() < Duration::from_secs(max_seconds) {
        std::thread::sleep(Duration::from_millis(100));
        threads = threads.max(status("Threads:"));
        rss = rss.max(status("VmRSS:"));
        if t0.elapsed() >= vanish_at {
            to_vanish.take().into_iter().for_each(|p| p.vanish(dead));
        }
        while each_second.len() <= t0.elapsed().as_secs() as usize {
            each_second.push(done.load(Ordering::SeqCst));
            maps = maps.max(std::fs::read("/proc/self/maps").map_or(0, |b| b.iter().filter(|c| **c == b'\n').count()));
        }
        if done.load(Ordering::SeqCst) >= clips || t0.elapsed().as_millis() % 1000 < 100 {
            if over(&Value::Object(conv.service.get_snap(&id).unwrap().head().clone())) {
                finished = true;
                break;
            }
        }
    }
    let seconds = t0.elapsed().as_secs_f64();
    let (cpu, tools, machine) = (cpu_seconds() - cpu0, cpu_of(libc::RUSAGE_CHILDREN) - tools0, machine_seconds() - machine0);
    let after = nodes_process.stats();
    let load_after = load();
    let job = conv.service.get(&id).unwrap();
    let mut states: std::collections::BTreeMap<String, usize> = Default::default();
    for i in job["items"].as_array().unwrap() {
        *states.entry(format!("{}:{}", i["state"].as_str().unwrap_or(""), i["failure"]["code"].as_str().or(i["resultCode"].as_str()).unwrap_or(""))).or_default() += 1;
    }
    let converted: usize = states.iter().filter(|(k, _)| k.starts_with("completed")).map(|(_, n)| n).sum();
    let failed: usize = states.iter().filter(|(k, _)| k.starts_with("failed")).map(|(_, n)| n).sum();
    let f = |v: &Value, k: &str| v[k].as_f64().unwrap_or(0.0);
    let requests = |v: &Value| v["requests"].as_object().unwrap().values().filter_map(Value::as_u64).sum::<u64>();
    let ideal = (count * at_once) as f64 * 1000.0 / encode_ms as f64;
    let (nodes_cpu, made) = (f(&after, "cpu") - f(&before, "cpu"), requests(&after) - requests(&before));
    println!("RESULT nodes {count} | at once {} | done {converted} | failed {failed} | seconds {seconds:.1}{} | clips/s {:.1} | ideal {ideal:.1} | most encoding {} | peak threads {threads} | peak RSS {} MB | CPU s {cpu:.1} (its ffmpeg and ffprobe {tools:.1} more) | HTTP requests {made} | load {load_before} to {load_after}, others' CPU s {:.1}, nodes' CPU s {nodes_cpu:.1}",
        count * at_once, if finished { "" } else { " (NOT FINISHED, stopped)" }, converted as f64 / seconds, f(&after, "peak"), rss / 1024, machine - cpu - tools - nodes_cpu);
    let sampled = |i: usize| { let d = |i: usize| after["samples"][i].as_f64().unwrap() - before["samples"][i].as_f64().unwrap(); d(i) / d(0).max(1.0) };
    // between the first quarter and the end (or until 3/4 of the clips were done): without the start and the tail
    let to = each_second.iter().position(|n| *n * 4 >= clips * 3).unwrap_or(each_second.len() - 1);
    let from = to / 3;
    println!("  steady clips/s (s {from} to {to}): {:.1}; clips encoding on average {:.1} of {}; clips waiting at nodes {:.1}; nodes with a free place {:.1}", (each_second[to] - each_second[from]) as f64 / (to - from).max(1) as f64,
        sampled(3), count * at_once, sampled(1), sampled(2));
    if gone > 0 {
        println!("  {gone} nodes vanished {} s after the start ({}); what is said of nodes below, and most encoding, is of the {} others", vanish_at.as_secs(), if dead { "connections refused" } else { "no answer" }, count - gone);
    }
    println!("  most memory mappings {maps}");
    println!("  done each 5 s: {:?}; paired in {:.1} s; clips {clips} of {} bytes, result {result_bytes}", each_second.iter().step_by(5).collect::<Vec<_>>(), paired.as_secs_f64(), clip.len());
    println!("  a clip at its node (mean s): waited {:.2}, finished until fetched {:.2}, until deleted {:.2}; handshakes full {} resumed {}; requests {}", f(&after, "queueS"), f(&after, "untilFetchedS"), f(&after, "untilDeletedS"),
        f(&after, "full") - f(&before, "full"), f(&after, "resumed") - f(&before, "resumed"), after["requests"]);
    let p = phases.lock().unwrap();
    let n = p.1.len().max(1) as f64;
    let mut list: Vec<_> = p.0.iter().filter(|(_, v)| **v > 0.0).map(|(k, v)| (k.clone(), v / n / 1000.0)).collect();
    list.sort_by(|a, b| b.1.total_cmp(&a.1));
    println!("  a clip here (mean s, {:.2} in all): {}", p.1.iter().sum::<f64>() / n / 1000.0, list.iter().map(|(k, v)| format!("{k} {v:.3}")).collect::<Vec<_>>().join(", "));
    drop(p);
    super::probe::on::print();
    at_once_now();
    println!("  clips: {states:?}");
    let mut said: Vec<_> = ctx.2.lock().unwrap().clone().into_iter().collect();
    said.sort_by_key(|x| std::cmp::Reverse(x.1));
    println!("  the nodes' log: {:?}", said.iter().take(8).collect::<Vec<_>>());
    if !finished {
        let t = Instant::now();
        let _ = conv.service.cancel(&id);
        println!("  cancelled in {:.1} s", t.elapsed().as_secs_f64());
    }
    conv.shutdown();
    // every clip is there: as it was, or its result
    let job = conv.service.get(&id).unwrap();
    let converted = job["items"].as_array().unwrap().iter().filter(|i| i["state"] == "completed").count();
    let (mut originals, mut results, mut other) = (0, 0, 0);
    for i in 0..clips {
        match std::fs::read(rc.join(clip_name(i))) {
            Ok(b) if b == clip => originals += 1,
            Ok(b) if real && !b.is_empty() || b.len() as u64 == result_bytes => results += 1,
            _ => other += 1,
        }
    }
    println!("  on the disk: {results} converted (the job says {converted}), {originals} originals untouched, {other} neither");
    assert_eq!((results, other), (converted, 0), "no clip lost");
    drop(nodes_process);
}
