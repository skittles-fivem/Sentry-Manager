//! test/lanes.test.js (with test/fixtures/lanesHarness.js): which GPU each
//! clip encodes on, how many run at once per GPU, lanes changed live, the
//! decode tiers per GPU, and the runtime's device list. ffmpeg is a small
//! shell script the test controls (hold an encode, finish it, fail it); the
//! encoder planner is the real one over a fake probe runner.

use super::super::devices::{Discovery, Encoders, Registry};
use super::super::planner::{Device, Planner, Selected};
use super::super::process::{ProcResult, RunOptions, Runner};
use super::super::runtime::{Converter, RuntimeOptions};
use super::super::testutil::{tempdir, TempDir};
use super::tools::{Inspected, Tools, VerifyRequest};
use super::Service;
use crate::converter::error::{CError, CResult};
use crate::converter::timeline::Timeline;
use crate::converter::verifier::Verdict;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub fn arc() -> Value {
    json!({ "id": "pci:0000:03:00.0", "kind": "dri", "vendor": "intel", "name": "Intel Arc A380", "node": "/dev/dri/renderD129", "index": null, "pci": "0000:03:00.0" })
}
pub fn uhd() -> Value {
    json!({ "id": "pci:0000:00:02.0", "kind": "dri", "vendor": "intel", "name": "Intel UHD Graphics 770", "node": "/dev/dri/renderD128", "index": null, "pci": "0000:00:02.0" })
}
pub fn t400() -> Value {
    json!({ "id": "pci:0000:01:00.0", "kind": "nvidia", "vendor": "nvidia", "name": "NVIDIA T400", "node": null, "index": 0, "pci": "0000:01:00.0" })
}
pub fn cpu() -> Value {
    super::super::devices::cpu_device()
}
const MISSING: &str = "pci:0000:09:00.0";
const ADVERTISED: [&str; 8] = ["libx265", "libsvtav1", "hevc_nvenc", "av1_nvenc", "hevc_qsv", "av1_qsv", "hevc_vaapi", "av1_vaapi"];
const ARC_NODE: &str = "/dev/dri/renderD129";
const UHD_NODE: &str = "/dev/dri/renderD128";

/// gpuOf(args): a render node, an NVIDIA index or none
pub fn gpu_of(args: &[String]) -> Option<String> {
    let at = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
    if let Some(g) = at("-gpu") {
        return Some(format!("nvidia{g}"));
    }
    if let Some(d) = at("-init_hw_device") {
        if let Some(c) = d.split(',').find_map(|p| p.strip_prefix("child_device=")) {
            return Some(c.to_string());
        }
    }
    at("-vaapi_device")
}

pub type Works = Arc<dyn Fn(&str, &[String]) -> Option<bool> + Send + Sync>;

/// desktopWorks: QSV on the Arc and (H.265 only) on the UHD 770, also the
/// default GPU without device arguments; NVENC on the T400. No VA-API.
pub fn desktop_works() -> Works {
    Arc::new(|encoder: &str, args: &[String]| {
        if encoder.starts_with("lib") {
            return Some(true);
        }
        let gpu = gpu_of(args);
        if encoder.ends_with("_qsv") {
            if gpu.as_deref() == Some(ARC_NODE) {
                return Some(true);
            }
            if gpu.as_deref() == Some(UHD_NODE) || gpu.is_none() {
                return Some(encoder == "hevc_qsv");
            }
            return Some(false);
        }
        if encoder.ends_with("_nvenc") {
            return Some(gpu.as_deref() == Some("nvidia0"));
        }
        Some(false)
    })
}

/// The probe runner the planner uses (None from `works`: a timeout).
pub struct FakeProbe {
    pub works: Works,
    pub calls: AtomicUsize,
    /// what ffmpeg -encoders lists (ADVERTISED when None)
    pub advertised: Option<Vec<String>>,
}
impl Runner for FakeProbe {
    fn run(&self, _c: &str, args: &[String], _o: &RunOptions) -> Result<ProcResult, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if args.iter().any(|a| a == "-encoders") {
            let list: Vec<String> = self.advertised.clone().unwrap_or_else(|| ADVERTISED.iter().map(|s| s.to_string()).collect());
            return Ok(ProcResult { status: Some(0), stdout: list.iter().map(|n| format!(" V..... {n}  x")).collect::<Vec<_>>().join("\n"), ..Default::default() });
        }
        let enc = args.iter().position(|a| a == "-c:v").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
        Ok(match (self.works)(&enc, args) {
            None => ProcResult { status: None, timed_out: true, ..Default::default() },
            Some(true) => ProcResult { status: Some(0), ..Default::default() },
            Some(false) => ProcResult { status: Some(1), stderr: "not here".into(), ..Default::default() },
        })
    }
}

impl Runner for Arc<FakeProbe> {
    fn run(&self, c: &str, a: &[String], o: &RunOptions) -> Result<ProcResult, String> {
        (**self).run(c, a, o)
    }
}

fn sample_timeline() -> Timeline {
    static T: OnceLock<Timeline> = OnceLock::new();
    T.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("lean-lanes-clip-{}.mp4", std::process::id()));
        let r = std::process::Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=12:duration=0.5", "-c:v", "libx264", "-bf", "0", "-pix_fmt", "yuv420p", "-use_editlist", "0"]).arg(&d).output().unwrap();
        assert!(r.status.success());
        let t = crate::converter::timeline::extract(&fs::read(&d).unwrap()).unwrap();
        let _ = fs::remove_file(&d);
        t
    })
    .clone()
}

/// The service's tools: every clip H.264, every encode verified ok or not as
/// the test says (a clip that begins with "hevc" is H.265), the encoder chosen by the real planner.
pub struct FakeTools {
    pub planner: Arc<Planner<Arc<FakeProbe>>>,
    pub ffmpeg: String,
    pub verify_ok: bool,
    /// the snapshot registry a passing verdict records its snapshot in
    pub registry: OnceLock<Arc<crate::converter::snapshot::Registry>>,
    pub verified: Mutex<Vec<String>>,
    /// every clip's timeline (None: sample_timeline's)
    pub timeline: Option<Timeline>,
    /// the clips whose header was read while clips were searched for
    pub header_reads: Arc<Mutex<Vec<String>>>,
    pub header_takes: Duration,
    pub outcome: Option<Outcome>,
    /// every encode is a file that cannot be read
    pub broken_encodes: bool,
}
/// What the check says of the encodes of a clip: (its original, how many of it were checked before)
/// to (why it failed, its size); None: it passes.
pub type Outcome = Arc<dyn Fn(&str, usize) -> Option<(&'static str, u64)> + Send + Sync>;
impl Tools for FakeTools {
    fn inspect_video(&self, s: &str, _c: &Arc<AtomicBool>) -> CResult<Inspected> {
        // (a clip that cannot be read fails as ffprobe says it, without the share's error)
        let bytes = fs::read(s).map_err(|_| CError::code("VIDEO_INSPECTION_FAILED"))?;
        Ok(Inspected { codec: if bytes.starts_with(b"hevc") { "h265" } else { "h264" }.into(), duration_seconds: 2.0 })
    }
    fn read_timeline(&self, _s: &str, _c: &AtomicBool) -> CResult<Timeline> {
        Ok(self.timeline.clone().unwrap_or_else(sample_timeline))
    }
    fn write_telemetry(&self, _codec: &str, _p: &str, _t: &Timeline, _c: &AtomicBool) -> CResult<()> {
        if self.broken_encodes {
            return Err(CError::code("INVALID_MP4"));
        }
        Ok(())
    }
    fn verify(&self, _r: &VerifyRequest) -> Verdict {
        if let Some(outcome) = &self.outcome {
            let before = {
                let mut v = self.verified.lock().unwrap();
                let n = v.iter().filter(|x| *x == _r.source).count();
                v.push(_r.source.to_string());
                n
            };
            if let Some((reason, size)) = outcome(_r.source, before) {
                return Verdict { ok: false, reason: Some(reason), retryable: false, source_bytes: None, output_bytes: Some(size), details: json!({}), publication_artifact: None, same_seconds: false, same_frame_times: false };
            }
        }
        self.verified.lock().unwrap().push(_r.candidate.to_string());
        let fail = Verdict { ok: false, reason: Some("decode-failed"), retryable: false, source_bytes: None, output_bytes: None, details: json!({}), publication_artifact: None, same_seconds: false, same_frame_times: false };
        if !self.verify_ok || fs::read(_r.candidate).map_or(true, |b| b.is_empty() || b == b"bad") {
            return fail;
        }
        // a passing verdict: the candidate adopted into a snapshot, as the verifier does
        let bytes = fs::read(_r.candidate).unwrap();
        let sha = crate::converter::tesla_sei::hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes));
        let Some(reg) = self.registry.get() else { return fail };
        let Ok(mut snap) = reg.create(&bytes, &sha, Some(Path::new(_r.candidate)), true) else { return fail };
        if snap.transfer().is_err() {
            return fail;
        }
        let artifact = crate::converter::snapshot::Artifact { path: snap.path.to_string_lossy().into_owned(), token: snap.token.clone(), sha256: sha, size: bytes.len() as u64 };
        Verdict { ok: true, reason: None, retryable: false, source_bytes: Some(4000), output_bytes: Some(bytes.len() as u64), details: json!({}), publication_artifact: Some(artifact), same_seconds: false, same_frame_times: false }
    }
    fn select(&self, codec: &str) -> CResult<Selected> {
        match self.planner.select(codec, true) {
            Ok(Some(s)) => Ok(s),
            Ok(None) => self.select_cpu_fallback(codec),
            Err(e) => Err(CError::new("ENCODER_UNAVAILABLE", e)),
        }
    }
    fn select_cpu_fallback(&self, codec: &str) -> CResult<Selected> {
        self.planner.select_cpu_fallback(codec).map_err(|e| CError::new("ENCODER_UNAVAILABLE", e))
    }
    fn select_for(&self, codec: &str, d: &Device) -> CResult<Selected> {
        match self.planner.select_for(codec, d, true) {
            Ok(Some(s)) => Ok(s),
            Ok(None) => self.select_cpu_fallback(codec),
            Err(e) => Err(CError::new("ENCODER_UNAVAILABLE", e)),
        }
    }
    fn read_video_codec(&self, source: &str, size: u64, cancel: &AtomicBool) -> std::io::Result<Option<String>> {
        self.header_reads.lock().unwrap().push(source.to_string());
        std::thread::sleep(self.header_takes);
        if fs::read(source)?.starts_with(b"hvc1") {
            return Ok(Some("h265".into()));
        }
        let o = crate::converter::mp4_header::ReadOptions { size: Some(size), cancel: Some(cancel), ..Default::default() };
        Ok(crate::converter::mp4_header::read_mp4_video_codec(Path::new(source), &o)?.map(str::to_string))
    }
    fn ffmpeg_path(&self) -> &str {
        &self.ffmpeg
    }
}

const SCRIPT: &str = r#"#!/bin/sh
CTL="$(dirname "$0")"
for last; do :; done
printf '%s\n' "$@" > "$CTL/spawned/$$.tmp" && mv "$CTL/spawned/$$.tmp" "$CTL/spawned/$$"
trap 'touch "$CTL/done/$$"; exit 143' TERM
if [ -e "$CTL/hold" ]; then
  while [ ! -e "$CTL/release/$$" ] && [ ! -e "$CTL/release-all" ]; do sleep 0.01; done
