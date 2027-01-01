//! nodes.js, the main side: other Sentry Managers paired here encode
//! clips for this one. Each GPU of a node, and its CPU, is a lane in the
//! Encoder (device "node:<id>@<its device>"; "node:<id>" for a node of an
//! older version, which lists no devices): this server reads the clip from
//! the share, sends it over HTTPS with the device to encode it on, takes the
//! encoded file back and then writes the telemetry, verifies and saves it
//! as it does for its own GPUs. Nodes never get share passwords and never
//! touch footage.

use super::cancel::Cancel;
use super::client::{self, connect_pinned, request, Answer, Body, Options, Target};
use super::ctx::{Level, NodesCtx};
use super::follow::{Follow, Followed};
use super::pin::{accept_authority, Pin};
use super::probe::mark;
use super::transfers::{downloads, uploads, Moves, Turn};
use super::{base64url, hmac_hex, is_local_device, jnum, normalize_code, pair_text, peer_str, peer_text, random_bytes, safe_int, same_hex, NodeError};
use crate::converter::contracts::{node_device_of, node_key_of};
use crate::ops::node_power::{clean_report, last_known, NodeRow};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const SETTINGS_KEY: &str = "nodes";
/// What each node had used when it last answered: written when one stops answering and when this
/// server stops, so one that is off stays in the totals after a restart.
pub const POWERS_KEY: &str = "nodes-last-power";
/// (a bound that no real fleet comes near: nothing here is sized for it)
pub const MAX_NODES: usize = 1_024;
pub const INFO_TTL_MS: i64 = 30_000;
/// a node that has not tested one of its devices yet is asked again this soon
const UNTESTED_TTL_MS: i64 = 3_000;
/// An idle server measures nothing: its first answer after a while has no watts yet. It is asked
/// again this soon, this many times (one that cannot measure its power never has any).
const WARMING_TTL_MS: i64 = 3_000;
const WARMING_ASKS: u8 = 3;
/// how long a node goes on measuring after it was asked (Ops::power_for_main)
const MEASURES_FOR_MS: i64 = 45_000;
const POWER_STALE_MS: i64 = 2 * INFO_TTL_MS + 15_000;
pub const POLL_MS: u64 = 1000;
const BUSY_WAIT_MS: i64 = 5 * 60_000;
const BUSY_POLL_MS: u64 = 3000;
/// Requests for a clip that may fail in a row while the node answers another's
const ASKED_IN_VAIN: u32 = 3;
/// A node just started may list no devices yet: it is asked again for this long
const STARTS_MS: i64 = 60_000;
/// The longest a clip waits for the answer to a question asked for all the clips of a node
const ASKED_FOR_ALL: Duration = Duration::from_secs(60);
/// A node found off this lately is not asked again for the next clip
const OFF_FOR_MS: i64 = 5_000;
/// An encoded clip that did not arrive is asked for again after these: the node still has it, and
/// its encode is worth more than the wait
const DOWNLOAD_AGAIN_MS: [u64; 3] = [1_000, 4_000, 10_000];
/// The longest an encoded clip waits for its turn to be brought back: the node keeps it for 10
/// minutes (one of an older version, whether it is asked for or not)
const DOWNLOAD_WAIT: Duration = Duration::from_secs(5 * 60);
const QUEUE_WAIT_MS: i64 = 30 * 60_000;
const MAX_NODE_DEVICES: usize = 16;
const MAX_SLOTS: i64 = 8;
/// how long a benchmark waits for a node that is busy with other clips
const BENCHMARK_BUSY_WAIT_MS: i64 = 30_000;

/// Why a failed encode ended, as a line before its close (none: the node could not encode the
/// clip): the node cannot be reached,
pub const UNREACHABLE_LINE: &str = "unreachable=1";
/// it answered and was then lost with the clip,
pub const LOST_LINE: &str = "lost=1";
/// it is there and does not have the clip any more (it was restarted, or updated),
pub const FORGOT_LINE: &str = "forgot=1";
/// or it stayed busy with other clips.
pub const BUSY_LINE: &str = "busy=1";
/// the clip only waited at the node, for longer than QUEUE_WAIT_MS
pub const WAITED_LINE: &str = "waited=1";
/// The reason itself follows this on a line of its own, for the person reading the job: every
/// failed encode says one.
pub const WHY_LINE: &str = "why=";
/// and which encoder the node uses for the clip (its GPU's, or its CPU's after it)
pub const ENCODER_LINE: &str = "encoder=";

// ---- addresses

fn host_ok(h: &str) -> bool {
    let b = h.as_bytes();
    if b.is_empty() || b.len() > 253 {
        return false;
    }
    let edge = |c: u8| c.is_ascii_alphanumeric();
    edge(b[0]) && edge(b[b.len() - 1]) && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'.' || *c == b'-')
}

fn port_of(digits: Option<&str>) -> Option<u16> {
    match digits {
        None => Some(9000),
        Some(d) if (1..=5).contains(&d.len()) && d.bytes().all(|c| c.is_ascii_digit()) => d.parse::<u32>().ok().filter(|p| (1..=65535).contains(p)).map(|p| p as u16),
        Some(_) => None,
    }
}

/// parseAddress: "192.168.1.20", "nas.local:9000", "[fd00::5]:9443" -> (host, port).
pub fn parse_address(text: &Value) -> Option<(String, u16)> {
    let s = super::js_text(text);
    let mut v = super::js_trim(&s).to_string();
    for p in ["http://", "https://"] {
        // (bytes: a slice of the text could end inside a character)
        if v.as_bytes().get(..p.len()).is_some_and(|b| b.eq_ignore_ascii_case(p.as_bytes())) {
            v = v[p.len()..].to_string();
            break;
        }
    }
    if let Some(i) = v.find('/') {
        v.truncate(i);
    }
    let (host, port) = if let Some(rest) = v.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        if inside.is_empty() || !inside.bytes().all(|c| c.is_ascii_hexdigit() || c == b':' || c == b'.') {
            return None;
        }
        let port = match after {
            "" => port_of(None),
            a => port_of(Some(a.strip_prefix(':')?)),
        }?;
        (inside.to_string(), port)
    } else {
        let (h, p) = match v.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (v.as_str(), None),
        };
        if h.is_empty() || h.contains('\n') {
            return None;
        }
        (h.to_string(), port_of(p)?)
    };
    if host.parse::<std::net::IpAddr>().is_err() && !host_ok(&host) {
        return None;
    }
    Some((host, port))
}

/// A stored node's address as the Nodes page shows it (without the usual port 9000).
fn address_text(node: &Value) -> String {
    let host = super::js_text(&node["host"]);
    if safe_int(&node["port"]) == Some(9000) { host } else { format!("{host}:{}", crate::ops::js::to_string(&node["port"])) }
}

// ---- what is known of each node

/// One of a node's devices as it listed it.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeDevice {
    pub id: String,
    pub kind: String,
    pub name: String,
    /// None: unknown (offline); Some((h265, av1))
    pub encoders: (Option<String>, Option<String>),
    /// H.265 and AV1: the node has not tested it yet (None above: "not known", not "cannot")
    pub untested: [bool; 2],
    pub slots: Option<i64>,
    pub busy: Option<i64>,
    pub encoding: Option<i64>,
    pub capacity: Option<i64>,
}

impl NodeDevice {
    /// { h265, av1 }: null for one it cannot encode, left out while the node has not tested it
    fn encoders_json(&self) -> Value {
        let mut m = Map::new();
        for (family, encoder, untested) in [("h265", &self.encoders.0, self.untested[0]), ("av1", &self.encoders.1, self.untested[1])] {
            if !untested {
                m.insert(family.into(), json!(encoder));
            }
        }
        Value::Object(m)
    }
}

/// What a node has. The header: a codec left out of a device's encoders is known here to be one it
/// has not tested yet (without it the node waits for its tests, or answers 503).
fn info_request<'a>(timeout_ms: u64) -> Options<'a> {
    Options { headers: vec![("X-Node-Untested".into(), "1".into())], ..Options::get("/node/v1/info", timeout_ms) }
}

/// info.get(id): { at, online, encoders, slots, busy, name, error, devices, hardware }
#[derive(Debug, Clone)]
pub struct Info {
    pub at: i64,
    pub online: bool,
    pub error: Option<String>,
    pub name: Option<String>,
    /// {} offline, { h265, av1 } online
    pub encoders: Value,
    pub slots: Option<i64>,
    pub busy: Option<i64>,
    pub encoding: Option<i64>,
    pub devices: Option<Vec<NodeDevice>>,
    pub hardware: Value,
    /// it encodes a clip on its CPU when its GPU cannot, if asked to (EncodeRequest::cpu_too)
    pub cpu_fallback: bool,
    /// it has only just begun to measure its power: how often it was asked since (0: it has not)
    pub warming: u8,
}

impl Info {
    fn ttl_ms(&self) -> i64 {
        let untested = self.online && self.devices.iter().flatten().any(|d| d.untested.contains(&true));
        if untested {
            UNTESTED_TTL_MS
        } else if self.online && self.warming > 0 {
            WARMING_TTL_MS
        } else {
            INFO_TTL_MS
        }
    }
}

/// Info::warming of a node that answered at `now` with `power`, `before` being what it said last.
pub(super) fn warming(before: Option<&Info>, now: i64, power: &Value) -> u8 {
    if !power.is_object() || power["totalW"].as_f64().is_some() {
        return 0;
    }
    match before.filter(|b| b.online && (0..=MEASURES_FOR_MS).contains(&(now - b.at))) {
        None => 1,
        Some(b) if (1..WARMING_ASKS).contains(&b.warming) => b.warming + 1,
        Some(_) => 0,
    }
}

