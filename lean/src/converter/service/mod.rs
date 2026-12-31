//! src/main/converter/jobService.js: the conversion pipeline over the job
//! store and the staging area, with Node's rules for what is written when,
//! which clip owns the job-level fields (the lead, the save slot holder),
//! and how a stop, a pause, a cancel, an outage and a restart end.
//!
//! Threads instead of promises: each job runs on its own thread with one
//! worker thread per conversion at once; every job-file write goes through
//! one lock per job (Node's persistChain). Ported for this server's jobs:
//! encoding on this server (lanes are kept in the job and run as its plain
//! number at once, as Node does when none of a job's GPUs is found; helper
//! servers are not ported yet).

pub mod cpu_gate;
mod encode;
pub mod feed;
pub mod lanes;
mod recover;
pub mod room;
pub mod tools;
pub mod turns;
mod work;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub mod lanes_tests;
#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod refusal_tests;

pub use encode::{parse_progress_line, Progress};

use super::contracts;
use super::error::CError;
use super::jobstore::states::{ItemState, JobState, ReplacementPhase};
use super::jobstore::items::Items;
use super::jobstore::{ClipsIn, ItemIn, JobStore, Manifest, Patch};
use super::staging::{self, Tx};
use crate::nodes::probe::mark;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tools::Tools;

// (ACTIVE_STATES, TERMINAL_STATES, IDLE_JOB_STATES: JobState::is_active, is_terminal, is_idle)
pub const OWNED_KEYS: [&str; 6] = ["stagedSource", "encodedCandidate", "publicationSnapshot", "destinationPartial", "replacementCandidate", "replacementBackup"];
const PRIVATE_SNAPSHOT_KEYS: [&str; 3] = ["ownedPaths", "ownedArtifacts", "publicationArtifact"];
pub const MAX_RECORDED_ATTEMPTS: i64 = 3;
pub const UNDER_SOURCE_SHARES: [f64; 2] = [0.85, 0.6];
pub const QUICK_RETRY_LIMIT: u32 = 2;
pub const SOURCE_READS_AT_ONCE: usize = 2;
/// While a job finds its clips: the headers read at once (each a few small reads, most of it
/// waiting for the disk; more at once make a hard disk slower, not faster), and how many clips the search may be ahead of what is done with them
pub const HEADER_READS_AT_ONCE: usize = 4;
pub const SEARCH_AHEAD: usize = 64;
/// tidy_old_jobs: how long a finished job's record is kept, and how many are kept whatever their age
pub const KEEP_JOBS_MS: i64 = 90 * 86_400_000;
pub const KEEP_JOBS: usize = 50;

/// An error as the service sees it: a code, and what Node attaches to one.
#[derive(Debug, Clone, Default)]
pub struct Fail {
    pub code: Option<String>,
    pub retryable: bool,
    pub path: Option<String>,
    pub network_probe_path: Option<String>,
    pub path_role: Option<String>,
    pub valid_final: Option<staging::Saved>,
    pub rolled_back: bool,
    pub replacement_record_stale: bool,
    pub cleanup_pending: Option<Vec<String>>,
    /// unsafe-owned-path and source-changed: which check refused and what did not match
    /// (staging::TxError::detail); node-encode-failed: what the node said
    pub detail: Option<String>,
}

impl Fail {
    pub fn code(code: &str) -> Fail {
        Fail { code: Some(code.into()), ..Default::default() }
    }
    pub fn is(&self, code: &str) -> bool {
        self.code.as_deref() == Some(code)
    }
}

impl From<CError> for Fail {
    fn from(e: CError) -> Fail {
        Fail { code: if e.code.is_empty() { None } else { Some(e.code) }, ..Default::default() }
    }
}

impl From<staging::TxError> for Fail {
    fn from(e: staging::TxError) -> Fail {
        Fail {
            code: Some(e.code.clone()),
            valid_final: e.valid_final.map(|b| *b),
            rolled_back: e.rolled_back.is_some(),
            cleanup_pending: e.cleanup_pending,
            detail: e.detail,
            ..Default::default()
        }
    }
}

// ---- refusal details -------------------------------------------------------------

/// Why a clip's unsafe-owned-path or source-changed refusal fired, or why its
/// node did not encode it (node-encode-failed), by (job id, item id). Kept in
/// memory only and shown as `failure.detail` in the job
/// snapshot of a clip whose failure is one of those: the job file keeps Node's format
/// (its failure record allows only code and retryable), so the stored job,
/// and every snapshot compared with Node's, are unchanged.
static FAILURE_DETAILS: Mutex<Option<Details>> = Mutex::new(None);
#[derive(Default)]
struct Details {
    of: HashMap<(String, String), Detail>,
    /// how many were ever kept
    count: u64,
}
struct Detail {
    text: String,
    /// what a node said: a full node can fail every clip of a job, so these make room first
    node: bool,
    /// the lower, the longer ago
    at: u64,
}
impl Details {
    fn keep(&mut self, key: (String, String), text: &str, node: bool) {
        if self.of.len() >= MAX_FAILURE_DETAILS && !self.of.contains_key(&key) {
            // (one forgotten, the oldest: it would show DETAIL_NOT_KNOWN, but the pages are sent
            // a job's latest failed clips)
            if let Some(k) = self.of.iter().min_by_key(|(_, d)| (!d.node, d.at)).map(|(k, _)| k.clone()) {
                self.of.remove(&k);
            }
        }
        self.count += 1;
        self.of.insert(key, Detail { text: text.to_string(), node, at: self.count });
    }
}
const MAX_FAILURE_DETAILS: usize = 4096;
pub const UNSAFE_OWNED_PATH_RESULT: &str = "unsafe-owned-path";
pub const SOURCE_CHANGED_RESULT: &str = "source-changed";
pub const NODE_ENCODE_FAILED_RESULT: &str = "node-encode-failed";
/// The failure codes whose refusal says why (logged with the clip's name,
/// failure.detail in the snapshot), and the name each is logged under.
pub fn detailed_failure(code: &str) -> Option<&'static str> {
    match code {
        UNSAFE_OWNED_PATH_RESULT => Some("UNSAFE_OWNED_PATH"),
        SOURCE_CHANGED_RESULT => Some("SOURCE_CHANGED"),
        NODE_ENCODE_FAILED_RESULT => Some("NODE_ENCODE_FAILED"),
        _ => None,
    }
}
/// The detail of a stored failure of one of those codes whose reason this
/// process never saw (the details are kept in memory only).
pub const DETAIL_NOT_KNOWN: &str = "not known: this clip failed before the server last restarted; run it again (Retry failed, or a new job if Retry failed is refused) to see why";
/// The detail of a refusal that named no check (no such refusal is known).
pub const DETAIL_NOT_RECORDED: &str = "not recorded: the refusal named no check";
/// The detail of a node-encode-failed whose node was cut off without a word.
pub const NODE_GAVE_NO_REASON: &str = "The node gave no reason.";

/// Every message the converter said (say.rs), for the tests.
#[cfg(test)]
pub(crate) static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A clip that ends with one of the codes of detailed_failure: one log line
/// naming the clip (its relative path), the check and the values that did
/// not match (or what its node said), and the detail kept for the job
/// snapshot. Returns the detail recorded.
pub fn note_clip_refusal(job: &str, item: &str, relative_path: &str, e: &Fail) -> String {
    let detail = e.detail.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| DETAIL_NOT_RECORDED.to_string());
    let label = detailed_failure(&stable_failure(e, "operation-failed")).unwrap_or("UNSAFE_OWNED_PATH");
    // (the two kinds apart: a node that fails every clip leaves the refusals their lines in the log)
    let node = label == "NODE_ENCODE_FAILED";
    super::say::warn_each(if node { "clip-not-by-node" } else { "clip-refused" }, format!("[CONVERTER] {label} clip {relative_path:?} ({job} {item}) failed: {detail}"));
    keep_failure_detail(job, item, Some(&detail), node);
    detail
}

/// Record (or, with None, forget) the refusal detail of a clip's failure.
pub fn set_failure_detail(job: &str, item: &str, detail: Option<&str>) {
    keep_failure_detail(job, item, detail, false);
}

fn keep_failure_detail(job: &str, item: &str, detail: Option<&str>, node: bool) {
    let mut g = FAILURE_DETAILS.lock().unwrap_or_else(|p| p.into_inner());
    let details = g.get_or_insert_with(Details::default);
    let key = (job.to_string(), item.to_string());
    match detail {
        Some(d) => details.keep(key, d, node),
        None => {
            details.of.remove(&key);
        }
    }
}

pub fn failure_detail(job: &str, item: &str) -> Option<String> {
    let g = FAILURE_DETAILS.lock().unwrap_or_else(|p| p.into_inner());
    g.as_ref().and_then(|m| m.of.get(&(job.to_string(), item.to_string())).map(|d| d.text.clone()))
}

/// The clips parked with their original beside the converted copy, not proven (BACKUP_UNPROVEN), as
/// (job id, item id). In memory only: a start that puts a job right looks at the files again.
static UNPROVEN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub fn set_backup_unproven(job: &str, item: &str, unproven: bool) {
    let mut u = UNPROVEN.lock().unwrap_or_else(|p| p.into_inner());
    u.retain(|(j, i)| (j.as_str(), i.as_str()) != (job, item));
    if unproven {
        u.push((job.to_string(), item.to_string()));
    }
}

pub fn backup_unproven(job: &str, item: &str) -> bool {
    UNPROVEN.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|(j, i)| (j.as_str(), i.as_str()) == (job, item))
}

/// A failed clip's snapshot with its refusal detail; one this process never
/// saw (the clip failed before a restart) says so.
fn with_failure_detail(job: &str, v: &Value) -> Option<Value> {
    with_detail_from(v, |item| failure_detail(job, item))
}

/// The refusal details noted for one job's clips, by clip id, as they are now.
fn failure_details_of(job: &str) -> HashMap<String, String> {
    let g = FAILURE_DETAILS.lock().unwrap_or_else(|p| p.into_inner());
    g.as_ref().map(|m| m.of.iter().filter(|((j, _), _)| j == job).map(|((_, i), d)| (i.clone(), d.text.clone())).collect()).unwrap_or_default()
}

/// with_failure_detail, the clip's detail looked up by `detail`
fn with_detail_from(v: &Value, detail: impl FnOnce(&str) -> Option<String>) -> Option<Value> {
    detailed_failure(v.get("failure").and_then(|f| f.get("code")).and_then(Value::as_str)?)?;
    let d = detail(v.get("id")?.as_str()?).unwrap_or_else(|| DETAIL_NOT_KNOWN.to_string());
    let mut c = v.clone();
    c["failure"]["detail"] = Value::String(d);
    Some(c)
}

// ---- leftover BACKUP- names ---------------------------------------------------------

/// What a replace job's discovery did with leftover BACKUP- names (leftovers.rs), by job
/// id. In memory only, as FAILURE_DETAILS: the snapshot shows it as `backupCleanup`; the
/// job file and its journal keep their format.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackupCleanup {
    pub removed: u64,
    pub restored: u64,
    pub binned: u64,
    pub kept: u64,
    /// of the kept: originals beside a converted copy that is not proven good
    pub unverified: u64,
    pub kept_why: Vec<(String, String)>,
}
static BACKUP_CLEANUP: Mutex<Option<HashMap<String, BackupCleanup>>> = Mutex::new(None);
const MAX_BACKUP_CLEANUP_JOBS: usize = 256;
pub const MAX_KEPT_WHY: usize = 20;

/// Count one name's outcome for the job, with its log line.
pub fn note_backup_cleanup(job: &str, rel_dir: &str, name: &str, o: &super::leftovers::Outcome) {
    use super::leftovers::Outcome;
    let line = super::leftovers::log_line(rel_dir, name, o);
    match o {
        Outcome::Kept(_) => super::say::warn_each("backup-kept", line),
        _ => super::say::info_each("backup-tidied", line),
    }
    let mut g = BACKUP_CLEANUP.lock().unwrap_or_else(|p| p.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_BACKUP_CLEANUP_JOBS && !map.contains_key(job) {
        if let Some(k) = map.keys().next().cloned() {
            map.remove(&k);
        }
    }
    let c = map.entry(job.to_string()).or_default();
    match o {
        Outcome::Removed | Outcome::RemovedCopy(_) | Outcome::RemovedExtra(_) => c.removed += 1,
        Outcome::Restored => c.restored += 1,
        Outcome::Binned { .. } => c.binned += 1,
        Outcome::Kept(why) => {
            c.kept += 1;
            if why.starts_with(super::leftovers::UNVERIFIED) {
                c.unverified += 1;
            }
            if c.kept_why.len() < MAX_KEPT_WHY {
                let rel = if rel_dir.is_empty() { name.to_string() } else { format!("{rel_dir}/{name}") };
                c.kept_why.push((rel, why.clone()));
            }
        }
    }
}

pub fn backup_cleanup(job: &str) -> Option<BackupCleanup> {
    let g = BACKUP_CLEANUP.lock().unwrap_or_else(|p| p.into_inner());
    g.as_ref().and_then(|m| m.get(job).cloned())
}

fn backup_cleanup_json(job: &str) -> Option<Value> {
    let c = backup_cleanup(job)?;
    if c == BackupCleanup::default() {
        return None;
    }
    let why: Vec<Value> = c.kept_why.iter().map(|(p, w)| json!({ "path": p, "why": w })).collect();
    Some(json!({ "removed": c.removed, "restored": c.restored, "binned": c.binned, "kept": c.kept, "unverified": c.unverified, "keptWhy": why }))
}

/// What a job's snapshot shows that is kept in memory only (its backupCleanup and its clips'
/// refusal details): it changes without a new revision of the job.
pub fn memory_facts(job: &str) -> Value {
    json!([backup_cleanup_json(job), failure_details_of(job)])
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.code.as_deref().unwrap_or("ERROR"))
    }
}

pub type SResult<T> = Result<T, Fail>;

/// stableFailure(error, fallback)
pub fn stable_failure(e: &Fail, fallback: &str) -> String {
    let raw = match &e.code {
        Some(c) => c.to_lowercase().replace('_', "-"),
        None => fallback.to_string(),
    };
    let ok = !raw.is_empty() && raw.len() <= 64 && raw.as_bytes()[0].is_ascii_alphanumeric() && raw.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        raw
    } else {
        fallback.to_string()
    }
}

// ---- ownership -----------------------------------------------------------------

/// A clip's files: { ownedPaths, ownedArtifacts, publicationArtifact? }
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Own {
    pub paths: Map<String, Value>,
    pub arts: Map<String, Value>,
    pub publication: Option<Value>,
}