fi
code=0
if [ -e "$CTL/fail-if" ]; then
  pat="$(cat "$CTL/fail-if")"
  case "$*" in *"$pat"*) code=1 ;; esac
fi
printf 'fps=100\nprogress=end\n'
[ "$code" = 0 ] && printf 'encoded' > "$last"
touch "$CTL/done/$$"
exit $code
"#;

pub struct Spawned {
    pub pid: String,
    pub args: Vec<String>,
    pub gpu: Option<String>,
}

pub struct Harness {
    pub dir: TempDir,
    pub conv: Converter,
    pub ctl: PathBuf,
    pub probe: Arc<FakeProbe>,
    pub resolved: Arc<Mutex<Vec<String>>>,
    pub header_reads: Arc<Mutex<Vec<String>>>,
}

pub struct HarnessOptions {
    pub clips: usize,
    pub devices: Vec<Value>,
    pub works: Works,
    pub hold: bool,
    pub default_device: Option<Option<String>>,
    pub verify_ok: bool,
    pub nodes: Option<Arc<dyn super::lanes::NodeLanes>>,
    pub compare: Option<Arc<dyn Fn(&str, &str, &Arc<AtomicBool>, Option<f64>) -> Value + Send + Sync>>,
    pub hold_discovered: Option<Arc<dyn Fn(&Value, &Value) -> bool + Send + Sync>>,
    pub timeline: Option<Timeline>,
    /// while set, every node is listed as one that cannot be reached
    pub nodes_away: Option<Arc<AtomicBool>>,
    /// while set, no node is listed (removed)
    pub nodes_removed: Option<Arc<AtomicBool>>,
    /// while set, a node is listed as one that has not tested its GPU yet
    pub untested: Option<Arc<AtomicBool>>,
    /// the nodes that cannot be reached now, by id
    pub away: Arc<Mutex<Vec<String>>>,
    /// the nodes that are there and cannot encode the codec now, by id
    pub unable: Arc<Mutex<Vec<String>>>,
    /// the free space beside the originals
    pub free_space: Option<u64>,
    /// the same, while it changes
    pub beside_free: Option<Arc<AtomicU64>>,
    /// the same, by the folder
    pub beside_of: Option<Arc<dyn Fn(&Path) -> u64 + Send + Sync>>,
    pub clip_limit: Option<usize>,
    pub known_codecs: Option<super::KnownCodecs>,
    pub footage_list: Option<super::FootageList>,
    pub protection: Option<super::Protection>,
    pub outcome: Option<Outcome>,
    pub broken_encodes: bool,
    /// how long each header read of the search takes
    pub header_takes: Duration,
    pub hooks: Option<Arc<dyn super::super::jobstore::StoreHooks>>,
    /// the server's CPUs and memory, and the free bytes of its temp disk (None: enough of each)
    pub host: Option<super::cpu_gate::Host>,
    pub temp_free: Option<u64>,
    /// temp folder and originals on one disk with this much free at first, and 4000 bytes less for
    /// each file the converter has on it
    pub one_disk: Option<u64>,
    /// the workers all jobs may have at once (None: this machine's)
    pub most_workers: Option<usize>,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        HarnessOptions { clips: 6, devices: vec![arc(), uhd(), cpu()], works: desktop_works(), hold: true, default_device: None, verify_ok: false, nodes: None, compare: None, hold_discovered: None, timeline: None, nodes_away: None, nodes_removed: None, untested: None, away: Default::default(), unable: Default::default(), free_space: None, beside_free: None, beside_of: None, clip_limit: None, known_codecs: None, header_takes: Duration::ZERO, footage_list: None, protection: None, outcome: None, broken_encodes: false, hooks: None, host: None, temp_free: None, one_disk: None, most_workers: None }
    }
}

fn clip_name(i: usize) -> String {
    format!("2026-10-20_07-{:02}-{:02}-front.mp4", 10 + i / 60, i % 60)
}

/// The files in `dir` and the folders in it whose name begins so.
fn files_in(dir: &Path, begins: &str) -> u64 {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|e| match e.file_type() {
        Ok(t) if t.is_dir() => files_in(&e.path(), begins),
        Ok(t) if t.is_file() => e.file_name().to_string_lossy().starts_with(begins) as u64,
        _ => 0,
    }).sum()
}

impl Harness {
    pub fn new(o: HarnessOptions) -> Harness {
        let dir = tempdir().unwrap();
        let ctl = dir.path().join("ctl");
        for d in ["spawned", "done", "release"] {
            fs::create_dir_all(ctl.join(d)).unwrap();
        }
        let ffmpeg = ctl.join("ffmpeg");
        fs::write(&ffmpeg, SCRIPT).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();
        if o.hold {
            fs::write(ctl.join("hold"), "").unwrap();
        }
        let rc = dir.path().join("footage/RecentClips");
        fs::create_dir_all(&rc).unwrap();
        for i in 0..o.clips {
            fs::write(rc.join(clip_name(i)), vec![0u8; 4000]).unwrap();
        }
        for d in ["data", "temp", "out"] {
            fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let probe = Arc::new(FakeProbe { works: o.works.clone(), calls: AtomicUsize::new(0), advertised: None });
        let planner = Arc::new(Planner::new(probe.clone(), "linux", "ffmpeg"));
        let header_reads = Arc::new(Mutex::new(vec![]));
        let tools = Arc::new(FakeTools { planner: planner.clone(), ffmpeg: ffmpeg.to_string_lossy().to_string(), verify_ok: o.verify_ok, registry: OnceLock::new(), verified: Mutex::new(vec![]), timeline: o.timeline.clone(), header_reads: header_reads.clone(), header_takes: o.header_takes, outcome: o.outcome.clone(), broken_encodes: o.broken_encodes });
        let tools2 = tools.clone();
        let devices = o.devices.clone();
        let resolved = Arc::new(Mutex::new(vec![]));
        let r2 = resolved.clone();
        let default = o.default_device.clone().unwrap_or_else(|| devices.iter().any(|d| d["id"] == uhd()["id"]).then(|| uhd()["id"].as_str().unwrap().to_string()));
        let dev2 = devices.clone();
        let mut ro = RuntimeOptions::new(dir.path().join("data"), dir.path().join("temp"), &ffmpeg.to_string_lossy(), "ffprobe");
        ro.tools = Some(tools);
        ro.encoders = Some(planner);
        ro.hold_discovered = o.hold_discovered.clone();
        ro.known_codecs = o.known_codecs.clone();
        ro.footage_list = o.footage_list.clone();
        ro.protection = o.protection.clone();
        ro.hooks = o.hooks.clone();
        let mut disc = Discovery::new(None);
        let dev3 = devices.clone();
        disc.fixed = Some(Arc::new(move || dev3.clone()));
        ro.discovery = Some(disc);
        let (nodes, compare) = (o.nodes.clone(), o.compare.clone());
        if let Some(free) = o.free_space {
            ro.replacement_free_space = Some(Box::new(move |_| Ok(free)));
        }
        if let Some(free) = o.beside_free.clone() {
            ro.replacement_free_space = Some(Box::new(move |_| Ok(free.load(Ordering::SeqCst))));
        }
        if let Some(free) = o.beside_of.clone() {
            ro.replacement_free_space = Some(Box::new(move |dir| Ok(free(dir))));
        }
        let one_disk = o.one_disk.map(|free| {
            let (temp, clips) = (dir.path().join("temp"), rc.clone());
            Arc::new(move || free.saturating_sub(4000 * (files_in(&temp, "") + files_in(&clips, "TEMP-"))))
        });
        if let Some(free) = one_disk.clone() {
            ro.replacement_free_space = Some(Box::new(move |_| Ok(free())));
        }
        let (away, removed, untested, clip_limit, gone) = (o.nodes_away.clone(), o.nodes_removed.clone(), o.untested.clone(), o.clip_limit, o.away.clone());
        let unable = o.unable.clone();
        let (host, temp_free, most_workers) = (o.host.clone(), o.temp_free, o.most_workers);
        ro.tune = Some(Box::new(move |so| {
            if let Some(n) = nodes {
                let n2 = n.clone();
                so.set_node_slots = Some(Arc::new(move |id: &str, s: &Value| n2.set_slots(id, s)));
                so.remote_nodes = Some(n);
            }
            so.compare_picture = compare;
            so.resolve_device = Some(Arc::new(move |id: &str| {
                r2.lock().unwrap().push(id.to_string());
                let mut d = dev2.iter().find(|d| d["id"] == id).cloned()?;
                if d["kind"] == "node" && removed.as_ref().is_some_and(|r| r.load(Ordering::SeqCst)) {
                    return None;
                }
                if d["kind"] == "node" && (away.as_ref().is_some_and(|a| a.load(Ordering::SeqCst)) || gone.lock().unwrap().iter().any(|g| g == id)) {
                    d["encoders"] = Value::Null;
                    d["online"] = json!(false);
                } else if d["kind"] == "node" && unable.lock().unwrap().iter().any(|g| g == id) {
                    d["encoders"] = json!({ "h265": null, "av1": null });
                } else if d["kind"] == "node" && untested.as_ref().is_some_and(|u| u.load(Ordering::SeqCst)) {
                    d["encoders"] = json!({});
                }
                Some(d)
            }));
            if let Some(n) = clip_limit {
                so.job_clip_limit = n;
            }
            // (a share or node that comes back is seen soon)
            so.backoff_initial_ms = 50;
            so.backoff_max_ms = 200;
            so.default_device = Some(Arc::new(move |_c: &str| default.clone()));
            so.encode_stall_ms = 60_000;
            so.node_test_wait_ms = 1_500;
            // (the lanes run as many CPU encodes at once as set, on any machine)
            let host = host.unwrap_or_else(super::cpu_gate::roomy_host);
            so.read_host = Arc::new(move || host.clone());
            if let Some(free) = temp_free {
                so.temp_free = Arc::new(move |_| Ok(free));
            }
            if let Some(free) = one_disk {
                so.temp_free = Arc::new(move |_| Ok(free()));
            }
            so.most_workers = most_workers.unwrap_or(so.most_workers);
        }));
        let conv = Converter::open(ro).unwrap();
        let _ = tools2.registry.set(conv.registry.clone());
        conv.start().unwrap();
        Harness { dir, conv, ctl, probe, resolved, header_reads }
    }

    pub fn service(&self) -> &Service {
        &self.conv.service
    }

    pub fn config(&self, over: Value) -> Value {
        let mut c = json!({
            "sourceRoot": self.dir.path().join("footage"), "destinationRoot": self.dir.path().join("out"),
            "codec": "h265", "profileId": "custom", "bitrateKbps": 250, "networkMode": "direct", "outputMode": "separate",
            "includedGroups": ["RecentClips", "SavedClips", "SentryClips"], "groupOrder": ["SavedClips", "SentryClips", "RecentClips"],
            "replacementConfirmed": false, "concurrency": 1, "verifyMode": "quick"
        });
        for (k, v) in over.as_object().unwrap() {
            c[k] = v.clone();
        }
        c
    }

    /// every encode started (the script's own records)
    pub fn spawned(&self) -> Vec<Spawned> {
        let mut out: Vec<Spawned> = fs::read_dir(self.ctl.join("spawned"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.ends_with(".tmp"))
            .filter_map(|pid| {
                let text = fs::read_to_string(self.ctl.join("spawned").join(&pid)).ok()?;
                let args: Vec<String> = text.lines().map(str::to_string).collect();
                Some(Spawned { gpu: gpu_of(&args), pid, args })
            })
            .collect();
        out.sort_by_key(|s| fs::metadata(self.ctl.join("spawned").join(&s.pid)).and_then(|m| m.modified()).ok());
        out
    }

    pub fn held(&self) -> Vec<Spawned> {
        self.spawned().into_iter().filter(|s| !self.ctl.join("done").join(&s.pid).exists()).collect()
    }

    pub fn finish(&self, s: &Spawned) {
        fs::write(self.ctl.join("release").join(&s.pid), "").unwrap();
    }

    pub fn finish_all(&self) {
        for s in self.held() {
            self.finish(&s);
        }
    }

    /// encodes running now, per lane (device id, or 'default')
    pub fn running(&self) -> HashMap<String, usize> {
        let mut m = HashMap::new();
        for live in self.service().active_encodes() {
            let k = live["deviceId"].as_str().unwrap_or("default").to_string();
            *m.entry(k).or_insert(0) += 1;
        }
        m
    }

    pub fn finish_job(&self, id: &str) -> Value {
        fs::write(self.ctl.join("release-all"), "").unwrap();
        self.service().when_idle(id).unwrap();
        let _ = fs::remove_file(self.ctl.join("release-all"));
        self.service().get(id).unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::write(self.ctl.join("release-all"), "");
        if let Ok(list) = self.conv.service.list() {
            for j in list {
                if !["completed", "failed", "cancelled"].contains(&j["state"].as_str().unwrap_or("")) {
                    let _ = self.conv.service.cancel(j["id"].as_str().unwrap_or(""));
                }
            }
        }
        self.conv.shutdown();
        // (a job thread's last write may land after when_idle: let it, then remove the folder)
        std::thread::sleep(Duration::from_millis(300));
        let _ = fs::remove_dir_all(self.dir.path());
    }
}

pub fn until(f: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn counts(pairs: &[(&str, usize)]) -> HashMap<String, usize> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

/// `n` encodes held here and the service listing `want`. Waits for both: a child marks itself held
/// before the service lists it, and the service lists a clip before its child is held.
fn settled(h: &Harness, n: usize, want: &HashMap<String, usize>) -> bool {
    until(|| h.held().len() == n && h.running() == *want)
}

/// None of these released encodes is held any more.
fn gone(h: &Harness, pids: &[String]) -> bool {
    h.held().iter().all(|s| !pids.contains(&s.pid))
}

/// Releases every held encode and returns their pids.
fn release_all_held(h: &Harness) -> Vec<String> {
    h.held()
        .into_iter()
        .map(|s| {
            h.finish(&s);
            s.pid
        })
        .collect()
}

fn id_of(v: Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn every_clip_encoded(h: &Harness, job: &Value, n: usize) {
    assert_eq!(job["items"].as_array().unwrap().len(), n);
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["state"] != "queued" && i["state"] != "processing"), "{job}");
    let _ = h;
}

fn ok_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg").arg("-version").output().is_ok_and(|o| o.status.success())
}

#[test]
fn each_lane_gets_its_own_workers_on_its_own_gpu() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 12, ..Default::default() });
    let (a, u) = (id_of(arc()), id_of(uhd()));
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": a, "concurrency": 3 }, { "device": u, "concurrency": 1 }] }))).unwrap();
    let want = counts(&[(&a, 3), (&u, 1)]);
    assert!(settled(&h, 4, &want), "four encodes at once: {:?}", h.running());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.held().len(), 4);
    assert_eq!(h.running(), want);
    let held = h.held();
    let on_arc: Vec<&Spawned> = held.iter().filter(|s| s.gpu.as_deref() == Some(ARC_NODE)).collect();
    assert_eq!(on_arc.len(), 3);
    assert_eq!(held.iter().filter(|s| s.gpu.as_deref() == Some(UHD_NODE)).count(), 1);
    let args = &on_arc[0].args;
    let i = args.iter().position(|x| x == "-init_hw_device").unwrap();
    let j = args.iter().position(|x| x == "-c:v").unwrap();
    assert_eq!(&args[i..j + 2], &["-init_hw_device", "qsv=qsvenc:hw_any,child_device=/dev/dri/renderD129", "-c:v", "hevc_qsv"]);
    assert_eq!(&args[5..9], &["-hwaccel", "vaapi", "-hwaccel_device", "/dev/dri/renderD129"], "decoded on the same GPU");
    let live = h.service().active_encodes();
    assert!(live.iter().filter(|e| e["deviceId"] == a.as_str()).all(|e| e["device"] == ARC_NODE && e["encoder"] == "hevc_qsv" && e["decode"] == "gpu"));
    assert!(live.iter().filter(|e| e["deviceId"] == u.as_str()).all(|e| e["device"] == UHD_NODE));
    assert_eq!(h.service().get(&id).unwrap()["config"]["concurrency"], 4);
    assert_eq!(h.service().set_concurrency(&id, &json!(0)).unwrap_err().code.as_deref(), Some("INVALID_CONCURRENCY"));
    assert_eq!(h.service().set_lanes(&id, &json!([{ "device": "/dev/dri/renderD128", "concurrency": 1 }])).unwrap_err().code.as_deref(), Some("INVALID_LANES"));
    let done = h.finish_job(&id);
    assert_eq!(done["state"], "completed");
    every_clip_encoded(&h, &done, 12);
    assert_eq!(h.service().set_lanes(&id, &json!([{ "device": a, "concurrency": 1 }])).unwrap_err().code.as_deref(), Some("JOB_NOT_ACTIVE"));
}