fn clean_encoder(v: &Value) -> Option<String> {
    v.as_str().filter(|s| (2..=32).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')).map(String::from)
}

fn count(v: &Value, max: i64) -> Option<i64> {
    safe_int(v).filter(|n| *n >= 0 && *n <= max)
}

/// parseDevices: a node's own devices as it lists them (None: an older node).
pub fn parse_devices(value: &Value) -> Option<Vec<NodeDevice>> {
    let a = value.as_array()?;
    let mut list: Vec<NodeDevice> = Vec::new();
    for d in a.iter().take(MAX_NODE_DEVICES) {
        let Some(id) = d["id"].as_str().filter(|id| is_local_device(id)) else { continue };
        if !d.is_object() || list.iter().any(|x| x.id == id) {
            continue;
        }
        let enc = if d["encoders"].is_null() { json!({}) } else { d["encoders"].clone() };
        let kind = if id == "cpu" {
            "cpu".to_string()
        } else {
            d["kind"].as_str().filter(|k| (2..=16).contains(&k.len()) && k.bytes().all(|c| c.is_ascii_lowercase())).unwrap_or("gpu").to_string()
        };
        let name = Some(peer_text(&d["name"], 64)).filter(|n| !n.is_empty()).unwrap_or_else(|| if id == "cpu" { "CPU".into() } else { id.to_string() });
        list.push(NodeDevice {
            id: id.into(),
            kind,
            name,
            encoders: (clean_encoder(&enc["h265"]), clean_encoder(&enc["av1"])),
            // (a node from before it told them apart sends null for both)
            untested: ["h265", "av1"].map(|f| d["encoders"].is_object() && enc.get(f).is_none()),
            slots: count(&d["slots"], MAX_SLOTS),
            busy: count(&d["busy"], 10_000),
            encoding: count(&d["encoding"], 10_000),
            capacity: count(&d["capacity"], 10_000),
        });
    }
    (!list.is_empty()).then_some(list)
}

/// parseHardware: a node's hardware as it names it (Null: an older node).
pub fn parse_hardware(value: &Value) -> Value {
    if !value.is_object() {
        return Value::Null;
    }
    let mut devices: Vec<Value> = Vec::new();
    for d in value["devices"].as_array().map(|a| &a[..a.len().min(MAX_NODE_DEVICES)]).unwrap_or(&[]) {
        let Some(id) = d["id"].as_str().filter(|id| is_local_device(id)) else { continue };
        if devices.iter().any(|x| x["id"] == json!(id)) {
            continue;
        }
        let name = peer_text(&d["name"], 160);
        devices.push(json!({ "id": id, "name": if name.is_empty() { Value::Null } else { json!(name) } }));
    }
    let cpu = peer_text(&value["cpu"], 160);
    let gpus: Vec<Value> = value["gpus"].as_array().map(|a| &a[..a.len().min(MAX_NODE_DEVICES)]).unwrap_or(&[]).iter().map(|g| peer_text(g, 160)).filter(|g| !g.is_empty()).map(Value::String).collect();
    json!({ "cpu": if cpu.is_empty() { Value::Null } else { json!(cpu) }, "gpus": gpus, "devices": devices })
}

/// the device a whole-node lane, a plain number and the benchmark use: its first GPU, else its CPU
fn default_device_of(devices: Option<&Vec<NodeDevice>>) -> Option<String> {
    let d = devices?;
    d.iter().find(|x| x.id != "cpu").map(|x| x.id.clone()).or_else(|| (!d.is_empty()).then(|| "cpu".to_string()))
}

fn listed_of(devices: &[NodeDevice]) -> Value {
    Value::Array(devices.iter().map(|d| json!({ "id": d.id, "kind": d.kind, "name": d.name })).collect())
}

/// A node's devices as kept with it (an offline node keeps its rows).
fn stored_devices(node: &Value) -> Option<Vec<NodeDevice>> {
    let a = node["devices"].as_array()?;
    Some(a.iter().map(|d| NodeDevice {
        id: super::js_text(&d["id"]),
        kind: d["kind"].as_str().unwrap_or("").to_string(),
        name: d["name"].as_str().unwrap_or("").to_string(),
        encoders: (None, None),
        untested: [false; 2],
        slots: None,
        busy: None,
        encoding: None,
        capacity: None,
    }).collect())
}

/// What the converter asks a node to encode (the converter's remoteEncode request).
#[derive(Debug, Clone)]
pub struct EncodeRequest {
    /// the lane: "node:<id>@<device>" or "node:<id>"
    pub device: String,
    pub source: PathBuf,
    pub target: PathBuf,
    pub codec: String,
    pub bitrate: Option<f64>,
    pub quality: Option<String>,
    pub hold_frames: i64,
    pub duration_us: Option<f64>,
    pub benchmark: bool,
    /// a clip the node's GPU cannot encode is encoded on the node's CPU (this server's own
    /// devices are all set to Off: nothing else can take it). An older node does not know it.
    pub cpu_too: bool,
}

/// What a remote encode tells the converter, as ffmpeg's process would.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildEvent {
    /// -progress lines ("out_time_us=…\nfps=…\nspeed=…x\nprogress=continue\n", "queued=1\n")
    Stdout(String),
    /// the end: code 0 (the encoded file is at the target), 1 (failed: encode it here), or None with the signal of a kill
    Close { code: Option<i32>, signal: Option<String> },
}

struct EncodeShared {
    closed: AtomicBool,
    /// the node answered for this clip
    reached: AtomicBool,
    tx: Mutex<Option<mpsc::Sender<ChildEvent>>>,
    controller: Cancel,
    upload: Mutex<Option<(Cancel, Arc<AtomicBool>)>>,
    job_id: Mutex<Option<String>>,
    target: Target,
    node_id: String,
    benchmark: bool,
    nodes: Nodes,
}

impl EncodeShared {
    fn emit(&self, text: String) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if let Some(tx) = &*self.tx.lock().unwrap() {
            let _ = tx.send(ChildEvent::Stdout(text));
        }
    }
    fn close(&self, code: Option<i32>, signal: Option<&str>) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if !self.benchmark {
            self.nodes.work(&self.node_id, -1);
        }
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(ChildEvent::Close { code, signal: signal.map(String::from) });
        }
    }
    /// the node deletes the clip and its encoded file
    fn forget(&self) {
        let Some(id) = self.job_id.lock().unwrap().take() else { return };
        let path = format!("/node/v1/jobs/{id}");
        let _ = request(&self.target, Options { method: "DELETE", ..Options::get(&path, 10_000) });
    }
    /// forget, not waited for. (Without a thread for it the node drops the clip by itself, once
    /// nobody has asked for it for a while.)
    fn forget_soon(self: &Arc<Self>) {
        let me = self.clone();
        let _ = std::thread::Builder::new().spawn(move || me.forget());
    }
}

/// The encode's handle: its events, and kill.
pub struct RemoteChild {
    pub events: mpsc::Receiver<ChildEvent>,
    pub killer: RemoteKill,
}

#[derive(Clone)]
pub struct RemoteKill(Arc<EncodeShared>);

impl RemoteKill {
    /// child.kill(signal): a clip that is all sent is let through (the node's
    /// answer holds the job's id, and without it the job could not be deleted there).
    pub fn kill(&self, signal: &str) -> bool {
        let s = self.0.clone();
        s.controller.abort();
        if let Some((c, sent)) = &*s.upload.lock().unwrap() {
            if !sent.load(Ordering::SeqCst) {
                c.abort();
            }
        }
        s.forget_soon();
        s.close(None, Some(signal));
        true
    }
}

impl RemoteChild {
    pub fn kill(&self, signal: &str) -> bool {
        self.killer.kill(signal)
    }
    /// Waits for the end: (code, signal); the progress lines are passed to `on_stdout`.
    pub fn wait_with(&self, mut on_stdout: impl FnMut(&str)) -> (Option<i32>, Option<String>) {
        while let Ok(e) = self.events.recv() {
            match e {
                ChildEvent::Stdout(s) => on_stdout(&s),
                ChildEvent::Close { code, signal } => return (code, signal),
            }
        }
        (None, None)
    }
    pub fn wait(&self) -> (Option<i32>, Option<String>) {
        self.wait_with(|_| {})
    }
}

struct Pending {
    done: Mutex<Option<Info>>,
    cv: Condvar,
}

/// A refresh under way: however it ends (its thread cannot start, or panics), those that wait for
/// it get an answer, and the next one can begin.
struct Refreshing {
    nodes: Nodes,
    node: Value,
    pending: Arc<Pending>,
    info: Option<Info>,
}

impl Refreshing {
    fn ask(&mut self) {
        self.info = Some(self.nodes.refresh_now(&self.node));
    }
}

impl Drop for Refreshing {
    fn drop(&mut self) {
        let id = self.node["id"].as_str().unwrap_or("");
        // (not asked: what is known of it, else that nothing is)
        let info = self.info.take().or_else(|| self.nodes.0.info.lock().unwrap_or_else(|p| p.into_inner()).get(id).cloned()).unwrap_or_else(|| Info {
            at: self.nodes.now(), online: false, error: Some("This server could not ask the node.".into()), name: None, encoders: json!({}), slots: None, busy: None, encoding: None,
            devices: stored_devices(&self.node), hardware: Value::Null, cpu_fallback: false, warming: 0,
        });
        self.nodes.0.refreshing.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
        *self.pending.done.lock().unwrap_or_else(|p| p.into_inner()) = Some(info);
        self.pending.cv.notify_all();
    }
}

struct NInner {
    ctx: Arc<dyn NodesCtx>,
    name: String,
    poll_ms: u64,
    info: Mutex<HashMap<String, Info>>,
    last_moved: Mutex<HashMap<String, i64>>,
    powers: Mutex<HashMap<String, (i64, Value)>>,
    working: Mutex<HashMap<String, i64>>,
    refreshing: Mutex<HashMap<String, Arc<Pending>>>,
    saving: Mutex<()>,
    /// the text of the list as it was last read, and the nodes in it
    listed: Mutex<(String, Arc<Vec<Value>>)>,
    /// the clips each node has now (by its id and address)
    followed: Mutex<HashMap<String, Arc<Follow>>>,
    /// when a node was last found gone with clips waiting to be sent to it
    lost_at: Mutex<HashMap<String, std::time::Instant>>,
    /// clips at once a job wanted of a node that could not be told: it is told when it is back
    owed: Mutex<HashMap<String, (String, Value)>>,
    /// (the tests') no thread can be started for a refresh
    #[cfg(test)]
    no_threads: AtomicBool,
}