impl Own {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("ownedPaths".into(), Value::Object(self.paths.clone()));
        m.insert("ownedArtifacts".into(), Value::Object(self.arts.clone()));
        if let Some(p) = &self.publication {
            m.insert("publicationArtifact".into(), p.clone());
        }
        Value::Object(m)
    }
    pub fn paths_typed(&self) -> staging::Paths {
        self.paths.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect()
    }
    pub fn arts_typed(&self) -> staging::Artifacts {
        self.arts.iter().filter_map(|(k, v)| serde_json::from_value(v.clone()).ok().map(|m| (k.clone(), m))).collect()
    }
    pub fn artifact(&self) -> Option<super::snapshot::Artifact> {
        self.publication.as_ref().and_then(|v| serde_json::from_value(v.clone()).ok())
    }
    pub fn from_typed(paths: &staging::Paths, arts: &staging::Artifacts) -> Own {
        Own {
            paths: paths.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect(),
            arts: arts.iter().map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap())).collect(),
            publication: None,
        }
    }
}

fn obj(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

/// composeOwnership(base, incoming, clearKeys)
pub fn compose(base: &Own, incoming: &Value, clear: &[String]) -> Own {
    let mut paths = base.paths.clone();
    let mut arts = base.arts.clone();
    let incoming_clears: Vec<String> = incoming.get("clearOwnedKeys").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    for k in clear.iter().chain(incoming_clears.iter()) {
        if !OWNED_KEYS.contains(&k.as_str()) {
            continue;
        }
        paths.shift_remove(k);
        arts.shift_remove(k);
    }
    for (k, v) in obj(incoming.get("ownedPaths")) {
        if OWNED_KEYS.contains(&k.as_str()) {
            paths.insert(k, v);
        }
    }
    for (k, v) in obj(incoming.get("ownedArtifacts")) {
        if OWNED_KEYS.contains(&k.as_str()) {
            arts.insert(k, v);
        }
    }
    let mut publication = None;
    if let Some(p) = incoming.get("publicationArtifact") {
        if super::jobstore::normalize::truthy(p) {
            publication = Some(p.clone());
        }
    } else if let Some(p) = &base.publication {
        publication = Some(p.clone());
    }
    if incoming.get("clearPublicationArtifact") == Some(&Value::Bool(true)) {
        publication = None;
    }
    Own { paths, arts, publication }
}

/// ownershipOf(value)
pub fn ownership_of(v: &Value) -> Own {
    compose(&Own::default(), v, &[])
}

/// A change of a clip's fields: Some sets, None removes (mergeItem).
pub type Changes = Vec<(&'static str, Option<Value>)>;

/// mergeItem(item, changes)
pub fn merge(item: &Value, changes: &Changes) -> Value {
    merged(item.clone(), changes)
}

/// `merge` into the clip itself
pub fn merged(item: Value, changes: &Changes) -> Value {
    let mut m = match item {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for (k, v) in changes {
        match v {
            Some(v) => {
                m.insert(k.to_string(), v.clone());
            }
            None => {
                m.shift_remove(*k);
            }
        }
    }
    Value::Object(m)
}

/// the item list with one clip replaced (the others are not gone through)
pub fn with_item(current: &Manifest, id: &str, f: impl FnOnce(Value) -> Value) -> ClipsIn {
    let set = current.items.position(id).map(|n| (n, f(current.items[n].value()))).into_iter().collect();
    ClipsIn::Few { of: current.items.clone(), set, add: vec![] }
}

/// with_item for the clip's new content
pub fn with_clip(current: &Manifest, id: &str, v: Value) -> ClipsIn {
    ClipsIn::Few { of: current.items.clone(), set: current.items.position(id).map(|n| (n, v)).into_iter().collect(), add: vec![] }
}

/// The state a paused job's recovery record was taken in (recovery.fromState).
pub fn recorded_from(m: &Manifest) -> Option<JobState> {
    m.get("recovery").and_then(|r| r.get("fromState")).and_then(Value::as_str).map(JobState::parse)
}

/// A clip's state, from a copy of the clip (`RtState::item`) or one being built.
pub fn item_state(item: &Value) -> ItemState {
    ItemState::parse(item["state"].as_str().unwrap_or(""))
}

fn carries_private(item: &Value, key: &str) -> bool {
    match item.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Array(a)) => !a.is_empty() || true,
        Some(_) => true,
    }
}

/// publicSnapshot(manifest)
pub fn public_snapshot(m: &Manifest) -> Value {
    Snap::of(m).to_value()
}

/// summaryOf(manifest): the snapshot without clips, the clip results counted
pub fn summary_of(m: &Manifest) -> Value {
    let mut snap = public_snapshot(&Manifest { top: m.top.clone(), config: m.config.clone(), items: Default::default() });
    let s = super::jobstore::summarize(m);
    for k in ["itemCounts", "progressClips", "itemTotal"] {
        snap[k] = s[k].clone();
    }
    snap
}

/// outputPath(config, item)
pub fn output_path(config: &Value, item: &Value) -> String {
    if config["outputMode"] == "replace" {
        return item["sourcePath"].as_str().unwrap_or("").to_string();
    }
    let mut p = super::owned::resolve(Path::new(config["destinationRoot"].as_str().unwrap_or("/")));
    for part in item["relativePath"].as_str().unwrap_or("").split('/') {
        p.push(part);
    }
    super::owned::resolve(&p).to_string_lossy().to_string()
}

/// The result of a clip or event file a separate-folder run finds at its destination already.
pub const ALREADY_IN_DESTINATION_RESULT: &str = "already-in-destination";
/// the result of a clip queued from a folder the scans leave out (a NAS recycle bin)
pub const SYSTEM_FOLDER_RESULT: &str = "system-folder";
/// originals of an in-place job no encode can replace, left as they are: cut off (a power cut, a full
/// drive), damaged inside, or with a frame timing that cannot be carried over
pub const CUT_OFF_RESULT: &str = "source-cut-off";
pub const DAMAGED_RESULT: &str = "source-damaged";
pub const TIMING_RESULT: &str = "source-timing-unsupported";
/// one with sound or any other track beside its video: the converted file would not have it
pub const EXTRA_TRACK_RESULT: &str = "extra-track";
pub const LEFT_RESULTS: [&str; 4] = [CUT_OFF_RESULT, DAMAGED_RESULT, TIMING_RESULT, EXTRA_TRACK_RESULT];
/// the result of a clip of a recording protected in Footage: an in-place job leaves it as recorded.
/// Never kept as settled, so it converts once it is not protected any more
pub const PROTECTED_RESULT: &str = "protected";
/// which clips are protected could not be read, so no original is replaced
pub const PROTECTION_UNREADABLE: &str = "PROTECTION_UNREADABLE";
/// the result of a clip whose replace stopped with the converted copy at its name and the original
/// beside it, which cannot be read or is not the file recorded: both are kept, and the job waits
pub const BACKUP_UNPROVEN_RESULT: &str = "backup-unproven";
/// a file changed this lately may still be written: what is wrong with it is not taken for damage
pub const SETTLED_MS: f64 = 10.0 * 60_000.0;

/// A separate-folder run's file that is at its destination already, from an earlier run
/// (outputs are put there whole, by a rename that never replaces). An event file is copied as
/// it is, so one of another size is not the same file.
pub fn already_at_destination(config: &Value, item: &Value) -> bool {
    if config["outputMode"] != "separate" || config["destinationRoot"].as_str().map_or(true, str::is_empty) {
        return false;
    }
    let Ok(st) = std::fs::symlink_metadata(output_path(config, item)) else { return false };
    if !st.is_file() {
        return false;
    }
    if item["kind"] == "asset" {
        return item["sourceBytes"].as_u64() == Some(st.len());
    }
    st.len() > 0
}

// ---- the service -------------------------------------------------------------

/// (original, encode, cancel, seconds) -> { ok, reason }: nodes::picture::compare_pictures
pub type ComparePicture = Arc<dyn Fn(&str, &str, &Arc<AtomicBool>, Option<f64>) -> Value + Send + Sync>;

#[derive(Clone)]
pub struct Options {
    pub store: Arc<JobStore>,
    pub staging: Arc<Tx>,
    pub tools: Arc<dyn Tools>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub backoff_initial_ms: u64,
    pub backoff_max_ms: u64,
    pub encode_stall_ms: u64,
    /// how long a clip only nodes can convert waits for a node to test its GPU
    pub node_test_wait_ms: u64,
    pub snapshot_interval_ms: u64,
    pub job_clip_limit: usize,
    pub discovery_batch_size: usize,
    pub discovery_flush_ms: i64,
    /// skipDiscovered(config, discovered): clips the host holds back
    pub skip_discovered: Option<Arc<dyn Fn(&Value, &Value) -> bool + Send + Sync>>,
    /// for tests: called with each encode's arguments before it starts
    pub on_spawn: Option<Arc<dyn Fn(&[String]) + Send + Sync>>,
    /// convertedIndex.js: clips known to be converted (only the real service has one)
    pub converted_index: Option<Arc<super::converted_index::ConvertedIndex>>,
    /// the codecs the footage list already knows of the clips (only the real service has it)
    pub known_codecs: Option<KnownCodecs>,
    /// the clips an in-place job begins with, before the disk is searched (only the real service has it)
    pub footage_list: Option<FootageList>,
    /// the clips the owner protected, left as recorded by in-place jobs (only the real service has it)
    pub protection: Option<Protection>,
    /// how long one MP4 header check may take before the clip takes the normal path
    pub header_check_timeout_ms: u64,
    /// resolveDevice(id): a lane's device from the devices the container has
    /// now (devices.rs, plus the helper servers' when they are ported)
    pub resolve_device: Option<Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>>,
    /// defaultDevice(codec): the device a job without lanes encodes on
    pub default_device: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
    /// setNodeSlots(nodeKey, slots): a helper server told how many it converts at once
    pub set_node_slots: Option<Arc<dyn Fn(&str, &Value) -> Result<(), String> + Send + Sync>>,
    /// the helper servers (index.js remoteNodes): a node lane's clip is encoded there
    pub remote_nodes: Option<Arc<dyn lanes::NodeLanes>>,
    /// comparePicture(source, candidate, cancel, durationSeconds): a node's
    /// encode shows the original's pictures (nodes::picture::compare_pictures)
    pub compare_picture: Option<ComparePicture>,
    /// ... with the original decoded on this server's CPU
    pub compare_picture_cpu: Option<ComparePicture>,
    /// decodeAccel(encoder, zeroCopy, device): GPU decode arguments (None: CPU decode)
    pub decode_accel: Option<Arc<dyn Fn(&str, bool, Option<&super::planner::Device>) -> Option<Vec<String>> + Send + Sync>>,
    /// the Recycle Bin for an original left beside its converted copy (leftovers.rs)
    pub originals_bin: Option<Arc<dyn super::leftovers::OriginalsBin>>,
    /// the kernel's OOM-kill counters (cpu_gate::oom_kills; tests: a fake)
    pub oom_kills: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    /// the memory and CPUs CPU encodes are planned with (cpu_gate::read_host; tests: a fake)
    pub read_host: Arc<dyn Fn() -> cpu_gate::Host + Send + Sync>,
    /// the free bytes of the temp disk (tests: a fake)
    pub temp_free: Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>,
    /// the workers all jobs have at once, at most (each has a thread, and one more while it encodes)
    pub most_workers: usize,
    /// tests: called when a finished job's runtime is about to leave the map (forget_finished)
    #[cfg(test)]
    pub before_forget: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Options {
    pub fn new(store: Arc<JobStore>, staging: Arc<Tx>, tools: Arc<dyn Tools>) -> Options {
        Options {
            store,
            staging,
            tools,
            now: Arc::new(|| super::jobstore::now_ms() as i64),
            backoff_initial_ms: 1_000,
            backoff_max_ms: 30_000,
            encode_stall_ms: 10 * 60_000,
            node_test_wait_ms: 2 * 60_000,
            snapshot_interval_ms: 250,
            job_clip_limit: 40_000,
            // (runtime.js: 200 at a time, every 250 ms while workers wait)
            discovery_batch_size: 200,
            discovery_flush_ms: 250,
            skip_discovered: None,
            on_spawn: None,
            converted_index: None,
            known_codecs: None,
            footage_list: None,
            protection: None,
            header_check_timeout_ms: 20_000,
            resolve_device: None,
            default_device: None,
            set_node_slots: None,
            decode_accel: None,
            remote_nodes: None,
            compare_picture: None,
            compare_picture_cpu: None,
            originals_bin: None,
            oom_kills: Arc::new(cpu_gate::oom_kills),
            read_host: Arc::new(cpu_gate::read_host),
            temp_free: Arc::new(staging::statvfs_free),
            most_workers: room::most_workers(),
            #[cfg(test)]
            before_forget: None,
        }
    }
}

pub type Listener = Arc<dyn Fn(&Event) + Send + Sync>;

/// What a listener is handed: the event as a JSON value (`e["type"]`, ...), and for a
/// "snapshot" event the job's public snapshot as a [`Snap`]. Its value's "snapshot" field
/// is then the snapshot without its clip list: the clips are read through [`Event::snap`],
/// so the job's clips are not copied for every snapshot (a 90,000-clip job made a copy
/// of every clip four times a second).
pub struct Event {
    value: Value,
    snap: Option<Snap>,
}

impl Event {
    pub fn new(value: Value) -> Event {
        Event { value, snap: None }
    }
    /// the public snapshot of a "snapshot" event
    pub fn snap(&self) -> Option<&Snap> {
        self.snap.as_ref()
    }
}

impl From<Value> for Event {
    fn from(value: Value) -> Event {
        Event::new(value)
    }
}

impl std::ops::Deref for Event {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.value
    }
}

/// A job's public snapshot (publicSnapshot) without copies of its clips: `public_snapshot`
/// is `snap.to_value()`, and its clip `n` is `snap.item(n)`.
pub struct Snap {
    /// every field but "items", in public_snapshot's order
    head: Map<String, Value>,
    items: Items,
    /// the job's refusal details as they were when the snapshot was taken (FAILURE_DETAILS)
    details: HashMap<String, String>,
}

impl Snap {
    pub fn of(m: &Manifest) -> Snap {
        let mut head = Map::new();
        for (k, v) in m.fields() {
            if !PRIVATE_SNAPSHOT_KEYS.contains(&k.as_str()) {
                head.insert(k, v);
            }
        }
        // (only when this process tidied something for the job: every other snapshot is as before)
        if let Some(c) = backup_cleanup_json(m.id()) {
            head.insert("backupCleanup".into(), c);
        }
        Snap { head, items: m.items.clone(), details: failure_details_of(m.id()) }
    }

    /// the snapshot without "items"
    pub fn head(&self) -> &Map<String, Value> {
        &self.head
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// clip `n` as the job keeps it (what it holds of every clip: its id, state and facts)
    pub fn clip(&self, n: usize) -> &super::jobstore::Item {
        &self.items[n]
    }

    /// the job's videos converted, skipped and failed (`Tally` of each clip as kept)
    pub fn clip_tally(&self) -> (u64, u64, u64) {
        let (mut ok, mut skipped, mut failed) = (0, 0, 0);
        for it in self.items.iter() {
            match it.tally() {
                super::jobstore::Tally::Converted => ok += 1,
                super::jobstore::Tally::Skipped => skipped += 1,
                super::jobstore::Tally::Failed => failed += 1,
                super::jobstore::Tally::Other => {}
            }
        }
        (ok, skipped, failed)
    }

    /// clip `n` as public_snapshot shows it. (Only this clip is read back: a node can fail every
    /// clip of a job of 40,000, and a live update sends 256.)
    pub fn item(&self, n: usize) -> Value {
        let it = &self.items[n];
        let mut v = it.value();
        if it.failure_code().and_then(detailed_failure).is_some() {
            if let Some(d) = with_detail_from(&v, |item| self.details.get(item).cloned()) {
                v = d;
            }
        }
        if !PRIVATE_SNAPSHOT_KEYS.iter().any(|k| carries_private(&v, k)) {
            return v;
        }
        let mut c = obj(Some(&v));
        for k in PRIVATE_SNAPSHOT_KEYS {
            c.shift_remove(k);
        }
        Value::Object(c)
    }

    /// public_snapshot(manifest)
    pub fn to_value(&self) -> Value {
        let mut out = self.head.clone();
        out.insert("items".into(), Value::Array((0..self.items.len()).map(|n| self.item(n)).collect()));
        Value::Object(out)
    }
}

/// One running ffmpeg (activeEncodes)
#[derive(Clone)]
pub struct ChildEntry {
    pub pid: i32,
    pub termination_requested: bool,
    /// a helper server's encode (no process here)
    pub remote: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// taken back from a node's queue (its row set lower)
    pub withdrawn: bool,
    /// the node has begun with it: it waits there now for the node's CPU
    pub begun: bool,
}

impl ChildEntry {
    /// Takes the clip back from its node: queued here again.
    fn withdraw(&mut self) {
        self.withdrawn = true;
        self.termination_requested = true;
        if let Some(kill) = &self.remote {
            kill("SIGTERM");
        }
    }
}

/// The runtime of one job (runtimeFor).
pub struct RtState {
    pub manifest: Manifest,
    pub queue: VecDeque<String>,
    pub queue_closed: bool,
    pub producer_done: bool,
    pub pause_requested: bool,
    pub cancel_requested: bool,
    pub stop_requested: bool,
    pub halted: bool,
    pub recovery_required: bool,
    pub recovery_item_id: Option<String>,
    pub pause_generation: u64,
    pub parked_workers: usize,
    pub live_workers: usize,
    pub retiring: usize,
    pub pause_persisted: bool,
    pub children: HashMap<String, ChildEntry>,
    pub encode_fps: HashMap<String, f64>,
    /// the encodes under way, here and on nodes, by their clip, in the order they began
    pub encodes: IndexMap<String, Value>,
    pub ownerships: HashMap<String, Own>,
    /// the clips in hand, as they were begun
    pub in_flight: indexmap::IndexSet<String>,
    pub lead_item_id: Option<String>,
    /// whose turn it is to be saved, and who waits for it
    pub saves: turns::SaveLine,
    pub running: bool,
    pub run_kind: Option<&'static str>,
    /// the step a stop interrupted (the job's state, or the one its pause recorded)
    pub stop_phase: Option<JobState>,
    pub stop_item_id: Option<String>,
    pub stop_while_paused: bool,
    pub item_sequence: usize,
    pub network_pause_owner: Option<u64>,
    pub last_progress: Option<Value>,
    /// when the live progress of a job with many clips in hand was last sent, and whether it is to be sent soon
    pub progress_at: Option<Instant>,
    pub progress_soon: bool,
    /// clips looked at while the job finds its clips (live progress clipsChecked)
    pub clips_checked: usize,
    pub suppress_launch: bool,
    pub snapshot_pending: bool,
    pub workers: Vec<std::thread::JoinHandle<SResult<()>>>,
    pub release_recovery: Option<bool>,
    /// workers per lane (None: the default lane of a job without lanes): (live, retiring)
    pub lane_counters: HashMap<Option<String>, (usize, usize)>,
    /// the lanes whose GPUs were found, while the job runs with lanes
    pub lane_plan: Option<lanes::LanePlan>,
    /// the device a job without lanes encodes on, once a switch needed it (None: not looked up)
    pub default_lane: Option<Option<String>>,
    /// consume() runs (Node: runtime.addWorker is set)
    pub consuming: bool,
    /// failed clips are being put back in the queue: the run does not end meanwhile
    pub requeueing: usize,
    /// ... and were, since the run last looked whether its workers left any of them
    pub requeued: bool,
    /// a node's clips being checked here, per node (takeCheckSlot)
    pub node_checks: HashMap<String, usize>,
    /// clips whose encode has ended and that are checked or saved (live progress finishing)
    pub finishing: std::collections::HashSet<String>,
    /// clips waiting for memory before their encode (live progress waitingForMemory)
    pub memory_waits: usize,
    /// clips waiting for a node that cannot be reached (only nodes convert this job)
    pub node_waits: usize,
    /// nodes that count as removed: their other clips do not wait for them again
    pub gone_nodes: std::collections::HashSet<String>,
    /// lanes whose node had not tested its GPU when a clip had waited for that long enough
    pub test_overdue: std::collections::HashSet<String>,
    /// nodes that just gave a clip back because they are gone, and when (the device list may
    /// still show them for a moment)
    pub nodes_left: HashMap<String, Instant>,
    /// how often a clip's node was lost with it
    pub node_losses: HashMap<String, u32>,
    /// a save beside an original was refused (no write access) in this run
    pub writes_refused: bool,
    /// saves of the job file that changed only its lanes or its number at once
    pub config_saves: i64,
    /// the newest try to recover the job in the background (an earlier one ends)
    pub recovery_try: u64,
    /// resumed while its recovery at the start was still ending: it runs once that has ended
    pub resumed_in_recovery: bool,
}

pub struct Runtime {
    pub st: Mutex<RtState>,
    pub cv: Condvar,
    /// the changes of the job file, one at a time
    pub persist: turns::Turns,
    pub abort: Mutex<Arc<AtomicBool>>,
}

impl Runtime {
    fn new(manifest: Manifest) -> Arc<Runtime> {
        let n = manifest.items.len();
        Arc::new(Runtime {
            st: Mutex::new(RtState {
                manifest,
                queue: VecDeque::new(),
                queue_closed: false,
                producer_done: false,
                pause_requested: false,
                cancel_requested: false,
                stop_requested: false,
                halted: false,
                recovery_required: false,
                recovery_item_id: None,
                pause_generation: 0,
                parked_workers: 0,
                live_workers: 0,
                retiring: 0,
                pause_persisted: false,
                children: HashMap::new(),
                encode_fps: HashMap::new(),
                encodes: Default::default(),
                ownerships: HashMap::new(),
                in_flight: Default::default(),
                lead_item_id: None,
                saves: Default::default(),
                running: false,
                run_kind: None,
                stop_phase: None,
                stop_item_id: None,
                stop_while_paused: false,
                item_sequence: n,
                network_pause_owner: None,
                last_progress: None,
                progress_at: None,
                progress_soon: false,
                clips_checked: 0,
                suppress_launch: false,
                snapshot_pending: false,
                workers: vec![],
                release_recovery: None,
                lane_counters: HashMap::new(),
                lane_plan: None,
                default_lane: None,
                consuming: false,
                requeueing: 0,
                requeued: false,
                node_checks: HashMap::new(),
                finishing: Default::default(),
                memory_waits: 0,
                node_waits: 0,
                gone_nodes: Default::default(),
                test_overdue: Default::default(),
                nodes_left: HashMap::new(),
                node_losses: HashMap::new(),
                writes_refused: false,
                config_saves: 0,
                recovery_try: 0,
                resumed_in_recovery: false,
            }),
            cv: Condvar::new(),
            persist: Default::default(),
            abort: Mutex::new(Arc::new(AtomicBool::new(false))),
        })
    }
    pub fn lock(&self) -> MutexGuard<'_, RtState> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub fn manifest(&self) -> Manifest {
        self.lock().manifest.clone()
    }
    pub fn signal(&self) -> Arc<AtomicBool> {
        self.abort.lock().unwrap().clone()
    }
    pub fn aborted(&self) -> bool {
        self.signal().load(Ordering::SeqCst)
    }
    /// Waits until then, or until `over`: looked at whenever the job changes, and each second.
    pub fn wait_until(&self, until: Instant, over: impl Fn(&RtState) -> bool) {
        let mut s = self.lock();
        while !over(&s) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            s = self.cv.wait_timeout(s, left.min(Duration::from_secs(1))).unwrap_or_else(|p| p.into_inner()).0;
        }
    }
    pub fn do_abort(&self) {
        self.signal().store(true, Ordering::SeqCst);
        self.lock().saves.look_again();
        self.cv.notify_all();
    }
}