#[test]
fn lanes_change_live_higher_starts_now_removed_finishes_first() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 24, ..Default::default() });
    let (a, u) = (id_of(arc()), id_of(uhd()));
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": a, "concurrency": 1 }, { "device": u, "concurrency": 1 }] }))).unwrap();
    assert!(until(|| h.held().len() == 2));
    let job = h.service().set_lanes(&id, &json!([{ "device": a, "concurrency": 3 }, { "device": u, "concurrency": 1 }])).unwrap();
    assert_eq!(job["config"]["concurrency"], 4);
    assert!(settled(&h, 4, &counts(&[(&a, 3), (&u, 1)])), "{:?}", h.running());
    let job = h.service().set_lanes(&id, &json!([{ "device": a, "concurrency": 0 }, { "device": u, "concurrency": 2 }])).unwrap();
    assert_eq!(job["config"]["lanes"], json!([{ "device": u, "concurrency": 2 }]));
    assert_eq!(job["config"]["concurrency"], 2);
    assert!(settled(&h, 5, &counts(&[(&a, 3), (&u, 2)])), "{:?}", h.running());
    let arc_encodes = h.spawned().iter().filter(|s| s.gpu.as_deref() == Some(ARC_NODE)).count();
    let released = release_all_held(&h);
    assert!(until(|| gone(&h, &released) && h.held().len() == 2 && h.running() == counts(&[(&u, 2)])), "{:?}", h.running());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.running(), counts(&[(&u, 2)]), "only the UHD converts now");
    assert_eq!(h.spawned().iter().filter(|s| s.gpu.as_deref() == Some(ARC_NODE)).count(), arc_encodes, "the Arc took no new clip");
    h.service().set_lanes(&id, &json!([{ "device": u, "concurrency": 1 }])).unwrap();
    let released = release_all_held(&h);
    assert!(until(|| gone(&h, &released) && h.held().len() == 1 && h.running() == counts(&[(&u, 1)])), "{:?}", h.running());
    // (the worker that stays takes the next clip; the other retires)
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(30));
        assert!(h.held().len() <= 1, "never two at once on the UHD now");
    }
    assert!(until(|| h.held().len() == 1));
    let done = h.finish_job(&id);
    assert_eq!(done["state"], "completed");
    every_clip_encoded(&h, &done, 24);
    assert_eq!(done["config"]["lanes"], json!([{ "device": u, "concurrency": 1 }]));
}

#[test]
fn set_lanes_on_a_job_without_lanes_and_the_default_gpu_never_runs_more_than_set() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 12, ..Default::default() });
    let (a, u) = (id_of(arc()), id_of(uhd()));
    let id = h.service().start(&h.config(json!({ "concurrency": 2 }))).unwrap();
    assert!(settled(&h, 2, &counts(&[("default", 2)])), "{:?}", h.running());
    assert!(h.held().iter().all(|s| s.gpu.is_none() && !s.args.iter().any(|x| x == "-init_hw_device")), "the default path names no GPU");
    assert_eq!(h.service().set_lanes(&id, &json!([{ "device": a, "concurrency": 0 }])).unwrap_err().code.as_deref(), Some("INVALID_LANES"));
    h.service().set_lanes(&id, &json!([{ "device": a, "concurrency": 2 }])).unwrap();
    assert!(settled(&h, 4, &counts(&[("default", 2), (&a, 2)])), "{:?}", h.running());
    let released = release_all_held(&h);
    assert!(until(|| gone(&h, &released) && h.running() == counts(&[(&a, 2)]) && h.held().len() == 2), "{:?}", h.running());
    let done = h.finish_job(&id);
    assert_eq!(done["state"], "completed");
    assert_eq!(done["config"]["lanes"], json!([{ "device": a, "concurrency": 2 }]));

    // lanes for the GPU a job without lanes runs on
    let h = Harness::new(HarnessOptions { clips: 20, ..Default::default() });
    let on_uhd = || h.held().iter().filter(|s| s.gpu.is_none() || s.gpu.as_deref() == Some(UHD_NODE)).count();
    let id = h.service().start(&h.config(json!({ "concurrency": 3 }))).unwrap();
    assert!(settled(&h, 3, &counts(&[("default", 3)])), "{:?}", h.running());
    h.service().set_lanes(&id, &json!([{ "device": u, "concurrency": 3 }, { "device": a, "concurrency": 1 }])).unwrap();
    let want = counts(&[("default", 3), (&a, 1)]);
    assert!(settled(&h, 4, &want), "the Arc starts at once: {:?}", h.running());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.running(), want);
    assert_eq!(on_uhd(), 3);
    let held_on = |gpu: Option<&str>| h.held().iter().filter(|s| s.gpu.as_deref() == gpu).count();
    for lane in 1..=3 {
        let old = h.held().into_iter().find(|s| s.gpu.is_none()).unwrap();
        h.finish(&old);
        let mut want = counts(&[(&u, lane), (&a, 1)]);
        if lane < 3 {
            want.insert("default".into(), 3 - lane);
        }
        // (the released encode gone and its slot taken on the UHD lane, as held here and as the service lists it)
        assert!(
            until(|| gone(&h, &[old.pid.clone()]) && held_on(Some(UHD_NODE)) == lane && held_on(None) == 3 - lane && h.running() == want),
            "{lane} on the UHD lane: {:?}",
            h.running()
        );
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(on_uhd(), 3, "never more than 3 on the UHD");
        assert_eq!(h.running(), want);
    }
    assert_eq!(h.finish_job(&id)["state"], "completed");
}