/// createNodes({ db, log, audit, name, pollMs, onPower })
#[derive(Clone)]
pub struct Nodes(Arc<NInner>);

/// How often a clip that waits or moves (a slot, a busy node, the clip sent or brought back)
/// tells the converter it is alive: its stall watch sees no progress lines meanwhile.
const BEAT_MS: u64 = 30_000;
const BEAT: Duration = Duration::from_millis(BEAT_MS);

/// "alive=1" (a line the converter reads as nothing but resets its stall watch with), at most every BEAT_MS.
struct Beat {
    s: Arc<EncodeShared>,
    at: std::time::Instant,
}

impl Beat {
    fn new(s: &Arc<EncodeShared>) -> Beat {
        Beat { s: s.clone(), at: std::time::Instant::now() }
    }
    fn tick(&mut self) {
        if self.at.elapsed() >= Duration::from_millis(BEAT_MS) {
            self.at = std::time::Instant::now();
            self.s.emit("alive=1\n".into());
        }
    }
}

/// The clip as it is sent, beating as it goes.
struct BeatReader<R> {
    inner: R,
    beat: Beat,
    moves: Moves,
}

impl<R: std::io::Read> std::io::Read for BeatReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.moves.moved(n as u64);
        self.beat.tick();
        Ok(n)
    }
}

fn valid_job_id(v: &Value) -> Option<String> {
    v.as_str().filter(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))).map(String::from)
}

impl Nodes {
    pub fn new(ctx: Arc<dyn NodesCtx>, name: Option<String>, poll_ms: Option<u64>) -> Nodes {
        let name = name.unwrap_or_else(|| ctx.hostname());
        let kept = ctx.setting(POWERS_KEY).ok().flatten().unwrap_or(Value::Null);
        let powers = kept.as_object().into_iter().flatten().filter_map(|(id, p)| Some((id.clone(), (p["at"].as_i64()?, p.clone())))).collect();
        Nodes(Arc::new(NInner {
            ctx,
            name,
            poll_ms: poll_ms.unwrap_or(POLL_MS),
            info: Mutex::new(HashMap::new()),
            last_moved: Mutex::new(HashMap::new()),
            powers: Mutex::new(powers),
            working: Mutex::new(HashMap::new()),
            refreshing: Mutex::new(HashMap::new()),
            saving: Mutex::new(()),
            listed: Default::default(),
            followed: Mutex::new(HashMap::new()),
            lost_at: Mutex::new(HashMap::new()),
            owed: Mutex::new(HashMap::new()),
            #[cfg(test)]
            no_threads: AtomicBool::new(false),
        }))
    }

    #[cfg(test)]
    pub fn without_threads(&self, yes: bool) {
        self.0.no_threads.store(yes, Ordering::SeqCst);
    }

    fn now(&self) -> i64 {
        self.0.ctx.now_ms()
    }

    pub fn ctx(&self) -> &dyn NodesCtx {
        &*self.0.ctx
    }

    fn work(&self, id: &str, by: i64) {
        let mut w = self.0.working.lock().unwrap();
        let n = w.get(id).copied().unwrap_or(if by < 0 { 1 } else { 0 });
        w.insert(id.into(), (n + by).max(0));
    }

    #[cfg(test)]
    pub fn note_converting(&self, id: &str, by: i64) {
        self.work(id, by);
    }

    /// This server's conversions have clips on the node now (a benchmark's are not counted).
    pub fn converting_on(&self, id: &str) -> bool {
        self.0.working.lock().unwrap().get(id).copied().unwrap_or(0) > 0
    }

    /// manager.db failing: logged here (once), a 500 to whoever asked.
    fn db_failed(&self, e: String) -> NodeError {
        self.0.ctx.log(Level::Error, &format!("Paired nodes: {e}"));
        NodeError::new("Internal error", 500, "NODE_ERROR")
    }

    /// The paired nodes as stored (each with an id and a token); an error when they cannot be
    /// read (never none: saved, that would unpair every node).
    pub fn stored(&self) -> Result<Vec<Value>, NodeError> {
        Ok(self.listed()?.to_vec())
    }

    /// `stored`, shared. The list is read from manager.db each time, so whoever changed it, it is
    /// what it says now; only its text is not taken apart again while it is the same (it is asked for
    /// several times for each clip).
    fn listed(&self) -> Result<Arc<Vec<Value>>, NodeError> {
        let text = self.0.ctx.setting_text(SETTINGS_KEY).map_err(|e| self.db_failed(e))?.unwrap_or_default();
        {
            let had = self.0.listed.lock().unwrap_or_else(|p| p.into_inner());
            if had.0 == text {
                return Ok(had.1.clone());
            }
        }
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let list: Arc<Vec<Value>> = Arc::new(v.as_array().map(|a| a.iter().filter(|n| n["id"].is_string() && n["token"].is_string()).cloned().collect()).unwrap_or_default());
        *self.0.listed.lock().unwrap_or_else(|p| p.into_inner()) = (text, list.clone());
        Ok(list)
    }

    /// The nodes for what is only planned around or shown (lanes, power, hardware, the vehicles
    /// lists): none when they cannot be read (logged in `stored`).
    fn known(&self) -> Arc<Vec<Value>> {
        self.listed().unwrap_or_default()
    }

    fn save(&self, list: &[Value]) -> Result<(), NodeError> {
        self.0.ctx.set_setting(SETTINGS_KEY, &Value::Array(list.to_vec())).map_err(|e| self.db_failed(e))
    }

    fn by_id(&self, id: &str) -> Result<Option<Value>, NodeError> {
        Ok(self.listed()?.iter().find(|n| n["id"].as_str() == Some(id)).cloned())
    }

    /// stored().map(n => n.id === id ? change(n) : n), saved
    fn update(&self, id: &str, change: impl Fn(&mut Map<String, Value>)) -> Result<(), NodeError> {
        let _g = self.0.saving.lock().unwrap();
        let list: Vec<Value> = self.stored()?.into_iter().map(|mut n| {
            if n["id"].as_str() == Some(id) {
                if let Some(o) = n.as_object_mut() {
                    change(o);
                }
            }
            n
        }).collect();
        self.save(&list)
    }

    fn target(node: &Value) -> Target {
        Target {
            host: super::js_text(&node["host"]),
            port: safe_int(&node["port"]).filter(|p| (1..=65535).contains(p)).unwrap_or(9000) as u16,
            token: node["token"].as_str().map(String::from),
            pin: Pin::from_json(&node["pin"]),
        }
    }

    /// Writes what each node used (see POWERS_KEY), when that changed. (under `saving`)
    fn keep_powers(&self) {
        let now: Map<String, Value> = {
            let p = self.0.powers.lock().unwrap();
            let mut ids: Vec<&String> = p.keys().collect();
            ids.sort();
            ids.into_iter().map(|id| (id.clone(), json!({ "at": p[id].0, "todayWh": p[id].1["todayWh"], "weekWh": p[id].1["weekWh"] }))).collect()
        };
        let now = Value::Object(now);
        // (a figure for the totals only: not kept, it is missing after a restart, as before)
        if let Ok(had) = self.0.ctx.setting(POWERS_KEY) {
            if had.unwrap_or_else(|| json!({})) != now {
                if let Err(e) = self.0.ctx.set_setting(POWERS_KEY, &now) {
                    self.0.ctx.log(Level::Warn, &format!("What the nodes used last was not kept: {e}"));
                }
            }
        }
    }

    /// This server stops.
    pub fn close(&self) {
        let _g = self.0.saving.lock().unwrap();
        self.keep_powers();
    }

    pub(super) fn note_power(&self, id: &str, json: &Value) {
        let power = clean_report(&json["power"]);
        if power.is_null() {
            self.0.powers.lock().unwrap().remove(id);
            return;
        }
        let at = self.now();
        let w = power["totalW"].as_f64();
        self.0.powers.lock().unwrap().insert(id.into(), (at, power));
        let encoding = self.0.working.lock().unwrap().get(id).copied().unwrap_or(0) > 0;
        self.0.ctx.node_power(id, at, w, encoding);
    }

    /// refresh(node): asks the node for /node/v1/info (8 s).
    fn refresh_now(&self, node: &Value) -> Info {
        let id = node["id"].as_str().unwrap_or("").to_string();
        let result: Result<Info, NodeError> = (|| {
            let r = request(&Nodes::target(node), info_request(8000))?;
            if r.status != 200 || !crate::ops::js::truthy(&r.json) {
                let e = peer_text(&r.json["error"], 160);
                return Err(NodeError::new(if e.is_empty() { format!("HTTP {}", r.status) } else { e }, 502, "NODE_ERROR"));
            }
            let j = &r.json;
            let enc = &j["encoders"];
            let devices = parse_devices(&j["devices"]);
            let info = Info {
                at: self.now(),
                online: true,
                error: None,
                name: Some(match j["name"].as_str() {
                    Some(n) => peer_str(n, 64),
                    None => super::js_text(&node["name"]),
                }),
                encoders: json!({ "h265": clean_encoder(&enc["h265"]), "av1": clean_encoder(&enc["av1"]) }),
                slots: safe_int(&j["slots"]).map(|s| s.clamp(1, MAX_SLOTS)),
                busy: safe_int(&j["busy"]),
                encoding: safe_int(&j["encoding"]),
                devices: devices.clone(),
                hardware: parse_hardware(&j["hardware"]),
                cpu_fallback: j["cpuFallback"] == json!(true),
                warming: warming(self.0.info.lock().unwrap().get(&id), self.now(), &j["power"]),
            };
            // remembered with the node when they change, for when it does not answer (a list that
            // cannot be read or kept is logged in stored or save: the node still answered)
            let _g = self.0.saving.lock().unwrap();
            let current = self.by_id(&id);
            if matches!(current, Ok(None)) {
                return Ok(info);
            }
            self.0.info.lock().unwrap().insert(id.clone(), info.clone());
            self.note_power(&id, j);
            if let Ok(Some(current)) = current {
                let now_listed = devices.as_deref().map(listed_of).unwrap_or(Value::Null);
                let kept = current.get("devices").cloned().filter(|d| crate::ops::js::truthy(d)).unwrap_or(Value::Null);
                if kept.to_string() != now_listed.to_string() {
                    if let Ok(stored) = self.stored() {
                        let list: Vec<Value> = stored.into_iter().map(|mut n| {
                            if n["id"].as_str() == Some(&id) {
                                if let Some(o) = n.as_object_mut() {
                                    o.shift_remove("devices");
                                    if !now_listed.is_null() {
                                        o.insert("devices".into(), now_listed.clone());
                                    }
                                }
                            }
                            n
                        }).collect();
                        self.save(&list).ok();
                    }
                }
            }
            Ok(info)
        })();
        match result {
            Ok(info) => {
                // (a job set its number while it was away)
                let owed = self.0.owed.lock().unwrap().remove(&id);
                match owed {
                    Some((lane, slots)) => {
                        let _ = self.set_job_slots(&lane, &slots);
                        self.0.info.lock().unwrap().get(&id).cloned().unwrap_or(info)
                    }
                    None => info,
                }
            }
            Err(e) => self.note_off(node, &e),
        }
    }