impl RtState {
    /// isLead(runtime, itemId)
    pub fn is_lead(&self, item: &str) -> bool {
        if self.recovery_required {
            return self.recovery_item_id.as_deref() == Some(item);
        }
        if let Some(h) = &self.saves.holder {
            return h == item;
        }
        if self.in_flight.len() <= 1 {
            return true;
        }
        self.lead_item_id.as_deref() == Some(item)
    }
    pub fn lead_item_id(&self) -> Option<String> {
        self.saves.holder.clone().or_else(|| self.lead_item_id.clone())
    }
    /// Whether this clip's encode sends the live speed: the lead's, or any while the lead is
    /// not encoding (it is checked, verified or saved).
    pub fn sends_speed(&self, item: &str) -> bool {
        self.is_lead(item) || self.lead_item_id().map_or(true, |l| !self.encodes.contains_key(&l))
    }
    pub fn item(&self, id: &str) -> Option<Value> {
        self.manifest.item(id).map(|i| i.value())
    }
    /// The job's number at once, over all its lanes.
    pub fn number(&self) -> i64 {
        let c = &self.manifest.config()["concurrency"];
        if contracts::is_valid_concurrency(c) { c.as_i64().unwrap() } else { contracts::CONCURRENCY_FALLBACK }
    }
    /// How many at once on this server's own default device: the job's number, or for a job with
    /// lanes of which none is found, what they gave this server's own devices (its number is the sum
    /// over all nodes, and as many encodes would start here).
    pub fn concurrency(&self) -> usize {
        let n = self.number();
        let n = match lanes::lanes_of(&self.manifest) {
            Some(l) => match contracts::lanes_total_here(&l) {
                0 => n.min(contracts::CONCURRENCY_RECOMMENDED),
                here => here,
            },
            None => n,
        };
        n.min(contracts::CONCURRENCY_MAX) as usize
    }
    pub fn stopped(&self) -> bool {
        self.cancel_requested || self.stop_requested
    }
}

pub struct Inner {
    pub o: Options,
    pub jobs: Mutex<HashMap<String, Arc<Runtime>>>,
    pub listeners: Mutex<Vec<(u64, Listener)>>,
    pub listener_seq: AtomicU64,
    pub shutting_down: AtomicBool,
    pub command: Mutex<()>,
    pub owner_seq: AtomicU64,
    pub reads: Arc<(Mutex<usize>, Condvar)>,
    /// the line of the clips to prepare, over every job
    pub feed: Arc<feed::Feed>,
    /// the temp disk's room promised to the clips in hand, and the checks of the nodes' encodes, over every job
    pub space: Arc<room::Space>,
    pub checks: Arc<room::Checks>,
    /// the workers of every job (Options::most_workers)
    pub workers: std::sync::atomic::AtomicUsize,
    /// clips a node gave back, encoded here at once (NODE_FALLBACK_AT_ONCE, every job)
    pub fallbacks: Arc<(Mutex<usize>, Condvar)>,
    /// decode tiers that failed while a slower one worked, per GPU and encoder (encodeDecodeBroken)
    pub decode_broken: lanes::TierFails,
    /// verify decodes that fell back to the CPU, per GPU and encoder
    pub verify_fallbacks: Mutex<HashMap<String, u32>>,
    /// CPU encodes at once on this server, by their memory (every job and automatic conversion)
    pub cpu_gate: Arc<cpu_gate::CpuGate>,
    /// what the log says of the jobs at rest (automatic conversion says its part there too)
    pub rests: Arc<super::rest_log::RestLog>,
}

/// The codec a discovered clip is known to have as it is now ("h264": not converted).
pub type KnownCodec = Arc<dyn Fn(&Value) -> Option<&'static str> + Send + Sync>;
/// The lookup for a job's config, made once as its clips are searched for; None: every clip not in
/// the converted index has its header read.
pub type KnownCodecs = Arc<dyn Fn(&Value) -> Option<KnownCodec> + Send + Sync>;
/// The files of a job's folder as the footage list has them now (None: it has no list).
pub type FootageList = Arc<dyn Fn(&Value) -> Option<Vec<super::scanner::ListedFile>> + Send + Sync>;

/// Whether a clip as the search found it is protected (no file or database is read for it).
pub type ProtectedClips = Arc<dyn Fn(&Value) -> bool + Send + Sync>;
/// The clips protected now, for a job's config: every one, or to ask about the one clip given (which
/// is less to put together). Err: it could not be read, and nothing may be replaced.
pub type Protection = Arc<dyn Fn(&Value, Option<&Value>) -> Result<ProtectedClips, String> + Send + Sync>;

/// createConverterJobService
#[derive(Clone)]
pub struct Service(pub Arc<Inner>);

pub fn service_error(code: &str) -> Fail {
    Fail::code(code)
}

impl Service {
    pub fn new(o: Options) -> Service {
        let feed: Arc<feed::Feed> = Default::default();
        Service(Arc::new(Inner {
            o,
            jobs: Mutex::new(HashMap::new()),
            listeners: Mutex::new(vec![]),
            listener_seq: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            command: Mutex::new(()),
            owner_seq: AtomicU64::new(1),
            reads: Arc::new((Mutex::new(0), Condvar::new())),
            space: room::Space::new(feed.clone()),
            feed,
            checks: Default::default(),
            workers: Default::default(),
            fallbacks: Arc::new((Mutex::new(0), Condvar::new())),
            decode_broken: Default::default(),
            verify_fallbacks: Mutex::new(HashMap::new()),
            cpu_gate: cpu_gate::CpuGate::new(),
            rests: Default::default(),
        }))
    }

    pub fn store(&self) -> &Arc<JobStore> {
        &self.0.o.store
    }

    /// devices' cpuLimits (cpu_gate::CpuGate::limits_json)
    pub fn cpu_limits(&self) -> Value {
        self.0.cpu_gate.limits_json(&(self.0.o.read_host)())
    }