#[test]
fn one_number_for_a_job_with_lanes() {
    if !ok_ffmpeg() {
        return;
    }
    let (a, u, t) = (id_of(arc()), id_of(uhd()), id_of(t400()));
    // the T400 is gone: the Arc's lane gets the number
    let h = Harness::new(HarnessOptions { clips: 12, ..Default::default() });
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": a, "concurrency": 2 }, { "device": t, "concurrency": 2 }] }))).unwrap();
    assert!(until(|| h.held().len() == 2));
    let job = h.service().set_concurrency(&id, &json!(3)).unwrap();
    assert_eq!(job["config"]["lanes"], json!([{ "device": a, "concurrency": 3 }]));
    assert_eq!(job["config"]["concurrency"], 3);
    assert!(settled(&h, 3, &counts(&[(&a, 3)])), "{:?}", h.running());
    assert_eq!(h.finish_job(&id)["state"], "completed");
    drop(h);
    // both GPUs here: no lanes, the UHD (the default GPU) never runs more than 2
    let two = Harness::new(HarnessOptions { clips: 12, ..Default::default() });
    let id = two.service().start(&two.config(json!({ "lanes": [{ "device": u, "concurrency": 1 }, { "device": a, "concurrency": 2 }] }))).unwrap();
    assert!(until(|| two.held().len() == 3));
    let job = two.service().set_concurrency(&id, &json!(2)).unwrap();
    assert!(job["config"].get("lanes").is_none());
    assert_eq!(job["config"]["concurrency"], 2);
    let want = counts(&[(&u, 1), (&a, 2), ("default", 1)]);
    assert!(settled(&two, 4, &want), "{:?}", two.running());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(two.running(), want);
    for s in two.held().into_iter().filter(|s| s.gpu.is_some()) {
        two.finish(&s);
    }
    assert!(until(|| two.running() == counts(&[("default", 2)])), "{:?}", two.running());
    let done = two.finish_job(&id);
    assert_eq!(done["state"], "completed");
    assert!(done["config"].get("lanes").is_none());
}

#[test]
fn a_lane_whose_gpu_is_missing_is_skipped_and_with_none_found_the_job_runs_as_before() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 8, devices: vec![arc(), cpu()], ..Default::default() });
    let a = id_of(arc());
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": a, "concurrency": 1 }, { "device": MISSING, "concurrency": 3 }] }))).unwrap();
    assert!(settled(&h, 1, &counts(&[(&a, 1)])), "{:?}", h.running());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.running(), counts(&[(&a, 1)]));
    assert_eq!(h.service().get(&id).unwrap()["config"]["concurrency"], 4);
    assert_eq!(h.service().slots_of(&id), Some(1));
    assert_eq!(h.service().slots_of("no-such-job"), None);
    h.service().set_lanes(&id, &json!([{ "device": MISSING, "concurrency": 2 }])).unwrap();
    for s in h.held() {
        h.finish(&s);
    }
    assert!(until(|| h.held().len() == 2 && h.running() == counts(&[("default", 2)])), "{:?}", h.running());
    assert_eq!(h.service().slots_of(&id), Some(2));
    assert!(h.held().iter().all(|s| s.gpu.is_none()));
    assert_eq!(h.finish_job(&id)["state"], "completed");
}