    /// The node does not answer: offline, its devices as last known, so their lanes stay.
    fn note_off(&self, node: &Value, e: &NodeError) -> Info {
        let id = node["id"].as_str().unwrap_or("").to_string();
        let before = self.0.info.lock().unwrap().get(&id).cloned();
        let listed = self.by_id(&id);
        let known = before.as_ref().and_then(|b| b.devices.clone()).or_else(|| listed.ok().flatten().and_then(|n| stored_devices(&n)));
        let stopped = before.as_ref().is_some_and(|b| b.online);
        let info = Info { at: self.now(), online: false, error: Some(e.message.clone()), name: None, encoders: json!({}), slots: None, busy: None, encoding: None, devices: known, hardware: before.map(|b| b.hardware).unwrap_or(Value::Null), cpu_fallback: false, warming: 0 };
        let _g = self.0.saving.lock().unwrap();
        // (kept only while the node is still listed: one removed while it was asked is not
        // brought back; a list that cannot be read keeps it, as before)
        if !matches!(self.by_id(&id), Ok(None)) {
            self.0.info.lock().unwrap().insert(id, info.clone());
            if stopped {
                self.keep_powers();
            }
        }
        info
    }

    /// The node is gone, with clips here waiting for it: offline from now on, and those still in
    /// line to be sent to it need not wait any more.
    pub(super) fn lost(&self, node: &Value, e: &NodeError) {
        self.note_off(node, e);
        let id = super::js_text(&node["id"]);
        self.0.lost_at.lock().unwrap().insert(id.clone(), std::time::Instant::now());
        uploads().wake(&id);
        // (those on their way to it and back would wait for their connections' time to run out, and
        // the other nodes' clips for their places)
        uploads().cut(&id);
        downloads().cut(&id);
        // (its other connections lead nowhere either)
        let t = Nodes::target(node);
        client::kept::forget(&t.host, t.port);
    }

    fn lost_since(&self, id: &str, from: std::time::Instant) -> bool {
        self.0.lost_at.lock().unwrap().get(id).is_some_and(|t| *t >= from)
    }

    /// Whether the node is known to be off: what it said when it was last asked, for OFF_FOR_MS;
    /// after that it is asked again, once for all the clips that want to know.
    fn known_off(&self, node: &Value) -> bool {
        let id = super::js_text(&node["id"]);
        let Some((at, false)) = self.0.info.lock().unwrap().get(&id).map(|i| (i.at, i.online)) else { return false };
        if (self.now() - at).abs() < OFF_FOR_MS {
            return true;
        }
        Nodes::wait(&self.start_refresh(node), Some(ASKED_FOR_ALL)).is_some_and(|i| !i.online)
    }

    /// The node has clips of this server's conversions: it is asked for its info (its power, for
    /// the job's energy) as often as when its page is open.
    pub(super) fn note_while_converting(&self, node: &Value) {
        let id = super::js_text(&node["id"]);
        let at = self.0.info.lock().unwrap().get(&id).map(|i| i.at).unwrap_or(0);
        if self.now() - at >= INFO_TTL_MS && self.converting_on(&id) {
            let _ = self.fresh(node);
        }
    }

    /// Follows a clip the node took (one thread per node asks for all of them).
    fn follow(&self, node: &Value, target: &Target, job: &str, device: Option<String>) -> Result<Followed, NodeError> {
        let key = format!("{}|{}|{}", super::js_text(&node["id"]), target.host, target.port);
        let of = self.0.followed.lock().unwrap().entry(key).or_insert_with(|| Arc::new(Follow::new(self.clone(), node.clone(), target.clone(), self.0.poll_ms))).clone();
        of.add(job, device)
    }

    pub(super) fn tidy_followed(&self) {
        self.0.followed.lock().unwrap().retain(|_, f| !f.idle());
    }

    /// A refresh in the background (one at a time per node): its result to wait for.
    fn start_refresh(&self, node: &Value) -> Arc<Pending> {
        let id = node["id"].as_str().unwrap_or("").to_string();
        let mut r = self.0.refreshing.lock().unwrap();
        if let Some(p) = r.get(&id) {
            return p.clone();
        }
        let p = Arc::new(Pending { done: Mutex::new(None), cv: Condvar::new() });
        r.insert(id.clone(), p.clone());
        drop(r);
        let mut asks = Refreshing { nodes: self.clone(), node: node.clone(), pending: p.clone(), info: None };
        let thread = std::thread::Builder::new();
        #[cfg(test)]
        let thread = if self.0.no_threads.load(Ordering::SeqCst) { thread.stack_size(1 << 60) } else { thread };
        // (a thread that does not start drops what it was to run, and that answers)
        let _ = thread.spawn(move || asks.ask());
        p
    }

    fn wait(p: &Pending, limit: Option<Duration>) -> Option<Info> {
        let mut g = p.done.lock().unwrap();
        match limit {
            None => {
                while g.is_none() {
                    g = p.cv.wait(g).unwrap();
                }
            }
            Some(d) => {
                let end = std::time::Instant::now() + d;
                while g.is_none() {
                    let left = end.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    g = p.cv.wait_timeout(g, left).unwrap().0;
                }
            }
        }
        g.clone()
    }

    /// fresh(node): what is known, asked again after 30 s in the background; nothing known: the
    /// answer to wait for.
    fn fresh(&self, node: &Value) -> Result<Info, Arc<Pending>> {
        let id = node["id"].as_str().unwrap_or("");
        let known = self.0.info.lock().unwrap().get(id).cloned();
        match known {
            Some(k) if self.now() - k.at < k.ttl_ms() => Ok(k),
            known => {
                let p = self.start_refresh(node);
                known.ok_or(p)
            }
        }
    }

    /// refresh(id) as nodes.js exports it: None when there is no such node (or the nodes
    /// cannot be read, logged in `stored`).
    pub fn refresh(&self, id: &str) -> Option<Info> {
        let node = self.by_id(id).ok()??;
        Some(self.refresh_now(&node))
    }

    pub fn has(&self, id: &str) -> Result<bool, NodeError> {
        Ok(self.listed()?.iter().any(|n| n["id"].as_str() == Some(id)))
    }

    /// The paired nodes as encoding devices for the converter's lanes (none when the nodes cannot
    /// be read, logged in `stored`).
    pub fn list(&self) -> Vec<Value> {
        self.list_checked().unwrap_or_default()
    }

    /// list(), with an error when the paired nodes cannot be read (an answer never leaves them out).
    pub fn list_checked(&self) -> Result<Vec<Value>, NodeError> {
        let nodes = self.listed()?;
        // (only those nothing is known of are waited for, all at the same time)
        let infos: Vec<Result<Info, Arc<Pending>>> = nodes.iter().map(|n| self.fresh(n)).collect();
        let infos: Vec<Option<Info>> = infos.into_iter().map(|i| i.map_or_else(|p| Nodes::wait(&p, None), Some)).collect();
        let mut out = Vec::new();
        for (node, i) in nodes.iter().zip(infos) {
            let Some(i) = i else { continue };
            let (nid, nname) = (super::js_text(&node["id"]), node["name"].clone());
            let name_text = crate::ops::js::to_string(&nname);
            let online = i.online;
            // (the number the owner set last under Nodes, see use_count: the pages' own rows follow it)
            let at_once = &node["atOnce"];
            let Some(devices) = &i.devices else {
                let mut row = json!({
                    "id": format!("node:{nid}"), "kind": "node", "nodeId": nid, "nodeName": nname, "deviceName": null, "name": format!("{name_text} (node)"),
                    "node": null, "index": null, "pci": null, "slots": i.slots,
                    "online": online, "encoders": if online { i.encoders.clone() } else { json!({ "h265": null, "av1": null }) }
                });
                if at_once["device"].is_null() && at_once.is_object() {
                    row["atOnce"] = json!({ "count": at_once["count"], "at": at_once["at"] });
                }
                out.push(row);
                continue;
            };
            let fallback = default_device_of(Some(devices));
            let set_on = at_once["device"].as_str().or(fallback.as_deref()).filter(|_| at_once.is_object());
            // what its CPU encodes with, for a clip one of its GPUs cannot encode
            let on_cpu = devices.iter().find(|d| d.id == "cpu" && online && i.cpu_fallback).map(|d| d.encoders_json());
            for d in devices {
                let mut row = json!({
                    "id": format!("node:{nid}@{}", d.id), "kind": "node", "nodeId": nid, "nodeName": nname,
                    "deviceId": d.id, "deviceKind": d.kind, "deviceName": d.name, "name": format!("{name_text} · {}", d.name),
                    "isDefault": Some(&d.id) == fallback.as_ref(),
                    "node": null, "index": null, "pci": null, "slots": d.slots,
                    "online": online, "encoders": if online { d.encoders_json() } else { json!({ "h265": null, "av1": null }) }
                });
                if let Some(e) = on_cpu.as_ref().filter(|_| d.id != "cpu") {
                    row["cpuFallback"] = e.clone();
                }
                if set_on == Some(d.id.as_str()) {
                    row["atOnce"] = json!({ "count": at_once["count"], "at": at_once["at"] });
                }
                out.push(row);
            }
        }
        Ok(out)
    }