    /// A place at the CPU gate for an encode this server does for another one (None: no room
    /// within `wait`). Planned as a front camera's: the clip's camera is not known here. It waits
    /// at the gate as this server's own clips do, so a place that gets free is no less likely its.
    /// `others`: CPU encodes run here that are not at the gate, so even its first needs the memory.
    pub fn cpu_room(&self, encoder: &str, others: bool, wait: Duration) -> Option<Box<dyn Send>> {
        let Some(class) = cpu_gate::CpuClass::of(encoder) else { return Some(Box::new(())) };
        let gate = &self.0.cpu_gate;
        let until = Instant::now() + wait;
        loop {
            let host = (self.0.o.read_host)();
            if !others || host.available >= gate.per_encode(class, true, &host) {
                if let Ok(t) = gate.try_take(class, true, &host) {
                    return Some(Box::new(t));
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            gate.wait(left.min(Duration::from_millis(250)));
        }
    }

    // ---- events

    /// subscribe(listener): returns its id for unsubscribe
    pub fn subscribe(&self, l: Listener) -> u64 {
        let id = self.0.listener_seq.fetch_add(1, Ordering::SeqCst);
        self.0.listeners.lock().unwrap().push((id, l));
        id
    }
    pub fn unsubscribe(&self, id: u64) {
        self.0.listeners.lock().unwrap().retain(|(i, _)| *i != id);
    }
    fn has_listeners(&self) -> bool {
        !self.0.listeners.lock().unwrap().is_empty()
    }

    /// emit(runtime, type, fields)
    pub fn emit(&self, rt: &Runtime, kind: &str, fields: Vec<(&str, Value)>) {
        if !self.has_listeners() {
            return;
        }
        let (id, revision) = {
            let s = rt.lock();
            (s.manifest.id().to_string(), s.manifest.revision())
        };
        self.emit_raw(kind, &id, Some(revision), fields);
    }
    fn emit_raw(&self, kind: &str, id: &str, revision: Option<i64>, fields: Vec<(&str, Value)>) {
        self.emit_event(kind, id, revision, fields, None);
    }

    /// emit(runtime, "snapshot", { snapshot }): the event's "snapshot" is the snapshot without
    /// its clips, which the listeners read through Event::snap
    fn emit_snapshot(&self, rt: &Runtime, snap: Snap) {
        if !self.has_listeners() {
            return;
        }
        let (id, current) = {
            let s = rt.lock();
            (s.manifest.id().to_string(), s.manifest.revision())
        };
        // (the revision of the manifest the snapshot was taken of: a delayed snapshot can be
        // emitted after a newer revision was stored)
        let revision = snap.head().get("revision").and_then(Value::as_i64).unwrap_or(current);
        let head = Value::Object(snap.head().clone());
        self.emit_event("snapshot", &id, Some(revision), vec![("snapshot", head)], Some(snap));
    }

    fn emit_event(&self, kind: &str, id: &str, revision: Option<i64>, fields: Vec<(&str, Value)>, snap: Option<Snap>) {
        let mut m = Map::new();
        m.insert("type".into(), json!(kind));
        m.insert("jobId".into(), json!(id));
        if let Some(r) = revision {
            m.insert("revision".into(), json!(r));
        }
        for (k, v) in fields {
            m.insert(k.into(), v);
        }
        let event = Event { value: Value::Object(m), snap };
        let ls: Vec<Listener> = self.0.listeners.lock().unwrap().iter().map(|(_, l)| l.clone()).collect();
        for l in ls {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| l(&event)));
        }
    }

    fn snapshot_urgent(previous: &Manifest, next: &Manifest) -> bool {
        let (ps, ns) = (previous.state(), next.state());
        if ps != ns && (ps.is_idle() || ns.is_idle()) {
            return true;
        }
        // a clip's encode starting goes out at once too: a short clip can finish within one timed
        // snapshot, and the page would never see the job encode (at most one per clip started)
        if ps != ns && ns == JobState::Encoding {
            return true;
        }
        let same = |k: &str| previous.get(k).unwrap_or(&Value::Null) == next.get(k).unwrap_or(&Value::Null);
        !same("recovery") || !same("failure") || !same("summary") || previous.get("summaryDismissed") != next.get("summaryDismissed")
    }