#[test]
fn a_job_without_lanes_keeps_its_arguments_and_one_gpus_broken_decode_stays_its_own() {
    if !ok_ffmpeg() {
        return;
    }
    // the default GPU encodes through QSV, decoded with VA-API on renderD128
    let h = Harness::new(HarnessOptions { clips: 1, hold: false, ..Default::default() });
    let id = h.service().start(&h.config(json!({ "concurrency": 1 }))).unwrap();
    assert_eq!(h.finish_job(&id)["state"], "completed");
    let args = &h.spawned()[0].args;
    assert_eq!(&args[..10], &["-nostdin", "-hide_banner", "-loglevel", "error", "-n", "-hwaccel", "vaapi", "-hwaccel_device", "/dev/dri/renderD128", "-i"]);
    assert_eq!(&args[11..13], &["-c:v", "hevc_qsv"]);
    assert!(h.resolved.lock().unwrap().is_empty(), "no device is looked up");
    drop(h);
    // NVIDIA as the default: zero-copy decode, no GPU index
    let works: Works = Arc::new(|e: &str, _a: &[String]| Some(e == "hevc_nvenc" || e.starts_with("lib")));
    let h = Harness::new(HarnessOptions { clips: 1, hold: false, works, ..Default::default() });
    let id = h.service().start(&h.config(json!({ "concurrency": 1 }))).unwrap();
    h.finish_job(&id);
    let args = &h.spawned()[0].args;
    assert_eq!(&args[..9], &["-nostdin", "-hide_banner", "-loglevel", "error", "-n", "-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
    assert_eq!(&args[11..13], &["-c:v", "hevc_nvenc"]);
    assert!(!args.iter().any(|a| a == "-gpu" || a == "-hwaccel_device"));
    drop(h);
    // decoding on the Arc fails; the UHD keeps decoding on its GPU
    let h = Harness::new(HarnessOptions { clips: 6, hold: false, ..Default::default() });
    fs::write(h.ctl.join("fail-if"), format!("-hwaccel_device {ARC_NODE}")).unwrap();
    let (a, u) = (id_of(arc()), id_of(uhd()));
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": a, "concurrency": 1 }, { "device": u, "concurrency": 1 }] }))).unwrap();
    let done = h.finish_job(&id);
    every_clip_encoded(&h, &done, 6);
    let all = h.spawned();
    let on_arc: Vec<&Spawned> = all.iter().filter(|s| s.gpu.as_deref() == Some(ARC_NODE)).collect();
    let on_uhd: Vec<&Spawned> = all.iter().filter(|s| s.gpu.as_deref() == Some(UHD_NODE)).collect();
    assert!(on_arc.len() >= 2 && !on_uhd.is_empty());
    assert!(on_gpu(on_arc[0]), "tried with GPU decoding first");
    // (each of its clips ends with the CPU decoding it: that many clips it had)
    let clips = on_arc.iter().filter(|s| !on_gpu(s)).count();
    assert_eq!(on_arc.len() - clips, clips.min(super::lanes::TIER_FAILS as usize), "then the Arc decodes on the CPU");
    assert!(on_uhd.iter().all(|s| s.args.iter().any(|x| x == "-hwaccel") && s.args.iter().any(|x| x == UHD_NODE)));
}

/// Whether this encode's original was decoded on the GPU.
fn on_gpu(s: &Spawned) -> bool {
    s.args.iter().any(|x| x == "-hwaccel")
}

/// Six clips on the Arc, one after another, its GPU decode failing for the arguments that hold
/// `fails`: whether each encode started was decoded on the GPU.
fn arc_decodes(fails: impl Fn(&Path) -> String) -> Vec<bool> {
    let h = Harness::new(HarnessOptions { clips: 6, hold: false, ..Default::default() });
    let clips = fs::canonicalize(h.dir.path().join("footage/RecentClips")).unwrap();
    fs::write(h.ctl.join("fail-if"), fails(&clips)).unwrap();
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": id_of(arc()), "concurrency": 1 }] }))).unwrap();
    let done = h.finish_job(&id);
    every_clip_encoded(&h, &done, 6);
    h.spawned().iter().map(on_gpu).collect()
}

#[test]
fn one_clip_the_gpu_cannot_decode_does_not_slow_the_clips_after_it() {
    if !ok_ffmpeg() {
        return;
    }
    let runs = arc_decodes(|clips| format!("-hwaccel_device {ARC_NODE} -i {}", clips.join(clip_name(1)).display()));
    assert_eq!((runs.len(), runs.iter().filter(|gpu| !**gpu).count()), (7, 1), "{runs:?}");
    // a GPU that never can: three clips try it, the ones after them do not
    let runs = arc_decodes(|_| format!("-hwaccel_device {ARC_NODE}"));
    assert_eq!((runs.len(), runs.iter().filter(|gpu| **gpu).count()), (9, 3), "{runs:?}");
}

#[test]
fn a_decode_tier_is_left_out_after_three_clips_in_a_row_and_tried_again_an_hour_later() {
    use super::lanes::{TierFails, TIER_RETRY_MS};
    let t = TierFails::default();
    let fail = |n: usize, now: i64| (0..n).for_each(|_| t.failed("gpu".into(), now));
    fail(2, 0);
    assert!(t.offered("gpu", 1));
    t.worked("gpu");
    fail(2, 2);
    assert!(t.offered("gpu", 3), "not three in a row");
    fail(1, 4);
    assert!(!t.offered("gpu", 5) && t.offered("zero-copy", 5), "only that tier");
    let later = 4 + TIER_RETRY_MS;
    assert!(!t.offered("gpu", later - 1) && t.offered("gpu", later));
    assert!(!t.offered("gpu", later + 1), "one clip tries it, not every lane");
    fail(1, later + 2);
    assert!(!t.offered("gpu", later + 3), "it failed again");
    assert!(t.offered("gpu", 2 * later + 2));
    t.worked("gpu");
    assert!(t.offered("gpu", 2 * later + 3) && t.offered("gpu", 2 * later + 3));
}

#[test]
fn an_in_place_job_does_not_read_the_headers_of_clips_whose_codec_is_known() {
    if !ok_ffmpeg() {
        return;
    }
    // (path, size, time) as the footage list knows them
    let list: Arc<Mutex<Vec<(PathBuf, u64, f64, &'static str)>>> = Default::default();
    let l = list.clone();
    let known: super::KnownCodecs = Arc::new(move |_config: &Value| {
        let list = l.lock().unwrap().clone();
        let is: super::KnownCodec = Arc::new(move |clip: &Value| list.iter().find(|(p, size, at, _)| clip["sourcePath"] == json!(p) && clip["sourceBytes"] == json!(size) && clip["mtimeMs"].as_f64() == Some(*at)).map(|k| k.3));
        Some(is)
    });
    let h = Harness::new(HarnessOptions { clips: 5, hold: false, known_codecs: Some(known), ..Default::default() });
    let clip = |i: usize| fs::canonicalize(h.dir.path().join("footage/RecentClips")).unwrap().join(clip_name(i));
    let at = |i: usize| crate::converter::jobstore::mtime_ms(&fs::metadata(clip(i)).unwrap());
    // the first is known, the second changed since, the third is new, the fourth converted already and
    // the fifth known to be
    fs::write(clip(3), [&b"hvc1"[..], &[0u8; 3996]].concat()).unwrap();
    *list.lock().unwrap() = vec![(clip(0), 4000, at(0), "h264"), (clip(1), 4000, at(1) - 1000.0, "h264"), (clip(4), 4000, at(4), "h265")];
    let config = h.config(json!({ "sourceRoot": fs::canonicalize(h.dir.path().join("footage")).unwrap(), "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true }));
    let id = h.service().start(&config).unwrap();
    let job = h.finish_job(&id);
    let mut read = h.header_reads.lock().unwrap().clone();
    read.sort();
    assert_eq!(read, (1..4).map(|i| clip(i).to_string_lossy().into_owned()).collect::<Vec<_>>());
    let items = job["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    let skipped: Vec<&Value> = items.iter().filter(|i| i["resultCode"] == "already-converted").collect();
    assert!(skipped.len() == 2 && skipped.iter().zip([3, 4]).all(|(s, i)| s["relativePath"].as_str().unwrap().ends_with(&clip_name(i))), "{job}");
}

#[test]
fn an_automatic_job_does_not_list_the_clips_converted_already() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 3, hold: false, ..Default::default() });
    let clip = |i: usize| h.dir.path().join("footage/RecentClips").join(clip_name(i));
    for i in 1..3 {
        fs::write(clip(i), [&b"hvc1"[..], &[0u8; 3996]].concat()).unwrap();
    }
    let config = h.config(json!({ "sourceRoot": fs::canonicalize(h.dir.path().join("footage")).unwrap(), "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true, "autoConvert": true }));
    let id = h.service().start(&config).unwrap();
    let job = h.finish_job(&id);
    let items = job["items"].as_array().unwrap();
    assert!(items.len() == 1 && items[0]["relativePath"].as_str().unwrap().ends_with(&clip_name(0)), "{job}");
    assert_eq!(job["discoveryComplete"], true);
}

#[test]
fn a_gpu_that_cannot_encode_the_codec_uses_the_cpu_encoder_for_its_lane() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 4, ..Default::default() });
    let (a, u) = (id_of(arc()), id_of(uhd()));
    let id = h.service().start(&h.config(json!({ "codec": "av1", "lanes": [{ "device": u, "concurrency": 1 }, { "device": a, "concurrency": 1 }] }))).unwrap();
    assert!(until(|| h.held().len() == 2 && h.service().active_encodes().len() == 2));
    let live = h.service().active_encodes();
    let on = |d: &str| live.iter().find(|e| e["deviceId"] == d).cloned().unwrap();
    let (lu, la) = (on(&u), on(&a));
    assert_eq!(json!([lu["encoder"], lu["hardware"], lu["device"], lu["decode"]]), json!(["libsvtav1", false, null, "cpu"]));
    assert_eq!(json!([la["encoder"], la["hardware"], la["device"]]), json!(["av1_qsv", true, ARC_NODE]));
    assert_eq!(h.finish_job(&id)["state"], "completed");
}

// ---- the runtime's device list

fn registry(devices: Vec<Value>, works: Works) -> (Registry, Arc<FakeProbe>) {
    let probe = Arc::new(FakeProbe { works, calls: AtomicUsize::new(0), advertised: None });
    let planner: Arc<dyn Encoders> = Arc::new(Planner::new(probe.clone(), "linux", "ffmpeg"));
    let mut d = Discovery::new(None);
    d.fixed = Some(Arc::new(move || devices.clone()));
    (Registry::new(d, planner), probe)
}

#[test]
fn a_device_list_without_the_paired_nodes_is_an_error_and_never_kept_as_the_list() {
    let (mut r, _) = registry(vec![uhd(), cpu()], desktop_works());
    let unreadable = Arc::new(AtomicBool::new(true));
    let u = unreadable.clone();
    let node = json!({ "id": "node:abcdefabcdef@cpu", "kind": "node", "nodeId": "abcdefabcdef", "name": "garage · CPU", "slots": 1, "online": true, "encoders": { "h265": "libx265", "av1": null } });
    r.remote_nodes = Some(Arc::new(move || if u.load(Ordering::SeqCst) { Err("Internal error".into()) } else { Ok(vec![node.clone()]) }));
    assert!(r.devices().is_err(), "not this server's devices alone, answered as the list");
    assert!(r.recent().is_err());
    assert_eq!(r.resolve_device(uhd()["id"].as_str().unwrap()), Some(uhd()), "a job still finds this server's own devices");
    let r = Arc::new(r);
    let auto = crate::converter::runtime::auto_devices(r.clone())().unwrap();
    assert_eq!(auto.iter().map(|d| d["id"].clone()).collect::<Vec<_>>(), [uhd()["id"].clone(), cpu()["id"].clone()], "automatic jobs keep this server's own devices");
    unreadable.store(false, Ordering::SeqCst);
    let ids: Vec<Value> = r.recent().unwrap().iter().map(|d| d["id"].clone()).collect();
    assert!(ids.contains(&json!("node:abcdefabcdef@cpu")), "the failed look-up kept nothing: {ids:?}");
}

#[test]
fn devices_list_each_device_with_its_proved_encoder_and_the_default_device() {
    let (r, probe) = registry(vec![uhd(), arc(), t400(), cpu()], desktop_works());
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0, "nothing is probed until something asks");
    let out = r.devices().unwrap();
    let got: Vec<Value> = out["devices"].as_array().unwrap().iter().map(|d| json!([d["id"], d["name"], d["encoders"]])).collect();
    assert_eq!(got, vec![
        json!([uhd()["id"], uhd()["name"], { "h265": "hevc_qsv", "av1": null }]),
        json!([arc()["id"], arc()["name"], { "h265": "hevc_qsv", "av1": "av1_qsv" }]),
        json!([t400()["id"], t400()["name"], { "h265": "hevc_nvenc", "av1": "av1_nvenc" }]),
        json!(["cpu", cpu()["name"], { "h265": "libx265", "av1": "libsvtav1" }]),
    ]);
    assert_eq!(out["devices"][1]["node"], ARC_NODE);
    assert_eq!(out["defaultDevice"], uhd()["id"]);
    assert_eq!(out["defaultDevices"], json!({ "h265": uhd()["id"], "av1": "cpu" }));
    let probed = probe.calls.load(Ordering::SeqCst);
    r.devices().unwrap();
    assert_eq!(probe.calls.load(Ordering::SeqCst), probed, "later calls are instant");
    assert_eq!(r.lookups.load(Ordering::SeqCst), 2, "looked up again each time");
    assert_eq!(r.resolve_device(arc()["id"].as_str().unwrap()), Some(arc()));
    assert_eq!(r.resolve_device("/dev/dri/renderD129"), None, "never a node path");
    assert_eq!(r.resolve_device(MISSING), None);

    let works: Works = { let d = desktop_works(); Arc::new(move |e: &str, a: &[String]| if e.ends_with("_nvenc") { Some(true) } else { d(e, a) }) };
    let (r, _) = registry(vec![arc(), t400(), cpu()], works);
    assert_eq!(r.devices().unwrap()["defaultDevice"], t400()["id"], "NVENC without a device is index 0");
    let (r, probe) = registry(vec![cpu()], Arc::new(|e: &str, _a: &[String]| Some(e.starts_with("lib"))));
    let mut c = cpu();
    c["encoders"] = Value::Null;
    assert_eq!(r.devices().unwrap(), json!({ "devices": [c], "defaultDevice": null, "defaultDevices": null }));
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn devices_with_one_gpu_test_nothing_and_a_busy_or_slow_gpu_is_not_ruled_out() {
    let (r, probe) = registry(vec![uhd(), cpu()], desktop_works());
    let (mut a, mut b) = (uhd(), cpu());
    a["encoders"] = Value::Null;
    b["encoders"] = Value::Null;
    assert_eq!(r.devices().unwrap(), json!({ "devices": [a, b], "defaultDevice": null, "defaultDevices": null }));
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    let (r, probe) = registry(vec![uhd(), arc(), cpu()], desktop_works());
    let busy = Arc::new(AtomicBool::new(true));
    let b2 = busy.clone();
    *r.encoding_now.lock().unwrap() = Some(Arc::new(move || b2.load(Ordering::SeqCst)));
    let out = r.devices().unwrap();
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0, "a GPU converting now is not tested");
    assert_eq!(out["devices"].as_array().unwrap().iter().map(|d| d["encoders"].clone()).collect::<Vec<_>>(), vec![json!({}), json!({}), json!({})]);
    assert_eq!(out["defaultDevices"], json!({ "h265": null, "av1": null }));
    busy.store(false, Ordering::SeqCst);
    let out = r.devices().unwrap();
    assert_eq!(out["devices"].as_array().unwrap().iter().map(|d| d["encoders"].clone()).collect::<Vec<_>>(), vec![json!({ "h265": "hevc_qsv", "av1": null }), json!({ "h265": "hevc_qsv", "av1": "av1_qsv" }), json!({ "h265": "libx265", "av1": "libsvtav1" })]);

    let slow = Arc::new(AtomicBool::new(true));
    let s2 = slow.clone();
    let d = desktop_works();
    let works: Works = Arc::new(move |e: &str, a: &[String]| {
        if s2.load(Ordering::SeqCst) && e == "hevc_qsv" && a.iter().any(|x| x == &format!("qsv=qsvenc:hw_any,child_device={ARC_NODE}")) {
            None
        } else {
            d(e, a)
        }
    });
    let (r, _) = registry(vec![uhd(), arc(), cpu()], works);
    assert_eq!(r.devices().unwrap()["devices"][1]["encoders"], json!({ "av1": "av1_qsv" }), "H.265 on the Arc: not known yet");
    slow.store(false, Ordering::SeqCst);
    assert_eq!(r.devices().unwrap()["devices"][1]["encoders"], json!({ "h265": "hevc_qsv", "av1": "av1_qsv" }));
}

#[test]
fn the_default_device_per_codec_and_nvenc_only_when_one_nvidia_gpu_can() {
    let mut arc0 = arc();
    arc0["node"] = json!(UHD_NODE);
    let node = UHD_NODE.to_string();
    let works: Works = Arc::new(move |e: &str, a: &[String]| {
        if e.starts_with("lib") {
            return Some(true);
        }
        let g = gpu_of(a);
        if e.ends_with("_qsv") {
            return Some(g.is_none() || g.as_deref() == Some(node.as_str()));
        }
        Some(e == "hevc_nvenc" && (g.is_none() || g.as_deref() == Some("nvidia0")))
    });
    let (r, _) = registry(vec![arc0.clone(), t400(), cpu()], works);
    let out = r.devices().unwrap();
    assert_eq!(out["defaultDevices"], json!({ "h265": t400()["id"], "av1": arc0["id"] }));
    let mut rtx = t400();
    rtx["id"] = json!("pci:0000:02:00.0");
    rtx["pci"] = json!("0000:02:00.0");
    rtx["index"] = json!(1);
    let (r, _) = registry(vec![t400(), rtx.clone(), cpu()], Arc::new(|e: &str, _a: &[String]| Some(e.starts_with("lib") || e == "hevc_nvenc")));
    assert_eq!(r.devices().unwrap()["defaultDevices"]["h265"], Value::Null);
    let (r, _) = registry(vec![t400(), rtx.clone(), cpu()], Arc::new(|e: &str, a: &[String]| Some(e.starts_with("lib") || (e == "hevc_nvenc" && gpu_of(a).as_deref() != Some("nvidia0")))));
    assert_eq!(r.devices().unwrap()["defaultDevices"]["h265"], rtx["id"]);
}

#[test]
fn lanes_find_their_gpus_with_one_lookup_and_callers_share_it() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = calls.clone();
    let probe = Arc::new(FakeProbe { works: Arc::new(|e: &str, _a: &[String]| Some(e.starts_with("lib"))), calls: AtomicUsize::new(0), advertised: None });
    let mut d = Discovery::new(None);
    let slow = Arc::new(AtomicBool::new(true));
    let s2 = slow.clone();
    d.fixed = Some(Arc::new(move || {
        c2.fetch_add(1, Ordering::SeqCst);
        if s2.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2_200));
        }
        vec![uhd(), arc(), cpu()]
    }));
    let r = Arc::new(Registry::new(d, Arc::new(Planner::new(probe, "linux", "ffmpeg"))));
    let found: Vec<Option<Value>> = [uhd()["id"].clone(), arc()["id"].clone(), json!("cpu")].iter().map(|id| r.resolve_device(id.as_str().unwrap())).collect();
    assert_eq!(found, vec![Some(uhd()), Some(arc()), Some(cpu())]);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one lookup for the three lanes");
    slow.store(false, Ordering::SeqCst);
    calls.store(0, Ordering::SeqCst);
    std::thread::scope(|s| {
        let r1 = r.clone();
        let r2 = r.clone();
        let r3 = r.clone();
        s.spawn(move || r1.devices().unwrap());
        s.spawn(move || r2.devices().unwrap());
        s.spawn(move || r3.resolve_device(arc()["id"].as_str().unwrap()));
    });
    assert!(calls.load(Ordering::SeqCst) <= 2);
    let _ = Path::new("");
}