    /// Each paired node's power for "All servers": [{ id, name, online, power }]. Never waits.
    pub fn power(&self) -> Vec<Value> {
        let t = self.now();
        self.known().iter().map(|node| {
            let _ = self.fresh(node);
            let id = super::js_text(&node["id"]);
            let online = self.0.info.lock().unwrap().get(&id).is_some_and(|i| i.online);
            let p = self.0.powers.lock().unwrap().get(&id).cloned();
            let power = match p {
                Some((at, power)) if online && t - at <= POWER_STALE_MS => power,
                // (asleep or off: the energy it used today and this week stays counted)
                Some((at, power)) => last_known(&power, at, t),
                None => Value::Null,
            };
            json!({ "id": id, "name": node["name"], "online": online, "power": power })
        }).collect()
    }

    /// power() as ops' NodeRow (OpsCtx::node_powers).
    pub fn power_rows(&self) -> Vec<NodeRow> {
        self.power().into_iter().map(|v| NodeRow { id: super::js_text(&v["id"]), name: crate::ops::js::to_string(&v["name"]), online: v["online"] == json!(true), power: v["power"].clone() }).collect()
    }

    /// Each paired node's hardware as it last named it, for the heartbeat. Never waits.
    pub fn hardware(&self) -> Vec<Value> {
        self.known().iter().map(|node| {
            let _ = self.fresh(node);
            let id = super::js_text(&node["id"]);
            let i = self.0.info.lock().unwrap().get(&id).cloned();
            let devices = i.as_ref().and_then(|i| i.devices.clone()).or_else(|| stored_devices(node));
            json!({ "id": id, "hardware": i.map(|i| i.hardware).unwrap_or(Value::Null),
                "devices": devices.map(|d| listed_of(&d)).unwrap_or(Value::Null) })
        }).collect()
    }

    /// What the Nodes page shows (a node slow to answer is shown as last known after 1.5 s).
    pub fn overview(&self) -> Result<Vec<Value>, NodeError> {
        let nodes = self.listed()?;
        let pending: Vec<Arc<Pending>> = nodes.iter().map(|n| self.start_refresh(n)).collect();
        let end = std::time::Instant::now() + Duration::from_millis(1500);
        for p in &pending {
            Nodes::wait(p, Some(end.saturating_duration_since(std::time::Instant::now())));
        }
        Ok(nodes.iter().map(|node| {
            let id = super::js_text(&node["id"]);
            let i = self.0.info.lock().unwrap().get(&id).cloned();
            let devices = i.as_ref().and_then(|i| i.devices.clone());
            let fallback = default_device_of(devices.as_ref());
            let slots = match &devices {
                Some(d) => json!(d.iter().map(|x| x.slots.unwrap_or(0)).sum::<i64>()),
                None => json!(i.as_ref().and_then(|i| i.slots)),
            };
            let online = i.as_ref().is_some_and(|i| i.online);
            let mut o = Map::new();
            o.insert("id".into(), node["id"].clone());
            o.insert("name".into(), node["name"].clone());
            o.insert("address".into(), json!(address_text(node)));
            if let Some(p) = node.get("pairedAt") {
                o.insert("pairedAt".into(), p.clone());
            }
            o.insert("online".into(), json!(online));
            o.insert("error".into(), if online { Value::Null } else { json!(i.as_ref().and_then(|i| i.error.clone()).filter(|e| !e.is_empty())) });
            o.insert("encoders".into(), i.as_ref().map(|i| i.encoders.clone()).unwrap_or_else(|| json!({})));
            o.insert("slots".into(), slots);
            o.insert("busy".into(), json!(i.as_ref().and_then(|i| i.busy)));
            o.insert("encoding".into(), json!(i.as_ref().and_then(|i| i.encoding)));
            o.insert("devices".into(), match &devices {
                Some(d) => Value::Array(d.iter().map(|x| json!({ "id": x.id, "lane": format!("node:{id}@{}", x.id), "kind": x.kind, "name": x.name, "encoders": x.encoders_json(), "slots": x.slots, "isDefault": Some(&x.id) == fallback.as_ref() })).collect()),
                None => Value::Null,
            });
            o.insert("defaultLane".into(), json!(match (&devices, &fallback) {
                (Some(_), Some(f)) => format!("node:{id}@{f}"),
                (Some(_), None) => format!("node:{id}@undefined"),
                _ => format!("node:{id}"),
            }));
            o.insert("defaultDeviceName".into(), match &devices {
                Some(d) => json!(d.iter().find(|x| Some(&x.id) == fallback.as_ref()).map(|x| x.name.clone()).filter(|n| !n.is_empty())),
                None => Value::Null,
            });
            o.insert("fingerprint".into(), json!(node["pin"]["fingerprint"].as_str().filter(|f| !f.is_empty())));
            o.insert("cars".into(), if node["cars"].is_array() { node["cars"].clone() } else { json!([]) });
            o.insert("trusted".into(), json!(node["trusted"] == json!(true)));
            Value::Object(o)
        }).collect())
    }