    fn queue_snapshot(&self, rt: &Arc<Runtime>, urgent: bool) {
        if !self.has_listeners() {
            return;
        }
        if urgent || self.0.o.snapshot_interval_ms == 0 {
            let snap = Snap::of(&rt.manifest());
            self.emit_snapshot(rt, snap);
            return;
        }
        {
            let mut s = rt.lock();
            if s.snapshot_pending {
                return;
            }
            s.snapshot_pending = true;
        }
        let me = self.clone();
        let rt2 = rt.clone();
        let ms = self.0.o.snapshot_interval_ms;
        let later = std::thread::Builder::new().spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            rt2.lock().snapshot_pending = false;
            if me.has_listeners() {
                let snap = Snap::of(&rt2.manifest());
                me.emit_snapshot(&rt2, snap);
            }
        });
        if later.is_err() {
            // (no thread for it: a later change sends one. The change this one is of is made, and
            // may be a step of a clip's save: it does not fail for this)
            rt.lock().snapshot_pending = false;
        }
    }

    // ---- writes

    /// update(runtime, buildPatch): one job-file write at a time per job. It answers once the change is
    /// on the disk; the changes other clips make meanwhile go there with the same flush.
    pub fn update(&self, rt: &Arc<Runtime>, build: impl FnOnce(&RtState) -> Option<Patch>) -> SResult<Manifest> {
        self.update_for(rt, None, build, || {})
    }

    /// update, for a clip: before the changes that wait when it is the one being saved. `written` is
    /// called once the change is made and before the wait for the disk: what
    /// another clip writes from then on is on the disk only with this change.
    pub fn update_for(&self, rt: &Arc<Runtime>, item_id: Option<&str>, build: impl FnOnce(&RtState) -> Option<Patch>, written: impl FnOnce()) -> SResult<Manifest> {
        let first = item_id.is_some_and(|id| rt.lock().saves.is(id));
        let t = mark();
        let chain = rt.persist.take(first);
        t.add("job file 1 wait for its turn");
        let held = mark();
        let t = mark();
        let (patch, previous) = {
            let s = rt.lock();
            (build(&s), s.manifest.clone())
        };
        let Some(mut patch) = patch else { return Ok(previous) };
        let new_state = patch.top.get("state").and_then(Value::as_str).map(JobState::parse);
        if let Some(ns) = &new_state {
            if !ns.is_paused() && !patch.top.contains_key("recovery") && recorded_from(&previous) == Some(JobState::PausedNetwork) {
                patch.top.insert("recovery".into(), Value::Null);
            }
            if *ns != previous.state() && !patch.top.contains_key("updatedAt") {
                let at = (self.0.o.now)();
                patch.top.insert("updatedAt".into(), json!(at));
                if previous.state().is_idle() {
                    if let Some(prev_at) = previous.get("updatedAt").and_then(Value::as_i64) {
                        if at > prev_at {
                            let paused = previous.get("pausedMs").and_then(Value::as_i64).unwrap_or(0);
                            patch.top.insert("pausedMs".into(), json!(paused + (at - prev_at)));
                        }
                    }
                }
            }
        }
        t.add("job file 2a change worked out");
        let config_only = patch.items.is_none() && patch.top.len() == 1 && patch.top.contains_key("config");
        let (next, change) = self.0.o.store.begin(previous.id(), patch).map_err(Fail::from)?;
        let urgent = Self::snapshot_urgent(&previous, &next);
        let made = || {
            let t = mark();
            let mut s = rt.lock();
            s.manifest = next.clone();
            s.config_saves += i64::from(config_only);
            drop(s);
            t.add("job file 2d taken over");
            let t = mark();
            written();
            self.queue_snapshot(rt, urgent);
            t.add("job file 2e told");
        };
        if next.state().is_idle() || next.state().is_terminal() {
            // (a job's end or pause counts, here and on the pages, once it is sure)
            self.0.o.store.settle(change).map_err(Fail::from)?;
            made();
        } else {
            made();
            drop(chain);
            held.add("job file 2 turn held");
            let t = mark();
            self.0.o.store.settle(change).map_err(Fail::from)?;
            t.add("job file 3 wait for the disk");
        }
        Ok(next)
    }

    /// itemPatch(runtime, itemId, changes, jobChanges)
    pub fn item_patch(&self, rt: &Arc<Runtime>, item_id: &str, changes: Changes, job: Vec<(&'static str, Value)>) -> SResult<Manifest> {
        if changes.is_empty() {
            // (only the lead says where the job is: any other clip has nothing to wait in line for)
            let s = rt.lock();
            if !s.is_lead(item_id) {
                return Ok(s.manifest.clone());
            }
        }
        self.update_for(rt, Some(item_id), |s| {
            let lead = s.is_lead(item_id);
            if !lead && changes.is_empty() {
                return None;
            }
            let mut p = Patch::new();
            if lead {
                for (k, v) in job {
                    p = p.set(k, v);
                }
            }
            Some(p.clips(with_item(&s.manifest, item_id, |it| merged(it, &changes))))
        }, || {})
    }

    /// transactionPersistence(runtime, itemId, { scope }) as the staging area's persist callback
    pub fn persistence(&self, rt: &Arc<Runtime>, item_id: &str, item_scope: bool) -> impl Fn(&Value) -> Result<(), String> + Sync + Send {
        self.persistence_with(rt, item_id, item_scope, None)
    }

    /// persistence, whose first record also holds what item_patch(changes, jobChanges) would have
    /// written just before it: one change of the job file, and one wait for the disk, for both.
    pub fn persistence_with(&self, rt: &Arc<Runtime>, item_id: &str, item_scope: bool, first: Option<(Changes, Vec<(&'static str, Value)>)>) -> impl Fn(&Value) -> Result<(), String> + Sync + Send {
        let first = Mutex::new(first);
        let me = self.clone();
        let rt = rt.clone();
        let item_id = item_id.to_string();
        move |snapshot: &Value| -> Result<(), String> {
            let clear: Vec<String> = snapshot.get("clearOwnedKeys").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
            let phase = snapshot.get("phase").and_then(Value::as_str).and_then(ReplacementPhase::known);
            let mut combined: Option<Own> = None;
            let (also, job) = first.lock().unwrap().take().unwrap_or_default();
            me.update_for(&rt, Some(&item_id), |s| {
                let item = s.manifest.item(&item_id).map(|i| i.value());
                let base = match &item {
                    Some(i) => ownership_of(i),
                    None => ownership_of(&Value::Object(s.manifest.top.to_map())),
                };
                let comb = compose(&base, snapshot, &clear);
                let mut changes: Changes = also;
                changes.extend([("ownedPaths", Some(Value::Object(comb.paths.clone()))), ("ownedArtifacts", Some(Value::Object(comb.arts.clone())))]);
                changes.push(("publicationArtifact", comb.publication.clone()));
                if let Some(p) = &phase {
                    changes.push(("replacementPhase", Some(p.clone().into())));
                }
                if let Some(e) = snapshot.get("itemFields").and_then(|f| f.get("expectedSource")) {
                    if super::jobstore::normalize::truthy(e) {
                        changes.push(("expectedSource", Some(e.clone())));
                    }
                }
                let items = match item {
                    Some(it) => with_clip(&s.manifest, &item_id, merged(it, &changes)),
                    None => ClipsIn::Few { of: s.manifest.items.clone(), set: vec![], add: vec![] },
                };
                let lead = s.is_lead(&item_id);
                if phase.is_none() && (item_scope || !lead) {
                    combined = Some(comb);
                    return Some(Patch::new().clips(items));
                }
                let mut p = Patch::new();
                if lead {
                    for (k, v) in job {
                        p = p.set(k, v);
                    }
                }
                if let Some(ph) = &phase {
                    p = p.set("replacementPhase", ph.clone().into()).state(JobState::Replacing).set("activeItemId", json!(item_id));
                }
                p = p.set("ownedPaths", Value::Object(comb.paths.clone())).set("ownedArtifacts", Value::Object(comb.arts.clone())).set("publicationArtifact", comb.publication.clone().unwrap_or(Value::Null)).clips(items);
                combined = Some(comb);
                Some(p)
            }, || {})
            .map_err(|e| e.to_string())?;
            if let Some(c) = combined {
                rt.lock().ownerships.insert(item_id.clone(), c);
            }
            Ok(())
        }
    }

    pub fn ownership_for(rt: &Runtime, id: &str) -> Option<Own> {
        rt.lock().ownerships.get(id).cloned()
    }
    pub fn set_ownership(rt: &Runtime, id: &str, v: Option<Own>) {
        let mut s = rt.lock();
        match v {
            Some(o) => {
                s.ownerships.insert(id.to_string(), o);
            }
            None => {
                s.ownerships.remove(id);
            }
        }
    }

    // ---- jobs

    fn runtime_of(&self, id: &str) -> Option<Arc<Runtime>> {
        self.0.jobs.lock().unwrap().get(id).cloned()
    }

    /// ensureRuntime(id)
    pub fn ensure_runtime(&self, id: &str) -> SResult<Arc<Runtime>> {
        if let Some(rt) = self.runtime_of(id) {
            return Ok(rt);
        }
        let m = self.0.o.store.load(id).map_err(Fail::from)?.ok_or_else(|| service_error("JOB_NOT_FOUND"))?;
        // (the job file is read without the lock: whoever made a runtime meanwhile wins, so one job
        // never has two, one of them running and out of reach of Pause and Cancel)
        let fresh = Runtime::new(m);
        Ok(self.0.jobs.lock().unwrap().entry(id.to_string()).or_insert(fresh).clone())
    }

    /// liveRuntime(id): a spent runtime is replaced by a fresh one
    fn live_runtime(&self, id: &str) -> SResult<Arc<Runtime>> {
        let rt = self.ensure_runtime(id)?;
        let spent = {
            let s = rt.lock();
            if s.running || self.0.shutting_down.load(Ordering::SeqCst) {
                return Ok(rt.clone());
            }
            rt.aborted() || s.recovery_required || s.cancel_requested || s.halted
        };
        if !spent {
            return Ok(rt);
        }
        let fresh = Runtime::new(rt.manifest());
        let mut jobs = self.0.jobs.lock().unwrap();
        match jobs.get(id) {
            // (replaced only while the map still holds the spent one)
            Some(cur) if !Arc::ptr_eq(cur, &rt) => Ok(cur.clone()),
            _ => {
                jobs.insert(id.to_string(), fresh.clone());
                Ok(fresh)
            }
        }
    }

    fn forget_finished(&self, rt: &Arc<Runtime>) {
        // (called with the commands' lock held; the map's lock first, then the runtime's, as
        // list_summaries takes them: a relaunch between the check and the removal would leave
        // the runtime running out of the map, and the next command make a second, idle one)
        let mut jobs = self.0.jobs.lock().unwrap();
        let s = rt.lock();
        let id = s.manifest.id().to_string();
        if s.running || self.0.shutting_down.load(Ordering::SeqCst) || !s.manifest.state().is_terminal() || s.recovery_required {
            return;
        }
        drop(s);
        #[cfg(test)]
        if let Some(hook) = &self.0.o.before_forget {
            hook();
        }
        if jobs.get(&id).is_some_and(|r| Arc::ptr_eq(r, rt)) {
            jobs.remove(&id);
        }
    }

    fn mutate<T>(&self, f: impl FnOnce() -> T) -> T {
        let _g = self.0.command.lock().unwrap_or_else(|p| p.into_inner());
        f()
    }

    /// Whether two source folders are one inside the other by what they are, not by how they
    /// are spelled (a bind mount or a second mount of the share): either one, or a folder
    /// above it, is the other (staging::folder_identity). A folder that does not resolve now
    /// may be either, so it overlaps. Also by place (mount_place): when only a folder below
    /// one of them is bind-mounted inside the other, the folders above each split at the
    /// mount point and identity alone does not see it.
    fn overlap_by_identity(x: &Path, y: &Path) -> bool {
        use super::staging::folder_identity;
        let (Some(ix), Some(iy)) = (folder_identity(x, None), folder_identity(y, None)) else { return true };
        let above = |p: &Path, k: &PathBuf| p.ancestors().any(|a| folder_identity(a, None).as_ref() == Some(k));
        above(x, &iy) || above(y, &ix) || super::mount_place::folders_overlap(x, y)
    }

    fn may_run_alongside(config: &Value, others: &[Value]) -> bool {
        let devices = |c: &Value| c.get("lanes").and_then(Value::as_array).map(|a| a.iter().filter_map(|l| l["device"].as_str().map(str::to_string)).collect::<Vec<_>>());
        let Some(mine) = devices(config).filter(|d| !d.is_empty()) else { return false };
        if config.get("autoConvert") != Some(&Value::Bool(true)) {
            return false;
        }
        let overlaps = |a: Option<&str>, b: Option<&str>| match (a, b) {
            (Some(a), Some(b)) => {
                let (x, y) = (super::owned::resolve(Path::new(a)), super::owned::resolve(Path::new(b)));
                x == y || x.starts_with(&y) || y.starts_with(&x) || Self::overlap_by_identity(&x, &y)
            }
            _ => true,
        };
        let mut taken = std::collections::HashSet::new();
        for other in others {
            let oc = &other["config"];
            let Some(theirs) = devices(oc).filter(|d| !d.is_empty()) else { return false };
            if oc.get("autoConvert") != Some(&Value::Bool(true)) || overlaps(oc["sourceRoot"].as_str(), config["sourceRoot"].as_str()) {
                return false;
            }
            if JobState::parse(other["state"].as_str().unwrap_or("")) == JobState::Paused {
                continue;
            }
            taken.extend(theirs);
        }
        mine.iter().all(|d| !taken.contains(d))
    }

    /// start(config): the new job's id
    pub fn start(&self, config: &Value) -> SResult<String> {
        self.mutate(|| {
            if self.0.shutting_down.load(Ordering::SeqCst) {
                return Err(service_error("SERVICE_SHUTDOWN"));
            }
            let mut active: Vec<(String, Value)> = Vec::new();
            for s in self.0.o.store.summaries().map_err(Fail::from)? {
                if JobState::parse(s["state"].as_str().unwrap_or("")).is_active() {
                    active.push((s["id"].as_str().unwrap_or("").to_string(), (*s).clone()));
                }
            }
            for rt in self.0.jobs.lock().unwrap().values() {
                let m = rt.manifest();
                if m.state().is_active() {
                    active.retain(|(id, _)| id != m.id());
                    active.push((m.id().to_string(), json!({ "state": m.state(), "config": m.config() })));
                }
            }
            if !active.is_empty() && !Self::may_run_alongside(config, &active.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>()) {
                return Err(service_error("JOB_ACTIVE"));
            }
            let now = (self.0.o.now)();
            let mut initial = Map::new();
            initial.insert("config".into(), config.clone());
            initial.insert("state".into(), JobState::Discovering.into());
            initial.insert("createdAt".into(), json!(now));
            initial.insert("updatedAt".into(), json!(now));
            initial.insert("items".into(), json!([]));
            initial.insert("counters".into(), contracts::create_empty_counters());
            initial.insert("summary".into(), Value::Null);
            initial.insert("summaryDismissed".into(), json!(false));
            initial.insert("discoveryComplete".into(), json!(false));
            let created = self.0.o.store.create(&initial).map_err(Fail::from)?;
            let rt = Runtime::new(created.clone());
            self.0.jobs.lock().unwrap().insert(created.id().to_string(), rt.clone());
            self.emit(&rt, "started", vec![("snapshot", public_snapshot(&created))]);
            self.launch(&rt, true, vec![]);
            Ok(created.id().to_string())
        })
    }

    /// get(id)
    pub fn get(&self, id: &str) -> SResult<Value> {
        self.get_snap(id).map(|s| s.to_value())
    }

    /// get(id) as a Snap (its clips not copied)
    pub fn get_snap(&self, id: &str) -> SResult<Snap> {
        let m = match self.runtime_of(id) {
            Some(rt) => rt.manifest(),
            None => self.0.o.store.load(id).map_err(Fail::from)?.ok_or_else(|| service_error("JOB_NOT_FOUND"))?,
        };
        Ok(Snap::of(&m))
    }

    /// list()
    pub fn list(&self) -> SResult<Vec<Value>> {
        Ok(self.0.o.store.list().map_err(Fail::from)?.iter().map(public_snapshot).collect())
    }

    /// listSummaries()
    pub fn list_summaries(&self) -> SResult<Vec<Value>> {
        let mut live: Vec<(String, Value)> = self.0.jobs.lock().unwrap().values().map(|rt| {
            let m = rt.manifest();
            (m.id().to_string(), summary_of(&m))
        }).collect();
        let mut out = Vec::new();
        // (a job running here is not read back from its files: its copy here takes its place)
        let held = |name: &str| live.iter().any(|(l, _)| l == name);
        let listed = self.0.o.store.summaries_but(&held).map_err(Fail::from)?;
        for s in listed {
            let s = match s {
                Ok(s) => s,
                Err(name) => {
                    if let Some(i) = live.iter().position(|(l, _)| *l == name) {
                        out.push(live.remove(i).1);
                    }
                    continue;
                }
            };
            let id = s["id"].as_str().unwrap_or("").to_string();
            if let Some(i) = live.iter().position(|(l, _)| *l == id) {
                out.push(live.remove(i).1);
            } else {
                // (a copy without the private keys, not a whole copy cut down)
                let v = match s.as_object() {
                    Some(m) => {
                        let mut c: Map<String, Value> = m.iter().filter(|(k, _)| k.as_str() != "items" && !PRIVATE_SNAPSHOT_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
                        // (publicSnapshot puts items last)
                        if let Some(items) = m.get("items") {
                            c.insert("items".into(), items.clone());
                        }
                        Value::Object(c)
                    }
                    None => (*s).clone(),
                };
                out.push(v);
            }
        }
        out.extend(live.into_iter().map(|(_, v)| v));
        Ok(out)
    }

    /// Delete the records of old finished jobs nothing needs any more (JobStore::remove_finished):
    /// older than KEEP_JOBS_MS, the newest KEEP_JOBS always kept. Returns how many went.
    pub fn tidy_old_jobs(&self) -> usize {
        let store = &self.0.o.store;
        store.clear_removed();
        let before = (self.0.o.now)() - KEEP_JOBS_MS;
        let Ok(mut list) = self.list_summaries() else { return 0 };
        let at = |s: &Value| s["updatedAt"].as_i64().unwrap_or(i64::MAX);
        list.sort_by_key(|s| std::cmp::Reverse(at(s)));
        // (a job that still names its next part looks for that part's record before it starts it)
        let waits = list.iter().any(|s| s["moreAfter"].is_string() && s["config"]["autoConvert"] != true);
        let mut n = 0;
        for s in list.iter().skip(KEEP_JOBS) {
            if self.0.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            let Some(id) = s["id"].as_str() else { continue };
            if at(s) >= before || !["completed", "cancelled"].contains(&s["state"].as_str().unwrap_or("")) || (waits && s["config"]["resumeAfter"].is_string()) {
                continue;
            }
            // (one at a time with the commands, so no Retry failed takes a job on its way out)
            let removed = self.mutate(|| self.runtime_of(id).is_none() && store.remove_finished(id, before).unwrap_or(false));
            n += usize::from(removed);
        }
        if n > 0 {
            super::say::info(format!("[CONVERTER] Deleted the records of {n} finished conversion(s) older than {} days", KEEP_JOBS_MS / 86_400_000));
        }
        n
    }

    /// liveJobs()
    pub fn live_jobs(&self) -> Vec<Value> {
        self.0.jobs.lock().unwrap().values().map(|rt| {
            let m = rt.manifest();
            json!({ "id": m.id(), "state": m.state(), "autoConvert": m.config().get("autoConvert") == Some(&Value::Bool(true)) })
        }).collect()
    }

    /// pause(id)
    pub fn pause(&self, id: &str) -> SResult<Value> {
        self.pause_snap(id).map(|s| s.to_value())
    }

    /// pause, its answer a [`Snap`] (no copy of every clip)
    pub fn pause_snap(&self, id: &str) -> SResult<Snap> {
        self.mutate(|| {
            let rt = self.ensure_runtime(id)?;
            if rt.manifest().state().is_terminal() {
                return Ok(Snap::of(&rt.manifest()));
            }
            rt.lock().pause_requested = true;
            self.0.feed.look_again();
            rt.cv.notify_all();
            self.emit(&rt, "pause_requested", vec![]);
            Ok(Snap::of(&rt.manifest()))
        })
    }

    fn wake_paused(rt: &Runtime) {
        let mut s = rt.lock();
        s.pause_generation += 1;
        drop(s);
        rt.cv.notify_all();
    }

    /// resume(id)
    pub fn resume(&self, id: &str) -> SResult<Value> {
        self.resume_snap(id).map(|s| s.to_value())
    }

    /// resume, its answer a [`Snap`] (no copy of every clip)
    pub fn resume_snap(&self, id: &str) -> SResult<Snap> {
        self.mutate(|| {
            let rt = self.live_runtime(id)?;
            let (state, pause_requested, running, from) = {
                let s = rt.lock();
                (s.manifest.state(), s.pause_requested, s.running, recorded_from(&s.manifest))
            };
            if state != JobState::Paused && !pause_requested {
                return Err(service_error("JOB_NOT_PAUSED"));
            }
            if from == Some(JobState::Replacing) && !running {
                // (no longer asked to pause, or the job would pause again as soon as it goes on)
                let asked = {
                    let mut s = rt.lock();
                    (std::mem::take(&mut s.pause_requested), std::mem::take(&mut s.pause_persisted))
                };
                if let Err(e) = self.resolve_replacement_before_cancel(&rt, id, true) {
                    let mut s = rt.lock();
                    (s.pause_requested, s.pause_persisted) = asked;
                    return Err(e);
                }
                self.emit(&rt, "resumed", vec![]);
                return Ok(Snap::of(&rt.manifest()));
            }
            // (a job a power cut interrupted and whose share is still away is recovered first, then goes
            // on: started now, the clip it had in hand would be lost)
            let unrecovered = !running && rt.manifest().items.iter().any(|i| i.state() == ItemState::Processing);
            if state != JobState::Paused && (running || unrecovered) {
                // (the try begun at the start may have given up since: a new one takes its place)
                let retry = if unrecovered { Some(self.next_recovery_try(id)?) } else { None };
                {
                    let mut s = rt.lock();
                    s.pause_requested = false;
                    s.pause_persisted = false;
                }
                Self::wake_paused(&rt);
                if let Some(now) = retry {
                    let (service, id) = (self.clone(), id.to_string());
                    std::thread::spawn(move || super::runtime::retry_recoveries(&service, vec![(id, now)]));
                }
                self.emit(&rt, "resumed", vec![]);
                return Ok(Snap::of(&rt.manifest()));
            }
            self.release_interrupted_save(&rt, false)?;
            let m = rt.manifest();
            // (its recovery ended before the clips it had in hand were put right: that is done first,
            // or they would stay as they are, with their files, in a job that ends without them)
            let undone = m.get("recovery").is_some_and(|r| super::jobstore::normalize::truthy(r) && r["action"] != "manual-intervention") && recorded_from(&m) != Some(JobState::Replacing);
            let active = m.str("activeItemId");
            if !running && undone && (unrecovered || active.is_some()) {
                // (a backup of an original is its own clip's to put right, never another's)
                if m.items.iter().any(|i| i.state() == ItemState::Processing && Some(i.id()) != active && i.get("ownedPaths").is_some_and(|o| o.get("replacementBackup").is_some())) {
                    return Err(service_error("RECOVERY_REQUIRED"));
                }
                let now = self.next_recovery_try(id)?;
                {
                    let mut s = rt.lock();
                    s.pause_requested = false;
                    s.pause_persisted = false;
                }
                Self::wake_paused(&rt);
                let (service, id) = (self.clone(), id.to_string());
                std::thread::spawn(move || super::runtime::retry_recoveries(&service, vec![(id, now)]));
                self.emit(&rt, "resumed", vec![]);
                return Ok(Snap::of(&rt.manifest()));
            }
            if m.str("activeItemId").is_some() && m.get("recovery").is_some_and(super::jobstore::normalize::truthy) {
                return Err(service_error("RECOVERY_REQUIRED"));
            }
            {
                let mut s = rt.lock();
                s.pause_requested = false;
                s.pause_persisted = false;
            }
            self.update(&rt, |_| Some(Patch::new().state(JobState::Waiting).set("recovery", Value::Null)))?;
            Self::wake_paused(&rt);
            let idle = {
                let mut s = rt.lock();
                s.resumed_in_recovery = s.running && s.run_kind == Some("recovery") && !s.consuming;
                !s.running
            };
            if idle {
                self.relaunch_async(&rt);
            }
            self.emit(&rt, "resumed", vec![]);
            Ok(Snap::of(&rt.manifest()))
        })
    }

    fn queued_ids(m: &Manifest) -> Vec<String> {
        m.items.iter().filter(|i| i.state() == ItemState::Queued).map(|i| i.id().to_string()).collect()
    }

    /// A job resumed while its recovery was ending has nothing running it once that ended
    /// (called by the recovery's thread, after it).
    fn run_if_resumed_in_recovery(&self, rt: &Arc<Runtime>) {
        self.mutate(|| {
            let due = {
                let mut s = rt.lock();
                std::mem::take(&mut s.resumed_in_recovery) && !s.running && !s.stopped() && !s.halted && !s.recovery_required && s.manifest.state() == JobState::Waiting
            };
            if due && !rt.aborted() && !self.0.shutting_down.load(Ordering::SeqCst) {
                self.relaunch_async(rt);
            }
        })
    }

    /// relaunch without waiting for the run
    fn relaunch_async(&self, rt: &Arc<Runtime>) {
        let m = rt.manifest();
        {
            let mut s = rt.lock();
            s.queue.clear();
            s.queue_closed = false;
            s.producer_done = false;
        }
        self.launch(rt, m.get("discoveryComplete") == Some(&Value::Bool(false)), Self::queued_ids(&m));
    }

    /// cancel(id)
    pub fn cancel(&self, id: &str) -> SResult<Value> {
        self.cancel_snap(id).map(|s| s.to_value())
    }

    /// cancel, its answer a [`Snap`] (no copy of every clip)
    pub fn cancel_snap(&self, id: &str) -> SResult<Snap> {
        self.mutate(|| {
            let rt = self.live_runtime(id)?;
            if recorded_from(&rt.manifest()) == Some(JobState::Replacing) {
                self.resolve_replacement_before_cancel(&rt, id, false)?;
            }
            self.release_interrupted_save(&rt, false)?;
            let m = rt.manifest();
            if m.get("recovery").and_then(|r| r.get("action")) == Some(&json!("manual-intervention")) && !rt.lock().running {
                return Err(service_error("RECOVERY_REQUIRED"));
            }
            if m.state() == JobState::Cancelled {
                return Ok(Snap::of(&m));
            }
            {
                let mut s = rt.lock();
                s.cancel_requested = true;
                s.queue_closed = true;
            }
            rt.do_abort();
            Self::wake_paused(&rt);
            self.terminate_children(&rt);
            if rt.lock().running {
                // (bounded, as Discard's: the other jobs' commands wait behind this one; a job whose
                // thread is still stuck on a dead share is finalized by that thread when it ends)
                self.wait_idle_for(&rt, std::time::Duration::from_secs(30));
            } else {
                self.finalize(&rt)?;
            }
            Ok(Snap::of(&rt.manifest()))
        })
    }

    /// discard(id)
    pub fn discard(&self, id: &str) -> SResult<Value> {
        self.mutate(|| {
            if let Some(rt) = self.runtime_of(id) {
                {
                    let mut s = rt.lock();
                    s.cancel_requested = true;
                    s.queue_closed = true;
                }
                rt.do_abort();
                Self::wake_paused(&rt);
                self.terminate_children(&rt);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                let mut s = rt.lock();
                while s.running && std::time::Instant::now() < deadline {
                    s = rt.cv.wait_timeout(s, std::time::Duration::from_millis(100)).unwrap().0;
                }
                drop(s);
                self.0.jobs.lock().unwrap().remove(id);
            }
            self.0.o.store.discard(id).map_err(Fail::from)?;
            UNPROVEN.lock().unwrap_or_else(|p| p.into_inner()).retain(|(j, _)| j != id);
            self.emit_raw("discarded", id, None, vec![]);
            Ok(json!({ "jobId": id, "discarded": true }))
        })
    }

    /// retryFailed(id)
    pub fn retry_failed(&self, id: &str) -> SResult<Value> {
        self.retry_failed_snap(id).map(|s| s.to_value())
    }

    /// retry_failed, its answer a [`Snap`] (no copy of every clip)
    pub fn retry_failed_snap(&self, id: &str) -> SResult<Snap> {
        self.mutate(|| {
            let rt = self.live_runtime(id)?;
            let m = rt.manifest();
            if recorded_from(&m) == Some(JobState::Replacing) {
                return Err(service_error("RECOVERY_REQUIRED"));
            }
            if self.hold_the_run(&rt)? {
                /// (given back however the requeue ends)
                struct Held<'a>(&'a Runtime);
                impl Drop for Held<'_> {
                    fn drop(&mut self) {
                        self.0.lock().requeueing -= 1;
                        self.0.cv.notify_all();
                    }
                }
                let _held = Held(&rt);
                self.requeue_failed(&rt)?;
                return Ok(Snap::of(&rt.manifest()));
            }
            // (it may have ended just now: a runtime that is spent is not run again)
            let rt = self.live_runtime(id)?;
            let m = rt.manifest();
            // at rest, as after a restart: its clips wait for the Resume with the others
            if m.state() == JobState::Paused {
                // (a clip was left half done: that is put right first, by a Resume or at the start)
                let recovery = m.get("recovery").filter(|r| super::jobstore::normalize::truthy(r));
                let half_done = m.items.iter().any(|i| i.state() == ItemState::Processing);
                if half_done || recovery.is_some_and(|r| m.str("activeItemId").is_some() || r["action"] == "manual-intervention") {
                    return Err(service_error("RECOVERY_REQUIRED"));
                }
                self.requeue_failed(&rt)?;
                return Ok(Snap::of(&rt.manifest()));
            }
            if !matches!(m.state(), JobState::Completed | JobState::Failed) {
                return Err(service_error("JOB_NOT_RETRYABLE"));
            }
            if !m.items.iter().any(|i| i.state() == ItemState::Failed) {
                return Err(service_error("NO_FAILED_ITEMS"));
            }
            for item in m.items.iter().filter(|i| i.state() == ItemState::Failed) {
                if !self.reconcile_item_ownership(&rt, item.id(), Some(ownership_of(&item.value())), false)? {
                    super::say::warn(format!("[CONVERTER] Retry failed refused: the files clip {:?} ({id} {}) kept from its failed run could not be cleaned up, so no clip ran again", item.str("relativePath").unwrap_or_default(), item.id()));
                    return Err(service_error("RECOVERY_REQUIRED"));
                }
            }
            let lanes = self.lanes_with_newer_counts(&m);
            self.update(&rt, |s| {
                let items = s.manifest.items.iter().map(|i| if i.state() == ItemState::Failed {
                    ItemIn::Raw(merge(&i.value(), &vec![("state", Some(ItemState::Queued.into())), ("attempts", Some(json!(0))), ("failure", None), ("resultCode", None)]))
                } else {
                    ItemIn::Trusted(i.clone())
                }).collect();
                let mut patch = Patch::new().state(JobState::Waiting).set("summary", Value::Null).set("summaryDismissed", json!(false)).set("failure", Value::Null);
                if let Some(lanes) = &lanes {
                    let mut c = s.manifest.config().clone();
                    c["concurrency"] = json!(contracts::lanes_total(lanes));
                    c["lanes"] = lanes.clone();
                    patch = patch.set("config", c);
                }
                Some(patch.items(items))
            })?;
            {
                let mut s = rt.lock();
                s.queue.clear();
                s.queue_closed = false;
                s.producer_done = false;
                // (a Pause pressed as the job ended was for that run)
                s.pause_requested = false;
                s.pause_persisted = false;
            }
            let ids = Self::queued_ids(&rt.manifest());
            self.launch(&rt, false, ids);
            Ok(Snap::of(&rt.manifest()))
        })
    }

    /// Whether the job runs, so that its failed clips go back into its queue: it does not end until
    /// `requeueing` is given back. A run that is just ending is waited for (false: it ended).
    fn hold_the_run(&self, rt: &Runtime) -> SResult<bool> {
        let until = Instant::now() + Duration::from_secs(10);
        let mut s = rt.lock();
        loop {
            if !s.running {
                return Ok(false);
            }
            // (a job that goes on after a restart runs within its recovery until it ends)
            let recovering = s.run_kind == Some("recovery") && !s.consuming;
            if s.stopped() || s.recovery_required || recovering || Instant::now() >= until {
                return Err(service_error("JOB_ACTIVE"));
            }
            if s.consuming {
                s.requeueing += 1;
                return Ok(true);
            }
            s = rt.cv.wait_timeout(s, Duration::from_millis(50)).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// The failed clips of a running job go back to the front of its queue, as new. One whose worker
    /// is not done with it yet, or whose files could not be cleaned up, stays failed.
    fn requeue_failed(&self, rt: &Arc<Runtime>) -> SResult<()> {
        let m = rt.manifest();
        let failed: Vec<_> = m.items.iter().filter(|i| i.state() == ItemState::Failed).cloned().collect();
        if failed.is_empty() {
            return Err(service_error("NO_FAILED_ITEMS"));
        }
        let mut again = std::collections::HashSet::new();
        let mut kept = 0;
        for item in &failed {
            if rt.lock().in_flight.contains(item.id()) {
                continue;
            }
            let own = Some(ownership_of(&item.value())).filter(|o| !o.paths.is_empty());
            let clean = match own {
                None => true,
                some => {
                    let r = self.reconcile_item_ownership(rt, item.id(), some, true);
                    rt.lock().ownerships.remove(item.id());
                    r?
                }
            };
            if clean {
                again.insert(item.id().to_string());
            } else {
                kept += 1;
            }
        }
        if kept > 0 {
            super::say::warn(format!("[CONVERTER] Retry failed left {kept} clips of job {} as they are: the files of their failed run could not be cleaned up", m.id()));
            if again.is_empty() {
                return Err(service_error("RECOVERY_REQUIRED"));
            }
        }
        self.update(rt, |s| {
            let items = s.manifest.items.iter().map(|i| if i.state() == ItemState::Failed && again.contains(i.id()) {
                ItemIn::Raw(merge(&i.value(), &vec![("state", Some(ItemState::Queued.into())), ("attempts", Some(json!(0))), ("failure", None), ("resultCode", None)]))
            } else {
                ItemIn::Trusted(i.clone())
            }).collect();
            Some(Patch::new().items(items))
        })?;
        {
            let mut s = rt.lock();
            for item in failed.iter().rev().filter(|i| again.contains(i.id())) {
                s.queue.push_front(item.id().to_string());
            }
            s.requeued = true;
        }
        rt.cv.notify_all();
        // (the workers without a clip left have ended)
        self.start_missing_workers(rt);
        self.queue_snapshot(rt, true);
        Ok(())
    }

    /// dismissSummary(id)
    pub fn dismiss_summary(&self, id: &str) -> SResult<Value> {
        self.dismiss_summary_snap(id).map(|s| s.to_value())
    }

    /// dismiss_summary, its answer a [`Snap`] (no copy of every clip)
    pub fn dismiss_summary_snap(&self, id: &str) -> SResult<Snap> {
        // (with the other commands, so it cannot interleave with a Retry failed, Cancel or Discard)
        self.mutate(|| {
            let rt = self.ensure_runtime(id)?;
            if rt.manifest().state() != JobState::Completed {
                return Err(service_error("JOB_NOT_COMPLETED"));
            }
            self.update(&rt, |_| Some(Patch::new().set("summary", Value::Null).set("summaryDismissed", json!(true))))?;
            self.emit(&rt, "summary_dismissed", vec![]);
            let snap = Snap::of(&rt.manifest());
            // (a finished job's runtime is not kept for the life of the app)
            self.forget_finished(&rt);
            Ok(snap)
        })
    }

    /// setConcurrency(id, value): a job with lanes gives the number to its
    /// one GPU still here, else carries on without lanes
    pub fn set_concurrency(&self, id: &str, value: &Value) -> SResult<Value> {
        self.set_concurrency_snap(id, value).map(|s| s.to_value())
    }

    /// set_concurrency, its answer a [`Snap`] (no copy of every clip)
    pub fn set_concurrency_snap(&self, id: &str, value: &Value) -> SResult<Snap> {
        self.mutate(|| {
            if !contracts::is_valid_concurrency(value) {
                return Err(service_error("INVALID_CONCURRENCY"));
            }
            let rt = self.ensure_runtime(id)?;
            if rt.manifest().state().is_terminal() {
                return Err(service_error("JOB_NOT_ACTIVE"));
            }
            let n = value.as_i64().unwrap();
            if let Some(lanes) = lanes::lanes_of(&rt.manifest()) {
                let kept: Vec<String> = match &rt.lock().lane_plan {
                    Some(p) if p.fallback => vec![],
                    Some(p) => p.devices.keys().cloned().collect(),
                    None => lanes.as_array().unwrap().iter().filter_map(|l| l["device"].as_str().map(str::to_string)).collect(),
                };
                if kept.len() == 1 {
                    return self.set_lanes_now_snap(&rt, &json!([{ "device": kept[0], "concurrency": n }]));
                }
                return self.drop_lanes_snap(&rt, n);
            }
            if rt.lock().concurrency() as i64 == n {
                return Ok(Snap::of(&rt.manifest()));
            }
            self.update(&rt, |s| {
                let mut c = s.manifest.config().clone();
                c["concurrency"] = json!(n);
                Some(Patch::new().set("config", c))
            })?;
            self.start_missing_workers(&rt);
            Ok(Snap::of(&rt.manifest()))
        })
    }

    /// setLanes(id, lanes): conversions at once per GPU changed while the job runs
    pub fn set_lanes(&self, id: &str, value: &Value) -> SResult<Value> {
        self.set_lanes_snap(id, value).map(|s| s.to_value())
    }

    /// set_lanes, its answer a [`Snap`] (no copy of every clip)
    pub fn set_lanes_snap(&self, id: &str, value: &Value) -> SResult<Snap> {
        self.mutate(|| {
            let lanes = match contracts::normalize_lanes(value) {
                Ok(Some(l)) => l,
                _ => return Err(service_error("INVALID_LANES")),
            };
            let rt = self.ensure_runtime(id)?;
            if rt.manifest().state().is_terminal() {
                return Err(service_error("JOB_NOT_ACTIVE"));
            }
            // Smallest (CPU only) has no lanes (its number at once is set_concurrency's)
            if rt.manifest().config()["profileId"] == contracts::SMALLEST_PROFILE_ID {
                return Err(service_error("INVALID_LANES"));
            }
            self.set_lanes_now_snap(&rt, &lanes)
        })
    }

    pub fn terminate_children(&self, rt: &Runtime) {
        self.0.feed.look_again();
        self.0.checks.look_again();
        // (those that wait to read an original, or to encode what a node gave back)
        self.0.reads.1.notify_all();
        self.0.fallbacks.1.notify_all();
        let mut s = rt.lock();
        for c in s.children.values_mut() {
            if c.termination_requested {
                continue;
            }
            c.termination_requested = true;
            if let Some(k) = &c.remote {
                k("SIGTERM");
                continue;
            }
            // SAFETY: a signal to the ffmpeg this job started
            unsafe {
                libc::kill(c.pid, libc::SIGTERM);
            }
        }
    }

    fn wait_idle_for(&self, rt: &Runtime, limit: std::time::Duration) {
        let deadline = std::time::Instant::now() + limit;
        let mut s = rt.lock();
        while s.running {
            let now = std::time::Instant::now();
            if now >= deadline {
                return;
            }
            s = rt.cv.wait_timeout(s, deadline - now).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    fn wait_idle(&self, rt: &Runtime) {
        let mut s = rt.lock();
        while s.running {
            s = rt.cv.wait(s).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// whenIdle(id)
    pub fn when_idle(&self, id: &str) -> SResult<Value> {
        let rt = self.ensure_runtime(id)?;
        self.wait_idle(&rt);
        Ok(public_snapshot(&rt.manifest()))
    }

    /// activeEncodes()
    pub fn active_encodes(&self) -> Vec<Value> {
        let jobs: Vec<Arc<Runtime>> = self.0.jobs.lock().unwrap().values().cloned().collect();
        jobs.iter().flat_map(|rt| rt.lock().encodes.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>()).collect()
    }

    /// slotsOf(id)
    pub fn slots_of(&self, id: &str) -> Option<usize> {
        self.runtime_of(id).map(|rt| {
            let s = rt.lock();
            match &s.lane_plan {
                Some(p) if !p.fallback => p.base.values().sum(),
                _ => s.concurrency(),
            }
        })
    }

    /// shutdown()
    pub fn shutdown(&self) {
        self.mutate(|| {
            if self.0.shutting_down.swap(true, Ordering::SeqCst) {
                let jobs: Vec<Arc<Runtime>> = self.0.jobs.lock().unwrap().values().cloned().collect();
                for rt in jobs {
                    self.wait_idle(&rt);
                }
                return;
            }
            let jobs: Vec<Arc<Runtime>> = self.0.jobs.lock().unwrap().values().cloned().collect();
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|rt| {
                    let me = self.clone();
                    std::thread::spawn(move || {
                        let m = rt.manifest();
                        if m.state().is_terminal() {
                            return;
                        }
                        let rec = |k: &str| m.get("recovery").and_then(|r| r.get(k)).and_then(Value::as_str).map(JobState::parse);
                        let running;
                        {
                            let mut s = rt.lock();
                            s.stop_phase = match m.state() {
                                JobState::PausedNetwork => rec("resumeState"),
                                JobState::Paused => rec("fromState"),
                                other => Some(other),
                            };
                            s.stop_item_id = m.str("activeItemId").map(str::to_string).or_else(|| s.lead_item_id());
                            s.stop_while_paused = s.pause_requested || (m.state() == JobState::Paused && !m.get("recovery").is_some_and(super::jobstore::normalize::truthy));
                            s.stop_requested = true;
                            s.queue_closed = true;
                            running = s.running;
                        }
                        rt.do_abort();
                        Self::wake_paused(&rt);
                        me.terminate_children(&rt);
                        if running {
                            me.wait_idle(&rt);
                        } else {
                            let _ = me.finalize(&rt);
                        }
                    })
                })
                .collect();
            for h in handles {
                let _ = h.join();
            }
        })
    }
}


#[cfg(test)]
mod failure_detail_tests {
    //! An unsafe-owned-path refusal's detail reaches the clip in the job
    //! snapshot, and only there: the stored job keeps Node's format.
    use super::*;
    use crate::converter::jobstore::{random_uuid, ItemIn, JobStore, Patch};

    #[test]
    fn a_node_that_fails_every_clip_does_not_push_out_the_refusals() {
        let mut d = Details::default();
        let key = |n: usize| ("job".to_string(), format!("item-{n:06}"));
        d.keep(key(0), "nlink 2 != 1", false);
        for n in 1..=2 * MAX_FAILURE_DETAILS {
            d.keep(key(n), "This node is short of disk space.", true);
        }
        assert_eq!(d.of.len(), MAX_FAILURE_DETAILS);
        assert_eq!(d.of[&key(0)].text, "nlink 2 != 1");
        // (the oldest went: the pages are sent the latest)
        assert!((MAX_FAILURE_DETAILS + 2..=2 * MAX_FAILURE_DETAILS).all(|n| d.of.contains_key(&key(n))));
        // with only refusals the oldest goes too, and one kept again takes no more room
        let mut d = Details::default();
        for n in 0..=MAX_FAILURE_DETAILS {
            d.keep(key(n), "a", false);
        }
        d.keep(key(5), "b", false);
        assert!(!d.of.contains_key(&key(0)) && d.of.contains_key(&key(1)) && d.of[&key(5)].text == "b");
        assert_eq!(d.of.len(), MAX_FAILURE_DETAILS);
    }

    #[test]
    fn a_refusal_detail_shows_on_the_failed_clip_and_is_never_stored() {
        let root = std::env::temp_dir().join(format!("lean-failure-detail-{}-{}", std::process::id(), random_uuid().unwrap()));
        std::fs::create_dir_all(&root).unwrap();
        let store = JobStore::new(&root).unwrap();
        let job = format!("job-{}", random_uuid().unwrap());
        let clip = |n: usize| {
            let ts = format!("2026-10-0{n}_07-00-00");
            let rel = format!("SentryClips/{ts}/{ts}-front.mp4");
            json!({ "id": format!("item-{n:06}"), "state": "queued", "kind": "video", "group": "SentryClips", "eventId": ts, "relativePath": rel, "sourcePath": format!("/footage/TeslaCam/{rel}"), "sourceBytes": 40_000_000, "mtimeMs": 1760000000000.0, "timestampKey": ts, "camera": "front", "attempts": 0 })
        };
        let mut initial = Map::new();
        initial.insert("id".into(), json!(job));
        initial.insert("state".into(), json!("waiting"));
        initial.insert("config".into(), json!({ "sourceRoot": "/footage/TeslaCam", "destinationRoot": null, "codec": "h265", "profileId": "balanced", "networkMode": "auto", "outputMode": "replace", "includedGroups": ["SentryClips"], "replacementConfirmed": true, "concurrency": 2, "verifyMode": "quick" }));
        initial.insert("items".into(), json!([clip(1), clip(2)]));
        initial.insert("discoveryComplete".into(), json!(true));
        store.create(&initial).unwrap();
        let failed = |code: &str| json!({ "state": "failed", "failure": { "code": code, "retryable": false }, "resultCode": code });
        let items = vec![
            ItemIn::Raw(Value::Object(merge_value(&clip(1), &failed("unsafe-owned-path")))),
            ItemIn::Raw(Value::Object(merge_value(&clip(2), &failed("decode-failed")))),
        ];
        let m = store.transition(&job, Patch::new().items(items)).unwrap();

        // what fail_item records: the refusal's detail, carried from the staging error
        let tx = staging::unsafe_path("remove-exact-owned", "/footage/TeslaCam/SentryClips/BACKUP-1-front.mp4", "nlink 2 != 1 (state owned)");
        let fail = Fail::from(tx);
        assert_eq!(stable_failure(&fail, "operation-failed"), UNSAFE_OWNED_PATH_RESULT);
        set_failure_detail(&job, "item-000001", fail.detail.as_deref());
        set_failure_detail(&job, "item-000002", Some("not shown: another code"));

        let snap = public_snapshot(&m);
        let items = snap["items"].as_array().unwrap();
        assert_eq!(items[0]["failure"], json!({ "code": "unsafe-owned-path", "retryable": false, "detail": "remove-exact-owned: nlink 2 != 1 (state owned)" }));
        assert_eq!(items[0]["resultCode"], "unsafe-owned-path", "the result code is unchanged");
        assert_eq!(items[1]["failure"], json!({ "code": "decode-failed", "retryable": false }), "only the codes of detailed_failure show a detail");
        // the stored job and the manifest itself carry no detail
        assert!(m.items[0].value()["failure"].get("detail").is_none());
        let stored = std::fs::read_to_string(root.join(&job).join("job.json")).unwrap_or_default() + &std::fs::read_to_string(root.join(&job).join("job.journal")).unwrap_or_default();
        assert!(stored.contains("unsafe-owned-path") && !stored.contains("nlink"), "{stored}");
        // forgotten (a restart): the snapshot says the reason is not known
        set_failure_detail(&job, "item-000001", None);
        assert_eq!(public_snapshot(&m)["items"][0]["failure"]["detail"], DETAIL_NOT_KNOWN);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn merge_value(a: &Value, b: &Value) -> Map<String, Value> {
        let mut m = a.as_object().unwrap().clone();
        for (k, v) in b.as_object().unwrap() {
            m.insert(k.clone(), v.clone());
        }
        m
    }
}

#[cfg(test)]
mod state_tests {
    //! A move the service never makes, tried anyway: the store refuses it,
    //! the caller gets INVALID_STATE_TRANSITION, and neither the runtime's
    //! copy of the job nor its file changes.
    use super::lanes_tests::{Harness, HarnessOptions};
    use super::*;

    #[test]
    fn a_refused_move_reaches_the_caller_and_the_job_stays_as_it_was() {
        if !std::process::Command::new("ffmpeg").arg("-version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let h = Harness::new(HarnessOptions { clips: 2, ..Default::default() });
        let svc = h.service();
        let id = svc.start(&h.config(json!({}))).unwrap();
        assert_eq!(h.finish_job(&id)["state"], "completed");
        let rt = svc.ensure_runtime(&id).unwrap();
        let before = rt.manifest().to_json();
        // (a finished job reopened as paused: a valid job file, a move never made)
        let e = svc.update(&rt, |_| Some(Patch::new().state(JobState::Paused).set("summary", Value::Null))).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("INVALID_STATE_TRANSITION"));
        assert_eq!(rt.manifest().to_json(), before, "the runtime's copy");
        assert_eq!(svc.store().load(&id).unwrap().unwrap().to_json(), before, "the job file");
        // the moves a finished job does make still work: Cancel, and a cancelled job stays cancelled
        assert_eq!(svc.cancel(&id).unwrap()["state"], "cancelled");
        let rt = svc.ensure_runtime(&id).unwrap();
        let e = svc.update(&rt, |_| Some(Patch::new().state(JobState::Waiting))).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("INVALID_STATE_TRANSITION"));
        assert_eq!(svc.get(&id).unwrap()["state"], "cancelled");
    }
}

#[cfg(test)]
mod alongside_tests {
    use super::Service;
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    fn cfg(root: &Path, device: &str) -> serde_json::Value {
        json!({ "sourceRoot": root, "autoConvert": true, "lanes": [{ "device": device }] })
    }

    #[test]
    fn jobs_of_one_folder_through_two_mount_points_never_run_alongside() {
        let tmp = crate::converter::testutil::tempdir().unwrap();
        let a = tmp.path().join("share/TeslaCam");
        fs::create_dir_all(a.join("SentryClips")).unwrap();
        let other = tmp.path().join("other/TeslaCam");
        fs::create_dir_all(&other).unwrap();
        let running = |root: &Path| json!({ "config": cfg(root, "gpu0"), "state": "running" });
        assert!(Service::may_run_alongside(&cfg(&other, "cpu"), &[running(&a)]), "two unrelated folders");
        assert!(!Service::may_run_alongside(&cfg(&a.join("SentryClips"), "cpu"), &[running(&a)]), "one inside the other");
        assert!(!Service::may_run_alongside(&cfg(&tmp.path().join("gone"), "cpu"), &[running(&a)]), "a folder that cannot be reached may be either");
        // a bind mount of the share (needs root)
        let at = tmp.path().join("bind");
        fs::create_dir_all(&at).unwrap();
        let ok = std::process::Command::new("mount").arg("--bind").arg(tmp.path().join("share")).arg(&at).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipped: a bind mount needs root");
            return;
        }
        let r1 = Service::may_run_alongside(&cfg(&at.join("TeslaCam"), "cpu"), &[running(&a)]);
        let r2 = Service::may_run_alongside(&cfg(&a, "cpu"), &[running(&at.join("TeslaCam/SentryClips"))]);
        let _ = std::process::Command::new("umount").arg(&at).status();
        assert!(!r1, "the same folder through a bind mount");
        assert!(!r2, "a folder inside it through a bind mount");
    }

    #[test]
    fn a_job_above_a_bind_mount_point_overlaps() {
        let tmp = crate::converter::testutil::tempdir().unwrap();
        let a = tmp.path().join("share/TeslaCam");
        fs::create_dir_all(a.join("SentryClips")).unwrap();
        let other = tmp.path().join("other/TeslaCam");
        fs::create_dir_all(&other).unwrap();
        // only SentryClips is bind-mounted, under another folder "view" (needs root)
        let view = tmp.path().join("view");
        let at = view.join("SentryClips");
        fs::create_dir_all(&at).unwrap();
        let ok = std::process::Command::new("mount").arg("--bind").arg(a.join("SentryClips")).arg(&at).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipped: a bind mount needs root");
            return;
        }
        let running = |root: &Path| json!({ "config": cfg(root, "gpu0"), "state": "running" });
        let r1 = Service::may_run_alongside(&cfg(&view, "cpu"), &[running(&a)]);
        let r2 = Service::may_run_alongside(&cfg(&a, "cpu"), &[running(&view)]);
        let r3 = Service::may_run_alongside(&cfg(&at, "cpu"), &[running(&a)]);
        let r4 = Service::may_run_alongside(&cfg(&a.join("SentryClips"), "cpu"), &[running(&view)]);
        let r5 = Service::may_run_alongside(&cfg(&other, "cpu"), &[running(&view)]);
        let _ = std::process::Command::new("umount").arg(&at).status();
        assert!(!r1, "a folder above the bind mount point and the real folder");
        assert!(!r2, "the real folder and a folder above the bind mount point");
        assert!(!r3, "the bind spelling inside the real folder");
        assert!(!r4, "the real subfolder inside the folder above the bind mount point");
        assert!(r5, "an unrelated folder still runs alongside");
    }
    #[test]
    fn by_parent_chain_jobs_of_one_folder_through_two_mount_points_never_run_alongside() {
        crate::converter::mount_place::with_parent_chain(jobs_of_one_folder_through_two_mount_points_never_run_alongside);
    }

    #[test]
    fn by_parent_chain_a_job_above_a_bind_mount_point_overlaps() {
        crate::converter::mount_place::with_parent_chain(a_job_above_a_bind_mount_point_overlaps);
    }
}

#[cfg(test)]
mod rc3_alongside_tests {
    use super::Service;
    use serde_json::json;
    use std::ffi::OsStr;
    use std::fs;
    use std::path::Path;

    fn cfg(root: &Path, device: &str) -> serde_json::Value {
        json!({ "sourceRoot": root, "autoConvert": true, "lanes": [{ "device": device }] })
    }
    fn mnt(args: &[&OsStr]) -> bool {
        std::process::Command::new("mount").args(args).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    }
    fn um(p: &Path) {
        let _ = std::process::Command::new("umount").arg(p).status();
    }

    #[test]
    fn rc3_a_job_through_a_hidden_mount_point_overlaps_a_job_above_the_bind_point() {
        let tmp = crate::converter::testutil::tempdir().unwrap();
        let real = tmp.path().join("real/TeslaCam");
        fs::create_dir_all(real.join("SentryClips/evt")).unwrap();
        let share = tmp.path().join("share/TeslaCam");
        fs::create_dir_all(share.join("SentryClips")).unwrap();
        let view = tmp.path().join("view");
        fs::create_dir_all(view.join("SentryClips")).unwrap();
        if !mnt(&[OsStr::new("-t"), OsStr::new("tmpfs"), OsStr::new("t"), share.join("SentryClips").as_os_str()]) {
            eprintln!("skipped: needs root");
            return;
        }
        assert!(mnt(&[OsStr::new("--bind"), real.as_os_str(), share.as_os_str()]));
        assert!(mnt(&[OsStr::new("--bind"), real.join("SentryClips").as_os_str(), view.join("SentryClips").as_os_str()]));
        let seen = share.join("SentryClips/evt").exists();
        let running = |root: &Path| json!({ "config": cfg(root, "gpu0"), "state": "running" });
        // share/TeslaCam/SentryClips is real/TeslaCam/SentryClips, which view/SentryClips also is
        let r1 = Service::may_run_alongside(&cfg(&share.join("SentryClips"), "cpu"), &[running(&view)]);
        let r2 = Service::may_run_alongside(&cfg(&view, "cpu"), &[running(&share.join("SentryClips"))]);
        um(&view.join("SentryClips"));
        um(&share);
        um(&share.join("SentryClips"));
        assert!(seen);
        assert!(!r1 && !r2, "two jobs over the same clips: r1={r1} r2={r2}");
    }

    #[test]
    fn rc3_probe_overlayfs_lower_and_merged() {
        let tmp = crate::converter::testutil::tempdir().unwrap();
        let lower = tmp.path().join("lower/TeslaCam");
        fs::create_dir_all(lower.join("SentryClips/evt")).unwrap();
        let (up, work, merged) = (tmp.path().join("up"), tmp.path().join("work"), tmp.path().join("merged"));
        for d in [&up, &work, &merged] {
            fs::create_dir_all(d).unwrap();
        }
        let o = format!("lowerdir={},upperdir={},workdir={}", tmp.path().join("lower").display(), up.display(), work.display());
        if !mnt(&[OsStr::new("-t"), OsStr::new("overlay"), OsStr::new("ov"), OsStr::new("-o"), OsStr::new(&o), merged.as_os_str()]) {
            eprintln!("skipped: no overlay");
            return;
        }
        let running = |root: &Path| json!({ "config": cfg(root, "gpu0"), "state": "running" });
        let r = Service::may_run_alongside(&cfg(&merged.join("TeslaCam"), "cpu"), &[running(&lower)]);
        let r2 = Service::may_run_alongside(&cfg(&lower.join("SentryClips"), "cpu"), &[running(&merged.join("TeslaCam"))]);
        um(&merged);
        assert!(!r && !r2, "an overlay and its lower folder are one set of files: {r} {r2}");
    }

    #[test]
    fn by_parent_chain_a_job_through_a_hidden_mount_point_overlaps_a_job_above_the_bind_point() {
        crate::converter::mount_place::with_parent_chain(rc3_a_job_through_a_hidden_mount_point_overlaps_a_job_above_the_bind_point);
    }

    #[test]
    fn by_parent_chain_an_overlay_and_its_lower_folder_overlap() {
        crate::converter::mount_place::with_parent_chain(rc3_probe_overlayfs_lower_and_merged);
    }

    /// After `mount --bind X /` this process keeps its old root and sees every mount below;
    /// the parent chain cannot tell that, so a share and a bind of its SentryClips never
    /// run alongside. Runs in a private mount namespace (root only).
    #[test]
    fn rc5_root_overmounted_alongside_by_parent_chain() {
        if crate::converter::mount_place::in_private_mount_namespace(concat!(module_path!(), "::rc5_root_overmounted_alongside_by_parent_chain")) {
            return;
        }
        let both = |x: &Path, y: &Path| {
            let running = |root: &Path| json!({ "config": cfg(root, "gpu0"), "state": "running" });
            (Service::may_run_alongside(&cfg(x, "cpu"), &[running(y)]), Service::may_run_alongside(&cfg(y, "cpu"), &[running(x)]))
        };
        let tmp = crate::converter::testutil::tempdir().unwrap();
        let (share, view, over, other) = (tmp.path().join("share"), tmp.path().join("view"), tmp.path().join("over"), tmp.path().join("other"));
        fs::create_dir_all(share.join("TeslaCam/SentryClips")).unwrap();
        for d in [&view, &over, &other] {
            fs::create_dir_all(d).unwrap();
        }
        assert!(mnt(&[OsStr::new("--bind"), share.join("TeslaCam/SentryClips").as_os_str(), view.as_os_str()]));
        assert!(mnt(&[OsStr::new("--bind"), over.as_os_str(), OsStr::new("/")]));
        assert!(share.join("TeslaCam/SentryClips").is_dir(), "this process still reaches its old root");
        let by_kernel = (both(&share, &view), both(&other, &share));
        crate::converter::mount_place::force_parent_chain(true);
        let by_chain = (both(&share, &view), both(&other, &share));
        crate::converter::mount_place::force_parent_chain(false);
        // (the namespace drops every mount when it exits; this one is unmounted now so the
        // test's folder can be removed)
        um(&view);
        if crate::converter::mount_place::mnt_id(Path::new("/")).is_some() {
            assert_eq!(by_kernel, ((false, false), (true, true)), "the kernel way: share and view overlap, other is apart");
        }
        assert_eq!(by_chain.0, (false, false), "two jobs over the same clips");
        assert_eq!(by_chain.1, (false, false), "the chain cannot place anything: nothing runs alongside");
    }
}

#[cfg(test)]
pub(crate) mod snap_tests {
    //! The snapshot handed to listeners without copies of its clips (Snap) gives
    //! exactly what public_snapshot gave, field order included.
    use super::*;

    /// publicSnapshot as it was written before Snap (the reference)
    pub(crate) fn reference_public_snapshot(m: &Manifest) -> Value {
        let mut out = Map::new();
        for (k, v) in &m.fields() {
            if k == "items" || PRIVATE_SNAPSHOT_KEYS.contains(&k.as_str()) {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
        let items: Vec<Value> = m
            .items
            .iter()
            .map(|it| {
                let value = it.value();
                let detailed = with_failure_detail(m.id(), &value);
                let v = detailed.as_ref().unwrap_or(&value);
                if !PRIVATE_SNAPSHOT_KEYS.iter().any(|k| carries_private(v, k)) {
                    return v.clone();
                }
                let mut c = obj(Some(v));
                for k in PRIVATE_SNAPSHOT_KEYS {
                    c.shift_remove(k);
                }
                Value::Object(c)
            })
            .collect();
        if let Some(c) = backup_cleanup_json(m.id()) {
            out.insert("backupCleanup".into(), c);
        }
        out.insert("items".into(), Value::Array(items));
        Value::Object(out)
    }

    /// A job of `n` clips in every state, some with private fields, cleanup-pending results,
    /// refusal details and an active clip.
    pub(crate) fn job(_name: &str, n: usize) -> Manifest {
        let id = &format!("job-{}", crate::converter::jobstore::random_uuid().unwrap());
        let items: Vec<Value> = (0..n)
            .map(|i| {
                let ts = format!("2026-10-{:02}_07-{:02}-00", 1 + i % 28, i % 60);
                let rel = format!("SentryClips/{ts}/{ts}-{i}-front.mp4");
                let mut c = json!({ "id": format!("item-{i:06}"), "state": "queued", "kind": if i % 13 == 5 { "asset" } else { "video" }, "group": "SentryClips", "eventId": ts, "relativePath": rel, "sourcePath": format!("/footage/TeslaCam/{rel}"), "sourceBytes": 40_000_000 + i, "mtimeMs": 1760000000000.0, "timestampKey": ts, "camera": "front", "attempts": 0 });
                if c["kind"] == "asset" {
                    c["assetType"] = json!("event-json");
                }
                match i % 7 {
                    0 => {
                        c["state"] = json!("completed");
                        c["outputPath"] = json!(format!("/footage/TeslaCam/{rel}"));
                        c["outputBytes"] = json!(20_000_000 + i);
                        c["resultCode"] = json!(if i % 3 == 0 { "converted" } else { "converted-cleanup-pending" });
                        if i % 2 == 0 {
                            c["eligibleVideo"] = json!(false);
                        }
                    }
                    1 => {
                        c["state"] = json!("failed");
                        let code = if i % 2 == 0 { UNSAFE_OWNED_PATH_RESULT } else { "decode-failed" };
                        c["failure"] = json!({ "code": code, "retryable": false });
                        c["resultCode"] = json!(code);
                    }
                    2 => c["state"] = json!("skipped"),
                    3 => {
                        c["ownedPaths"] = json!({ "stagedSource": format!("/data/converter-temp/{i}.mp4") });
                    }
                    4 if i == 4 => c["state"] = json!("processing"),
                    _ => {}
                }
                c
            })
            .collect();
        let root = std::env::temp_dir().join(format!("lean-snap-{}-{}", std::process::id(), crate::converter::jobstore::random_uuid().unwrap()));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::converter::jobstore::JobStore::new(&root).unwrap();
        let mut initial = Map::new();
        initial.insert("id".into(), json!(id));
        initial.insert("state".into(), json!("waiting"));
        initial.insert("config".into(), json!({ "sourceRoot": "/footage/TeslaCam", "destinationRoot": null, "codec": "h265", "profileId": "balanced", "networkMode": "auto", "outputMode": "replace", "includedGroups": ["SentryClips"], "replacementConfirmed": true, "concurrency": 2, "verifyMode": "quick" }));
        initial.insert("items".into(), Value::Array(items));
        initial.insert("discoveryComplete".into(), json!(true));
        if n > 4 {
            initial.insert("activeItemId".into(), json!("item-000004"));
        }
        let m = store.create(&initial).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        for i in (1..n).step_by(14) {
            set_failure_detail(id, &format!("item-{i:06}"), Some(&format!("detail of {i}")));
        }
        m
    }

    #[test]
    fn a_snap_is_the_public_snapshot_and_sanitizes_the_same() {
        for n in [0, 3, 256, 257, 900] {
            let m = job(&format!("snap-job-{n}"), n);
            let want = reference_public_snapshot(&m);
            let snap = Snap::of(&m);
            assert_eq!(serde_json::to_string(&snap.to_value()).unwrap(), serde_json::to_string(&want).unwrap(), "{n} clips");
            assert_eq!(serde_json::to_string(&public_snapshot(&m)).unwrap(), serde_json::to_string(&want).unwrap());
            let (a, b) = (crate::converter::ipc::sanitize_snap(&snap).unwrap(), crate::converter::ipc::sanitize_snapshot(&want).unwrap());
            assert_eq!(serde_json::to_string(&a).unwrap(), serde_json::to_string(&b).unwrap(), "{n} clips");
            if n > 256 {
                // (what the clips hold that the snapshot changes: private fields, refusal details)
                assert!(m.items.iter().any(|i| carries_private(&i.value(), "ownedPaths")));
                assert!(want["items"].as_array().unwrap().iter().all(|i| i.get("ownedPaths").is_none_or(|o| o.as_object().is_some_and(|o| o.is_empty()))));
                assert!(want["items"].as_array().unwrap().iter().any(|i| i["failure"]["detail"].is_string()));
                assert_eq!(a["itemsTruncated"], true);
                assert!(a["itemStateCounts"]["failed"].as_u64().unwrap() > 0 && a["cleanupPendingCount"].as_u64().unwrap() > 0);
            }
        }
    }
}

#[cfg(test)]
mod bigjob_cost;

#[cfg(test)]
mod transition_cost {
    //! What one change of a big job costs (run by hand: `N=40000 K=400 cargo test --release
    //! --lib -- --ignored --nocapture transition_cost`).
    use super::*;
    #[test]
    #[ignore]
    fn time_one_clip_change_in_a_big_job() {
        let n: usize = std::env::var("N").ok().and_then(|s| s.parse().ok()).unwrap_or(40_000);
        let root = std::env::temp_dir().join(format!("lean-tcost-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = JobStore::new(&root).unwrap();
        let m = snap_tests::job("x", n);
        let id = m.id().to_string();
        let mut init = m.fields();
        init.insert("items".into(), Value::Array(m.items.iter().map(|i| i.value().clone()).collect()));
        init.remove("revision");
        init.remove("schemaVersion");
        let job = store.create(&init).unwrap();
        let _ = job;
        let t = std::time::Instant::now();
        let k: usize = std::env::var("K").ok().and_then(|s| s.parse().ok()).unwrap_or(50);
        let mut cur = store.load(&id).unwrap().unwrap();
        for r in 0..k {
            let it = format!("item-{:06}", 6 + 7 * r);
            let items = with_item(&cur, &it, |v| merged(v, &vec![("state", Some(json!("skipped")))]));
            cur = store.transition(&id, Patch::new().clips(items)).unwrap();
        }
        let per_items = t.elapsed().as_secs_f64() * 1000.0 / k as f64;
        let t = std::time::Instant::now();
        for r in 0..k {
            cur = store.transition(&id, Patch::new().set("activeItemId", if r % 2 == 0 { json!("item-000004") } else { Value::Null })).unwrap();
        }
        let per_top = t.elapsed().as_secs_f64() * 1000.0 / k as f64;
        let t = std::time::Instant::now();
        for _ in 0..10 { let _ = public_snapshot(&cur); }
        let snap = t.elapsed().as_secs_f64() * 100.0;
        eprintln!("N={n}: clip change {per_items:.1} ms, top change {per_top:.1} ms, full public_snapshot {snap:.1} ms");
        // what a live snapshot costs with no window open: the runtime's copy, Snap::of, and the
        // Activity line's clip counts (wire/converter.rs slim_snap)
        let reps = 50;
        let t = std::time::Instant::now();
        for _ in 0..reps { std::hint::black_box(cur.clone()); }
        let clone = t.elapsed().as_secs_f64() * 1000.0 / reps as f64;
        let t = std::time::Instant::now();
        for _ in 0..reps { std::hint::black_box(Snap::of(&cur)); }
        let of = t.elapsed().as_secs_f64() * 1000.0 / reps as f64;
        // (a live update with a window open: the clips it sends read back, their refusal details with them)
        let t = std::time::Instant::now();
        for _ in 0..reps { let _ = std::hint::black_box(crate::converter::ipc::sanitize_snap(&Snap::of(&cur))); }
        let live = t.elapsed().as_secs_f64() * 1000.0 / reps as f64;
        eprintln!("N={n}: Snap::of and the clips a live update sends {live:.2} ms");
        let s = Snap::of(&cur);
        let t = std::time::Instant::now();
        for _ in 0..reps {
            let mut c = 0u64;
            for k in 0..s.len() {
                let it = s.clip(k).value();
                if it["kind"] == "video" && matches!(it["state"].as_str(), Some("completed" | "skipped" | "failed")) { c += 1; }
            }
            std::hint::black_box(c);
        }
        let count = t.elapsed().as_secs_f64() * 1000.0 / reps as f64;
        let t = std::time::Instant::now();
        for _ in 0..reps { std::hint::black_box(s.clip_tally()); }
        let tally = t.elapsed().as_secs_f64() * 1000.0 / reps as f64;
        eprintln!("N={n}: manifest clone {clone:.2} ms, Snap::of {of:.2} ms, clip count reading every clip's fields (as before) {count:.2} ms, clip tally {tally:.2} ms");
        let _ = std::fs::remove_dir_all(&root);
    }
}