#[test]
fn smallest_encodes_every_clip_with_libx265_here_never_on_its_gpu_lanes() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 4, hold: false, verify_ok: true, ..Default::default() });
    let (a, u) = (id_of(arc()), id_of(uhd()));
    let smallest = |over: Value| {
        let mut c = h.config(over);
        c.as_object_mut().unwrap().remove("bitrateKbps");
        c
    };
    assert!(h.service().start(&smallest(json!({ "profileId": "smallest", "codec": "av1" }))).is_err(), "H.265 only");
    let id = h.service().start(&smallest(json!({ "profileId": "smallest", "concurrency": 2, "lanes": [{ "device": a, "concurrency": 1 }, { "device": u, "concurrency": 1 }] }))).unwrap();
    let done = h.finish_job(&id);
    assert_eq!(done["state"], "completed");
    every_clip_encoded(&h, &done, 4);
    let spawned = h.spawned();
    assert_eq!(spawned.len(), 4);
    for s in &spawned {
        let at = |k: &str| s.args.iter().position(|x| x == k).unwrap();
        assert_eq!(s.args[at("-c:v") + 1], "libx265");
        // 4,000 bytes in 2 s: 16 kbit/s, so 9.6 kbit/s at most
        assert_eq!(&s.args[at("-crf")..at("-crf") + 6], &["-crf", "27", "-maxrate", "9600", "-bufsize", "19200"]);
        assert!(!s.args.iter().any(|x| x == "-bf") && s.args.iter().any(|x| x == "+negative_cts_offsets"));
        assert_eq!(s.gpu, None, "{:?}", s.args);
    }
}

#[test]
fn a_running_smallest_job_refuses_lanes() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 2, ..Default::default() });
    let mut c = h.config(json!({ "profileId": "smallest" }));
    c.as_object_mut().unwrap().remove("bitrateKbps");
    let id = h.service().start(&c).unwrap();
    assert!(until(|| h.held().len() == 1), "one encode at once");
    let refused = h.service().set_lanes(&id, &json!([{ "device": id_of(arc()), "concurrency": 1 }])).unwrap_err();
    assert_eq!(refused.code.as_deref(), Some("INVALID_LANES"));
    let job = h.service().set_concurrency(&id, &json!(2)).unwrap();
    assert_eq!((&job["config"]["concurrency"], job["config"].get("lanes")), (&json!(2), None));
    assert_eq!(h.finish_job(&id)["state"], "completed");
}

/// A clip found while the scan goes on past clips it does not take (known or held back) is
/// given to the workers by the time since the last batch, not only once another clip is found.
#[test]
fn a_found_clip_is_queued_while_the_scan_passes_over_clips_it_does_not_take() {
    if !ok_ffmpeg() {
        return;
    }
    let clips = 40;
    let watch: Arc<OnceLock<(Service, String)>> = Arc::new(OnceLock::new());
    let queued_by_then = Arc::new(AtomicUsize::new(usize::MAX));
    let (w2, q2) = (watch.clone(), queued_by_then.clone());
    let last = clip_name(clips - 1);
    let hold: Arc<dyn Fn(&Value, &Value) -> bool + Send + Sync> = Arc::new(move |_c: &Value, d: &Value| {
        let rel = d["relativePath"].as_str().unwrap_or("");
        // the first two are taken (the first goes to the workers at once, the second waits
        // for the next batch), the rest held back one by one
        if rel.ends_with(&clip_name(0)) || rel.ends_with(&clip_name(1)) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
        if rel.ends_with(&last) {
            if let Some((s, id)) = w2.get() {
                q2.store(s.get(id).map(|j| j["items"].as_array().map_or(0, Vec::len)).unwrap_or(0), Ordering::SeqCst);
            }
        }
        true
    });
    let h = Harness::new(HarnessOptions { clips, hold_discovered: Some(hold), ..Default::default() });
    let id = h.service().start(&h.config(json!({}))).unwrap();
    let _ = watch.set((h.service().clone(), id.clone()));
    assert!(until(|| h.service().get(&id).unwrap()["discoveryComplete"] == true));
    assert_eq!(queued_by_then.load(Ordering::SeqCst), 2, "the second clip was queued before the scan ended");
    let done = h.finish_job(&id);
    assert_eq!(done["state"], "completed");
    every_clip_encoded(&h, &done, 2);
}

fn results(job: &Value) -> Vec<String> {
    let mut all: Vec<String> = job["items"].as_array().unwrap().iter().map(|i| format!("{}:{}", i["state"].as_str().unwrap_or(""), i["resultCode"].as_str().unwrap_or(""))).collect();
    all.sort();
    all
}

/// The clips no encode was started for.
fn not_started(h: &Harness, clips: usize) -> Vec<PathBuf> {
    let started: Vec<String> = h.spawned().into_iter().flat_map(|s| s.args).collect();
    (0..clips).map(|i| h.dir.path().join("footage/RecentClips").join(clip_name(i))).filter(|p| !started.iter().any(|a| a.ends_with(p.file_name().unwrap().to_str().unwrap()))).collect()
}

#[test]
fn a_second_run_to_a_separate_folder_skips_what_is_there_and_copies_h265_clips() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 2, hold: false, verify_ok: true, ..Default::default() });
    let id = h.service().start(&h.config(json!({}))).unwrap();
    assert_eq!(results(&h.finish_job(&id)), vec!["completed:converted"; 2]);
    let encoded = h.spawned().len();
    // two new clips, one of them H.265 already
    let rc = h.dir.path().join("footage/RecentClips");
    fs::write(rc.join(clip_name(2)), vec![0u8; 4000]).unwrap();
    fs::write(rc.join(clip_name(3)), b"hevc already").unwrap();
    let id = h.service().start(&h.config(json!({}))).unwrap();
    let job = h.finish_job(&id);
    assert_eq!(results(&job), vec!["completed:converted", "completed:copied", "skipped:already-in-destination", "skipped:already-in-destination"]);
    assert_eq!(h.spawned().len(), encoded + 1, "only the new H.264 clip is encoded");
    assert_eq!(fs::read(h.dir.path().join("out/RecentClips").join(clip_name(3))).unwrap(), b"hevc already", "copied as it is");
}

#[test]
fn a_clip_still_being_copied_when_found_is_converted_by_the_size_it_has_then() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 3, verify_ok: true, ..Default::default() });
    let id = h.service().start(&h.config(json!({}))).unwrap();
    assert!(until(|| h.held().len() == 1 && h.service().get(&id).unwrap()["discoveryComplete"] == true));
    // (the last one: the next may be read already while the first encodes)
    let grown = not_started(&h, 3).pop().unwrap();
    fs::write(&grown, vec![0u8; 9000]).unwrap();
    let job = h.finish_job(&id);
    assert_eq!(results(&job), vec!["completed:converted"; 3]);
    let item = job["items"].as_array().unwrap().iter().find(|i| i["relativePath"].as_str().is_some_and(|r| r.ends_with(grown.file_name().unwrap().to_str().unwrap()))).unwrap().clone();
    assert_eq!(item["sourceBytes"], 9000, "{item}");
}

#[test]
fn a_dropped_share_pauses_the_queued_clips_and_a_deleted_clip_is_missing() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 4, verify_ok: true, ..Default::default() });
    let id = h.service().start(&h.config(json!({}))).unwrap();
    assert!(until(|| h.held().len() == 1 && h.service().get(&id).unwrap()["discoveryComplete"] == true));
    fs::remove_file(not_started(&h, 4).pop().unwrap()).unwrap();
    let (share, away) = (h.dir.path().join("footage"), h.dir.path().join("footage-away"));
    fs::rename(&share, &away).unwrap();
    h.finish_all();
    let state = || h.service().get(&id).unwrap()["state"].as_str().unwrap_or("").to_string();
    assert!(until(|| state().contains("network")), "paused for the share: {}", state());
    fs::rename(&away, &share).unwrap();
    let job = h.finish_job(&id);
    assert_eq!(results(&job), vec!["completed:converted", "completed:converted", "completed:converted", "failed:source-missing"]);
}

#[test]
fn retry_failed_does_not_start_the_next_part_again() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 3, hold: false, verify_ok: true, clip_limit: Some(2), ..Default::default() });
    fs::write(h.ctl.join("fail-if"), "front.mp4").unwrap();
    let first = h.service().start(&h.config(json!({}))).unwrap();
    let jobs = || h.service().list().unwrap();
    assert!(until(|| jobs().len() == 2 && jobs().iter().all(|j| ["completed", "failed"].contains(&j["state"].as_str().unwrap_or("")))), "the next part runs by itself");
    assert!(until(|| h.service().get(&first).unwrap()["moreAfter"].is_null()), "the first part no longer names it");
    fs::remove_file(h.ctl.join("fail-if")).unwrap();
    h.service().retry_failed(&first).unwrap();
    assert_eq!(results(&h.finish_job(&first)), vec!["completed:converted"; 2]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(jobs().len(), 2, "the next part is not run again");
}

#[test]
fn another_clip_sends_the_speed_while_the_lead_is_not_encoding() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 2, ..Default::default() });
    let id = h.service().start(&h.config(json!({ "concurrency": 2 }))).unwrap();
    assert!(until(|| h.held().len() == 2 && h.service().active_encodes().len() == 2));
    let rt = h.service().ensure_runtime(&id).unwrap();
    {
        let mut s = rt.lock();
        let lead = s.lead_item_id().unwrap();
        let other = s.encodes.keys().find(|i| **i != lead).unwrap().clone();
        assert!(s.sends_speed(&lead) && !s.sends_speed(&other));
        let live = s.encodes.shift_remove(&lead).unwrap();
        assert!(s.sends_speed(&other), "the lead is checked or saved now");
        s.encodes.insert(lead, live);
    }
    h.finish_job(&id);
}

/// With many clips in hand their steps are told together, four times a second at most, and the last
/// of them is told; with few each is told at once.
#[test]
fn the_steps_of_many_clips_are_told_together() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 1, ..Default::default() });
    let id = h.service().start(&h.config(json!({ "concurrency": 1 }))).unwrap();
    assert!(until(|| h.held().len() == 1 && h.service().active_encodes().len() == 1));
    let rt = h.service().ensure_runtime(&id).unwrap();
    let told = Arc::new(Mutex::new(vec![]));
    let t2 = told.clone();
    h.service().subscribe(Arc::new(move |e: &super::Event| {
        if e["type"] == "progress" {
            t2.lock().unwrap().push(e["progress"]["finishing"].as_u64().unwrap_or(0));
        }
    }));
    for n in 1..=3 {
        rt.lock().finishing.insert(format!("few-{n}"));
        h.service().note_waiting(&rt);
    }
    assert_eq!(*told.lock().unwrap(), [1, 2, 3]);
    told.lock().unwrap().clear();
    let others: Vec<String> = (0..100).map(|n| format!("many-{n}")).collect();
    rt.lock().in_flight.extend(others.iter().cloned());
    let begun = std::time::Instant::now();
    for o in &others {
        rt.lock().finishing.insert(o.clone());
        h.service().note_waiting(&rt);
    }
    assert!(until(|| told.lock().unwrap().last() == Some(&103)));
    assert!(told.lock().unwrap().len() as u128 <= 2 + begun.elapsed().as_millis() / 250, "{:?}", told.lock().unwrap());
    {
        let mut s = rt.lock();
        s.finishing.clear();
        s.in_flight.retain(|i| !others.contains(i));
    }
    h.finish_job(&id);
}