    /// Pairs with a node that is showing a pairing code.
    pub fn add(&self, address: &Value, code: &Value) -> Result<Value, NodeError> {
        let Some((host, port)) = parse_address(address) else { return Err(NodeError::bad("Enter the node's address, like 192.168.1.30 or nas.local:9000.")) };
        let key = normalize_code(code);
        if key.chars().count() != 12 {
            return Err(NodeError::bad("Enter the 12-character pairing code shown on the node."));
        }
        let nodes = self.listed()?;
        if nodes.len() >= MAX_NODES {
            return Err(NodeError::bad(format!("At most {MAX_NODES} nodes.")));
        }
        if nodes.iter().any(|n| n["host"].as_str() == Some(&host) && safe_int(&n["port"]) == Some(port as i64)) {
            return Err(NodeError::bad("That node is already paired."));
        }
        // pairing: no pin yet; the code proves both sides saw the same certificate
        let probe = connect_pinned(&host, port, None, 10_000)?;
        let _ = probe.tcp.shutdown(std::net::Shutdown::Both);
        let my_name = super::js_slice(&self.0.name, 64);
        let proof = hmac_hex(&key, &pair_text::main(&probe.fingerprint, &my_name));
        let draft = Target { host: host.clone(), port, token: None, pin: None };
        let body = serde_json::to_vec(&json!({ "name": my_name, "proof": proof })).unwrap();
        let r = request(&draft, Options {
            method: "POST", path: "/node/v1/pair", pin: Some(Pin { fingerprint: Some(probe.fingerprint.clone()), authority: None }),
            headers: vec![("Content-Type".into(), "application/json".into())], body: Body::Bytes(body), timeout_ms: 15_000, deadline_ms: None, on_response: None, cancel: None,
        })?;
        if r.status == 404 {
            return Err(NodeError::new("That server is not set up as a node: on its Nodes page, show a pairing code first.", 409, "NODE_ERROR"));
        }
        if r.status != 200 {
            let e = peer_text(&r.json["error"], 160);
            return Err(NodeError::new(if e.is_empty() { format!("The node refused ({}).", r.status) } else { e }, if r.status == 403 { 403 } else { 502 }, "NODE_ERROR"));
        }
        let token = r.json["token"].as_str().filter(|t| t.len() == 43 && t.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'));
        let verified = token.is_some_and(|t| r.json["proof"].as_str().is_some_and(|p| same_hex(p, &hmac_hex(&key, &pair_text::worker(&probe.fingerprint, t)))));
        if !verified {
            return Err(NodeError::new("The node's answer could not be verified, so it was not paired.", 502, "NODE_ERROR"));
        }
        let token = token.unwrap().to_string();
        // its certificate authority, when it issued the certificate seen now
        let authority = accept_authority(&r.json["authority"], &probe.raw);
        let mut id: String = base64url(&random_bytes(9)).to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect();
        while id.len() < 12 {
            id.push('0');
        }
        id.truncate(12);
        let name = Some(peer_text(&r.json["name"], 64)).filter(|n| !n.is_empty()).unwrap_or_else(|| host.clone());
        let node = json!({ "id": id, "name": name, "host": host, "port": port, "token": token, "pin": { "fingerprint": probe.fingerprint, "authority": authority }, "pairedAt": self.now() });
        {
            let _g = self.0.saving.lock().unwrap();
            let mut list = self.stored()?;
            list.push(node.clone());
            self.save(&list)?;
        }
        self.refresh_now(&node);
        Ok(node)
    }

    /// A name of your own for the node: Ok(None) when there is no such node.
    pub fn rename(&self, id: &str, new_name: &Value) -> Result<Option<(Value, String)>, NodeError> {
        let Some(node) = self.by_id(id)? else { return Ok(None) };
        let Some(s) = new_name.as_str() else { return Err(NodeError::bad("Enter a name.")) };
        let clean = peer_str(s, 64);
        if clean.is_empty() {
            return Err(NodeError::bad("Enter a name."));
        }
        self.update(id, |o| {
            o.insert("name".into(), json!(clean));
        })?;
        Ok(Some((node["name"].clone(), clean)))
    }

    /// The node's address changed (a new one from the router): kept only when the same node answers
    /// there, with its pinned certificate and this pairing's token. Its id, and so its lanes, name,
    /// vehicles and trust, stay. Ok(None) when there is no such node.
    pub fn set_address(&self, id: &str, address: &Value) -> Result<Option<(String, String)>, NodeError> {
        let Some((host, port)) = parse_address(address) else { return Err(NodeError::bad("Enter the node's address, like 192.168.1.30 or nas.local:9000.")) };
        let nodes = self.listed()?;
        let Some(node) = nodes.iter().find(|n| n["id"].as_str() == Some(id)).cloned() else { return Ok(None) };
        if nodes.iter().any(|n| n["id"] != node["id"] && n["host"].as_str() == Some(&host) && safe_int(&n["port"]) == Some(port as i64)) {
            return Err(NodeError::bad("Another node is already paired at that address."));
        }
        let mut moved = node.clone();
        moved["host"] = json!(host);
        moved["port"] = json!(port);
        let target = Nodes::target(&moved);
        // (without a pin any server would be believed, and be sent the token)
        if target.pin.is_none() {
            return Err(NodeError::bad("This node's certificate is not known: remove it and pair it again."));
        }
        let r = request(&target, info_request(8000))?;
        if r.status != 200 || !crate::ops::js::truthy(&r.json) {
            let e = peer_text(&r.json["error"], 160);
            return Err(NodeError::new(format!("The node answered at that address, but refused ({}). Its address was not changed.", if e.is_empty() { format!("HTTP {}", r.status) } else { e }), 502, "NODE_ERROR"));
        }
        self.update(id, |o| {
            o.insert("host".into(), json!(host));
            o.insert("port".into(), json!(port));
        })?;
        let was = Nodes::target(&node);
        client::kept::forget(&was.host, was.port);
        self.refresh_now(&moved);
        Ok(Some((address_text(&node), address_text(&moved))))
    }

    /// The vehicles a node converts for first, in order (at most 64).
    pub fn set_cars(&self, id: &str, cars: &Value) -> Result<Option<Vec<String>>, NodeError> {
        if self.by_id(id)?.is_none() {
            return Ok(None);
        }
        let ok = |c: &Value| c.as_str().is_some_and(|s| {
            let b = s.as_bytes();
            !b.is_empty() && b.len() <= 64 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
        });
        let Some(a) = cars.as_array().filter(|a| a.len() <= 64 && a.iter().all(ok)) else { return Err(NodeError::bad("A list of vehicles, at most 64.")) };
        let mut list: Vec<String> = Vec::new();
        for c in a {
            let c = c.as_str().unwrap().to_string();
            if !list.contains(&c) {
                list.push(c);
            }
        }
        let v = json!(list);
        self.update(id, |o| {
            o.insert("cars".into(), v.clone());
        })?;
        Ok(Some(list))
    }

    /// Trusted: its encodes skip the picture check here. None when there is no such node.
    pub fn set_trusted(&self, id: &str, trusted: &Value) -> Result<Option<bool>, NodeError> {
        if self.by_id(id)?.is_none() {
            return Ok(None);
        }
        let t = trusted == &json!(true);
        self.update(id, |o| {
            o.insert("trusted".into(), json!(t));
        })?;
        Ok(Some(t))
    }

    /// The node of any lane ("node:<id>@<device>", "node:<id>" or a plain id).
    pub fn node_id_of(id: &str) -> String {
        match node_key_of(id) {
            Some(k) => k["node:".len()..].to_string(),
            None => id.split('@').next().unwrap_or("").to_string(),
        }
    }

    /// (a node that cannot be read is not trusted: its encodes get the picture check)
    pub fn trusted(&self, id: &str) -> bool {
        self.by_id(&Nodes::node_id_of(id)).ok().flatten().is_some_and(|n| n["trusted"] == json!(true))
    }

    /// A vehicle removed: out of every node's Vehicles first list (a list that cannot be read
    /// or kept is logged in stored or save).
    pub fn forget_car(&self, car: &str) {
        let _g = self.0.saving.lock().unwrap();
        let Ok(all) = self.stored() else { return };
        let has = |n: &Value| n["cars"].as_array().is_some_and(|a| a.iter().any(|c| c.as_str() == Some(car)));
        if !all.iter().any(has) {
            return;
        }
        let list: Vec<Value> = all.into_iter().map(|mut n| {
            if has(&n) {
                let kept: Vec<Value> = n["cars"].as_array().unwrap().iter().filter(|c| c.as_str() != Some(car)).cloned().collect();
                n.as_object_mut().unwrap().insert("cars".into(), Value::Array(kept));
            }
            n
        }).collect();
        self.save(&list).ok();
    }

    /// { 'node:<id>': [vehicle id, ...] } for the nodes that have a list.
    pub fn car_lists(&self) -> IndexMap<String, Vec<String>> {
        self.known().iter().filter_map(|n| {
            let a = n["cars"].as_array().filter(|a| !a.is_empty())?;
            Some((format!("node:{}", super::js_text(&n["id"])), a.iter().map(super::js_text).collect()))
        }).collect()
    }

    pub fn remove(&self, id: &str) -> Result<Option<Value>, NodeError> {
        let Some(node) = self.by_id(id)? else { return Ok(None) };
        {
            let _g = self.0.saving.lock().unwrap();
            let list: Vec<Value> = self.stored()?.into_iter().filter(|n| n["id"].as_str() != Some(id)).collect();
            self.save(&list)?;
            // (under `saving`: a refresh that ends after this sees the node gone and keeps nothing)
            self.0.info.lock().unwrap().remove(id);
            self.0.powers.lock().unwrap().remove(id);
            self.0.working.lock().unwrap().remove(id);
            self.0.lost_at.lock().unwrap().remove(id);
            self.0.owed.lock().unwrap().remove(id);
        }
        let t = Nodes::target(&node);
        client::kept::forget(&t.host, t.port);
        Ok(Some(node))
    }

    fn known_devices(&self, node: &Value) -> Option<Vec<NodeDevice>> {
        let id = super::js_text(&node["id"]);
        self.0.info.lock().unwrap().get(&id).and_then(|i| i.devices.clone()).or_else(|| stored_devices(node))
    }

    /// The converter's remoteEncode: sends `source` to the node, follows its
    /// progress and writes the encoded file to `target` (created new).
    pub fn encode(&self, req: EncodeRequest) -> Result<RemoteChild, NodeError> {
        let Some(node) = self.by_id(&Nodes::node_id_of(&req.device))? else { return Err(NodeError::new("No such node.", 404, "NODE_ERROR")) };
        let node_id = super::js_text(&node["id"]);
        let on_device = node_device_of(&req.device).map(String::from).or_else(|| default_device_of(self.known_devices(&node).as_ref()));
        let (tx, rx) = mpsc::channel();
        if !req.benchmark {
            self.work(&node_id, 1);
        }
        let shared = Arc::new(EncodeShared {
            closed: AtomicBool::new(false),
            reached: AtomicBool::new(false),
            tx: Mutex::new(Some(tx)),
            controller: Cancel::new(),
            upload: Mutex::new(None),
            job_id: Mutex::new(None),
            target: Nodes::target(&node),
            node_id: node_id.clone(),
            benchmark: req.benchmark,
            nodes: self.clone(),
        });
        let me = self.clone();
        let s = shared.clone();
        let node_name = crate::ops::js::to_string(&node["name"]);
        let started = std::thread::Builder::new().spawn(move || {
            match me.run_encode(&s, &node, &req, on_device) {
                Ok(true) => {
                    s.forget();
                    s.close(Some(0), None);
                }
                // (cancelled: a job the node accepted just as the kill came is deleted there too;
                // forget sends it once at most)
                Ok(false) => s.forget_soon(),
                Err(e) => {
                    if s.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    if e.code != "CANCELLED" {
                        me.0.ctx.log(Level::Warn, &format!("Node {node_name}: {}", e.message));
                    }
                    s.forget_soon();
                    let why = match e.code {
                        "NODE_BUSY" => Some(BUSY_LINE),
                        "NODE_WAITED" => Some(WAITED_LINE),
                        "NODE_FORGOT" => Some(FORGOT_LINE),
                        "NODE_UNREACHABLE" | "NODE_TIMEOUT" => Some(if s.reached.load(Ordering::SeqCst) { LOST_LINE } else { UNREACHABLE_LINE }),
                        _ => None,
                    };
                    if let Some(line) = why {
                        s.emit(format!("{line}\n"));
                    }
                    if e.code != "CANCELLED" {
                        s.emit(format!("{WHY_LINE}{}\n", peer_str(&e.message, 360)));
                    }
                    s.close(Some(1), None);
                }
            }
        });
        if let Err(e) = started {
            shared.close(None, None);
            return Err(NodeError::new(format!("This server could not start sending the clip ({}).", client::errno_name(&e)), 500, "NODE_ERROR"));
        }
        Ok(RemoteChild { events: rx, killer: RemoteKill(shared) })
    }

    /// The encode itself: Ok(true) done, Ok(false) cancelled (kill already closed it).
    fn run_encode(&self, s: &Arc<EncodeShared>, node: &Value, req: &EncodeRequest, on_device: Option<String>) -> Result<bool, NodeError> {
        let controller = &s.controller;
        let node_id = &s.node_id;
        let size = std::fs::metadata(&req.source).map_err(|e| NodeError::new(format!("This server could not read the clip ({}).", client::errno_name(&e)), 500, "NODE_ERROR"))?.len();
        let mut settings = Map::new();
        settings.insert("codec".into(), json!(req.codec));
        settings.insert("holdFrames".into(), json!(req.hold_frames));
        match req.quality.as_deref().filter(|q| !q.is_empty()) {
            Some(q) => {
                settings.insert("quality".into(), json!(q));
            }
            None => {
                if let Some(b) = req.bitrate {
                    settings.insert("bitrate".into(), jnum(b));
                }
            }
        }
        if let Some(d) = req.duration_us.filter(|d| *d != 0.0 && d.is_finite()) {
            settings.insert("durationUs".into(), jnum(d));
        }
        if let Some(d) = &on_device {
            settings.insert("device".into(), json!(d));
        }
        let settings = Value::Object(settings).to_string();
        let target = &s.target;
        let gone = |e: String| NodeError::new(if e.is_empty() { "Could not reach the node.".into() } else { e }, 502, "NODE_UNREACHABLE");
        if self.known_off(node) {
            return Err(gone(String::new()));
        }
        let mut wait_until = self.now() + if req.benchmark { BENCHMARK_BUSY_WAIT_MS } else { BUSY_WAIT_MS };
        let mut beat = Beat::new(s);
        // why the node did not take the clip when it last said "not now"
        let mut not_now = String::new();
        let sent: Answer;
        // (a node with fewer clips is sent one before a node with more)
        let _there;
        let mut silent = 0;
        let mut starts: Option<i64> = None;
        loop {
            let free = match request(target, Options { cancel: Some(controller), ..info_request(10_000) }) {
                Ok(a) => a,
                Err(e) if e.code == "CANCELLED" => return Err(e),
                // asked once more, for all the clips that wait for it; unreachable: fail over at
                // once (only a node that answers "busy" is waited for)
                Err(e) => {
                    let again = Nodes::wait(&self.start_refresh(node), Some(ASKED_FOR_ALL));
                    if !matches!(e.code, "NODE_UNREACHABLE" | "NODE_TIMEOUT") || again.is_none_or(|i| !i.online) {
                        self.lost(node, &e);
                        return Err(gone(String::new()));
                    }
                    // (it answers that and not this, time after time: no use either)
                    silent += 1;
                    if silent >= ASKED_IN_VAIN {
                        return Err(gone(String::new()));
                    }
                    if controller.wait(Duration::from_millis(self.0.poll_ms)) {
                        return Ok(false);
                    }
                    continue;
                }
            };
            silent = 0;
            s.reached.store(true, Ordering::SeqCst);
            if free.status != 200 {
                return Err(gone(peer_text(&free.json["error"], 160)));
            }
            if !req.benchmark {
                self.note_power(node_id, &free.json);
            }
            let mut state = if crate::ops::js::truthy(&free.json) { free.json.clone() } else { json!({}) };
            if let Some(dev) = &on_device {
                let Some(list) = state["devices"].as_array() else {
                    if !req.benchmark && self.now() - *starts.get_or_insert(self.now()) < STARTS_MS {
                        if controller.wait(Duration::from_millis(BUSY_POLL_MS)) {
                            return Ok(false);
                        }
                        beat.tick();
                        continue;
                    }
                    return Err(NodeError::new("The node did not list its devices: it may still be starting.", 502, "NODE_DEVICE_GONE"));
                };
                let listed = list.iter().find(|d| d["id"].as_str() == Some(dev)).cloned();
                match listed {
                    Some(l) => state = l,
                    None => return Err(NodeError::new("The node no longer has that device.", 502, "NODE_DEVICE_GONE")),
                }
            }
            let capacity = safe_int(&state["capacity"]).or_else(|| safe_int(&state["slots"]));
            let busy = !req.benchmark && capacity.is_some() && safe_int(&state["busy"]).is_some_and(|b| b >= capacity.unwrap());
            if !busy {
                if controller.aborted() {
                    return Ok(false);
                }
                let (from, began) = (std::time::Instant::now(), self.now());
                let t = mark();
                let slot = match uploads().take(node_id, controller, BEAT, None, &mut || {
                    beat.tick();
                    !self.lost_since(node_id, from)
                }) {
                    Turn::Go(p) => p,
                    Turn::GivenUp => {
                        // (it was never sent there: not lost with it)
                        s.reached.store(false, Ordering::SeqCst);
                        return Err(gone(String::new()));
                    }
                    Turn::Aborted | Turn::Late => return Ok(false),
                };
                t.add("node 1 wait to be sent");
                // (the line is this server's: the node was not busy meanwhile)
                wait_until += self.now() - began;
                let there = uploads().has(node_id);
                let upload = slot.stop().clone();
                let done = Arc::new(AtomicBool::new(false));
                *s.upload.lock().unwrap() = Some((upload.clone(), done.clone()));
                let t = mark();
                let file = std::fs::File::open(&req.source);
                let mut headers = vec![("Content-Type".to_string(), "video/mp4".to_string()), ("Content-Length".to_string(), size.to_string()), ("X-Node-Job".to_string(), settings.clone())];
                if req.benchmark {
                    headers.push(("X-Node-Benchmark".into(), "1".into()));
                }
                if req.cpu_too {
                    headers.push(("X-Node-Cpu-Fallback".into(), "1".into()));
                }
                let result = match file {
                    Err(e) => Err(NodeError::new(format!("This server could not read the clip ({}).", client::errno_name(&e)), 502, "NODE_UNREACHABLE")),
                    Ok(f) => {
                        let d = done.clone();
                        // (as long as it was said to be, also when it has grown since)
                        let f = BeatReader { inner: std::io::Read::take(f, size), beat: Beat::new(s), moves: slot.moves() };
                        request(target, Options {
                            method: "POST", path: "/node/v1/jobs", headers, cancel: Some(&upload), timeout_ms: 60_000, deadline_ms: Some(30 * 60_000), pin: None, on_response: None,
                            body: Body::Reader { reader: Box::new(f), on_end: Some(Box::new(move || d.store(true, Ordering::SeqCst))) },
                        })
                    }
                };
                let cut = slot.was_cut();
                drop(slot);
                t.add("node 2 sent");
                *s.upload.lock().unwrap() = None;
                let answer = match result {
                    // (the node was lost before it had the clip)
                    Err(e) if e.code == "CANCELLED" && cut && !controller.aborted() => {
                        s.reached.store(false, Ordering::SeqCst);
                        return Err(gone(String::new()));
                    }
                    Err(e) if e.code == "CANCELLED" => return Err(e),
                    other => other,
                };
                let status = answer.as_ref().map(|a| a.status).unwrap_or(0);
                if controller.aborted() {
                    // cancelled while the node answered: delete what it accepted
                    if let Ok(a) = &answer {
                        if a.status == 200 {
                            if let Some(id) = valid_job_id(&a.json["id"]) {
                                *s.job_id.lock().unwrap() = Some(id);
                                s.forget();
                            }
                        }
                    }
                    return Ok(false);
                }
                match answer {
                    Ok(a) if status != 503 => {
                        sent = a;
                        _there = there;
                        break;
                    }
                    Err(e) if self.now() >= wait_until => return Err(e),
                    Ok(a) => not_now = peer_text(&a.json["error"], 160),
                    Err(_) => {}
                }
            } else {
                not_now.clear();
            }
            if self.now() >= wait_until {
                return Err(NodeError::new(if not_now.is_empty() { "All of the node's slots stayed busy.".into() } else { not_now }, 503, "NODE_BUSY"));
            }
            if controller.wait(Duration::from_millis(BUSY_POLL_MS)) {
                return Ok(false);
            }
            beat.tick();
        }
        let Some(job_id) = valid_job_id(&sent.json["id"]).filter(|_| sent.status == 200) else {
            let e = peer_text(&sent.json["error"], 160);
            return Err(NodeError::new(if e.is_empty() { format!("The node refused the clip ({}).", sent.status) } else { e }, 502, "NODE_ERROR"));
        };
        *s.job_id.lock().unwrap() = Some(job_id.clone());
        if controller.aborted() {
            // (a kill that came before the id was kept could not delete the job)
            s.forget();
            return Ok(false);
        }
        let mut last_out: i64 = -1;
        let mut encoder: Option<String> = None;
        let queued_since = self.now();
        let job_path = format!("/node/v1/jobs/{job_id}");
        let followed = self.follow(node, target, &job_id, on_device)?;
        let clip = &followed.clip;
        // (it took the clip, and does not know it any more: the clip is no worse for it)
        let forgot = |a: &Answer| {
            let e = peer_text(&a.json["error"], 160);
            NodeError::new(if e.is_empty() { "The node lost the clip (404).".into() } else { e }, 502, "NODE_FORGOT")
        };
        let woken = {
            let clip = clip.clone();
            controller.on_abort(move || clip.wake())
        };
        let mut waits = false;
        loop {
            // what the node says of it (follow.rs asks, and tries again a few times before the
            // clip counts as lost; a clear answer counts at once)
            let st = clip.next(controller, BEAT);
            if controller.aborted() {
                return Ok(false);
            }
            let too_long = || {
                let moved_at = self.0.last_moved.lock().unwrap().get(node_id).copied().unwrap_or(0);
                self.now() - queued_since.max(moved_at) > QUEUE_WAIT_MS
            };
            let waited = || NodeError::new("The node stopped converting the clips waiting on it.", 503, if req.benchmark { "NODE_BUSY" } else { "NODE_WAITED" });
            let Some(st) = st else {
                // (nothing new: it still waits, or the node is asked again)
                if waits && too_long() {
                    return Err(waited());
                }
                beat.tick();
                continue;
            };
            let st = st?;
            if st.status == 404 {
                return Err(forgot(&st));
            }
            if st.status != 200 || !crate::ops::js::truthy(&st.json) {
                let e = peer_text(&st.json["error"], 160);
                return Err(NodeError::new(if e.is_empty() { format!("The node lost the clip ({}).", st.status) } else { e }, 502, "NODE_ERROR"));
            }
            let j = &st.json;
            // which encoder has it there; another one starts the clip from the beginning
            if let Some(e) = clean_encoder(&j["encoder"]).filter(|e| encoder.as_ref() != Some(e)) {
                s.emit(format!("{ENCODER_LINE}{e}\n"));
                if encoder.replace(e).is_some() {
                    last_out = -1;
                }
            }
            let out = safe_int(&j["outTimeUs"]);
            let moved = out.is_some_and(|o| o > last_out);
            let state = j["state"].as_str().unwrap_or("");
            if moved || state == "done" {
                self.0.last_moved.lock().unwrap().insert(node_id.clone(), self.now());
                if moved {
                    last_out = out.unwrap();
                }
                let mut lines = vec![format!("out_time_us={}", last_out.max(0))];
                if let Some(f) = j["fps"].as_f64().filter(|f| f.is_finite()) {
                    lines.push(format!("fps={}", crate::ops::js::num_text(f)));
                }
                if let Some(sp) = j["speed"].as_f64().filter(|f| f.is_finite()) {
                    lines.push(format!("speed={}x", crate::ops::js::num_text(sp)));
                }
                lines.push(format!("progress={}", if state == "done" { "end" } else { "continue" }));
                s.emit(format!("{}\n", lines.join("\n")));
            }
            waits = state == "queued";
            if waits {
                if too_long() {
                    return Err(waited());
                }
                s.emit("queued=1\n".into());
                continue;
            }
            if state == "failed" {
                // (a node from before it told its reason sends none)
                let why = peer_text(&j["why"], 300);
                return Err(NodeError::new(if why.is_empty() { "The node could not encode the clip.".into() } else { format!("The node could not encode the clip: {why}") }, 502, "NODE_ERROR"));
            }
            if state == "done" {
                break;
            }
        }
        controller.remove(woken);
        // the encoded file, brought back in its turn. One that did not arrive is asked for again
        // while the node is there: it still has it
        let mut again = DOWNLOAD_AGAIN_MS.iter();
        let got = loop {
            let t = mark();
            let place = match downloads().take(node_id, controller, BEAT, Some(DOWNLOAD_WAIT), &mut || {
                beat.tick();
                clip.lost().is_none()
            }) {
                Turn::Go(p) => Some(p),
                Turn::Late => None,
                Turn::Aborted => return Ok(false),
                Turn::GivenUp => return Err(clip.lost().unwrap_or_else(|| gone(String::new()))),
            };
            t.add("node 4 wait to be brought back");
            let t = mark();
            // (ended by a kill, or with its node)
            let stop = place.as_ref().map_or_else(Cancel::new, |p| p.stop().clone());
            let killed = {
                let stop = stop.clone();
                controller.on_abort(move || stop.abort())
            };
            let got = self.bring_back(s, req, size, &job_path, &stop, place.as_ref().map(|p| p.moves()));
            controller.remove(killed);
            let got = match got {
                Err(e) if e.code == "CANCELLED" && !controller.aborted() => Err(gone(String::new())),
                other => other,
            };
            drop(place);
            t.add("node 5 brought back");
            let failed = match &got {
                Ok(a) => matches!(a.status, 502..=504),
                Err(e) => matches!(e.code, "NODE_UNREACHABLE" | "NODE_TIMEOUT"),
            };
            match again.next() {
                Some(ms) if failed && clip.lost().is_none() => {
                    if controller.wait(Duration::from_millis(*ms)) {
                        return Ok(false);
                    }
                    if let Some(e) = clip.lost() {
                        return Err(e);
                    }
                }
                _ => break got?,
            }
        };
        if got.status == 404 {
            return Err(forgot(&got));
        }
        // anything but the file (the job gone, stopped or not done there): not encoded
        if got.status != 200 || got.value.is_none() {
            let e = peer_text(&got.json["error"], 160);
            return Err(NodeError::new(if e.is_empty() { format!("The node did not send the encoded file ({}).", got.status) } else { e }, 502, "NODE_ERROR"));
        }
        Ok(true)
    }

    /// Fetches the encoded file into the target, written new (never over an existing file); what
    /// did not arrive whole is removed.
    fn bring_back(&self, s: &Arc<EncodeShared>, req: &EncodeRequest, size: u64, job_path: &str, stop: &Cancel, moves: Option<Moves>) -> Result<Answer, NodeError> {
        let not_saved = |e: &std::io::Error| NodeError::new(format!("This server could not save the clip the node sent back ({}).", client::errno_name(e)), 500, "NODE_ERROR");
        let out_path = req.target.clone();
        let mut beat = Beat::new(s);
        let watch = stop.clone();
        request(&s.target, Options {
            cancel: Some(stop), deadline_ms: Some(30 * 60_000),
            on_response: Some(Box::new(move |head, body| {
                let expected = head.header("content-length").and_then(|v| v.parse::<u64>().ok());
                // a node cannot fill this server's disk: never past twice the original
                let limit = size * 2 + 1024 * 1024;
                let large = || NodeError::new("The node sent back a file far larger than the clip.", 502, "NODE_ERROR");
                if expected.is_some_and(|e| e > limit) {
                    return Err(large());
                }
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                if watch.aborted() {
                    return Err(NodeError::cancelled());
                }
                let mut out = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&out_path)
                    .map_err(|e| not_saved(&e))?;
                // (this thread made the file, so it removes what it could not finish: a kill's
                // cleanup may already have run, and would never see it)
                let result = (|| {
                    let mut written: u64 = 0;
                    let mut buf = vec![0u8; 256 * 1024];
                    loop {
                        let n = body.read(&mut buf).map_err(client::stream_error)?;
                        if n == 0 {
                            break;
                        }
                        written += n as u64;
                        match &moves {
                            Some(m) => m.moved(n as u64),
                            None => downloads().moved(n as u64),
                        }
                        if written > limit {
                            return Err(large());
                        }
                        out.write_all(&buf[..n]).map_err(|e| not_saved(&e))?;
                        beat.tick();
                    }
                    out.flush().map_err(|e| not_saved(&e))?;
                    if expected.is_some_and(|e| e != written) {
                        return Err(NodeError::new("The encoded file did not arrive whole.", 502, "NODE_ERROR"));
                    }
                    if watch.aborted() {
                        return Err(NodeError::cancelled());
                    }
                    Ok(written)
                })();
                if result.is_err() {
                    drop(out);
                    let _ = std::fs::remove_file(&out_path);
                }
                result
            })),
            ..Options::get(&format!("{job_path}/output"), 60_000)
        })
    }