/// The headers of the clips a job finds are read several at once; the clips are listed in their
/// order all the same, and a Cancel in the middle ends the search.
#[test]
fn the_headers_of_a_search_are_read_several_at_once_and_the_clips_kept_in_order() {
    if !ok_ffmpeg() {
        return;
    }
    let h = Harness::new(HarnessOptions { clips: 100, hold: false, verify_ok: false, header_takes: Duration::from_millis(100), ..Default::default() });
    let rc = h.dir.path().join("footage/RecentClips");
    for i in 0..100 {
        fs::write(rc.join(clip_name(i)), [&b"hvc1"[..], &[0u8; 3996]].concat()).unwrap();
    }
    let config = h.config(json!({ "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true }));
    let at = Instant::now();
    let id = h.service().start(&config).unwrap();
    let job = h.finish_job(&id);
    assert!(at.elapsed() < Duration::from_secs(5), "one after another they take 10 s: {:?}", at.elapsed());
    assert_eq!(h.header_reads.lock().unwrap().len(), 100);
    let names: Vec<String> = job["items"].as_array().unwrap().iter().map(|i| i["relativePath"].as_str().unwrap().rsplit('/').next().unwrap().to_string()).collect();
    assert_eq!(names, (0..100).map(clip_name).collect::<Vec<_>>());
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["resultCode"] == "already-converted"));
    // cancelled while it searches: the rest is not read
    let at = Instant::now();
    fs::remove_dir_all(h.dir.path().join("data/converter-index")).ok();
    for i in 0..100 {
        fs::write(rc.join(clip_name(i)), [&b"hvc1"[..], &[1u8; 3000]].concat()).unwrap();
    }
    let id = h.service().start(&config).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let job = h.service().cancel(&id).unwrap();
    assert_eq!(job["state"], "cancelled");
    assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
    assert!(h.header_reads.lock().unwrap().len() < 150);
}

/// An in-place job begins with the clips the footage list has, and the disk is searched after it for
/// the others: each clip is listed once, and none the list alone has is left out of the search's sight.
#[test]
fn an_in_place_job_begins_with_the_footage_list_and_the_search_adds_what_it_lacks() {
    if !ok_ffmpeg() {
        return;
    }
    let files: Arc<Mutex<Vec<crate::converter::scanner::ListedFile>>> = Default::default();
    let f2 = files.clone();
    let list: super::FootageList = Arc::new(move |_: &Value| Some(f2.lock().unwrap().clone()));
    let h = Harness::new(HarnessOptions { clips: 6, hold: false, verify_ok: false, footage_list: Some(list), ..Default::default() });
    let root = fs::canonicalize(h.dir.path().join("footage")).unwrap();
    // the list lacks the first two, and has the fourth twice as big as it is now
    *files.lock().unwrap() = (2..6).map(|i| {
        let rel = format!("RecentClips/{}", clip_name(i));
        let st = fs::metadata(root.join(&rel)).unwrap();
        crate::converter::scanner::ListedFile { size: if i == 3 { 8000 } else { st.len() }, mtime_ms: crate::converter::jobstore::mtime_ms(&st), rel }
    }).collect();
    let config = h.config(json!({ "sourceRoot": root, "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true }));
    let id = h.service().start(&config).unwrap();
    let job = h.finish_job(&id);
    let names: Vec<&str> = job["items"].as_array().unwrap().iter().map(|i| i["relativePath"].as_str().unwrap().rsplit('/').next().unwrap()).collect();
    assert_eq!(names, [2, 3, 4, 5, 0, 1].map(clip_name), "the list's first, then what the search found");
    assert_eq!(job["discoveryComplete"], true);
    assert_eq!(job["items"][1]["sourceBytes"], 4000, "its size as it is now");
}

/// The clips protected now, by the number of their name; Err while `unread`.
#[derive(Clone, Default)]
struct Kept {
    clips: Arc<Mutex<Vec<usize>>>,
    unread: Arc<AtomicBool>,
    /// how often they were read
    reads: Arc<AtomicUsize>,
}
impl Kept {
    fn of(clips: &[usize]) -> Kept {
        Kept { clips: Arc::new(Mutex::new(clips.to_vec())), ..Default::default() }
    }
    fn set(&self, clips: &[usize]) {
        *self.clips.lock().unwrap() = clips.to_vec();
    }
    fn protection(&self) -> super::Protection {
        let me = self.clone();
        Arc::new(move |config: &Value, _only: Option<&Value>| {
            assert_eq!(config["outputMode"], "replace", "a separate folder never touches an original");
            me.reads.fetch_add(1, Ordering::SeqCst);
            if me.unread.load(Ordering::SeqCst) {
                return Err("database disk image is malformed".into());
            }
            let kept: Vec<String> = me.clips.lock().unwrap().iter().map(|i| clip_name(*i)).collect();
            Ok(Arc::new(move |d: &Value| kept.iter().any(|k| d["relativePath"].as_str().unwrap().ends_with(k.as_str()))) as super::ProtectedClips)
        })
    }
}
/// each clip's end, by its place in the folder
fn ends(job: &Value) -> Vec<String> {
    let mut all: Vec<(String, String)> = job["items"].as_array().unwrap().iter().map(|i| (i["relativePath"].as_str().unwrap().to_string(), format!("{}:{}", i["state"].as_str().unwrap(), i["resultCode"].as_str().unwrap_or("")))).collect();
    all.sort();
    all.into_iter().map(|x| x.1).collect()
}
fn in_place(over: Value) -> Value {
    let mut c = json!({ "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true });
    for (k, v) in over.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

/// Protected clips stay as recorded in an in-place job, whether the footage list has them or the disk
/// search finds them, their headers unread; a separate folder gets them converted.
#[test]
fn protected_clips_are_left_as_recorded_by_an_in_place_job() {
    let kept = Kept::of(&[1, 3]);
    let files: Arc<Mutex<Vec<crate::converter::scanner::ListedFile>>> = Default::default();
    let f2 = files.clone();
    let list: super::FootageList = Arc::new(move |_: &Value| Some(f2.lock().unwrap().clone()));
    let h = Harness::new(HarnessOptions { clips: 5, hold: false, verify_ok: true, footage_list: Some(list), protection: Some(kept.protection()), ..Default::default() });
    let root = fs::canonicalize(h.dir.path().join("footage")).unwrap();
    let bytes = |i: usize| fs::read(root.join("RecentClips").join(clip_name(i))).unwrap();
    // to a separate folder first: every clip, and protection is not asked for
    let id = h.service().start(&h.config(json!({}))).unwrap();
    assert_eq!(ends(&h.finish_job(&id)), ["completed:converted"; 5]);
    let encoded = h.spawned().len();
    h.header_reads.lock().unwrap().clear();
    // (the list has the first three; the search finds the others)
    *files.lock().unwrap() = (0..3).map(|i| {
        let rel = format!("RecentClips/{}", clip_name(i));
        let st = fs::metadata(root.join(&rel)).unwrap();
        crate::converter::scanner::ListedFile { size: st.len(), mtime_ms: crate::converter::jobstore::mtime_ms(&st), rel }
    }).collect();
    let id = h.service().start(&h.config(in_place(json!({ "sourceRoot": root })))).unwrap();
    let job = h.finish_job(&id);
    assert_eq!(ends(&job), ["completed:converted", "skipped:protected", "completed:converted", "skipped:protected", "completed:converted"], "{}", job["items"]);
    assert_eq!(job["state"], "completed");
    assert_eq!(h.spawned().len(), encoded + 3);
    assert_eq!((bytes(1), bytes(3)), (vec![0u8; 4000], vec![0u8; 4000]));
    assert_eq!(bytes(0), b"encoded");
    assert!(!h.header_reads.lock().unwrap().iter().any(|p| p.ends_with(&clip_name(1)) || p.ends_with(&clip_name(3))));
    // once to begin, then twice for each clip it converts: never once per clip it finds
    assert_eq!(kept.reads.load(Ordering::SeqCst), 1 + 2 * 3);
    // not protected any more: the next job converts it
    kept.set(&[3]);
    let id = h.service().start(&h.config(in_place(json!({ "sourceRoot": root, "autoConvert": true })))).unwrap();
    let job = h.finish_job(&id);
    let has = |i: usize| job["items"].as_array().unwrap().iter().any(|x| x["relativePath"].as_str().unwrap().ends_with(&clip_name(i)));
    assert!(has(1) && !has(3), "an automatic job lists no protected clip: {}", job["items"]);
    assert_eq!((bytes(1), bytes(3)), (b"encoded".to_vec(), vec![0u8; 4000]));
}

/// Protected while the job runs: a clip that waits is not begun, and one whose encode is done is not
/// saved over its original; nothing made for it is left.
#[test]
fn a_clip_protected_while_the_job_runs_keeps_its_original() {
    for network in ["direct", "staging"] {
        let kept = Kept::default();
        let h = Harness::new(HarnessOptions { clips: 3, verify_ok: true, protection: Some(kept.protection()), ..Default::default() });
        let id = h.service().start(&h.config(in_place(json!({ "networkMode": network })))).unwrap();
        assert!(until(|| h.held().len() == 1));
        kept.set(&[0, 2]);
        let job = h.finish_job(&id);
        assert_eq!(ends(&job), ["skipped:protected", "completed:converted", "skipped:protected"], "{network}: {}", job["items"]);
        assert_eq!(job["state"], "completed");
        assert_eq!(h.spawned().len(), 2, "the third was never encoded");
        let rc = h.dir.path().join("footage/RecentClips");
        for i in [0, 2] {
            assert_eq!(fs::read(rc.join(clip_name(i))).unwrap(), vec![0u8; 4000]);
        }
        assert_eq!(fs::read_dir(&rc).unwrap().count(), 3, "{:?}", walk(&rc));
        let left = walk(&h.dir.path().join("temp"));
        assert!(!left.iter().any(|p| p.ends_with(".mp4")), "{left:?}");
        let owned = |v: &Value| v["ownedPaths"].as_object().is_some_and(|o| !o.is_empty());
        let stored = h.service().store().load(&id).unwrap().unwrap();
        assert!(!stored.items.iter().any(|i| owned(&i.value())), "no record of a file that is gone");
        assert!(job["replacementPhase"].is_null());
    }
}

/// Which clips are protected cannot be read: no original is replaced, and it is no lasting failure.
#[test]
fn nothing_is_replaced_while_the_protection_cannot_be_read() {
    let kept = Kept::default();
    let h = Harness::new(HarnessOptions { clips: 2, verify_ok: true, protection: Some(kept.protection()), ..Default::default() });
    let id = h.service().start(&h.config(in_place(json!({})))).unwrap();
    assert!(until(|| h.held().len() == 1));
    kept.unread.store(true, Ordering::SeqCst);
    let job = h.finish_job(&id);
    assert_eq!(ends(&job), ["failed:protection-unreadable"; 2], "{}", job["items"]);
    let rc = h.dir.path().join("footage/RecentClips");
    for i in 0..2 {
        assert_eq!(fs::read(rc.join(clip_name(i))).unwrap(), vec![0u8; 4000]);
    }
    assert_eq!(h.spawned().len(), 1, "the second was not encoded for nothing");
    kept.unread.store(false, Ordering::SeqCst);
    h.service().retry_failed(&id).unwrap();
    assert_eq!(ends(&h.finish_job(&id)), ["completed:converted"; 2]);
}

/// The encode takes the pictures alone: an original with sound is not replaced by one without.
#[test]
fn a_clip_with_another_track_keeps_its_original() {
    let timeline = Timeline { other_tracks: true, ..sample_timeline() };
    for network in ["direct", "staging"] {
        let h = Harness::new(HarnessOptions { clips: 1, hold: false, verify_ok: true, timeline: Some(timeline.clone()), ..Default::default() });
        let id = h.service().start(&h.config(in_place(json!({ "networkMode": network })))).unwrap();
        let job = h.finish_job(&id);
        assert_eq!(ends(&job), ["skipped:extra-track"], "{}", job["items"]);
        assert!(h.spawned().is_empty(), "known before any encode");
        assert_eq!(fs::read(h.dir.path().join("footage/RecentClips").join(clip_name(0))).unwrap(), vec![0u8; 4000]);
        // (a separate folder keeps the original as well, sound and all)
        let id = h.service().start(&h.config(json!({}))).unwrap();
        assert_eq!(ends(&h.finish_job(&id)), ["completed:converted"]);
    }
}

/// An encode that cannot be read is no reason to call its original damaged: the clip failed, and is tried again.
#[test]
fn a_broken_encode_is_not_taken_for_a_broken_original() {
    let h = Harness::new(HarnessOptions { clips: 1, hold: false, verify_ok: true, broken_encodes: true, ..Default::default() });
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    for e in fs::read_dir(h.dir.path().join("footage/RecentClips")).unwrap() {
        fs::File::options().write(true).open(e.unwrap().path()).unwrap().set_modified(long_ago).unwrap();
    }
    let id = h.service().start(&h.config(json!({ "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true }))).unwrap();
    let job = h.finish_job(&id);
    assert_eq!((&job["items"][0]["state"], &job["items"][0]["failure"]["code"]), (&json!("failed"), &json!("invalid-mp4")), "{}", job["items"][0]);
    let left: Vec<_> = walk(&h.dir.path().join("temp"));
    assert!(!left.iter().any(|p| p.contains("encoded")), "{left:?}");
}
fn walk(dir: &Path) -> Vec<String> {
    fs::read_dir(dir).into_iter().flatten().flatten().flat_map(|e| if e.path().is_dir() { walk(&e.path()) } else { vec![e.path().to_string_lossy().into_owned()] }).collect()
}

/// Retry failed while the job still runs: its failed clips go next, also once the workers that had
/// nothing left to do have ended, and the job ends with none failed.
#[test]
fn failed_clips_go_back_into_the_queue_of_a_running_job() {
    let bad = |src: &str| src.contains(&clip_name(0)) || src.contains(&clip_name(1));
    let outcome: Outcome = Arc::new(move |src: &str, n: usize| (bad(src) && n == 0).then_some(("decode-failed", 10)));
    for clips in [3, 6] {
        let h = Harness::new(HarnessOptions { clips, hold: true, verify_ok: true, outcome: Some(outcome.clone()), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "concurrency": 3 }))).unwrap();
        assert_eq!(h.service().retry_failed(&id).unwrap_err().code.as_deref(), Some("NO_FAILED_ITEMS"));
        let of = |n: usize| h.held().into_iter().find(|s| s.args.iter().any(|a| a.contains(&clip_name(n))));
        let state = |n: usize| h.service().get(&id).unwrap()["items"][n]["state"].as_str().unwrap().to_string();
        for n in 0..2 {
            assert!(until(|| of(n).is_some()));
            h.finish(&of(n).unwrap());
        }
        assert!(until(|| state(0) == "failed" && state(1) == "failed"));
        // (with 3 clips the two other workers have ended by now, with 6 they have other clips)
        std::thread::sleep(Duration::from_millis(100));
        let job = h.service().retry_failed(&id).unwrap();
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["state"] != "failed"), "{}", job["items"]);
        assert_ne!(job["state"], "completed");
        if clips == 6 {
            // the next one free takes the first of them, not the clips behind
            assert!(until(|| h.held().len() == 3));
            h.finish(&of(2).unwrap());
        }
        assert!(until(|| of(0).is_some()), "it runs again while clip 2 does or did");
        let job = h.finish_job(&id);
        assert_eq!(job["state"], "completed");
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["state"] == "completed"), "{}", job["items"]);
        assert_eq!(job["items"].as_array().unwrap().len(), clips);
    }
}

/// Retry failed just as the job ends: whichever comes first, no clip is left behind in the queue.
#[test]
fn a_retry_as_the_last_worker_leaves_loses_no_clip() {
    for i in 0..12u64 {
        let outcome: Outcome = Arc::new(|src: &str, n: usize| (src.contains(&clip_name(0)) && n == 0).then_some(("decode-failed", 10)));
        let h = Harness::new(HarnessOptions { clips: 2, hold: false, verify_ok: true, outcome: Some(outcome), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "concurrency": 1 }))).unwrap();
        let states = || h.service().get(&id).unwrap()["items"].as_array().unwrap().iter().map(|i| i["state"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let end = Instant::now() + Duration::from_secs(20);
        while states() != ["failed", "completed"] && Instant::now() < end {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_micros(i * 150));
        h.service().retry_failed(&id).unwrap();
        h.service().when_idle(&id).unwrap();
        assert_eq!(states(), ["completed", "completed"], "round {i}");
    }
}

/// A clip whose worker panics has failed, and can be tried again; the others and the job go on.
#[test]
fn a_panic_fails_its_clip_and_nothing_else() {
    let outcome: Outcome = Arc::new(|src: &str, n| if src.contains(&clip_name(0)) && n == 0 { panic!("a test's panic") } else { None });
    let h = Harness::new(HarnessOptions { clips: 3, hold: false, verify_ok: true, outcome: Some(outcome), ..Default::default() });
    let id = h.service().start(&h.config(json!({ "concurrency": 2 }))).unwrap();
    let states = || h.service().get(&id).unwrap()["items"].as_array().unwrap().iter().map(|i| i["state"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert!(until(|| h.service().get(&id).unwrap()["state"] == "completed"), "{}", h.service().get(&id).unwrap()["state"]);
    assert_eq!(states(), ["failed", "completed", "completed"]);
    h.service().retry_failed(&id).unwrap();
    h.service().when_idle(&id).unwrap();
    assert_eq!(states(), ["completed", "completed", "completed"]);
}

/// Holds the clip saved second between its original's backup and its copy's promotion, until the
/// record of the one saved first was written a second time.
#[derive(Default)]
struct SavedTwice {
    first: Mutex<Option<String>>,
    /// the next flush fails
    fails: Arc<AtomicBool>,
    copy_ready: AtomicBool,
    between: AtomicBool,
    again: AtomicBool,
    /// what the job said of its replace right after that
    said: Mutex<Option<(Value, Value)>>,
}

impl super::super::jobstore::StoreHooks for SavedTwice {
    fn before_write(&self, patch: &super::super::jobstore::Patch, current: &super::super::jobstore::Manifest) {
        use super::super::jobstore::ClipsIn;
        if !patch.top.contains_key("counters") {
            return;
        }
        match &patch.items {
            Some(ClipsIn::Few { .. }) if self.first.lock().unwrap().is_none() => {
                *self.first.lock().unwrap() = current.str("activeItemId").map(str::to_string);
                self.fails.store(true, Ordering::SeqCst);
            }
            // (written again: the clip is completed already)
            Some(ClipsIn::All(_)) => self.again.store(true, Ordering::SeqCst),
            _ => {}
        }
    }
    fn after_write(&self, next: &super::super::jobstore::Manifest, _previous: Option<&super::super::jobstore::Manifest>) {
        let end = Instant::now() + Duration::from_secs(10);
        let wait = |f: &AtomicBool| while !f.load(Ordering::SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        };
        if next.items.iter().filter(|i| i.value()["ownedArtifacts"]["replacementCandidate"]["state"] == "owned").count() == 2 {
            self.copy_ready.store(true, Ordering::SeqCst);
        }
        if self.again.load(Ordering::SeqCst) {
            let mut said = self.said.lock().unwrap();
            if said.is_none() {
                *said = Some((next.get("activeItemId").cloned().unwrap_or(Value::Null), next.get("replacementPhase").cloned().unwrap_or(Value::Null)));
            }
            return;
        }
        if next.str("replacementPhase") != Some("original-backed-up") {
            return;
        }
        match self.first.lock().unwrap().clone() {
            // (the first waits until the second stands in line behind it)
            None => {
                wait(&self.copy_ready);
                std::thread::sleep(Duration::from_millis(30));
            }
            Some(_) => {
                self.between.store(true, Ordering::SeqCst);
                wait(&self.again);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// The record of a clip that was saved did not reach the disk and is written again, while the next
/// clip's original is set aside: what the job says of that replace stays, or a stop then would leave
/// a backup nobody puts back.
#[test]
fn a_saved_clip_recorded_again_leaves_the_next_clips_replace_alone() {
    if !std::process::Command::new("ffmpeg").arg("-version").output().is_ok_and(|o| o.status.success()) {
        return;
    }
    // (another clip has to be saved within the moment before the second try: nearly always)
    for _ in 0..6 {
        let hook = Arc::new(SavedTwice::default());
        let h = Harness::new(HarnessOptions { clips: 2, verify_ok: true, hooks: Some(hook.clone()), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true, "concurrency": 2 }))).unwrap();
        assert!(until(|| h.held().len() == 2));
        let fails = hook.fails.clone();
        h.service().store().on_flush(&id, move || !fails.swap(false, Ordering::SeqCst));
        let job = h.finish_job(&id);
        // (on a busy machine the flush that fails can hold the second clip's next step as well: that
        // clip then ends before its original is touched, and the moment wanted here did not come)
        let items = job["items"].as_array().unwrap();
        if let Some(i) = items.iter().find(|i| i["resultCode"] == "transaction-state-persist-failed") {
            assert_eq!(i["replacementPhase"], "candidate-written", "before its original was set aside: {i}");
            let source = std::path::Path::new(i["sourcePath"].as_str().unwrap());
            assert_eq!(Some(std::fs::metadata(source).unwrap().len()), i["sourceBytes"].as_u64(), "its original is as it was");
            assert_eq!(std::fs::read_dir(source.parent().unwrap()).unwrap().count(), 2, "and nothing lies beside it");
            continue;
        }
        assert!(items.iter().all(|i| i["resultCode"] == "converted"), "{job}");
        assert_eq!(job["counters"]["files"], 2, "each counted once: {}", job["counters"]);
        if !hook.between.load(Ordering::SeqCst) || !hook.again.load(Ordering::SeqCst) {
            continue;
        }
        let (active, phase) = hook.said.lock().unwrap().clone().unwrap();
        assert_eq!(phase, "original-backed-up", "the second clip's step is still there");
        assert!(active.is_string() && active.as_str() != hook.first.lock().unwrap().as_deref(), "{active}");
        return;
    }
    panic!("the second clip was never being replaced as the first was recorded again");
}