    /// Sets how many clips the node converts at once: a number (its default
    /// device, or the whole node of an older version), or { lane or device id: 0..8 }.
    pub fn set_slots(&self, id: &str, slots: &Value) -> Result<Option<Info>, NodeError> {
        let Some(node) = self.by_id(&Nodes::node_id_of(id))? else { return Err(NodeError::new("No such node.", 404, "NODE_ERROR")) };
        let body = if let Some(o) = slots.as_object() {
            let entries: Vec<(String, &Value)> = o.iter().map(|(k, n)| (node_device_of(k).map(String::from).unwrap_or_else(|| k.clone()), n)).collect();
            if entries.is_empty() || entries.len() > MAX_NODE_DEVICES || entries.iter().any(|(k, n)| !is_local_device(k) || safe_int(n).is_none_or(|n| !(0..=MAX_SLOTS).contains(&n))) {
                return Err(NodeError::bad("Clips at once per device: 0 to 8."));
            }
            let mut m = Map::new();
            for (k, n) in entries {
                m.insert(k, json!(safe_int(n).unwrap()));
            }
            json!({ "slots": m })
        } else {
            let Some(n) = safe_int(slots).filter(|n| (1..=MAX_SLOTS).contains(n)) else { return Err(NodeError::bad("Clips at once: 1 to 8.")) };
            let on = node_device_of(id).map(String::from).or_else(|| default_device_of(self.known_devices(&node).as_ref()));
            match on {
                Some(d) => json!({ "slots": { d: n } }),
                None => json!({ "slots": n }),
            }
        };
        let r = request(&Nodes::target(&node), Options {
            method: "POST", headers: vec![("Content-Type".into(), "application/json".into())], body: Body::Bytes(body.to_string().into_bytes()),
            ..Options::get("/node/v1/slots", 10_000)
        })?;
        if r.status != 200 {
            let e = peer_text(&r.json["error"], 160);
            return Err(NodeError::new(if e.is_empty() { format!("The node refused ({}).", r.status) } else { e }, 502, "NODE_ERROR"));
        }
        self.0.owed.lock().unwrap().remove(&super::js_text(&node["id"]));
        self.refresh_now(&node);
        Ok(self.0.info.lock().unwrap().get(&super::js_text(&node["id"])).cloned())
    }
}

impl Nodes {
    /// set_slots for a job that starts or changes: a node known to be off is not asked (the job
    /// does not wait for it), and one that could not be told is told once it answers again.
    pub fn set_job_slots(&self, id: &str, slots: &Value) -> Result<(), NodeError> {
        let nid = Nodes::node_id_of(id);
        let off = self.0.info.lock().unwrap().get(&nid).is_some_and(|i| !i.online);
        let r = if off { Err(NodeError::new("Could not reach the node.", 502, "NODE_UNREACHABLE")) } else { self.set_slots(id, slots).map(|_| ()) };
        if r.as_ref().is_err_and(|e| matches!(e.code, "NODE_UNREACHABLE" | "NODE_TIMEOUT")) {
            self.0.owed.lock().unwrap().insert(nid, (id.to_string(), slots.clone()));
        }
        r
    }

    /// set_slots by the owner (the benchmark's "Use N at once"): remembered with its time, for
    /// the pages' own rows. The lane ids that mean that device: its own, and the whole node's for
    /// its default one.
    pub fn use_count(&self, id: &str, slots: &Value) -> Result<Vec<String>, NodeError> {
        self.set_slots(id, slots)?;
        let nid = Nodes::node_id_of(id);
        let Some(node) = self.by_id(&nid)? else { return Err(NodeError::new("No such node.", 404, "NODE_ERROR")) };
        let default = default_device_of(self.known_devices(&node).as_ref());
        let on = node_device_of(id).map(String::from).or_else(|| default.clone());
        let mark = json!({ "device": on, "count": slots, "at": self.now() });
        // (not kept, which save logged: only the rows other browsers remember stay as they were)
        self.update(&nid, |o| {
            o.insert("atOnce".into(), mark.clone());
        }).ok();
        let mut lanes = vec![];
        if let Some(d) = &on {
            lanes.push(format!("node:{nid}@{d}"));
        }
        if on == default {
            lanes.push(format!("node:{nid}"));
        }
        Ok(lanes)
    }
}

impl Info {
    /// The info as the tests and the page read it.
    pub fn to_json(&self) -> Value {
        json!({ "at": self.at, "online": self.online, "error": self.error, "name": self.name, "encoders": self.encoders, "slots": self.slots, "busy": self.busy, "encoding": self.encoding,
            "devices": self.devices.as_ref().map(|d| d.iter().map(|x| json!({ "id": x.id, "kind": x.kind, "name": x.name, "encoders": x.encoders_json(), "slots": x.slots })).collect::<Vec<_>>()), "hardware": self.hardware })
    }
}
