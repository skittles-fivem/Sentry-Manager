//! jobService.js: launch, produce (discovery), the workers, one clip's
//! conversion (processVideoOnceChecked with the split save, the server's
//! staging area always splits), assets, failures and the job's end.

use super::encode::EncodeRequest;
use super::*;
use super::super::jobstore::states::ArtifactState;
use super::super::jobstore::Item;
use super::super::planner::{self, Selected};
use super::super::staging::{Op, SourceAuthority};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub struct Cleanup {
    pub cleaned: bool,
    pub recovery_required: bool,
    pub pending: Vec<String>,
    /// the files still recorded after it (its result)
    pub own: Own,
}

impl Cleanup {
    fn done() -> Cleanup {
        Cleanup { cleaned: true, recovery_required: false, pending: vec![], own: Own::default() }
    }
    fn result_value(&self) -> Value {
        let mut v = self.own.to_value();
        if !self.pending.is_empty() {
            v["cleanupPending"] = json!(self.pending);
        }
        v
    }
}

/// Flags raised a while after they were asked for (AbortSignal.timeout), all by one thread that is
/// there for as long as there are any: every clip saved has one, and each had a thread that slept its time out.
struct Timeouts {
    after: Duration,
    /// as they are due: each has the same time
    due: Mutex<VecDeque<(Instant, std::sync::Weak<AtomicBool>)>>,
}

impl Timeouts {
    fn new(after: Duration) -> Arc<Timeouts> {
        Arc::new(Timeouts { after, due: Default::default() })
    }

    fn due(&self) -> std::sync::MutexGuard<'_, VecDeque<(Instant, std::sync::Weak<AtomicBool>)>> {
        self.due.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn flag(self: &Arc<Timeouts>) -> Arc<AtomicBool> {
        let f = Arc::new(AtomicBool::new(false));
        let first = {
            let mut due = self.due();
            due.push_back((Instant::now() + self.after, Arc::downgrade(&f)));
            due.len() == 1
        };
        if first {
            let me = self.clone();
            if std::thread::Builder::new().spawn(move || me.raise()).is_err() {
                // (no thread to raise it: what it is for goes on without a limit)
                self.due().clear();
            }
        }
        f
    }

    /// Raises each when it is due, until none is left.
    fn raise(&self) {
        loop {
            let left = {
                let mut due = self.due();
                let Some((at, flag)) = due.front() else { return };
                let left = at.saturating_duration_since(Instant::now());
                match flag.upgrade() {
                    Some(_) if !left.is_zero() => left,
                    // (its time is up, or nobody has it any more)
                    flag => {
                        if let Some(f) = flag {
                            f.store(true, Ordering::SeqCst);
                        }
                        due.pop_front();
                        if due.is_empty() {
                            return;
                        }
                        continue;
                    }
                }
            };
            std::thread::sleep(left);
        }
    }
}

/// AbortSignal.timeout for the clean-up after a clip
pub fn timeout_flag() -> Arc<AtomicBool> {
    static ALL: std::sync::OnceLock<Arc<Timeouts>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| Timeouts::new(CLEANUP_LIMIT)).flag()
}

/// how long the clean-up after a clip may take before what is left is noted for later
const CLEANUP_LIMIT: Duration = Duration::from_secs(15);

/// How often one that waits looks by itself. What it waits for wakes it, so this is only for a change
/// that did not.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

fn own_of_typed(paths: &staging::Paths, arts: &staging::Artifacts) -> Own {
    Own::from_typed(paths, arts)
}

pub fn authority_value(a: &SourceAuthority) -> Value {
    json!({ "size": a.size, "sha256": a.sha256, "device": a.device, "inode": a.inode })
}

pub fn authority_of(v: Option<&Value>) -> Option<SourceAuthority> {
    let v = v?;
    Some(SourceAuthority {
        size: v.get("size")?.as_u64()?,
        sha256: v.get("sha256")?.as_str()?.to_string(),
        device: match v.get("device")? {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        inode: match v.get("inode")? {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
    })
}

struct Item_ {
    v: Value,
}
impl Item_ {
    fn s(&self, k: &str) -> String {
        self.v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
    }
    fn n(&self, k: &str) -> u64 {
        self.v.get(k).and_then(Value::as_u64).unwrap_or(0)
    }
}

/// convert()'s end for an original that is left as it is; its detail is the clip's result.
const LEFT_AS_IT_IS: &str = "ORIGINAL_LEFT_AS_IT_IS";

fn left_as_it_is(result: &str) -> Fail {
    Fail { detail: Some(result.into()), ..Fail::code(LEFT_AS_IT_IS) }
}

impl Service {
    // ---- the clips in hand and the lead (whose turn it is to be saved: turns.rs)

    pub fn begin_item(rt: &Runtime, item: &Value) {
        let id = item["id"].as_str().unwrap_or("").to_string();
        let mut s = rt.lock();
        s.in_flight.insert(id.clone());
        if s.lead_item_id.as_ref().map_or(true, |l| !s.in_flight.contains(l)) {
            s.lead_item_id = Some(id.clone());
        }
        s.ownerships.insert(id, ownership_of(item));
    }

    pub fn finish_item(&self, rt: &Runtime, id: &str) {
        let mut paths: Vec<String> = Self::ownership_for(rt, id).map(|o| o.paths.values().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if let Some(i) = rt.lock().item(id) {
            paths.extend(obj(i.get("ownedPaths")).values().filter_map(|v| v.as_str().map(str::to_string)));
        }
        self.0.o.staging.release_leases(&paths);
        let mut s = rt.lock();
        s.in_flight.shift_remove(id);
        s.finishing.remove(id);
        s.ownerships.remove(id);
        s.children.remove(id);
        s.saves.leave(id);
        if s.lead_item_id.as_deref() == Some(id) {
            s.lead_item_id = s.in_flight.first().cloned();
        }
        drop(s);
        rt.cv.notify_all();
    }

    // ---- files

    fn op<'a>(&self, rt: &Runtime, item_id: &str, cancel: &'a AtomicBool, persist: &'a (dyn Fn(&Value) -> Result<(), String> + Sync)) -> Op<'a> {
        let m = rt.manifest();
        Op { job_id: m.id().to_string(), item_id: item_id.to_string(), cancel: Some(cancel), persist: Some(persist), codec: m.config()["codec"].as_str().map(str::to_string), ..Default::default() }
    }

    /// cleanupOwnership(runtime, itemId, ownership, signal, { scope })
    pub fn cleanup_ownership(&self, rt: &Arc<Runtime>, item_id: &str, ownership: Option<&Own>, cancel: Option<Arc<AtomicBool>>, item_scope: bool) -> Cleanup {
        let Some(own) = ownership else { return Cleanup::done() };
        if own.paths.is_empty() {
            return Cleanup::done();
        }
        let keys: Vec<String> = own.paths.keys().cloned().collect();
        if own.paths.contains_key("replacementBackup") && own.arts.get("replacementBackup").and_then(|a| a.get("state")).and_then(Value::as_str).map(ArtifactState::parse) != Some(ArtifactState::Intent) {
            return Cleanup { cleaned: false, recovery_required: true, pending: keys, own: own.clone() };
        }
        let cancel = cancel.unwrap_or_else(|| rt.signal());
        let persist = self.persistence(rt, item_id, item_scope);
        let m = rt.manifest();
        let mut op = self.op(rt, item_id, &cancel, &persist);
        op.source = m.item(item_id).and_then(|i| i.str("sourcePath"));
        op.source_root = m.config()["sourceRoot"].as_str().map(str::to_string);
        op.owned_paths = own.paths_typed();
        op.owned_artifacts = own.arts_typed();
        op.publication_artifact = own.artifact();
        match self.0.o.staging.cleanup_owned_artifacts(&op) {
            Ok(r) => {
                let result_own = Own { paths: own_of_typed(&r.owned_paths, &r.owned_artifacts).paths, arts: own_of_typed(&r.owned_paths, &r.owned_artifacts).arts, publication: r.publication_artifact.as_ref().map(|a| serde_json::to_value(a).unwrap()) };
                let recovery_required = !r.cleaned && r.cleanup_pending.iter().any(|k| k == "replacementBackup");
                if r.cleaned {
                    let base = Self::ownership_for(rt, item_id).unwrap_or_else(|| own.clone());
                    Self::set_ownership(rt, item_id, Some(compose(&base, &json!({}), &keys)));
                } else {
                    // (a kept file is never silent: say which clip and which of its files)
                    let rel = m.item(item_id).and_then(|i| i.str("relativePath")).unwrap_or_default();
                    super::super::say::warn_each("cleanup-kept", format!("[CONVERTER] Cleanup kept the files of clip {rel:?} ({} {item_id}): {}", m.id(), r.cleanup_pending.join(", ")));
                    let base = Self::ownership_for(rt, item_id).unwrap_or_default();
                    let mut incoming = result_own.to_value();
                    if !r.clear_owned_keys.is_empty() {
                        incoming["clearOwnedKeys"] = json!(r.clear_owned_keys);
                    }
                    Self::set_ownership(rt, item_id, Some(compose(&base, &incoming, &[])));
                }
                Cleanup { cleaned: r.cleaned, recovery_required, pending: r.cleanup_pending, own: result_own }
            }
            Err(e) => {
                // (the files stay owned and a Retry failed waits for them: say why)
                let rel = m.item(item_id).and_then(|i| i.str("relativePath")).unwrap_or_default();
                super::super::say::warn_each("cleanup-kept", format!("[CONVERTER] Cleanup kept the files of clip {rel:?} ({} {item_id}): {}{}", m.id(), e.code, e.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()));
                Cleanup { cleaned: false, recovery_required: false, pending: e.cleanup_pending.unwrap_or(keys), own: own.clone() }
            }
        }
    }

    /// reconcileItemOwnership(runtime, itemId, ownership, { scope })
    pub fn reconcile_item_ownership(&self, rt: &Arc<Runtime>, item_id: &str, ownership: Option<Own>, item_scope: bool) -> SResult<bool> {
        let Some(own) = ownership.filter(|o| !o.paths.is_empty()) else { return Ok(true) };
        Self::set_ownership(rt, item_id, Some(ownership_of(&own.to_value())));
        let current = Self::ownership_for(rt, item_id);
        let cleanup = self.cleanup_ownership(rt, item_id, current.as_ref(), None, item_scope);
        if cleanup.cleaned {
            self.item_patch(rt, item_id, vec![("ownedPaths", Some(json!({}))), ("ownedArtifacts", Some(json!({}))), ("publicationArtifact", None), ("replacementPhase", None)], vec![])?;
            let item = rt.lock().item(item_id).unwrap_or(Value::Null);
            Self::set_ownership(rt, item_id, Some(ownership_of(&item)));
            return Ok(true);
        }
        let mut retained = compose(&own, &cleanup.result_value(), &[]);
        if !retained.paths.contains_key("publicationSnapshot") {
            retained.publication = None;
        }
        let job = if item_scope {
            vec![]
        } else {
            vec![("ownedPaths", Value::Object(retained.paths.clone())), ("ownedArtifacts", Value::Object(retained.arts.clone())), ("publicationArtifact", retained.publication.clone().unwrap_or(Value::Null))]
        };
        self.item_patch(rt, item_id, vec![("ownedPaths", Some(Value::Object(retained.paths.clone()))), ("ownedArtifacts", Some(Value::Object(retained.arts.clone()))), ("publicationArtifact", retained.publication.clone()), ("resultCode", Some(json!("cleanup-pending")))], job)?;
        Ok(false)
    }

    // ---- the network

    fn path_present(&self, rt: &Runtime, target: &str) -> bool {
        if rt.aborted() {
            return false;
        }
        self.0.o.tools.check_path(target, false)
    }

    /// goneWhileShareAnswers
    fn gone_while_share_answers(&self, rt: &Runtime, target: &str, role: &str) -> bool {
        let m = rt.manifest();
        let Some(root) = m.config()["sourceRoot"].as_str() else { return false };
        if role == "destination" {
            return false;
        }
        let root_path = super::super::owned::resolve(Path::new(root));
        let target_path = super::super::owned::resolve(Path::new(target));
        if target_path == root_path {
            return false;
        }
        if !target_path.starts_with(&root_path) {
            return self.path_present(rt, &root_path.to_string_lossy());
        }
        let mut dir = target_path.parent().map(Path::to_path_buf);
        while let Some(d) = dir {
            if d == root_path || d.as_os_str().len() <= root_path.as_os_str().len() {
                break;
            }
            if self.path_present(rt, &d.to_string_lossy()) {
                return true;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
        // (the first clip, one in the middle and the last, or the one next to it for the target itself:
        // only their records are read back, not those of every clip of the job)
        let other = |n: usize| m.items.get(n).and_then(|i| i.str("sourcePath")).filter(|p| super::super::owned::resolve(Path::new(p)) != target_path);
        let last = m.items.len().saturating_sub(1);
        [(0, 1), (last / 2, last / 2 + 1), (last, last.saturating_sub(1))].into_iter().filter_map(|(n, next)| other(n).or_else(|| other(next))).any(|p| self.path_present(rt, &p))
    }

    /// waitForNetwork(runtime, target, options): true after a real outage
    pub fn wait_for_network(&self, rt: &Arc<Runtime>, target: &str, persist: bool, item_id: Option<&str>, path_role: Option<&str>, resume_state: Option<JobState>, phase_opt: Option<ReplacementPhase>) -> SResult<bool> {
        let (do_persist, item, observed, phase, owner, away_since) = {
            let mut s = rt.lock();
            // (away before the start already: since when)
            let away_since = if s.manifest.state() == JobState::PausedNetwork { s.manifest.get("updatedAt").and_then(Value::as_i64).filter(|at| *at > 0) } else { None };
            let do_persist = persist && s.network_pause_owner.is_none() && item_id.map_or(true, |i| s.is_lead(i));
            let pick = item_id.map(str::to_string).or_else(|| s.lead_item_id()).or_else(|| s.manifest.str("activeItemId").map(str::to_string));
            let item = pick.and_then(|i| s.item(&i));
            let observed = resume_state.unwrap_or_else(|| s.manifest.state());
            let phase = if observed == JobState::Replacing { phase_opt.or_else(|| s.manifest.replacement_phase()) } else { None };
            let owner = if do_persist {
                let o = self.0.owner_seq.fetch_add(1, Ordering::SeqCst);
                s.network_pause_owner = Some(o);
                Some(o)
            } else {
                None
            };
            (do_persist, item, observed, phase, owner, away_since)
        };
        let resume = if observed == JobState::Discovering && item.is_some() { JobState::Waiting } else { observed.clone() };
        let phase = if resume == JobState::Replacing { phase } else { None };
        let norm = super::super::owned::resolve(Path::new(target)).to_string_lossy().to_lowercase();
        let role = path_role.map(str::to_string).unwrap_or_else(|| match &item {
            Some(i) if super::super::owned::resolve(Path::new(i["sourcePath"].as_str().unwrap_or(""))).to_string_lossy().to_lowercase() == norm => "source".into(),
            Some(i) if output_path(rt.manifest().config(), i).to_lowercase() == norm => "destination".into(),
            _ => "discovery".into(),
        });
        let result = (|| -> SResult<bool> {
            let mut persisted = false;
            if do_persist {
                let still_lead = |s: &RtState| item_id.map_or(true, |i| s.is_lead(i));
                let item_id_v = item.as_ref().and_then(|i| i.get("id").cloned()).unwrap_or(Value::Null);
                let mut rec = Map::new();
                rec.insert("fromState".into(), JobState::PausedNetwork.into());
                rec.insert("action".into(), json!("resume-network"));
                rec.insert("pathRole".into(), json!(role));
                rec.insert("resumeState".into(), resume.clone().into());
                if let Some(p) = &phase {
                    rec.insert("phase".into(), p.clone().into());
                }
                let mut did = false;
                self.update(rt, |s| {
                    if !still_lead(s) {
                        return Some(Patch::new());
                    }
                    did = true;
                    Some(Patch::new().state(JobState::PausedNetwork).set("activeItemId", item_id_v.clone()).set("recovery", Value::Object(rec.clone())))
                })?;
                persisted = did;
            }
            self.emit(rt, "paused_network", vec![("status", json!("waiting"))]);
            let mut delay = self.0.o.backoff_initial_ms;
            let mut outage = false;
            let ended = |rt: &Runtime| {
                let s = rt.lock();
                s.cancel_requested || s.stop_requested || rt.aborted()
            };
            while !ended(rt) {
                let mut available = self.0.o.tools.check_path(target, role == "destination");
                if ended(rt) {
                    return Err(service_error("CANCELLED"));
                }
                if !available {
                    if self.gone_while_share_answers(rt, target, &role) {
                        available = true;
                    } else {
                        // (a look that finds the share at once is no pause)
                        if persisted && !outage {
                            let m = rt.manifest();
                            self.0.rests.share_away(m.id(), m.config(), away_since);
                        }
                        outage = true;
                    }
                }
                if available {
                    if persisted {
                        let id = rt.manifest().id().to_string();
                        self.0.rests.resuming(&id, Some("share"));
                        let resume2 = resume.clone();
                        let phase2 = phase.clone();
                        self.update(rt, |s| {
                            if item_id.map_or(true, |i| s.is_lead(i)) && s.manifest.state() == JobState::PausedNetwork {
                                let mut p = Patch::new().state(resume2.clone()).set("recovery", Value::Null);
                                if resume2 == JobState::Replacing {
                                    p = p.set("replacementPhase", phase2.clone().map(Value::from).unwrap_or(Value::Null));
                                }
                                Some(p)
                            } else {
                                Some(Patch::new())
                            }
                        })?;
                        self.0.rests.goes_on(&id, "share");
                    }
                    self.emit(rt, "network_reconnected", vec![("status", json!("resuming"))]);
                    return Ok(outage);
                }
                rt.wait_until(Instant::now() + Duration::from_millis(delay), |s| s.stopped() || rt.aborted());
                if ended(rt) {
                    return Err(service_error("CANCELLED"));
                }
                delay = (delay * 2).min(self.0.o.backoff_max_ms);
            }
            Err(service_error("CANCELLED"))
        })();
        if let Some(o) = owner {
            let mut s = rt.lock();
            if s.network_pause_owner == Some(o) {
                s.network_pause_owner = None;
            }
        }
        result
    }

    pub fn is_retryable_network(f: &Fail) -> bool {
        f.code.as_deref().is_some_and(tools::is_retryable)
    }

    /// retryTransactionOperation
    fn retry_transaction<T>(&self, rt: &Arc<Runtime>, item_id: &str, target: &str, probe: &str, mut op: impl FnMut() -> SResult<T>) -> SResult<T> {
        let mut quick = 0;
        loop {
            match op() {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if !Self::is_retryable_network(&e) {
                        return Err(e);
                    }
                    let _ = target;
                    if !self.reconcile_item_ownership(rt, item_id, Self::ownership_for(rt, item_id), false)? {
                        return Err(service_error("OWNED_CLEANUP_FAILED"));
                    }
                    if self.wait_for_network(rt, probe, true, Some(item_id), Some("destination"), None, None)? {
                        quick = 0;
                    } else {
                        quick += 1;
                        if quick > QUICK_RETRY_LIMIT {
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    /// prepareDestination(config, destination): ensureContainedDestinationParent + revalidate
    fn prepare_destination(&self, config: &Value, destination: &str) -> SResult<()> {
        let guard = ensure_destination_parent(config["destinationRoot"].as_str().unwrap_or(""), destination)?;
        guard.revalidate()
    }

    // ---- discovery

    fn next_item_id(rt: &Runtime) -> String {
        let mut s = rt.lock();
        s.item_sequence += 1;
        format!("item-{:06}", s.item_sequence)
    }

    fn create_queue_item(rt: &Runtime, discovered: &Value, changes: Vec<(&str, Value)>) -> Value {
        let mut m = obj(Some(discovered));
        m.insert("id".into(), json!(Self::next_item_id(rt)));
        m.insert("state".into(), ItemState::Queued.into());
        m.insert("attempts".into(), json!(0));
        for (k, v) in changes {
            m.insert(k.into(), v);
        }
        m.shift_remove("ino");
        Value::Object(m)
    }

    fn discovery_due(&self, rt: &Runtime, pending: usize, last_flush: i64, pending_work: usize) -> bool {
        let b = self.0.o.discovery_batch_size;
        if b == 1 {
            return true;
        }
        let s = rt.lock();
        if pending >= b.max(s.manifest.items.len() / 4) {
            return true;
        }
        if pending_work == 0 {
            return false;
        }
        let short = s.queue.len() < s.number() as usize * 2;
        short && (self.0.o.now)() - last_flush >= self.0.o.discovery_flush_ms
    }

    fn close_queue(rt: &Runtime) {
        rt.lock().queue_closed = true;
        rt.cv.notify_all();
    }

    /// produce(runtime)
    fn produce(&self, rt: &Arc<Runtime>) -> SResult<()> {
        let m = rt.manifest();
        // each clip known by its relativePath and sourcePath, as a 128-bit hash of the two (not a
        // copy of both: 43,000 clips held about 8 MB of them while the folder was read)
        let identity = |v: &Value| clip_identity(v["relativePath"].as_str().unwrap_or(""), v["sourcePath"].as_str().unwrap_or(""));
        let mut known: std::collections::HashSet<u128> = m.items.iter().map(|i| identity(&i.value())).collect();
        let resume_after = m.config().get("resumeAfter").and_then(Value::as_str).map(str::to_string);
        let order = super::super::scanner::group_order(m.config().get("groupOrder")).unwrap_or_else(|_| super::super::scanner::DEFAULT_GROUP_ORDER.to_vec());
        let config = m.config().clone();
        let mut full = false;
        let mut pending: Vec<Value> = vec![];
        let mut pending_work = 0usize;
        let mut last_flush = i64::MIN / 2;
        let stopped = |rt: &Runtime| rt.lock().stopped();
        let flush = |pending: &mut Vec<Value>, pending_work: &mut usize, last_flush: &mut i64| -> SResult<()> {
            if pending.is_empty() {
                return Ok(());
            }
            let batch = std::mem::take(pending);
            *pending_work = 0;
            // (the ids to queue are taken first, so the clips themselves go to the store without
            // a copy: a quarter of a big job's clips at a time)
            let queued: Vec<String> = batch.iter().filter(|it| item_state(it) == ItemState::Queued).map(|it| it["id"].as_str().unwrap().to_string()).collect();
            self.update(rt, move |s| Some(Patch::new().clips(ClipsIn::Few { of: s.manifest.items.clone(), set: vec![], add: batch })))?;
            if self.0.o.discovery_batch_size > 1 {
                *last_flush = (self.0.o.now)();
            }
            // (told once: with a job's workers all idle at its start each clip woke every one of them)
            rt.lock().queue.extend(queued);
            rt.cv.notify_all();
            Ok(())
        };
        let signal = rt.signal();
        let mut failure: Option<Fail> = None;
        // a replace job settles leftover BACKUP- names of an earlier replace first (leftovers.rs)
        let replace = config.get("outputMode").and_then(Value::as_str) == Some("replace");
        // the clips whose codec the footage list has: their headers are not read again
        let codecs = if replace { self.0.o.known_codecs.as_ref().and_then(|f| f(&config)) } else { None };
        // (not read now: each clip is asked about again before its encode, and waits for the answer there)
        let protected: Option<super::ProtectedClips> = self.0.o.protection.as_ref().filter(|_| replace).and_then(|read| {
            read(&config, None).map_err(|e| super::super::say::warn_each("protection-unread", format!("[CONVERTER] Which clips are protected could not be read as a job began: {e}"))).ok()
        });
        let is_protected = |d: &Value| d["kind"] == "video" && protected.as_ref().is_some_and(|p| p(d));
        let automatic = config.get("autoConvert") == Some(&json!(true));
        let mut told = Instant::now();
        // (what is known when the search begins is not read ahead)
        let begun_with = known.clone();
        // the last clip in the search's order that the job has (the footage list's come before it)
        let mut searched: Option<String> = None;
        let mut look = |d: super::super::scanner::Discovered, read: Option<Reading>, from: From| -> bool {
            let again = from == From::DiskAgain;
            if stopped(rt) {
                return false;
            }
            // (a folder of clips that need nothing adds none to the list for minutes: the pages are
            // told each second how far it has looked, so the job does not seem stuck)
            if d.value["kind"] == "video" && !again {
                rt.lock().clips_checked += 1;
            }
            if told.elapsed() >= Duration::from_secs(1) {
                told = Instant::now();
                self.note_waiting(rt);
            }
            // a clip passed over: the clips found before it still go to the workers on time
            // (the same batches' rule as after a clip found, by the time since the last one)
            let mut passed = |pending: &mut Vec<Value>, pending_work: &mut usize, last_flush: &mut i64| -> bool {
                if *pending_work > 0 && self.discovery_due(rt, pending.len(), *last_flush, *pending_work) {
                    if let Err(e) = flush(pending, pending_work, last_flush) {
                        failure = Some(e);
                        return false;
                    }
                }
                true
            };
            if let Some(after) = &resume_after {
                if super::super::scanner::compare_scan_paths(d.value["relativePath"].as_str().unwrap_or(""), after, &order) != std::cmp::Ordering::Greater {
                    return passed(&mut pending, &mut pending_work, &mut last_flush);
                }
            }
            let key = identity(&d.value);
            if known.contains(&key) {
                return passed(&mut pending, &mut pending_work, &mut last_flush);
            }
            if let Some(skip) = &self.0.o.skip_discovered {
                if skip(&config, &d.value) {
                    return passed(&mut pending, &mut pending_work, &mut last_flush);
                }
            }
            if known.len() >= self.0.o.job_clip_limit {
                full = true;
                return false;
            }
            // (a separate folder gets its converted clips too, copied as they are: those are
            // queued, and one that is there already from an earlier run is skipped)
            let done = if !replace {
                super::already_at_destination(&config, &d.value).then_some(super::ALREADY_IN_DESTINATION_RESULT)
            } else {
                let mut found = d.value.clone();
                found["ino"] = json!(d.ino);
                if is_protected(&d.value) {
                    // (its header is not read: converted already or not, it stays as it is)
                    let converted = self.0.o.converted_index.as_ref().is_some_and(|i| i.has(&found).is_some()) || codecs.as_ref().and_then(|known| known(&found)).is_some_and(|c| c != "h264");
                    Some(if converted { "already-converted" } else { super::PROTECTED_RESULT })
                } else {
                    self.converted_codec_of(rt, &found, codecs.as_deref(), read).map(|_| "already-converted")
                }
            };
            // (an automatic job is about new clips: one converted already is not listed in it, nor a
            // protected one. The index has the converted one now, so the next check does not count it
            // as new either)
            if replace && automatic && (done == Some(super::PROTECTED_RESULT) || (done.is_some() && self.0.o.converted_index.is_some())) {
                return passed(&mut pending, &mut pending_work, &mut last_flush);
            }
            known.insert(key);
            if let Some(code) = done {
                pending.push(Self::create_queue_item(rt, &d.value, vec![("state", ItemState::Skipped.into()), ("eligibleVideo", json!(false)), ("resultCode", json!(code))]));
            } else {
                pending.push(Self::create_queue_item(rt, &d.value, vec![]));
                pending_work += 1;
            }
            if self.discovery_due(rt, pending.len(), last_flush, pending_work) {
                if let Err(e) = flush(&mut pending, &mut pending_work, &mut last_flush) {
                    failure = Some(e);
                    return false;
                }
            }
            true
        };
        // The folders are listed and the headers read ahead, several at once, while the clips are
        // looked at one by one in their order: on hard disks each header waits for the disk, and
        // one after another a thousand clips took minutes.
        let over = AtomicBool::new(false);
        let (send, found) = std::sync::mpsc::sync_channel::<(super::super::scanner::Discovered, Option<Reading>, From)>(SEARCH_AHEAD);
        let (ask, asked) = std::sync::mpsc::channel::<(Value, std::sync::mpsc::SyncSender<Option<String>>)>();
        let asked = Mutex::new(asked);
        let scan = std::thread::scope(|threads| {
            for _ in 0..if replace { HEADER_READS_AT_ONCE } else { 0 } {
                threads.spawn(|| loop {
                    let next = asked.lock().unwrap_or_else(|p| p.into_inner()).recv();
                    let Ok((clip, answer)) = next else { break };
                    if over.load(Ordering::SeqCst) || stopped(rt) {
                        continue;
                    }
                    let _ = answer.send(self.header_codec(rt, &clip));
                });
            }
            let search = threads.spawn(|| {
                let ask = ask;
                let send = send;
                let retry = |dir: &Path, op: &mut dyn FnMut() -> std::io::Result<Vec<std::fs::DirEntry>>| -> std::io::Result<Vec<std::fs::DirEntry>> {
                    let mut quick = 0;
                    loop {
                        match op() {
                            Ok(v) => return Ok(v),
                            Err(e) => {
                                let code = super::super::owned::code_of(&e);
                                if !tools::is_retryable(code) || rt.aborted() {
                                    return Err(e);
                                }
                                match self.wait_for_network(rt, &dir.to_string_lossy(), false, None, None, None, None) {
                                    Ok(true) => quick = 0,
                                    Ok(false) => {
                                        quick += 1;
                                        if quick > QUICK_RETRY_LIMIT {
                                            return Err(e);
                                        }
                                    }
                                    Err(_) => return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "CANCELLED")),
                                }
                            }
                        }
                    }
                };
                let tidy = |d: &super::super::scanner::TidyDir| -> bool { !stopped(rt) && !rt.aborted() && self.tidy_backups(rt, d) };
                let tidy_ref: Option<super::super::scanner::Tidy> = if replace { Some(&tidy) } else { None };
                let ahead = |d: &super::super::scanner::Discovered| -> Option<Reading> {
                    let later = resume_after.as_ref().is_none_or(|after| super::super::scanner::compare_scan_paths(d.value["relativePath"].as_str().unwrap_or(""), after, &order) == std::cmp::Ordering::Greater);
                    if !replace || d.value["kind"] != "video" || !later || is_protected(&d.value) || begun_with.contains(&identity(&d.value)) || self.0.o.skip_discovered.as_ref().is_some_and(|skip| skip(&config, &d.value)) {
                        return None;
                    }
                    let mut clip = d.value.clone();
                    clip["ino"] = json!(d.ino);
                    if self.0.o.converted_index.as_ref().is_some_and(|i| i.has(&clip).is_some()) || codecs.as_ref().is_some_and(|known| known(&clip).is_some()) {
                        return None;
                    }
                    let (answer, read) = std::sync::mpsc::sync_channel(1);
                    ask.send((clip, answer)).ok().map(|_| read)
                };
                // The footage list first: a job begins with nearly all its clips at once, and the disk
                // is searched after it for what the list does not have. (A clip gone or changed since
                // is found out when its turn comes, as one that goes while it waits.)
                let mut listed = std::collections::HashSet::new();
                if let Some(files) = self.0.o.footage_list.as_ref().filter(|_| replace).and_then(|f| f(&config)) {
                    let clips = super::super::scanner::listed_clips(&config, &files);
                    drop(files);
                    // (more than a job takes: only the search knows where the next one goes on)
                    if clips.len() + begun_with.len() <= self.0.o.job_clip_limit {
                        for d in clips {
                            listed.insert(identity(&d.value));
                            let read = ahead(&d);
                            if send.send((d, read, From::List)).is_err() {
                                return Ok(());
                            }
                        }
                    }
                }
                super::super::scanner::scan_tidy(&config, Some(&signal), Some(&retry), tidy_ref, &mut |d| {
                    let from = if listed.contains(&identity(&d.value)) { From::DiskAgain } else { From::Disk };
                    let read = ahead(&d);
                    send.send((d, read, from)).is_ok()
                })
            });
            // (let go of when no more is to be looked at: the search then ends)
            let found = found;
            for (d, read, from) in found.iter() {
                let rel = d.value["relativePath"].as_str().map(str::to_string);
                if look(d, read, from) {
                    if from != From::List {
                        searched = rel;
                    }
                } else {
                    over.store(true, Ordering::SeqCst);
                    break;
                }
            }
            drop(found);
            search.join().unwrap_or_else(|_| Err(super::super::error::CError::code("DISCOVERY_FAILED")))
        });
        let outcome = match (scan, failure) {
            (_, Some(f)) => Err(f),
            // (the search was ahead of the last clip this job takes: what it met there is the next one's)
            _ if full => Ok(()),
            (Err(e), None) => Err(Fail::from(e)),
            (Ok(()), None) => Ok(()),
        };
        let outcome = outcome.and_then(|_| {
            if !stopped(rt) {
                flush(&mut pending, &mut pending_work, &mut last_flush)?;
                let last = if full { searched.or_else(|| rt.manifest().items.last().and_then(|i| i.str("relativePath"))) } else { None };
                self.update(rt, |_| {
                    let p = Patch::new().set("discoveryComplete", json!(true));
                    Some(match &last {
                        Some(l) => p.set("moreAfter", json!(l)),
                        None => p,
                    })
                })?;
                if let Some(index) = self.0.o.converted_index.clone() {
                    std::thread::spawn(move || {
                        index.flush();
                    });
                }
            }
            Ok(())
        });
        rt.lock().producer_done = true;
        Self::close_queue(rt);
        if let Err(e) = outcome {
            let controlled = {
                let s = rt.lock();
                s.cancel_requested || s.stop_requested || s.recovery_required || e.is("CANCELLED")
            } || rt.aborted();
            if !controlled {
                let code = stable_failure(&e, "discovery-failed");
                if let Some(label) = super::detailed_failure(&code) {
                    super::super::say::warn(format!("[CONVERTER] {label} job {} failed: {}", rt.manifest().id(), e.detail.as_deref().unwrap_or(super::DETAIL_NOT_RECORDED)));
                }
                let retryable = Self::is_retryable_network(&e);
                self.update(rt, |_| Some(Patch::new().state(JobState::Failed).set("activeItemId", Value::Null).set("summary", Value::Null).set("summaryDismissed", json!(false)).set("failure", json!({ "code": code, "retryable": retryable }))))?;
                return Err(e);
            }
        }
        Ok(())
    }

    /// The leftover BACKUP- names of one folder, before any of its clips is queued; true
    /// when an original was put back (the folder is listed again).
    fn tidy_backups(&self, rt: &Arc<Runtime>, d: &super::super::scanner::TidyDir) -> bool {
        use super::super::leftovers::{self, Folder, Outcome, Tidy};
        let job = rt.manifest().id().to_string();
        let owners = || self.backup_owners(rt);
        let tools = self.0.o.tools.clone();
        let verify = move |original: &std::path::Path, converted: &std::path::Path, codec: &'static str| tools.verify_converted(original, converted, codec);
        // (asked anew for each clip, as before a replace)
        let protected = |clip: &str| {
            let rel = if d.rel.is_empty() { clip.to_string() } else { format!("{}/{clip}", d.rel) };
            match self.protected_now(rt, &json!({ "kind": "video", "relativePath": rel })) {
                Ok(false) => None,
                Ok(true) => Some("the clip is protected".to_string()),
                Err(_) => Some("whether the clip is protected could not be read".to_string()),
            }
        };
        let more_than_copy = |original: &std::path::Path| match self.0.o.tools.read_timeline(&original.to_string_lossy(), &rt.signal()) {
            Ok(t) if t.other_tracks => Some("it has another track beside its video (sound, for example), which the copy does not have".to_string()),
            Ok(_) => None,
            Err(e) => Some(format!("whether it has another track beside its video could not be read ({})", e.code)),
        };
        let t = Tidy { tx: &self.0.o.staging, bin: self.0.o.originals_bin.as_deref(), verify: Some(&verify), protected: &protected, more_than_copy: &more_than_copy, owners: &owners };
        let results = leftovers::tidy_folder(&t, &Folder { real_root: d.real_root, dir: d.dir, real_dir: &d.real_dir, found: &d.found });
        let mut changed = false;
        for (name, outcome) in &results {
            changed |= *outcome == Outcome::Restored;
            super::note_backup_cleanup(&job, &d.rel, name, outcome);
        }
        if !results.is_empty() {
            // (the snapshot's backupCleanup)
            self.queue_snapshot(rt, false);
        }
        changed
    }

    /// Everything the job records own (every job's, read in full: one that cannot be read
    /// keeps the folder as it is), the runtimes' copies first, with the clips' files they
    /// hold in memory.
    fn backup_owners(&self, rt: &Arc<Runtime>) -> Result<super::super::leftovers::Owners, String> {
        let mut o = super::super::leftovers::Owners::default();
        let me = rt.manifest().id().to_string();
        let stored = self.0.o.store.list_strict().map_err(|e| format!("the Encoder's job records could not all be read: {e}"))?;
        let live: Vec<Arc<Runtime>> = self.0.jobs.lock().unwrap().values().cloned().collect();
        let mut seen = std::collections::HashSet::new();
        for r in &live {
            let (m, held) = {
                let s = r.lock();
                (s.manifest.clone(), s.ownerships.values().map(|own| own.to_value()).collect::<Vec<_>>())
            };
            seen.insert(m.id().to_string());
            for h in &held {
                o.add_owned(h, m.id());
            }
            o.add_manifest(&m, m.id() == me);
        }
        for m in &stored.manifests {
            if !seen.contains(m.id()) {
                o.add_manifest(m, m.id() == me);
            }
        }
        for d in &stored.damaged {
            o.add_damaged(&d.id, &d.parts)?;
        }
        Ok(o)
    }

    /// convertedCodecOf(runtime, discovered): 'h265' / 'av1' for a clip that is converted already,
    /// from the index or the footage list (`known`; no file access) or else from its MP4 header
    /// (`read`: being read already); None leaves it to the normal path, as does anything unexpected.
    /// Each clip is inspected before its encode all the same, so a wrong answer of an original only
    /// queues a clip that is skipped then.
    pub fn converted_codec_of(&self, rt: &Arc<Runtime>, discovered: &Value, known: Option<&(dyn Fn(&Value) -> Option<&'static str> + Send + Sync)>, read: Option<Reading>) -> Option<String> {
        if discovered["kind"] != "video" {
            return None;
        }
        if let Some(index) = &self.0.o.converted_index {
            if let Some(c) = index.has(discovered) {
                return Some(c);
            }
        }
        let codec = match known.and_then(|known| known(discovered)) {
            Some(c) => Some(c.to_string()),
            None => match read {
                Some(read) => read.recv().ok().flatten(),
                None => self.header_codec(rt, discovered),
            },
        };
        let codec = codec.filter(|c| c == "h265" || c == "av1")?;
        if let Some(index) = &self.0.o.converted_index {
            index.add(discovered, &codec);
        }
        Some(codec)
    }

    /// Whether an in-place job leaves this clip because it is protected now (read again each time: it
    /// may have been protected since the job began). An answer that cannot be had is asked for a few
    /// times; then the clip fails, its original as it is.
    pub fn protected_now(&self, rt: &Arc<Runtime>, item: &Value) -> SResult<bool> {
        let config = rt.manifest().config().clone();
        let Some(read) = self.0.o.protection.as_ref().filter(|_| config["outputMode"] == "replace" && item["kind"] != "asset") else { return Ok(false) };
        let mut delay = self.0.o.backoff_initial_ms;
        for last in [false, false, true] {
            match read(&config, Some(item)) {
                Ok(protected) => return Ok(protected(item)),
                Err(e) if last => super::super::say::warn_each("protection-unread", format!("[CONVERTER] Whether {:?} is protected could not be read, so it is left as it is: {e}", item["relativePath"].as_str().unwrap_or(""))),
                Err(_) => {
                    let s = rt.lock();
                    drop(rt.cv.wait_timeout_while(s, Duration::from_millis(delay), |s| !s.stopped() && !s.recovery_required).unwrap_or_else(|p| p.into_inner()));
                    delay = (delay * 2).min(self.0.o.backoff_max_ms);
                }
            }
            if rt.lock().stopped() || rt.aborted() {
                return Err(service_error("CANCELLED"));
            }
        }
        Err(service_error(super::PROTECTION_UNREADABLE))
    }

    /// The codec of a clip from its MP4 header. A share that drops meanwhile is waited for.
    fn header_codec(&self, rt: &Arc<Runtime>, discovered: &Value) -> Option<String> {
        let source = discovered["sourcePath"].as_str()?.to_string();
        let size = discovered["sourceBytes"].as_u64().unwrap_or(0);
        let mut quick = 0;
        loop {
            if rt.aborted() {
                return None;
            }
            // withTimeout(..., headerCheckTimeoutMs): a read stuck on a share is left behind
            let (tx, rx) = std::sync::mpsc::channel();
            let tools = self.0.o.tools.clone();
            let signal = rt.signal();
            let src = source.clone();
            std::thread::spawn(move || {
                let _ = tx.send(tools.read_video_codec(&src, size, &signal));
            });
            match rx.recv_timeout(std::time::Duration::from_millis(self.0.o.header_check_timeout_ms)) {
                Ok(Ok(c)) => return c,
                Ok(Err(e)) => {
                    let code = super::super::owned::code_of(&e);
                    if !tools::is_retryable(code) || rt.aborted() {
                        return None;
                    }
                    match self.wait_for_network(rt, &source, false, None, None, None, None) {
                        Ok(true) => quick = 0,
                        Ok(false) => {
                            quick += 1;
                            if quick > QUICK_RETRY_LIMIT {
                                return None;
                            }
                        }
                        Err(_) => return None,
                    }
                }
                Err(_) => return None,
            }
        }
    }

    /// rememberConverted(target, codec): the converted clip's new file goes
    /// into the index (best effort, off the worker's path)
    pub fn remember_converted(&self, target: &str, codec: &str) {
        let Some(index) = self.0.o.converted_index.clone() else { return };
        let (target, codec) = (target.to_string(), codec.to_string());
        std::thread::spawn(move || {
            let Ok(st) = std::fs::metadata(&target) else { return };
            if !st.is_file() {
                return;
            }
            use std::os::unix::fs::MetadataExt;
            index.add(&json!({ "sourcePath": target, "sourceBytes": st.len(), "mtimeMs": super::super::jobstore::normalize::num(super::super::jobstore::mtime_ms(&st)), "ino": st.ino() }), &codec);
        });
    }

    pub fn flush_converted_index(&self) {
        if let Some(index) = &self.0.o.converted_index {
            index.flush();
        }
    }

    // ---- pause

    fn persist_pause_when_parked(&self, rt: &Arc<Runtime>) -> SResult<()> {
        {
            let mut s = rt.lock();
            if !s.pause_requested || s.cancel_requested || s.pause_persisted || s.recovery_required || s.stop_requested || s.halted {
                return Ok(());
            }
            if s.live_workers == 0 || s.parked_workers < s.live_workers {
                return Ok(());
            }
            s.pause_persisted = true;
        }
        self.update(rt, |_| Some(Patch::new().state(JobState::Paused).set("activeItemId", Value::Null)))?;
        self.emit(rt, "paused", vec![]);
        Ok(())
    }

    fn wait_while_paused(&self, rt: &Arc<Runtime>) -> SResult<()> {
        let generation = {
            let mut s = rt.lock();
            if !s.pause_requested || s.cancel_requested {
                return Ok(());
            }
            s.parked_workers += 1;
            s.pause_generation
        };
        let r = self.persist_pause_when_parked(rt);
        let mut s = rt.lock();
        while s.pause_generation == generation && !s.cancel_requested && !s.stop_requested && !s.halted && !s.recovery_required {
            s = rt.cv.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.parked_workers -= 1;
        r
    }

    // ---- workers

    /// startMissingWorkers(runtime): the workers each lane is missing. They are counted in the moment
    /// they are found missing: many may look at once (each clip place of a node that is away does),
    /// and each would start all of them.
    pub fn start_missing_workers(&self, rt: &Arc<Runtime>) {
        let missing = {
            let mut s = rt.lock();
            let running = s.running && (!s.queue_closed || !s.queue.is_empty());
            if !running || !s.consuming || s.cancel_requested || s.stop_requested {
                return;
            }
            // (with every clip found, no lane needs more new ones than there are clips waiting: one clip
            // that came back from a node does not start a worker for each place of a fleet)
            let useful = if s.queue_closed { s.queue.len() } else { usize::MAX };
            let most = self.most_on_a_lane(&s);
            let lack = |s: &RtState, id: &Option<String>| s.lane_limit(id).min(most).saturating_sub(s.device_active(id)).min(useful);
            let missing: Vec<(Option<lanes::Lane>, usize)> = match &s.lane_plan {
                Some(p) if !p.fallback => p.devices.iter().filter_map(|(id, d)| {
                    let n = lack(&s, &Some(id.clone()));
                    (n > 0).then(|| (Some(lanes::Lane { id: id.clone(), device: d.clone() }), n))
                }).collect(),
                _ => vec![(None, lack(&s, &None))],
            };
            self.count_workers(&mut s, &missing);
            missing
        };
        self.add_workers(rt, missing);
    }

    /// Workers of this job have ended: the other jobs may have had to do with fewer than they asked
    /// for (most_on_a_lane), and get the rest now.
    pub(super) fn give_the_others_workers(&self, ended: &Arc<Runtime>) {
        let others: Vec<Arc<Runtime>> = self.0.jobs.lock().unwrap().values().filter(|r| !Arc::ptr_eq(r, ended)).cloned().collect();
        for rt in &others {
            self.start_missing_workers(rt);
        }
    }

    /// The workers each lane may have now, so that all jobs together stay within what this process
    /// can have (room::most_workers): with more, every lane gives up as many as the others.
    fn most_on_a_lane(&self, s: &RtState) -> usize {
        let others = self.0.workers.load(Ordering::SeqCst).saturating_sub(s.live_workers);
        let budget = self.0.o.most_workers.saturating_sub(others);
        match &s.lane_plan {
            Some(p) if !p.fallback => room::fair_share(|| p.limits.values().copied(), budget),
            _ => budget.max(1),
        }
    }

    /// Workers about to start, as live ones.
    fn count_workers(&self, s: &mut RtState, starting: &[(Option<lanes::Lane>, usize)]) {
        for (lane, n) in starting.iter().filter(|(_, n)| *n > 0) {
            s.live_workers += n;
            s.lane_counter(&lane.as_ref().map(|l| l.id.clone())).0 += n;
            self.0.workers.fetch_add(*n, Ordering::SeqCst);
        }
    }

    /// Starts workers that are counted already, and says how many; the system may have no thread for
    /// more of them (the ones there are go on without those).
    fn add_workers(&self, rt: &Arc<Runtime>, wanted: Vec<(Option<lanes::Lane>, usize)>) -> usize {
        let (mut started, mut left) = (0, vec![]);
        for (lane, n) in wanted {
            let mut lacking = n;
            while lacking > 0 && left.is_empty() {
                let (me, rt2, lane2) = (self.clone(), rt.clone(), lane.clone());
                match std::thread::Builder::new().spawn(move || me.work(&rt2, lane2)) {
                    Ok(h) => {
                        rt.lock().workers.push(h);
                        started += 1;
                        lacking -= 1;
                    }
                    Err(e) => {
                        super::super::say::warn_each("no-worker", format!("[CONVERTER] No thread for another clip at once: {e}"));
                        break;
                    }
                }
            }
            if lacking > 0 {
                left.push((lane.map(|l| l.id), lacking));
            }
        }
        if !left.is_empty() {
            {
                let mut s = rt.lock();
                for (id, n) in &left {
                    s.live_workers -= n;
                    self.0.workers.fetch_sub(*n, Ordering::SeqCst);
                    s.lane_counter(id).0 -= n;
                }
            }
            rt.cv.notify_all();
            // (the others may all be paused already, and waited for these)
            let _ = self.persist_pause_when_parked(rt);
        }
        started
    }

    /// work(runtime, lane): one worker (its live counts already taken)
    fn work(&self, rt: &Arc<Runtime>, lane: Option<lanes::Lane>) -> SResult<()> {
        let lane_id = lane.as_ref().map(|l| l.id.clone());
        let over = |s: &RtState| {
            let (live, retiring) = s.lane_counters.get(&lane_id).copied().unwrap_or((0, 0));
            live.saturating_sub(retiring) > s.lane_limit(&lane_id)
        };
        let mut retired = false;
        let mut standby = self.0.o.backoff_initial_ms.max(1);
        // (a panic ends this worker alone, and its counts are given back: the run waits for them)
        let mut panicked = false;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> SResult<()> {
            loop {
                {
                    let s = rt.lock();
                    if s.cancel_requested || s.stop_requested || s.recovery_required {
                        break;
                    }
                }
                self.wait_while_paused(rt)?;
                {
                    let mut s = rt.lock();
                    if s.stopped() {
                        break;
                    }
                    if over(&s) {
                        s.lane_counter(&lane_id).1 += 1;
                        s.retiring += 1;
                        retired = true;
                        break;
                    }
                }
                // (its node is away and another one takes the clips, or it cannot encode them and another
                // one can or may: none is taken here meanwhile)
                if lane.as_ref().is_some_and(|l| self.another_node_converts(rt, l) || self.left_to_another_lane(rt, l)) {
                    // (the other node's workers may have ended before a clip came back)
                    self.start_missing_workers(rt);
                    let s = rt.lock();
                    if s.queue_closed && s.queue.is_empty() {
                        break;
                    }
                    let goes_on = |s: &mut RtState| !(s.queue_closed && s.queue.is_empty()) && !s.stopped() && !s.recovery_required && !s.pause_requested;
                    drop(rt.cv.wait_timeout_while(s, Duration::from_millis(standby), goes_on));
                    standby = (standby * 2).min(self.0.o.backoff_max_ms.min(5_000)).max(1);
                    continue;
                }
                standby = self.0.o.backoff_initial_ms.max(1);
                // queue.shift()
                let next = {
                    let mut s = rt.lock();
                    loop {
                        if let Some(n) = s.queue.pop_front() {
                            break Some(n);
                        }
                        if s.queue_closed {
                            break None;
                        }
                        s = rt.cv.wait(s).unwrap_or_else(|p| p.into_inner());
                    }
                };
                let Some(next) = next else { break };
                if rt.lock().pause_requested {
                    self.wait_while_paused(rt)?;
                }
                {
                    let mut s = rt.lock();
                    if s.cancel_requested || s.stop_requested || s.recovery_required {
                        break;
                    }
                    if over(&s) {
                        s.queue.push_front(next);
                        s.lane_counter(&lane_id).1 += 1;
                        s.retiring += 1;
                        retired = true;
                        drop(s);
                        rt.cv.notify_all();
                        break;
                    }
                }
                let Some(item) = rt.lock().item(&next) else { continue };
                if item_state(&item) != ItemState::Queued {
                    continue;
                }
                Self::begin_item(rt, &item);
                let id = item["id"].as_str().unwrap_or("");
                // (a panic fails its clip, which is cleaned up after as any other: a save slot it had would
                // stop every other clip)
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| if super::super::scanner::in_system_folder(item["relativePath"].as_str().unwrap_or("")) && Self::ownership_for(rt, id).is_none_or(|o| o.paths.is_empty()) {
                    // (queued by an earlier version from a NAS recycle bin or snapshot)
                    self.skip_as(rt, id, super::SYSTEM_FOLDER_RESULT)
                } else if item["kind"] == "asset" {
                    self.process_asset(rt, &item, ("asset-retained", "copied"))
                } else {
                    self.keep_original_when_no_savings(rt, &item, lane.as_ref())
                }))
                .unwrap_or_else(|_| Err(service_error("WORKER_PANICKED")));
                // (one tried before, whose share was away meanwhile, goes the way of a clip taken
                // back from a node: its record says it is under way)
                let begun = rt.lock().item(id).is_some_and(|i| item_state(&i) != ItemState::Queued);
                let outcome = outcome.map_err(|e| if begun && e.is(feed::GIVEN_BACK) { service_error("NODE_WITHDRAWN") } else { e });
                if outcome.as_ref().is_err_and(|e| e.is(feed::GIVEN_BACK)) {
                    // (nothing was done with it yet: it waits in the queue again)
                    self.finish_item(rt, id);
                    rt.lock().queue.push_front(next);
                    rt.cv.notify_all();
                    continue;
                }
                let r = match outcome {
                    Ok(()) => Ok(()),
                    Err(e) => self.fail_item(rt, item["id"].as_str().unwrap(), &e),
                };
                self.finish_item(rt, item["id"].as_str().unwrap());
                r?;
            }
            Ok(())
        }))
        .unwrap_or_else(|_| {
            panicked = true;
            Err(service_error("WORKER_PANICKED"))
        });
        if r.is_err() && !panicked {
            let mut s = rt.lock();
            s.halted = true;
            s.queue_closed = true;
        }
        {
            let mut s = rt.lock();
            s.live_workers -= 1;
            self.0.workers.fetch_sub(1, Ordering::SeqCst);
            let c = s.lane_counter(&lane_id);
            c.0 -= 1;
            if retired {
                c.1 -= 1;
                s.retiring -= 1;
            }
        }
        rt.cv.notify_all();
        if retired {
            // its GPU may be waiting for it (a switch to or from lanes)
            self.start_missing_workers(rt);
            if rt.lock().retiring == 0 {
                self.give_the_others_workers(rt);
            }
        }
        let _ = self.persist_pause_when_parked(rt);
        r
    }

    /// consume(runtime): a job with lanes first finds its GPUs (again when
    /// the lanes changed meanwhile)
    fn consume(&self, rt: &Arc<Runtime>) -> SResult<()> {
        let mut plan = None;
        let mut current = lanes::lanes_of(&rt.manifest());
        while let Some(l) = current {
            let resolved = self.resolve_lanes(&l);
            let latest = lanes::lanes_of(&rt.manifest());
            if latest.as_ref() == Some(&l) {
                plan = Some(resolved);
                break;
            }
            current = latest;
        }
        let start: Vec<(Option<lanes::Lane>, usize)> = {
            let mut s = rt.lock();
            s.lane_plan = plan.clone();
            s.consuming = true;
            let most = self.most_on_a_lane(&s);
            let start = match &plan {
                Some(p) if !p.fallback => p.devices.iter().map(|(id, d)| (Some(lanes::Lane { id: id.clone(), device: d.clone() }), p.limits.get(id).copied().unwrap_or(0).min(most))).collect(),
                _ => vec![(None, s.concurrency().min(most))],
            };
            // (counted before the first one runs: see start_missing_workers)
            self.count_workers(&mut s, &start);
            start
        };
        let mut first_err = None;
        let wanted: usize = start.iter().map(|(_, n)| n).sum();
        let started = self.add_workers(rt, start);
        if wanted > 0 && started == 0 {
            // (none of its clips is converted: that is no job completed)
            first_err = Some(service_error("NO_THREADS"));
        }
        loop {
            let h = {
                let mut s = rt.lock();
                loop {
                    if let Some(h) = s.workers.pop() {
                        break Some(h);
                    }
                    // (a worker is counted before its thread is kept; failed clips may come back)
                    if s.live_workers == 0 && s.requeueing == 0 {
                        // (put back just as the last worker had found the queue empty)
                        if std::mem::take(&mut s.requeued) && !s.queue.is_empty() && !s.stopped() && !s.recovery_required && !s.halted {
                            drop(s);
                            self.start_missing_workers(rt);
                            s = rt.lock();
                            continue;
                        }
                        s.consuming = false;
                        break None;
                    }
                    s = rt.cv.wait_timeout(s, Duration::from_millis(50)).unwrap_or_else(|p| p.into_inner()).0;
                }
            };
            let Some(h) = h else { break };
            match h.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => first_err = first_err.or(Some(e)),
                Err(_) => first_err = first_err.or(Some(service_error("WORKER_PANICKED"))),
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// launch(runtime, { discover, itemIds }): the job runs on a thread of its own
    pub fn launch(&self, rt: &Arc<Runtime>, discover: bool, item_ids: Vec<String>) {
        {
            let mut s = rt.lock();
            if s.suppress_launch {
                return;
            }
            if s.running && s.run_kind != Some("recovery") {
                return;
            }
            s.running = true;
            if s.run_kind != Some("recovery") {
                s.run_kind = Some("job");
            }
            for id in item_ids {
                s.queue.push_back(id);
            }
            if !discover {
                s.producer_done = true;
                s.queue_closed = true;
            }
        }
        let from_recovery = rt.lock().run_kind == Some("recovery");
        let me = self.clone();
        let rt2 = rt.clone();
        let body = move || {
            let mut no_thread = Ok(());
            let producer = if discover {
                let me2 = me.clone();
                let rt3 = rt2.clone();
                let started = std::thread::Builder::new().spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me2.produce(&rt3))).unwrap_or_else(|_| {
                        // (the workers end instead of waiting for more clips)
                        rt3.lock().producer_done = true;
                        Self::close_queue(&rt3);
                        Err(service_error("PRODUCER_PANICKED"))
                    })
                });
                if let Err(e) = &started {
                    super::super::say::warn(format!("[CONVERTER] No thread to look for a job's clips: {e}"));
                    no_thread = Err(service_error("NO_THREADS"));
                    rt2.lock().producer_done = true;
                    Self::close_queue(&rt2);
                }
                started.ok()
            } else {
                None
            };
            let consumed = me.consume(&rt2);
            let produced = producer.map(|h| h.join().unwrap_or_else(|_| Err(service_error("PRODUCER_PANICKED")))).unwrap_or(no_thread);
            let rejected = produced.err().or(consumed.err());
            let state_failed = rt2.manifest().state() == JobState::Failed;
            let controlled = {
                let s = rt2.lock();
                s.cancel_requested || s.stop_requested || s.recovery_required
            };
            if let (Some(e), false, false) = (&rejected, state_failed, controlled) {
                let code = stable_failure(e, "operation-failed");
                if let Some(label) = super::detailed_failure(&code) {
                    super::super::say::warn(format!("[CONVERTER] {label} job {} failed: {}", rt2.manifest().id(), e.detail.as_deref().unwrap_or(super::DETAIL_NOT_RECORDED)));
                }
                me.fail_run(&rt2, &code);
            } else {
                let _ = me.finalize(&rt2);
            }
            me.flush_converted_index();
        };
        if from_recovery {
            // (inside the recovery run: it waits for this one)
            body();
            return;
        }
        let me = self.clone();
        let rt3 = rt.clone();
        let started = std::thread::Builder::new().spawn(move || {
            body();
            {
                let mut s = rt3.lock();
                s.running = false;
                s.run_kind = None;
            }
            rt3.cv.notify_all();
            // (with the commands: a Retry failed that took this runtime and relaunches it must
            // not find it dropped from the map meanwhile, running where no command reaches it)
            me.mutate(|| me.forget_finished(&rt3));
            me.give_the_others_workers(&rt3);
        });
        if let Err(e) = started {
            // (or it would show as running for good, with nothing that runs it)
            super::super::say::warn(format!("[CONVERTER] No thread to run a job: {e}"));
            {
                let mut s = rt.lock();
                s.running = false;
                s.run_kind = None;
            }
            self.fail_run(rt, "no-threads");
            rt.cv.notify_all();
        }
    }

    /// The run ended without its clips done.
    fn fail_run(&self, rt: &Arc<Runtime>, code: &str) {
        let _ = self.update(rt, |_| Some(Patch::new().state(JobState::Failed).set("activeItemId", Value::Null).set("summary", Value::Null).set("summaryDismissed", json!(false)).set("failure", json!({ "code": code, "retryable": false }))));
    }

    // ---- one clip

    /// How the original is read ("staging": copied here first, else where it is), with the clip's
    /// room on the temp disk. Err: the disk of which the clips in hand have all the room, and one of
    /// them has to end first. `beside`: the free bytes of the disk of an original to replace.
    fn source_mode(&self, rt: &Runtime, item: &Item_, beside: Option<Result<u64, ()>>) -> SResult<Result<(&'static str, room::Hold), room::Disk>> {
        let m = rt.manifest();
        let mode = m.config()["networkMode"].as_str().unwrap_or("direct").to_string();
        let network = if mode == "auto" { staging::classify_path(&item.s("sourcePath")).map_err(Fail::from)? } else { staging::Classification { kind: "network", reason: "not-asked" } };
        let saves = rt.lock().saves.is(&item.s("id"));
        let temp = self.0.o.staging.temp_root();
        let free = (self.0.o.temp_free)(temp).map_err(|_| ());
        let (size, source) = (item.n("sourceBytes"), item.s("sourcePath"));
        let disk = beside.map(|b| room::disk_of(Path::new(&source).parent().unwrap_or(Path::new("/")), temp, b, free));
        // (its size is not known yet, only that it is smaller than the original. With less room
        // a clip could be encoded at every check and thrown away each time; while others in hand give
        // some back as they are saved, it waits for that)
        if let (Some(d), Some(Ok(b))) = (disk, beside) {
            if b < size.saturating_add(staging::REPLACEMENT_KEPT_FREE) {
                if saves || !self.0.space.others(d) {
                    return Err(service_error("INSUFFICIENT_REPLACEMENT_SPACE"));
                }
                Self::say_beside_full(b);
                return Ok(Err(d));
            }
        }
        Ok(match self.0.space.take(size, &mode, &network, saves, disk, free)? {
            room::Fits::Yes(how, hold) => Ok((how, hold)),
            room::Fits::Later => {
                super::super::say::warn_each("temp-full", format!("[CONVERTER] The disk of the converter's temp folder has room for no more clips at once ({} MB free): the next ones wait until one is done", free.unwrap_or(0) >> 20));
                Err(room::Disk::Temp)
            }
        })
    }

    fn say_beside_full(free: u64) {
        super::super::say::warn_each("originals-full", format!("[CONVERTER] The disk of the originals has room for no more replacements at once ({} MB free): the next ones wait until one is saved", free >> 20));
    }

    /// videoSource: (source to read, its staged ownership, the original's fingerprint)
    fn video_source(&self, rt: &Arc<Runtime>, item: &Item_, mode: &str) -> SResult<(String, Option<Own>, Option<SourceAuthority>)> {
        let id = item.s("id");
        let replacing = rt.manifest().config()["outputMode"] == "replace";
        let signal = rt.signal();
        if mode != "staging" {
            let mut expected = None;
            if replacing {
                let a = self.0.o.staging.capture_source(&item.s("sourcePath"), Some(&signal)).map_err(Fail::from)?;
                expected = Some(a);
            }
            return Ok((item.s("sourcePath"), None, expected));
        }
        let persist = self.persistence(rt, &id, false);
        let mut op = self.op(rt, &id, &signal, &persist);
        op.source = Some(item.s("sourcePath"));
        op.record_expected_source = replacing;
        let staged = self.0.o.staging.stage_source(&op).map_err(Fail::from)?;
        let authority = staged.expected_source.clone();
        if replacing {
            let recorded = rt.lock().item(&id).and_then(|i| authority_of(i.get("expectedSource")));
            if recorded.as_ref() != Some(&authority) {
                self.item_patch(rt, &id, vec![("expectedSource", Some(authority_value(&authority)))], vec![])?;
            }
        }
        let own = Own::from_typed(&staged.owned_paths, &staged.owned_artifacts);
        Ok((staged.staged_source.clone(), if own.paths.is_empty() { None } else { Some(own) }, Some(authority)))
    }

    /// A separate-folder run's file that an earlier run put at its destination: nothing to do.
    fn skip_already_there(&self, rt: &Arc<Runtime>, id: &str) -> SResult<()> {
        self.skip_as(rt, id, super::ALREADY_IN_DESTINATION_RESULT)
    }

    fn skip_as(&self, rt: &Arc<Runtime>, id: &str, code: &str) -> SResult<()> {
        self.item_patch(rt, id, vec![("state", Some(ItemState::Skipped.into())), ("eligibleVideo", Some(json!(false))), ("resultCode", Some(json!(code)))], vec![("state", JobState::Waiting.into()), ("activeItemId", Value::Null)])?;
        Ok(())
    }

    /// The share's error when `source` cannot be opened and read now (None: it can, or it
    /// fails for another reason). What a program says of it ("cannot read the file") does not
    /// tell a dropped share from a bad clip.
    fn source_lost(&self, rt: &Runtime, source: &str) -> Option<Fail> {
        use std::io::Read;
        if rt.aborted() {
            return None;
        }
        let e = std::fs::File::open(source).and_then(|mut f| f.read(&mut [0u8; 1])).err()?;
        lost_source(&e, source)
    }

    /// `e`, or the share's error when the original cannot be read now: the job then waits for
    /// the share instead of failing the clip.
    fn or_source_lost(&self, rt: &Runtime, e: Fail, source: &str) -> Fail {
        if ["VIDEO_INSPECTION_FAILED", "STAGING_FAILED", "SOURCE_CHANGED"].iter().any(|c| e.is(c)) {
            if let Some(lost) = self.source_lost(rt, source) {
                return lost;
            }
        }
        e
    }

    /// Waits while the share of a file to copy does not answer.
    fn wait_for_source(&self, rt: &Arc<Runtime>, id: &str, source: &str) -> SResult<()> {
        while self.source_lost(rt, source).is_some() {
            if !self.wait_for_network(rt, source, true, Some(id), Some("source"), None, None)? {
                if !self.path_present(rt, source) {
                    return Err(service_error("SOURCE_MISSING"));
                }
                break;
            }
        }
        Ok(())
    }

    /// processAsset (also a video kept because converting saves nothing)
    pub fn process_asset(&self, rt: &Arc<Runtime>, item_v: &Value, codes: (&str, &str)) -> SResult<()> {
        let item = Item_ { v: item_v.clone() };
        let id = item.s("id");
        let m = rt.manifest();
        if m.config()["outputMode"] == "replace" {
            self.item_patch(rt, &id, vec![("state", Some(ItemState::Skipped.into())), ("resultCode", Some(json!(codes.0))), ("eligibleVideo", Some(json!(false)))], vec![("state", JobState::Waiting.into()), ("activeItemId", Value::Null)])?;
            return Ok(());
        }
        if super::already_at_destination(m.config(), item_v) {
            return self.skip_already_there(rt, &id);
        }
        // (a share that stops answering is waited for, as a clip's conversion does)
        self.wait_for_source(rt, &id, &item.s("sourcePath"))?;
        let destination = output_path(m.config(), item_v);
        self.acquire_commit(rt, &id)?;
        self.item_patch(rt, &id, vec![("state", Some(ItemState::Processing.into())), ("eligibleVideo", Some(json!(false)))], vec![("state", JobState::Copying.into()), ("activeItemId", json!(id))])?;
        let config = m.config().clone();
        let result = self.retry_transaction(rt, &id, &destination, config["destinationRoot"].as_str().unwrap_or(""), || {
            self.wait_for_source(rt, &id, &item.s("sourcePath"))?;
            self.prepare_destination(&config, &destination)?;
            let signal = rt.signal();
            let persist = self.persistence(rt, &id, false);
            let mut op = self.op(rt, &id, &signal, &persist);
            op.source = Some(item.s("sourcePath"));
            op.source_root = config["sourceRoot"].as_str().map(str::to_string);
            op.destination = Some(destination.clone());
            op.destination_root = config["destinationRoot"].as_str().map(str::to_string);
            self.0.o.staging.copy_asset(&op).map_err(Fail::from)
        });
        let result = match result {
            Ok(r) => r,
            Err(e) => match e.valid_final.clone() {
                Some(v) => v,
                None => return Err(e),
            },
        };
        let own = Own::from_typed(&result.owned_paths, &result.owned_artifacts);
        let cleanup = self.cleanup_ownership(rt, &id, Some(&own), None, false);
        let completed: Changes = vec![
            ("state", Some(ItemState::Completed.into())),
            ("eligibleVideo", Some(json!(false))),
            ("outputPath", Some(json!(result.final_path))),
            ("outputBytes", Some(json!(result.output_bytes))),
            ("resultCode", Some(json!(if cleanup.pending.is_empty() { codes.1 } else { "completed-cleanup-pending" }))),
            ("ownedPaths", Some(if cleanup.cleaned { json!({}) } else { Value::Object(own.paths.clone()) })),
            ("ownedArtifacts", Some(if cleanup.cleaned { json!({}) } else { Value::Object(own.arts.clone()) })),
        ];
        self.update(rt, |s| {
            let finished = merge(&s.item(&id).unwrap_or(Value::Null), &completed);
            let counters = contracts::add_completed_file(s.manifest.get("counters").unwrap_or(&Value::Null), &finished);
            let items = with_clip(&s.manifest, &id, finished);
            Some(Patch::new().state(JobState::Waiting).set("activeItemId", Value::Null).set("ownedPaths", Value::Null).set("ownedArtifacts", Value::Null).set("publicationArtifact", Value::Null).set("counters", counters).clips(items))
        })?;
        Ok(())
    }

    fn keep_original_when_no_savings(&self, rt: &Arc<Runtime>, item: &Value, lane: Option<&lanes::Lane>) -> SResult<()> {
        match self.process_video(rt, item, lane) {
            Err(e) if e.is("KEEP_ORIGINAL") && Self::ownership_for(rt, item["id"].as_str().unwrap()).map_or(true, |o| o.paths.is_empty()) => {
                let current = rt.lock().item(item["id"].as_str().unwrap()).unwrap_or_else(|| item.clone());
                self.process_asset(rt, &current, ("no-savings", "no-savings"))
            }
            other => other,
        }
    }

    /// processVideo: network waits around processVideoOnce
    fn process_video(&self, rt: &Arc<Runtime>, item: &Value, lane: Option<&lanes::Lane>) -> SResult<()> {
        let id = item["id"].as_str().unwrap().to_string();
        let mut quick = 0;
        loop {
            if rt.lock().stopped() {
                return Err(service_error("CANCELLED"));
            }
            let current = rt.lock().item(&id).unwrap_or_else(|| item.clone());
            match self.process_video_once(rt, &current, lane) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if !Self::is_retryable_network(&e) {
                        return Err(e);
                    }
                    let affected = e.path.clone().unwrap_or_else(|| item["sourcePath"].as_str().unwrap_or("").to_string());
                    if Self::ownership_for(rt, &id).is_some_and(|o| !o.paths.is_empty()) && !self.reconcile_item_ownership(rt, &id, Self::ownership_for(rt, &id), false)? {
                        return Err(service_error("OWNED_CLEANUP_FAILED"));
                    }
                    let probe = e.network_probe_path.clone().unwrap_or(affected);
                    if self.wait_for_network(rt, &probe, true, Some(&id), e.path_role.as_deref(), None, None)? {
                        quick = 0;
                        continue;
                    }
                    if !self.path_present(rt, item["sourcePath"].as_str().unwrap_or("")) {
                        return Err(service_error("SOURCE_MISSING"));
                    }
                    quick += 1;
                    if quick > QUICK_RETRY_LIMIT {
                        return Err(e);
                    }
                }
            }
        }
    }

    fn compose_into(rt: &Runtime, id: &str, incoming: &Own) {
        let base = Self::ownership_for(rt, id).unwrap_or_default();
        Self::set_ownership(rt, id, Some(compose(&base, &incoming.to_value(), &[])));
    }

    /// processVideoOnceChecked
    fn process_video_once(&self, rt: &Arc<Runtime>, item_v: &Value, lane: Option<&lanes::Lane>) -> SResult<()> {
        let mut item = Item_ { v: item_v.clone() };
        let id = item.s("id");
        let signal = rt.signal();
        let mut timing = Timing::new();
        let separate = rt.manifest().config()["outputMode"] != "replace";
        if super::already_at_destination(rt.manifest().config(), &item.v) {
            return self.skip_already_there(rt, &id);
        }
        let source_path = item.s("sourcePath");
        let t = mark();
        let (mut place, mut ready) = self.take_place(rt, &id, lane, false)?;
        t.add("clip 1 wait for a place to prepare");
        let placed = mark();
        self.note_waiting(rt);
        match std::fs::metadata(&source_path) {
            // a clip that was still being copied when the scan found it: its size is the one
            // it has now (bitrates, space and savings are worked out from it)
            Ok(st) if st.is_file() && st.len() != item.n("sourceBytes") => {
                let (size, mtime) = (json!(st.len()), super::super::jobstore::normalize::num(super::super::jobstore::mtime_ms(&st)));
                self.item_patch(rt, &id, vec![("sourceBytes", Some(size.clone())), ("mtimeMs", Some(mtime.clone()))], vec![])?;
                item.v["sourceBytes"] = size;
                item.v["mtimeMs"] = mtime;
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(lost) = lost_source(&e, &source_path) {
                    return Err(lost);
                }
            }
        }
        // (protected since it was found, or queued by an earlier version)
        if self.protected_now(rt, &item.v)? {
            return self.skip_as(rt, &id, super::PROTECTED_RESULT);
        }
        let inspected = match self.0.o.tools.inspect_video(&source_path, &signal).map_err(|e| self.or_source_lost(rt, Fail::from(e), &source_path)) {
            Ok(i) => i,
            Err(e) => match self.beyond_repair(&e, &source_path).filter(|_| !separate) {
                Some(code) => return self.skip_as(rt, &id, code),
                None => return Err(e),
            },
        };
        timing.mark("inspect");
        if inspected.codec == "h265" || inspected.codec == "av1" {
            // its header could not tell: remembered now, the next run skips it
            if let Some(index) = &self.0.o.converted_index {
                index.add(&item.v, &inspected.codec);
            }
            // (copied as it is, or the separate folder would miss it without a word)
            if separate {
                // (its copy waits its turn to be saved, and one that has that turn may wait for a place)
                drop(place);
                drop(ready);
                return self.process_asset(rt, &item.v, ("already-converted", "copied"));
            }
            self.item_patch(rt, &id, vec![("state", Some(ItemState::Skipped.into())), ("eligibleVideo", Some(json!(false))), ("resultCode", Some(json!("already-converted")))], vec![("state", JobState::Waiting.into()), ("activeItemId", Value::Null)])?;
            return Ok(());
        }
        if inspected.codec != "h264" {
            return Err(service_error("UNSUPPORTED_CODEC"));
        }
        // (said before the encode, not after it: the copy could not be saved beside the original)
        if !separate {
            if let Some(dir) = Path::new(&source_path).parent() {
                let probe = rt.lock().writes_refused;
                if staging::refuses_writes(dir) || (probe && staging::refuses_a_write_test(dir)) {
                    return Err(service_error(staging::READ_ONLY));
                }
            }
        }
        let (mode, hold) = loop {
            let beside = (!separate).then(|| self.0.o.staging.free_beside(&source_path));
            let full = match self.source_mode(rt, &item, beside)? {
                Ok(found) => break found,
                Err(full) => full,
            };
            // (nothing is held while it waits: what the others need to end may be just that)
            self.0.feed.no_room(rt.manifest().id(), full);
            drop(place);
            drop(ready);
            (place, ready) = self.take_place(rt, &id, lane, true)?;
        };
        let step = if mode == "staging" { JobState::Staging } else { JobState::Waiting };
        self.item_patch(rt, &id, vec![("state", Some(ItemState::Processing.into())), ("eligibleVideo", Some(json!(true)))], vec![("state", step.into()), ("activeItemId", json!(id))])?;
        let (source, staged_own, expected) = {
            let t = mark();
            let _read = self.take_read_slot(rt)?;
            t.add("clip 2a wait for a read slot");
            self.video_source(rt, &item, mode).map_err(|e| self.or_source_lost(rt, e, &source_path))?
        };
        hold.copied();
        drop(place);
        placed.add("clip 2 place held");
        timing.mark("source");
        let taken = item.n("sourceBytes");
        let r = match expected.as_ref().filter(|a| a.size != taken) {
            Some(a) => Err(Fail { detail: Some(format!("source-size: {} bytes read != size {taken} (stat): still being copied", a.size)), ..Fail::code("SOURCE_CHANGED") }),
            None => self.convert(rt, &item, &source, staged_own.as_ref(), expected.as_ref(), &inspected, &mut timing, lane, ready, &hold),
        };
        if let Err(e) = r {
            // (one left as it is only now, its encode done: with everything made for it)
            let made = if e.is(LEFT_AS_IT_IS) { Self::ownership_for(rt, &id).filter(|o| !o.paths.is_empty()) } else { None }.or(staged_own);
            let cleanup = self.cleanup_ownership(rt, &id, made.as_ref(), None, false);
            if !cleanup.cleaned {
                if let Some(o) = &made {
                    Self::compose_into(rt, &id, o);
                }
            } else if let Some(why) = e.detail.as_deref().filter(|_| e.is(LEFT_AS_IT_IS)) {
                // (the staged copy is gone: the record no longer names it)
                self.item_patch(rt, &id, vec![("ownedPaths", Some(json!({}))), ("ownedArtifacts", Some(json!({}))), ("publicationArtifact", None)], vec![("ownedPaths", json!({})), ("ownedArtifacts", json!({})), ("publicationArtifact", Value::Null), ("replacementPhase", Value::Null)])?;
                return self.skip_as(rt, &id, why);
            }
            return Err(e);
        }
        Ok(())
    }

    /// The result of an original no encode can replace, by what reading it failed with: it is left
    /// as it is and is no failure of the job. None: another failure, or a file still being written.
    fn beyond_repair(&self, e: &Fail, source: &str) -> Option<&'static str> {
        let code = e.code.as_deref()?;
        if code == super::super::timeline::OTHER_TRACKS {
            return Some(super::EXTRA_TRACK_RESULT);
        }
        if !["VIDEO_INSPECTION_FAILED", "SOURCE_DAMAGED", "SOURCE_TIMING_UNSUPPORTED", "INVALID_H264", "INVALID_MP4"].contains(&code) {
            return None;
        }
        let st = std::fs::metadata(source).ok()?;
        if ((self.0.o.now)() as f64 - super::super::jobstore::mtime_ms(&st)).abs() < super::SETTLED_MS {
            return None;
        }
        if code == "SOURCE_TIMING_UNSUPPORTED" {
            return Some(super::TIMING_RESULT);
        }
        match crate::footage::integrity::check_file(Path::new(source)) {
            Ok(Some(problem)) => Some(if ["empty", "cut off", "no index"].iter().any(|p| problem.starts_with(p)) { super::CUT_OFF_RESULT } else { super::DAMAGED_RESULT }),
            // (ffprobe can fail for other reasons: only a file that is seen to be broken)
            Ok(None) if code != "VIDEO_INSPECTION_FAILED" => Some(super::DAMAGED_RESULT),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn convert(&self, rt: &Arc<Runtime>, item: &Item_, source: &str, staged_own: Option<&Own>, expected: Option<&SourceAuthority>, inspected: &tools::Inspected, timing: &mut Timing, lane: Option<&lanes::Lane>, ready: feed::Ready, hold: &room::Hold) -> SResult<()> {
        let mut ready = Some(ready);
        let id = item.s("id");
        let signal = rt.signal();
        let m = rt.manifest();
        let config = m.config.clone();
        let config = config.value();
        drop(m);
        // (told apart here: what is made of the original later can be broken too, with the same codes)
        let timeline = self.0.o.tools.read_timeline(source, &signal).map_err(Fail::from).map_err(|e| {
            let left = if config["outputMode"] == "replace" { self.beyond_repair(&e, &item.s("sourcePath")) } else { None };
            match left {
                Some(why) => left_as_it_is(why),
                None if e.is("INVALID_MP4") || e.is("INVALID_H264") => Fail::code("SOURCE_DAMAGED"),
                None => e,
            }
        })?;
        // (the encode takes the pictures alone: what else the original has would go with it)
        if timeline.other_tracks && config["outputMode"] == "replace" {
            return Err(left_as_it_is(super::EXTRA_TRACK_RESULT));
        }
        timing.mark("timeline");
        let hold_frames = super::super::lead_in::hold_frames(Some(&timeline.lead_in)) as i64;
        // the original's zero-length frames, left out by the encode
        let drop_frames = super::super::lead_in::filtered_frames(Some(&timeline.lead_in), Some(&timeline.undecodable));
        // (which frames are shown was seen of this server's CPU decoder: it is that one's to decode)
        let seen = timeline.undecodable.seen_skipped.is_some();
        let codec = config["codec"].as_str().unwrap_or("h265").to_string();
        let profile_id = config["profileId"].as_str().unwrap_or("").to_string();
        let custom = profile_id == "custom";
        let mut quality: Option<String> = if profile_id == "quality" { config["qualityLevel"].as_str().map(str::to_string) } else { None };
        // Smallest (CPU only): libx265 here, peaks at 60% of this clip's own average
        // bitrate. A clip given back the original's timing keeps its frame order.
        let cpu_only = profile_id == contracts::SMALLEST_PROFILE_ID;
        let smallest = cpu_only.then(|| planner::Smallest { maxrate: contracts::smallest_maxrate(item.n("sourceBytes") as f64, inspected.duration_seconds) });
        let keep_order = cpu_only && super::super::lead_in::source_timing_for(Some(&timeline.lead_in), Some(&timeline.undecodable)).is_some();
        let no_target = !contracts::has_size_target(&profile_id);
        let target_bytes = if no_target { None } else { Some(contracts::target_output_bytes(item.n("sourceBytes"), &profile_id)) };
        let initial = |target: f64| planner::calculate_initial_bitrate(&codec, target, inspected.duration_seconds, 0.0, 0.0).map(|b| b as f64).map_err(|_| service_error("INVALID_BITRATE"));
        let mut bitrate: Option<f64> = if quality.is_some() || cpu_only {
            None
        } else if custom {
            Some(config["bitrateKbps"].as_f64().unwrap_or(0.0) * 1000.0)
        } else {
            Some(initial(target_bytes.unwrap_or(0.0))?)
        };
        // a node that was offline when this worker got its lane has no encoder in it: looked up
        // again for each clip, so the node is used once it is back
        let mut lane_now = lane.cloned();
        let mut node_delay = self.0.o.backoff_initial_ms;
        if let Some(l) = lane_now.as_mut().filter(|l| !cpu_only && drop_frames.is_empty() && !seen && l.id.starts_with("node:")) {
            let able = |d: &Value| d["encoders"][codec.as_str()].as_str().is_some_and(|e| !e.is_empty());
            // (there, and it has not tested that device yet: it does that as soon as it is asked)
            let untested = |d: &Value| d["online"] != json!(false) && not_tested(d, &codec);
            let mut testing: Option<Instant> = None;
            let mut test_delay = self.0.o.backoff_initial_ms;
            let mut unlisted = 0u32;
            while !able(&l.device) {
                match self.0.o.resolve_device.as_ref().and_then(|f| f(&l.id)) {
                    Some(d) => {
                        l.device = d;
                        unlisted = 0;
                        rt.lock().gone_nodes.remove(&l.id);
                    }
                    None => unlisted += 1,
                }
                if unlisted == 0 && untested(&l.device) && rt.lock().own_lanes_off() && testing.get_or_insert_with(Instant::now).elapsed() < Duration::from_millis(self.0.o.node_test_wait_ms) {
                    self.wait_for_node(rt, l, &mut test_delay, false)?;
                    continue;
                }
                if able(&l.device) || (unlisted == 0 && l.device["online"] != json!(false)) || !rt.lock().own_lanes_off() {
                    break;
                }
                // (a node that was removed never comes back; the nodes are also not listed for a
                // moment while manager.db cannot be read)
                if unlisted > 0 {
                    let mut s = rt.lock();
                    if unlisted > NODE_GONE_LOOKS || s.gone_nodes.contains(&l.id) {
                        s.gone_nodes.insert(l.id.clone());
                        break;
                    }
                }
                self.wait_for_node(rt, l, &mut node_delay, true)?;
            }
            // only nodes convert this job, and this one's GPU cannot encode it: its CPU does (as
            // this server's CPU does for its own GPUs)
            if !able(&l.device) && unlisted == 0 && l.device["online"] != json!(false) && rt.lock().own_lanes_off() {
                if let Some(e) = l.device["cpuFallback"][codec.as_str()].as_str().filter(|e| !e.is_empty()).map(str::to_string) {
                    super::super::say::warn_each("node-cpu", format!("[CONVERTER] {} cannot encode {} now: its CPU encodes the clips instead ({e})", l.device["name"].as_str().unwrap_or(&l.id), if codec == "h265" { "H.265" } else { "AV1" }));
                    l.device["encoders"] = json!({ codec.as_str(): e });
                }
            }
        }
        let lane = lane_now.as_ref();
        let mut selected: Selected = match lane {
            _ if cpu_only => self.0.o.tools.select_cpu_fallback(&codec),
            Some(l) => self.0.o.tools.select_for(&codec, &super::super::devices::device_of(&l.device)),
            None => self.0.o.tools.select(&codec),
        }
        .map_err(Fail::from)?;
        // a node is not told which pictures to leave out: such a clip is encoded here
        if (seen || !drop_frames.is_empty()) && selected.remote {
            selected = self.local_encoder(&codec, cpu_only)?;
        }
        // set once a node gave the clip back (or its lane landed here because
        // the node has no encoder for the codec): its encodes here wait their turn
        let mut from_node = lane.is_some_and(|l| l.id.starts_with("node:")) && !selected.remote;
        if from_node && rt.lock().own_lanes_off() {
            // (another node does it, or may once it is back: the clip waits for that one. Not one that
            // no node is given)
            if let Some(l) = lane.filter(|l| !seen && drop_frames.is_empty() && self.another_lane_may(rt, l)) {
                super::super::say::warn_each("node-unable", format!("[CONVERTER] {} cannot encode {} now: its clips are left to the other nodes", l.device["name"].as_str().unwrap_or(&l.id), if codec == "h265" { "H.265" } else { "AV1" }));
                if not_tested(&l.device, &codec) {
                    // (else it would take the same clip again, and wait as long once more)
                    rt.lock().test_overdue.insert(l.id.clone());
                }
                return Err(service_error("NODE_WITHDRAWN"));
            }
            return Err(service_error("NODE_NO_ENCODER"));
        }
        if from_node {
            // (on this server's GPU when it has one, as a clip a node gave back)
            selected = self.local_encoder(&codec, cpu_only)?;
        }
        let mut used_cpu_fallback = !selected.hardware;
        let mut check: Option<(Option<CheckSlot>, room::Check)> = None;
        let mut timeline = super::super::timeline::Kept::Whole(timeline);
        let zero_copy = hold_frames == 0 && drop_frames.is_empty();
        let mut tiers = if seen { vec![] } else { self.encode_decode_tiers(&selected, zero_copy) };
        let mut failed_tiers: Vec<String> = vec![];
        let mut tier_retry = false;
        if selected.hardware && !no_target {
            bitrate = bitrate.map(|b| (tools::bitrate_floor(&codec) as f64).max((b * 0.93).floor()));
        }
        let mut size_retry = 0i64;
        let mut under_source = 0usize;
        let mut attempts = rt.lock().item(&id).and_then(|i| i["attempts"].as_i64()).unwrap_or(0);
        let mut latest: Option<Own> = staged_own.cloned();
        // (a front camera's encode takes the most memory; the others' are planned smaller)
        let front = item.s("camera") == "front";
        // encodes again after an out-of-memory kill (or another SIGKILL): kept here, not an attempt
        let mut killed_retries = 0u32;
        // (what the original was when it was read here: with the first record of its encode. One copied
        // to the temp disk has it in the record of the copy)
        let mut read_now = expected.filter(|_| staged_own.is_none());
        'encode: while !rt.lock().stopped() {
            rt.lock().finishing.remove(&id);
            // a slower decode tier with the same encoder is not a new attempt
            if !tier_retry {
                attempts += 1;
            }
            tier_retry = false;
            attempts = attempts.min(MAX_RECORDED_ATTEMPTS);
            let mut begins: Changes = vec![("attempts", Some(json!(attempts))), ("encoder", Some(json!(selected.codec)))];
            if let Some(a) = read_now.take() {
                begins.push(("expectedSource", Some(authority_value(a))));
            }
            let job = vec![("state", JobState::Encoding.into()), ("activeItemId", json!(id))];
            // its node's row was set to Off while the clip was being read: back to the queue
            if selected.remote && lane.is_some_and(|l| rt.lock().lane_limit(&Some(l.id.clone())) == 0) {
                self.item_patch(rt, &id, begins, job)?;
                return Err(service_error("NODE_WITHDRAWN"));
            }
            // (written with the name of the encode's file, before there is one)
            let persist = self.persistence_with(rt, &id, false, Some((begins, job)));
            let mut op = self.op(rt, &id, &signal, &persist);
            op.extension = Some(".mp4".into());
            let reserved = self.0.o.staging.reserve_encode_output(&op).map_err(Fail::from)?;
            let reserved_own = Own::from_typed(&reserved.owned_paths, &reserved.owned_artifacts);
            latest = Some(reserved_own.clone());
            Self::compose_into(rt, &id, &reserved_own);
            let duration_us = {
                let d = contracts::js_round(inspected.duration_seconds * 1_000_000.0) as i64;
                if d != 0 { Some(d) } else { None }
            };
            let used_tier = tiers.first().cloned();
            let fallback = if from_node { Some(self.take_fallback_slot(rt)?) } else { None };
            // a CPU encoder whose memory grows with the CPUs: at most as many at once as fit
            // (keyed by the encoder chosen now: a GPU lane's clip can fall back to the CPU)
            let cpu_class = if selected.hardware || selected.remote { None } else { cpu_gate::CpuClass::of(&selected.codec) };
            let ticket = match cpu_class {
                Some(c) => Some(self.take_cpu_slot(rt, c, front)?),
                None => None,
            };
            let node_why = std::cell::RefCell::new(None);
            let node_encoder = std::cell::RefCell::new(None);
            let node_cpu_too = selected.remote && rt.lock().own_lanes_off();
            hold.encodes();
            // (it can wait at the node for long, as one of thousands)
            if selected.remote {
                timeline = timeline.packed();
            }
            let encoded = self.run_child(rt, &id, &EncodeRequest { source, target: &reserved.path, codec: &codec, encoder: &selected, bitrate, quality: quality.as_deref(), duration_us, hold_frames, drop_frames: &drop_frames, smallest, keep_order, decode: used_tier.as_ref().map(|t| t.1.as_slice()), lane_id: lane.map(|l| l.id.as_str()), ticket: ticket.as_ref(), node_why: &node_why, node_cpu_too, node_encoder: &node_encoder });
            // (its lane has a clip fewer ready)
            drop(ready.take());
            let running_at_end = ticket.as_ref().map_or(0.0, |t| t.running_now());
            drop(ticket);
            drop(fallback);
            hold.encoded();
            timing.mark("encode");
            if let Err(code) = encoded {
                let settle = if code == "cancelled" { timeout_flag() } else { rt.signal() };
                let mut failed_own = reserved_own.clone();
                // (an encode that ended before it wrote anything has no file to look at)
                let written = std::fs::symlink_metadata(&reserved.path).is_ok();
                let mut op = self.op(rt, &id, &settle, &persist);
                op.owned_paths = reserved.owned_paths.clone();
                op.owned_artifacts = reserved.owned_artifacts.clone();
                if let Some(a) = written.then(|| self.0.o.staging.adopt_encode_output(&op)).and_then(Result::ok) {
                    failed_own = Own::from_typed(&a.owned_paths, &a.owned_artifacts);
                    latest = Some(failed_own.clone());
                    Self::compose_into(rt, &id, &failed_own);
                }
                let cleanup = self.cleanup_ownership(rt, &id, Some(&failed_own), Some(settle.clone()), false);
                if !cleanup.cleaned {
                    Self::compose_into(rt, &id, &failed_own);
                    return Err(service_error("OWNED_CLEANUP_FAILED"));
                }
                if code == "cancelled" {
                    return Err(service_error("CANCELLED"));
                }
                // taken back from a node's queue: queued here again (see failItem)
                if code == "withdrawn" {
                    return Err(service_error("NODE_WITHDRAWN"));
                }
                // killed for lack of memory (or by another SIGKILL): not this encoder's fault, so
                // the same encoder and decode run it again once there is memory for it
                if code == "out-of-memory" || code == "encoder-killed" {
                    let oom = code == "out-of-memory";
                    if oom {
                        self.0.cpu_gate.note_oom(cpu_class, running_at_end);
                    }
                    self.after_kill(rt, item, oom, &mut killed_retries, cpu_class)?;
                    tier_retry = true;
                    continue;
                }
                // the share dropped under the encode: the job waits for it, no encoder is at fault
                if let Some(lost) = self.source_lost(rt, source) {
                    return Err(lost);
                }
                // only nodes convert this job, and this one cannot be reached: the clip waits
                // for it, then goes there again (not a new attempt)
                // (or it only waited there, for long: the same, but the node is not away)
                let waited = code == "node-waited";
                // (or it was restarted and does not know the clip any more, but it is there: any node
                // of the job takes the clip, this one too)
                let forgot = code == "node-forgot";
                if let Some(l) = lane.filter(|_| selected.remote && (code == "node-unreachable" || code == "node-lost" || forgot || waited)) {
                    let losses = {
                        let mut s = rt.lock();
                        if !forgot {
                            s.nodes_left.insert(contracts::node_key_of(&l.id).unwrap_or(&l.id).to_string(), Instant::now());
                        }
                        let n = s.node_losses.entry(id.clone()).or_insert(0);
                        *n += u32::from(code != "node-unreachable");
                        *n
                    };
                    // another node of the job can take it: back to the queue, whether or not this
                    // server converts too. (Counted for the clip: one that brings nodes down
                    // does not go round them all)
                    if losses <= NODE_LOST_RETRIES && (forgot || self.another_node_converts(rt, l)) {
                        return Err(service_error("NODE_WITHDRAWN"));
                    }
                    if losses <= NODE_LOST_RETRIES && rt.lock().own_lanes_off() {
                        self.wait_for_node(rt, l, &mut node_delay, !waited)?;
                        tier_retry = true;
                        continue;
                    }
                    // (Retry failed begins again)
                    rt.lock().node_losses.remove(&id);
                }
                // the same GPU encoder with a slower decode before giving up on it
                if let Some(t) = used_tier {
                    failed_tiers.push(t.0);
                    tiers.remove(0);
                    tier_retry = true;
                    continue;
                }
                // a node that failed: this server's own encoder takes the clip, then the CPU
                if selected.remote {
                    if rt.lock().own_lanes_off() {
                        // (sent before this server was set to Off: once more, for the node's CPU)
                        let find = self.0.o.resolve_device.as_ref().filter(|_| !node_cpu_too);
                        if lane.and_then(|l| find?(&l.id)).is_some_and(|d| d["cpuFallback"][codec.as_str()].as_str().is_some_and(|e| !e.is_empty())) {
                            tier_retry = true;
                            continue;
                        }
                        let why = node_why.take().filter(|w| !w.is_empty()).unwrap_or_else(|| super::NODE_GAVE_NO_REASON.to_string());
                        return Err(Fail { detail: Some(why), ..service_error("NODE_ENCODE_FAILED") });
                    }
                    from_node = true;
                    selected = self.local_encoder(&codec, cpu_only)?;
                    tiers = if seen { vec![] } else { self.encode_decode_tiers(&selected, zero_copy) };
                    used_cpu_fallback = !selected.hardware;
                    continue;
                }
                if selected.hardware && !used_cpu_fallback {
                    selected = self.0.o.tools.select_cpu_fallback(&codec).map_err(Fail::from)?;
                    used_cpu_fallback = true;
                    continue;
                }
                return Err(service_error("ENCODER_FAILED"));
            }
            rt.lock().finishing.insert(id.clone());
            self.note_waiting(rt);
            self.mark_broken_tiers(&selected, &mut failed_tiers);
            // (not the encoder planned: what the clip is kept as converted with)
            if let Some(e) = node_encoder.take() {
                let on_cpu = |e: &str| cpu_gate::CpuClass::of(e).is_some();
                if on_cpu(&e) && !on_cpu(&selected.codec) {
                    super::super::say::warn_each("node-cpu", format!("[CONVERTER] {}: its GPU could not encode {:?}, its CPU did ({e})", selected.device.as_ref().and_then(|d| d.name.as_deref()).unwrap_or("A node"), item.s("relativePath")));
                }
                selected.codec = e;
            }
            if let Some(t) = &used_tier {
                self.note_tier_ok(&t.0);
            }
            let mut op = self.op(rt, &id, &signal, &persist);
            op.owned_paths = reserved.owned_paths.clone();
            op.owned_artifacts = reserved.owned_artifacts.clone();
            let adopted = self.0.o.staging.adopt_encode_output(&op).map_err(Fail::from)?;
            let mut adopted_own = Own::from_typed(&adopted.owned_paths, &adopted.owned_artifacts);
            latest = Some(adopted_own.clone());
            Self::compose_into(rt, &id, &adopted_own);
            // (a clip of a node is this server's work from here on: only as many at once as it is
            // good for, whichever nodes they are from)
            let node_id = selected.device.as_ref().map(|d| d.id.clone()).unwrap_or_default();
            let trusted = selected.remote && self.0.o.remote_nodes.as_ref().is_some_and(|n| n.trusted(&node_id));
            self.item_patch(rt, &id, vec![], vec![("state", JobState::WritingTelemetry.into()), ("activeItemId", json!(id))])?;
            if selected.remote {
                check = Some(self.take_check_slot(rt, lane, !trusted)?);
                timing.mark("checkWait");
            }
            let known = timeline.open();
            if let Err(e) = self.0.o.tools.write_telemetry(&codec, &reserved.path, &known, &signal) {
                let mut op = self.op(rt, &id, &signal, &persist);
                op.owned_paths = adopted_own.paths_typed();
                op.owned_artifacts = adopted_own.arts_typed();
                if let Ok(a) = self.0.o.staging.adopt_encode_output(&op) {
                    adopted_own = Own::from_typed(&a.owned_paths, &a.owned_artifacts);
                    Self::compose_into(rt, &id, &adopted_own);
                }
                let _ = latest;
                return Err(Fail::from(e));
            }
            let mut op = self.op(rt, &id, &signal, &persist);
            op.owned_paths = adopted_own.paths_typed();
            op.owned_artifacts = adopted_own.arts_typed();
            let adopted = self.0.o.staging.adopt_encode_output(&op).map_err(Fail::from)?;
            adopted_own = Own::from_typed(&adopted.owned_paths, &adopted.owned_artifacts);
            latest = Some(adopted_own.clone());
            Self::compose_into(rt, &id, &adopted_own);
            timing.mark("metadata");
            self.item_patch(rt, &id, vec![], vec![("state", JobState::Verifying.into()), ("activeItemId", json!(id))])?;
            // Encoded on another server: its pictures must match the original's
            // before anything else is checked or saved (unless the node is trusted)
            if selected.remote && !trusted {
                let same = match &self.0.o.compare_picture {
                    Some(f) => f(source, &adopted.path, &signal, Some(inspected.duration_seconds)),
                    None => json!({ "ok": false, "reason": "no-picture-check" }),
                };
                timing.mark("picture");
                if rt.aborted() || rt.lock().stopped() {
                    return Err(service_error("CANCELLED"));
                }
                if same["ok"] != true {
                    let here = !rt.lock().own_lanes_off();
                    let shown = selected.device.as_ref().and_then(|d| d.name.clone()).unwrap_or_else(|| "a node".into());
                    super::super::say::warn_each("not-its-pictures", format!("[CONVERTER] The encode from {shown} does not show the original's pictures; {}: {:?} {}", if here { "encoding it on this server instead" } else { "not encoded here (this server is set to Off)" }, item.s("relativePath"), same.to_string().chars().take(200).collect::<String>()));
                    let cleanup = self.cleanup_ownership(rt, &id, Some(&adopted_own), None, false);
                    if !cleanup.cleaned {
                        Self::compose_into(rt, &id, &adopted_own);
                        return Err(service_error("OWNED_CLEANUP_FAILED"));
                    }
                    if let Some(lost) = self.source_lost(rt, source) {
                        return Err(lost);
                    }
                    if !here {
                        return Err(service_error("NODE_PICTURE_MISMATCH"));
                    }
                    from_node = true;
                    drop(check.take());
                    selected = self.local_encoder(&codec, cpu_only)?;
                    tiers = if seen { vec![] } else { self.encode_decode_tiers(&selected, zero_copy) };
                    used_cpu_fallback = !selected.hardware;
                    continue;
                }
            }
            // a clip whose shown frames were seen, not known: its pictures are compared as well
            if seen {
                let same = match &self.0.o.compare_picture_cpu {
                    Some(compare) => compare(source, &adopted.path, &signal, Some(inspected.duration_seconds)),
                    None => json!({ "ok": false, "reason": "no-picture-check" }),
                };
                timing.mark("picture");
                if rt.aborted() || rt.lock().stopped() {
                    return Err(service_error("CANCELLED"));
                }
                if same["ok"] != true {
                    super::super::say::warn_each("not-its-pictures", format!("[CONVERTER] The encode does not show the original's pictures: {:?} {}", item.s("relativePath"), same.to_string().chars().take(200).collect::<String>()));
                    let cleanup = self.cleanup_ownership(rt, &id, Some(&adopted_own), None, false);
                    if !cleanup.cleaned {
                        Self::compose_into(rt, &id, &adopted_own);
                        return Err(service_error("OWNED_CLEANUP_FAILED"));
                    }
                    if let Some(lost) = self.source_lost(rt, source) {
                        return Err(lost);
                    }
                    // (the check itself did not run through: tried again, as any failure is)
                    if same["reason"] == "decode-failed" {
                        return Err(service_error("PICTURE_CHECK_FAILED"));
                    }
                    return Err(if config["outputMode"] == "replace" { left_as_it_is(super::TIMING_RESULT) } else { service_error("SOURCE_TIMING_UNSUPPORTED") });
                }
            }
            let verify_mode = contracts::effective_verify_mode(config["verifyMode"].as_str(), config["outputMode"].as_str());
            let verify_accel = if verify_mode == "full" { self.verify_decode_accel(&selected) } else { None };
            let verified_key = Self::decode_key(&selected);
            let me = self.clone();
            let oom_before_verify = (self.0.o.oom_kills)();
            let verdict = self.0.o.tools.verify(&tools::VerifyRequest {
                source,
                candidate: &adopted.path,
                codec: &codec,
                profile_id: &profile_id,
                timeline: &known,
                source_duration_us: duration_us.map(|d| d as f64),
                verify_mode,
                keep_off_target: config.get("keepOffTarget") == Some(&json!(true)),
                allow_larger: no_target && config.get("keepLarger") == Some(&json!(true)) && under_source >= UNDER_SOURCE_SHARES.len(),
                cancel: signal.clone(),
                decode_accel: verify_accel.unwrap_or_default(),
                on_decode_accel_fallback: Some(Arc::new(move || me.note_verify_fallback(&verified_key))),
            });
            timing.mark("verify");
            drop(known);
            drop(check.take());
            let details = verdict.details.clone();
            if verdict.ok && details.get("larger") == Some(&json!(true)) {
                super::super::say::info_each("kept-larger", format!("[CONVERTER] Kept although larger (option on): {:?} {} bytes larger than the original", item.s("relativePath"), details["largerBytes"]));
            }
            if verdict.ok && details.get("offTarget") == Some(&json!(true)) {
                let retry = planner::decide_size_retry(size_retry, Some("profile-size"), &codec, &selected.codec, bitrate.unwrap_or(0.0), verdict.output_bytes.unwrap_or(0) as f64, target_bytes.unwrap_or(0.0)).unwrap_or((false, None));
                if retry.0 {
                    let cleanup = self.cleanup_ownership(rt, &id, Some(&adopted_own), None, false);
                    if !cleanup.cleaned {
                        Self::compose_into(rt, &id, &adopted_own);
                        return Err(Fail { code: Some("profile-size".into()), retryable: true, ..Default::default() });
                    }
                    size_retry += 1;
                    bitrate = retry.1.map(|b| b as f64);
                    continue;
                }
                super::super::say::info_each("off-target", format!("[CONVERTER] Kept off its size target (option on): {:?} {}% smaller, target {}%", item.s("relativePath"), details["offTargetSavedPercent"], details["offTargetTargetPercent"]));
            }
            if !verdict.ok {
                // a check's ffmpeg or ffprobe ended by a signal (no exit status) while the
                // OOM-kill counters rose: killed for lack of memory, not a bad encode
                let verify_oom = details.to_string().contains("invalid-runner-result") && matches!((oom_before_verify, (self.0.o.oom_kills)()), (Some(b), Some(a)) if a > b);
                // (bigger than the original is a size target missed as well, and by more: asked again by how
                // much it was missed, of the same encoder)
                let missed = if !no_target && verdict.reason == Some("not-smaller") { Some("profile-size") } else { verdict.reason };
                let retry = planner::decide_size_retry(size_retry, missed, &codec, &selected.codec, bitrate.unwrap_or(0.0), verdict.output_bytes.unwrap_or(0) as f64, target_bytes.unwrap_or(0.0)).unwrap_or((false, None));
                let cleanup = self.cleanup_ownership(rt, &id, Some(&adopted_own), None, false);
                if !cleanup.cleaned {
                    Self::compose_into(rt, &id, &adopted_own);
                    let detail = (verdict.reason == Some(super::super::verifier::reasons::SOURCE_CHANGED)).then(|| verify_source_detail(&details));
                    return Err(Fail { code: Some(verdict.reason.unwrap_or("VERIFICATION_FAILED").into()), retryable: verdict.retryable, detail, ..Default::default() });
                }
                if let Some(lost) = self.source_lost(rt, source) {
                    return Err(lost);
                }
                if verify_oom && !rt.aborted() && !rt.lock().stopped() {
                    self.0.cpu_gate.note_oom(None, 0.0);
                    self.after_kill(rt, item, true, &mut killed_retries, None)?;
                    tier_retry = true;
                    continue;
                }
                if retry.0 {
                    size_retry += 1;
                    bitrate = retry.1.map(|b| b as f64);
                    continue;
                }
                if verdict.reason == Some("not-smaller") {
                    // (a size target counts from what it asked for: only less than that is another try)
                    let asked = bitrate.filter(|_| !no_target);
                    while under_source < UNDER_SOURCE_SHARES.len() {
                        let share = UNDER_SOURCE_SHARES[under_source];
                        under_source += 1;
                        let mut b = initial((item.n("sourceBytes") as f64 * share).floor())?;
                        if selected.hardware {
                            b = (tools::bitrate_floor(&codec) as f64).max((b * 0.93).floor());
                        }
                        if asked.is_none_or(|a| b < a) {
                            quality = None;
                            bitrate = Some(b);
                            continue 'encode;
                        }
                    }
                    return Err(service_error("KEEP_ORIGINAL"));
                }
                // a node's encode that does not verify: encoded here instead
                if selected.remote && !rt.lock().own_lanes_off() {
                    let shown = selected.device.as_ref().and_then(|d| d.name.clone()).unwrap_or_else(|| "a node".into());
                    super::super::say::warn_each("node-not-verified", format!("[CONVERTER] The encode from {shown} did not verify ({}); encoding it on this server instead: {:?} {}", verdict.reason.unwrap_or("unknown"), item.s("relativePath"), details.to_string().chars().take(300).collect::<String>()));
                    from_node = true;
                    selected = self.local_encoder(&codec, cpu_only)?;
                    tiers = if seen { vec![] } else { self.encode_decode_tiers(&selected, zero_copy) };
                    used_cpu_fallback = !selected.hardware;
                    continue;
                }
                super::super::say::warn_each("not-verified", format!("[CONVERTER] Verification failed: {:?} {} {}", item.s("relativePath"), verdict.reason.unwrap_or("unknown"), details.to_string().chars().take(600).collect::<String>()));
                let detail = (verdict.reason == Some(super::super::verifier::reasons::SOURCE_CHANGED)).then(|| verify_source_detail(&details));
                return Err(Fail { code: Some(verdict.reason.unwrap_or("VERIFICATION_FAILED").into()), retryable: verdict.retryable, detail, ..Default::default() });
            }
            let Some(artifact) = verdict.publication_artifact.clone() else { return Err(service_error("INVALID_PUBLICATION_ARTIFACT")) };
            let destination = output_path(config, &item.v);
            // (it can wait in line to be saved for long)
            drop(timeline);
            return self.save_split(rt, item, &artifact, &destination, timing, expected, &codec, &verdict, &selected, attempts, hold);
        }
        self.cleanup_ownership(rt, &id, latest.as_ref(), None, false);
        Err(service_error("CANCELLED"))
    }

    /// publicationError: network errors while saving go to the path the job waits for
    fn publication_error(&self, rt: &Runtime, e: Fail, destination: &str) -> Fail {
        if !Self::is_retryable_network(&e) {
            return e;
        }
        let m = rt.manifest();
        let replace = m.config()["outputMode"] == "replace";
        Fail {
            code: e.code.clone(),
            path: Some(destination.into()),
            network_probe_path: m.config()[if replace { "sourceRoot" } else { "destinationRoot" }].as_str().map(str::to_string),
            path_role: Some(if replace { "source" } else { "destination" }.into()),
            retryable: true,
            ..Default::default()
        }
    }

    /// saveSplit
    #[allow(clippy::too_many_arguments)]
    fn save_split(&self, rt: &Arc<Runtime>, item: &Item_, artifact: &super::super::snapshot::Artifact, destination: &str, timing: &mut Timing, expected: Option<&SourceAuthority>, codec: &str, verdict: &super::super::verifier::Verdict, selected: &Selected, attempts: i64, hold: &room::Hold) -> SResult<()> {
        let id = item.s("id");
        let config = rt.manifest().config().clone();
        let replace = config["outputMode"] == "replace";
        let signal = rt.signal();
        let outside = self.persistence(rt, &id, true);
        let common = self.persistence(rt, &id, false);
        let prepared = {
            let mut op = self.op(rt, &id, &signal, &outside);
            op.publication_artifact = Some(artifact.clone());
            let r = if replace {
                op.source = Some(item.s("sourcePath"));
                op.expected_source = expected.cloned();
                op.source_root = config["sourceRoot"].as_str().map(str::to_string);
                self.prepare_beside(rt, &id, &op, hold)
            } else {
                self.prepare_destination(&config, destination).and_then(|_| {
                    op.destination = Some(destination.into());
                    self.0.o.staging.prepare_publication(&op).map_err(Fail::from)
                })
            };
            r.map_err(|e| {
                if e.is(staging::READ_ONLY) {
                    // (from now on each clip's folder is tried before its encode)
                    rt.lock().writes_refused = true;
                }
                self.publication_error(rt, e, destination)
            })?
        };
        // the original's time, for what was made from it (its preview, its speeds): only when it
        // still is the one it had before the encode, so it is that of the file that was encoded
        // (its contents were compared just now)
        let original_ms = if replace {
            std::fs::metadata(item.s("sourcePath"))
                .ok()
                .filter(|m| m.len() == item.n("sourceBytes"))
                .map(|m| super::super::jobstore::mtime_ms(&m))
                .filter(|at| item.v["mtimeMs"].as_f64().is_some_and(|was| (was - at).abs() < 0.01))
        } else {
            None
        };
        timing.mark("save");
        let t = mark();
        // (the original is read in full once more before it is touched: while the clip before this one
        // is saved, if there is one, and then only seen to be untouched since)
        let mut proven = None;
        self.acquire_commit_with(rt, &id, || {
            if replace {
                let t = mark();
                proven = self.0.o.staging.prove_source(&prepared, Some(&signal));
                t.add(if proven.is_some() { "clip 3a original read before it" } else { "clip 3a read, and again in it" });
            }
        })?;
        t.add("clip 3 wait for the save turn");
        let turn = mark();
        timing.mark("saveWait");
        let slot_started = Instant::now();
        let saved = (|| -> SResult<staging::Saved> {
            let op = Op { prepared: Some(&prepared), persist: Some(&common), proven_source: proven.as_ref(), ..Default::default() };
            if replace {
                // (looked at once more, with nothing left to do but the swap)
                if self.protected_now(rt, &item.v)? {
                    return Err(left_as_it_is(super::PROTECTED_RESULT));
                }
                self.0.o.staging.swap_replacement(&op).map_err(Fail::from)
            } else {
                self.update_for(rt, Some(&id), |s| {
                    let e = s.item(&id).unwrap_or(Value::Null);
                    Some(Patch::new().state(JobState::Copying).set("activeItemId", json!(id)).set("ownedPaths", e.get("ownedPaths").cloned().unwrap_or(json!({}))).set("ownedArtifacts", e.get("ownedArtifacts").cloned().unwrap_or(json!({}))).set("publicationArtifact", e.get("publicationArtifact").cloned().unwrap_or(Value::Null)))
                }, || {})?;
                self.prepare_destination(&config, destination)?;
                self.0.o.staging.commit_publication(&op).map_err(Fail::from)
            }
        })();
        let published = match saved {
            Ok(p) => p,
            Err(e) => match e.valid_final.clone() {
                Some(v) => v,
                None => {
                    if e.rolled_back {
                        let mut cleared = false;
                        for attempt in 0..3u64 {
                            if attempt > 0 {
                                std::thread::sleep(Duration::from_millis(100 * attempt));
                            }
                            cleared = self
                                .update(rt, |s| {
                                    if attempt > 0 || (s.manifest.str("activeItemId") == Some(id.as_str()) && s.manifest.get("replacementPhase").is_some()) {
                                        Some(Patch::new().state(JobState::Waiting).set("activeItemId", Value::Null).set("replacementPhase", Value::Null).set("ownedPaths", json!({})).set("ownedArtifacts", json!({})).set("publicationArtifact", Value::Null))
                                    } else {
                                        None
                                    }
                                })
                                .is_ok();
                            if cleared {
                                break;
                            }
                        }
                        if !cleared {
                            return Err(Fail { code: Some("REPLACEMENT_RECORD_STALE".into()), replacement_record_stale: true, ..Default::default() });
                        }
                    }
                    return Err(self.publication_error(rt, e, destination));
                }
            },
        };
        let memory = Self::ownership_for(rt, &id).unwrap_or_default();
        let mut leftover = Own::default();
        for k in ["stagedSource", "encodedCandidate"] {
            if let (Some(p), Some(a)) = (memory.paths.get(k), memory.arts.get(k)) {
                leftover.paths.insert(k.into(), p.clone());
                leftover.arts.insert(k.into(), a.clone());
            }
        }
        let pub_own = Own::from_typed(&published.owned_paths, &published.owned_artifacts);
        leftover.paths.extend(pub_own.paths.clone());
        leftover.arts.extend(pub_own.arts.clone());
        let artifact_v = serde_json::to_value(artifact).unwrap();
        if leftover.paths.contains_key("publicationSnapshot") {
            leftover.publication = Some(artifact_v.clone());
        }
        let mut completed: Changes = vec![
            ("state", Some(ItemState::Completed.into())),
            ("eligibleVideo", Some(json!(true))),
            ("outputPath", Some(json!(published.final_path))),
            ("outputBytes", Some(json!(verdict.output_bytes.unwrap_or(0)))),
            ("attempts", Some(json!(attempts))),
            ("encoder", Some(json!(selected.codec))),
            ("resultCode", Some(json!(if published.cleanup_pending.is_empty() { "converted" } else { "completed-cleanup-pending" }))),
        ];
        if verdict.details.get("offTarget") == Some(&json!(true)) {
            completed.push(("offTarget", Some(json!({ "savedPercent": verdict.details["offTargetSavedPercent"], "targetPercent": verdict.details["offTargetTargetPercent"] }))));
        }
        completed.push(("ownedPaths", Some(Value::Object(leftover.paths.clone()))));
        completed.push(("ownedArtifacts", Some(Value::Object(leftover.arts.clone()))));
        completed.push(("publicationArtifact", leftover.publication.clone()));
        completed.push(("replacementPhase", None));
        completed.push(("failure", None));
        let mut slot_ms = 0;
        // (the original is replaced: a record the disk did not take is written again, whole, before
        // the clip counts as one that failed)
        for attempt in 0..3u64 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(100 * attempt));
            }
            let recorded = self.update_for(rt, Some(&id), |s| {
                // (on another try the turn was given away: what the job says of a replace can be the
                // next clip's by now, and is left to it. Without it a stop would leave that one's
                // original under its backup name, with nothing that says how far it got)
                let mine = attempt == 0 || s.manifest.str("activeItemId").is_none_or(|a| a == id);
                let p = if !mine { Patch::new() } else { Patch::new().state(JobState::Waiting).set("activeItemId", Value::Null).set("ownedPaths", Value::Null).set("ownedArtifacts", Value::Null).set("publicationArtifact", Value::Null).set("replacementPhase", Value::Null) };
                let was = s.item(&id).unwrap_or(Value::Null);
                if item_state(&was) == ItemState::Completed {
                    // (it is so here already, and counted)
                    return Some(p.set("counters", s.manifest.get("counters").cloned().unwrap_or(Value::Null)).items(s.manifest.items.iter().cloned().map(ItemIn::Trusted).collect()));
                }
                let finished = merge(&was, &completed);
                let counters = contracts::add_completed_file(s.manifest.get("counters").unwrap_or(&Value::Null), &finished);
                let items = with_clip(&s.manifest, &id, finished);
                Some(p.set("counters", counters).clips(items))
            }, || {
                // (the next clip's save may begin: its own records follow this one)
                if slot_ms == 0 {
                    slot_ms = slot_started.elapsed().as_millis() as i64;
                }
                Self::release_commit(rt, &id);
                turn.add("clip 4 save turn held");
            });
            match recorded {
                Err(e) if attempt == 2 => return Err(e),
                Err(_) => {}
                Ok(_) => break,
            }
        }
        Self::set_ownership(rt, &id, Some(leftover.clone()));
        timing.mark("save");
        let cleanup = self.cleanup_ownership(rt, &id, Some(&leftover), Some(timeout_flag()), true);
        let retained = if cleanup.cleaned { None } else { Some(compose(&leftover, &cleanup.result_value(), &[])) };
        timing.mark("cleanup");
        let (phases, total) = timing.result();
        let _ = self.update(rt, |s| {
            let mut changes: Changes = vec![];
            match &retained {
                Some(r) => {
                    changes.push(("ownedPaths", Some(Value::Object(r.paths.clone()))));
                    changes.push(("ownedArtifacts", Some(Value::Object(r.arts.clone()))));
                    let keep = r.paths.contains_key("publicationSnapshot") && leftover.publication.is_some();
                    changes.push(("publicationArtifact", if keep { leftover.publication.clone() } else { None }));
                    changes.push(("resultCode", Some(json!("completed-cleanup-pending"))));
                }
                None => {
                    changes.push(("ownedPaths", Some(json!({}))));
                    changes.push(("ownedArtifacts", Some(json!({}))));
                    changes.push(("publicationArtifact", None));
                }
            }
            let timings = contracts::add_item_timings(s.manifest.get("timings"), &phases);
            Some(Patch::new().set("timings", timings).clips(with_item(&s.manifest, &id, |it| merged(it, &changes))))
        });
        Self::set_ownership(rt, &id, retained);
        let mut fields = vec![
            ("itemId", json!(id)),
            ("relativePath", json!(item.s("relativePath"))),
            ("encoder", json!(selected.codec)),
            ("outputPath", json!(published.final_path)),
            ("sourceBytes", json!(item.n("sourceBytes"))),
            ("outputBytes", json!(verdict.output_bytes.unwrap_or(0))),
            ("attempts", json!(attempts)),
            ("slotMs", json!(slot_ms)),
        ];
        fields.push(("phases", phases));
        fields.push(("totalMs", json!(total)));
        // (never for a copy in another folder: its original is still there)
        if let Some(at) = original_ms.filter(|_| published.final_path == item.s("sourcePath")) {
            fields.push(("replaced", json!({ "mtimeMs": at, "sameSeconds": verdict.same_seconds, "sameFrameTimes": verdict.same_frame_times })));
        }
        self.remember_converted(&published.final_path, codec);
        self.emit(rt, "item_timing", fields);
        Ok(())
    }

    /// prepareReplacement, which waits for room while other clips in hand give some back as they are
    /// saved: the encode is done, and it would be thrown away.
    fn prepare_beside(&self, rt: &Arc<Runtime>, id: &str, op: &Op, hold: &room::Hold) -> SResult<staging::Prepared> {
        let over = || if rt.aborted() || rt.lock().stopped() { Err(service_error("CANCELLED")) } else { Ok(()) };
        loop {
            match self.0.o.staging.prepare_replacement(op).map_err(Fail::from) {
                Err(e) if e.is("INSUFFICIENT_REPLACEMENT_SPACE") => {
                    // (one that has the turn to be saved never waits for those in line for it)
                    if !rt.lock().saves.is(id) && hold.wait_beside(&over)? {
                        Self::say_beside_full(self.0.o.staging.free_beside(op.source.as_deref().unwrap_or("")).unwrap_or(0));
                        continue;
                    }
                    // (before the others look again: its encode is what they get room from)
                    self.cleanup_ownership(rt, id, Self::ownership_for(rt, id).as_ref(), None, false);
                    return Err(e);
                }
                other => {
                    hold.beside();
                    return other;
                }
            }
        }
    }

    /// failItem(runtime, itemId, error)
    pub fn fail_item(&self, rt: &Arc<Runtime>, item_id: &str, e: &Fail) -> SResult<()> {
        let retryable = e.retryable || Self::is_retryable_network(e);
        let code = stable_failure(e, "operation-failed");
        // why an unsafe-owned-path or source-changed refusal fired, or a node did not encode it: logged
        // with the clip's name, shown as failure.detail in the snapshot (never stored)
        if super::detailed_failure(&code).is_some() {
            let m = rt.manifest();
            let rel = m.item(item_id).and_then(|i| i.str("relativePath")).unwrap_or_default();
            super::note_clip_refusal(m.id(), item_id, &rel, e);
        } else {
            super::set_failure_detail(rt.manifest().id(), item_id, None);
        }
        if e.code.is_none() {
            super::super::say::warn_each("clip-failure", format!("[CONVERTER] Unexpected clip failure: {e:?}"));
        }
        let ownership = Self::ownership_for(rt, item_id);
        if ownership.as_ref().is_some_and(|o| o.paths.contains_key("replacementBackup")) || e.is("ROLLBACK_FAILED") || e.is(staging::BACKUP_UNPROVEN) || e.replacement_record_stale {
            {
                let mut s = rt.lock();
                if !s.recovery_required {
                    s.recovery_required = true;
                    s.recovery_item_id = Some(item_id.to_string());
                }
                s.queue_closed = true;
            }
            rt.do_abort();
            self.terminate_children(rt);
            Self::wake_paused(rt);
            let phase = rt.manifest().replacement_phase().unwrap_or(ReplacementPhase::RollbackFailed);
            let unproven = e.is(staging::BACKUP_UNPROVEN);
            super::set_backup_unproven(rt.manifest().id(), item_id, unproven);
            self.item_patch(rt, item_id, vec![("state", Some(ItemState::Processing.into())), ("resultCode", Some(json!(if unproven { super::BACKUP_UNPROVEN_RESULT } else { "recovery-required" }))), ("failure", None)], vec![
                ("state", JobState::Paused.into()),
                ("activeItemId", json!(item_id)),
                ("replacementPhase", phase.clone().into()),
                ("recovery", json!({ "fromState": JobState::Replacing, "phase": phase, "action": "manual-intervention" })),
                ("summary", Value::Null),
                ("summaryDismissed", json!(false)),
            ])?;
            return Ok(());
        }
        let cleanup = self.cleanup_ownership(rt, item_id, ownership.as_ref(), None, false);
        if cleanup.cleaned {
            let cur = Self::ownership_for(rt, item_id);
            Self::set_ownership(rt, item_id, cur.map(|o| ownership_of(&o.to_value())));
        }
        let (halted_by_recovery, stop_requested, cancel_requested) = {
            let s = rt.lock();
            (s.recovery_required && s.recovery_item_id.as_deref() != Some(item_id), s.stop_requested, s.cancel_requested)
        };
        let withdrawn = e.is("NODE_WITHDRAWN") && !cancel_requested && cleanup.cleaned;
        let stopped = (stop_requested || halted_by_recovery || withdrawn) && !cancel_requested;
        let terminally = cancel_requested;
        let own = ownership.clone().unwrap_or_default();
        let next = if stopped { ItemState::Queued } else if terminally { ItemState::Cancelled } else { ItemState::Failed };
        let changes: Changes = vec![
            ("state", Some(next.into())),
            ("failure", if stopped || terminally { None } else { Some(json!({ "code": code, "retryable": retryable })) }),
            ("resultCode", if stopped && cleanup.cleaned { None } else { Some(json!(if !cleanup.cleaned { "cleanup-pending".to_string() } else { code.clone() })) }),
            ("ownedPaths", if !cleanup.cleaned { Some(Value::Object(own.paths.clone())) } else { None }),
            ("ownedArtifacts", if !cleanup.cleaned { Some(Value::Object(own.arts.clone())) } else { None }),
            // (it goes with the snapshot it describes: left behind, the record is refused as a whole,
            // and the clip keeps naming files that are gone)
            ("publicationArtifact", if !cleanup.cleaned && own.paths.contains_key("publicationSnapshot") { own.publication.clone() } else { None }),
        ];
        let phase = rt.manifest().replacement_phase().map(Value::from).unwrap_or(Value::Null);
        self.item_patch(rt, item_id, changes, vec![
            ("state", (if terminally { JobState::Cancelled } else { JobState::Waiting }).into()),
            ("activeItemId", Value::Null),
            ("ownedPaths", if !cleanup.cleaned { Value::Object(own.paths.clone()) } else { json!({}) }),
            ("ownedArtifacts", if !cleanup.cleaned { Value::Object(own.arts.clone()) } else { json!({}) }),
            ("publicationArtifact", if !cleanup.cleaned { own.publication.clone().unwrap_or(Value::Null) } else { Value::Null }),
            ("replacementPhase", if !cleanup.cleaned { phase } else { Value::Null }),
        ])?;
        if withdrawn {
            let attempts = rt.lock().item(item_id).and_then(|i| i["attempts"].as_i64()).unwrap_or(0);
            if attempts > 0 {
                self.item_patch(rt, item_id, vec![("attempts", Some(json!(attempts - 1)))], vec![])?;
            }
            let mut s = rt.lock();
            if !s.stop_requested && !s.recovery_required {
                s.queue.push_front(item_id.to_string());
                drop(s);
                rt.cv.notify_all();
            }
        }
        Ok(())
    }

    /// finalize(runtime)
    pub fn finalize(&self, rt: &Arc<Runtime>) -> SResult<()> {
        {
            let _chain = rt.persist.take(false);
        }
        let m = rt.manifest();
        let (recovery_required, cancel, stop, stop_while_paused, stop_item, stop_phase) = {
            let s = rt.lock();
            (s.recovery_required, s.cancel_requested, s.stop_requested, s.stop_while_paused, s.stop_item_id.clone(), s.stop_phase.clone())
        };
        if recovery_required || m.get("recovery").and_then(|r| r.get("action")) == Some(&json!("manual-intervention")) {
            return Ok(());
        }
        if cancel {
            if m.state() != JobState::Cancelled || m.items.iter().any(|i| i.state().is_in_flight()) {
                self.update(rt, |s| {
                    let items = s.manifest.items.iter().map(|i| if i.state().is_in_flight() { ItemIn::Raw(merge(&i.value(), &vec![("state", Some(ItemState::Cancelled.into())), ("failure", None)])) } else { ItemIn::Trusted(i.clone()) }).collect();
                    Some(Patch::new().state(JobState::Cancelled).set("activeItemId", Value::Null).set("summary", Value::Null).set("summaryDismissed", json!(false)).set("failure", Value::Null).items(items))
                })?;
            }
            self.emit(rt, "cancelled", vec![]);
            return Ok(());
        }
        let owns_in_flight = |i: &Arc<Item>| i.state().is_in_flight() && i.owns_paths();
        if stop && stop_while_paused && !m.items.iter().any(owns_in_flight) {
            self.update(rt, |s| {
                let items = s.manifest.items.iter().map(|i| if i.state() == ItemState::Processing { ItemIn::Raw(merge(&i.value(), &vec![("state", Some(ItemState::Queued.into())), ("failure", None)])) } else { ItemIn::Trusted(i.clone()) }).collect();
                Some(Patch::new().state(JobState::Paused).set("activeItemId", Value::Null).set("recovery", Value::Null).items(items))
            })?;
            self.emit(rt, "paused", vec![]);
            return Ok(());
        }
        if stop {
            self.update(rt, |s| {
                let cur = &s.manifest;
                let unresolved = cur.items.iter().find(|i| i.owns_paths()).map(|i| i.value());
                let interrupted = cur.items.iter().find(|i| Some(i.id()) == stop_item.as_deref() && i.state() == ItemState::Processing && i.owns_paths()).map(|i| i.id().to_string());
                let mapped = match &stop_phase {
                    Some(JobState::Copying) => JobState::Copying,
                    Some(JobState::Replacing) => JobState::Replacing,
                    _ => JobState::Encoding,
                };
                let phase = cur.replacement_phase();
                let replacing_now = mapped == JobState::Replacing && phase.is_some();
                let nothing_half_done = interrupted.is_none() && !replacing_now && !cur.items.iter().any(owns_in_flight);
                let recovery = if nothing_half_done {
                    json!({ "fromState": JobState::Waiting, "action": if cur.get("discoveryComplete") == Some(&json!(false)) { "resume-discovery" } else { "resume-queue" } })
                } else if mapped == JobState::Copying {
                    json!({ "fromState": JobState::Copying, "action": if interrupted.is_some() { "manual-intervention" } else { "restart-copy" } })
                } else if mapped == JobState::Replacing && phase.is_some() {
                    json!({ "fromState": JobState::Replacing, "phase": phase, "action": "manual-intervention" })
                } else {
                    json!({ "fromState": JobState::Encoding, "action": if interrupted.is_some() { "cleanup-and-restart-encoding" } else { "restart-encoding" } })
                };
                let un = unresolved.unwrap_or(json!({}));
                let items = cur.items.iter().map(|i| {
                    if Some(i.id()) == interrupted.as_deref() {
                        ItemIn::Raw(merge(&i.value(), &vec![("state", Some(ItemState::Processing.into())), ("failure", None)]))
                    } else if i.state() == ItemState::Processing {
                        ItemIn::Raw(merge(&i.value(), &vec![("state", Some(ItemState::Queued.into())), ("failure", None)]))
                    } else {
                        ItemIn::Trusted(i.clone())
                    }
                }).collect();
                Some(Patch::new()
                    .state(JobState::Paused)
                    .set("activeItemId", interrupted.map(Value::from).unwrap_or(Value::Null))
                    .set("summary", Value::Null).set("summaryDismissed", json!(false)).set("failure", Value::Null)
                    .set("recovery", recovery)
                    .set("ownedPaths", un.get("ownedPaths").cloned().unwrap_or(json!({})))
                    .set("ownedArtifacts", un.get("ownedArtifacts").cloned().unwrap_or(json!({})))
                    .set("publicationArtifact", un.get("publicationArtifact").cloned().unwrap_or(Value::Null))
                    .set("replacementPhase", if mapped == JobState::Replacing { phase.map(Value::from).unwrap_or(Value::Null) } else { Value::Null })
                    .items(items))
            })?;
            self.emit(rt, "paused", vec![]);
            return Ok(());
        }
        if m.state() == JobState::Failed {
            return Ok(());
        }
        if m.get("discoveryComplete") == Some(&json!(false)) {
            let from = if m.state() == JobState::Discovering { JobState::Discovering } else { JobState::Waiting };
            self.update(rt, |_| Some(Patch::new().state(JobState::Paused).set("activeItemId", Value::Null).set("summary", Value::Null).set("summaryDismissed", json!(false)).set("failure", Value::Null).set("recovery", json!({ "fromState": from, "action": "resume-discovery" }))))?;
            self.emit(rt, "paused", vec![]);
            return Ok(());
        }
        let summary = contracts::serialize_summary(m.get("counters").unwrap_or(&Value::Null));
        let s2 = summary.clone();
        self.update(rt, |s| {
            let un = s.manifest.items.iter().find(|i| i.owns_paths()).map(|i| i.value()).unwrap_or(json!({}));
            Some(Patch::new().state(JobState::Completed).set("activeItemId", Value::Null).set("summary", s2.clone()).set("summaryDismissed", json!(false))
                .set("ownedPaths", un.get("ownedPaths").cloned().unwrap_or(json!({})))
                .set("ownedArtifacts", un.get("ownedArtifacts").cloned().unwrap_or(json!({})))
                .set("publicationArtifact", un.get("publicationArtifact").cloned().unwrap_or(Value::Null))
                .set("replacementPhase", Value::Null))
        })?;
        self.emit(rt, "completed", vec![("summary", summary)]);
        let m = rt.manifest();
        if let Some(more) = m.str("moreAfter") {
            if m.config().get("autoConvert") != Some(&json!(true)) {
                let mut config = m.config().clone();
                let part = config.get("part").and_then(Value::as_i64).unwrap_or(1);
                if let Some(c) = config.as_object_mut() {
                    c.shift_remove("resumeAfter");
                    c.shift_remove("part");
                }
                config["resumeAfter"] = json!(more);
                config["part"] = json!(part + 1);
                let me = self.clone();
                let (job, created) = (m.id().to_string(), m.get("createdAt").and_then(Value::as_i64).unwrap_or(0));
                std::thread::spawn(move || {
                    // (after this run has ended)
                    std::thread::sleep(Duration::from_millis(50));
                    if !me.next_part_started(&config, created) {
                        if let Err(e) = me.start(&config) {
                            super::super::say::warn(format!("[CONVERTER] The next part of the conversion could not start: {e}"));
                            return;
                        }
                    }
                    me.forget_more_after(&job);
                });
            }
        }
        Ok(())
    }

    /// The part `config` starts has run already (a job that was retried after it: its record
    /// may be from before forget_more_after).
    fn next_part_started(&self, config: &Value, since: i64) -> bool {
        let same = |c: &Value| ["sourceRoot", "destinationRoot", "resumeAfter", "part"].iter().all(|k| c[*k] == config[*k]);
        self.0.o.store.summaries().is_ok_and(|l| l.iter().any(|s| same(&s["config"]) && s["createdAt"].as_i64().is_some_and(|at| at >= since)))
    }

    /// The next part runs (or ran): a later Retry failed of this job must not start it again.
    /// Written without an update for the page, which shows the next part now.
    fn forget_more_after(&self, id: &str) {
        self.mutate(|| {
            let Ok(rt) = self.ensure_runtime(id) else { return };
            {
                let _chain = rt.persist.take(false);
                match self.0.o.store.transition(id, Patch::new().set("moreAfter", Value::Null)) {
                    Ok(next) => rt.lock().manifest = next,
                    Err(e) => super::super::say::warn(format!("[CONVERTER] Job {id} still names its next part: {e}")),
                }
            }
            self.forget_finished(&rt);
        });
    }
}

/// The error of a source that cannot be read because its share does not answer, or that is
/// gone (None: another error, the clip's own).
fn lost_source(e: &std::io::Error, source: &str) -> Option<Fail> {
    let code = super::super::owned::code_of(e);
    tools::is_retryable(code).then(|| Fail { path: Some(source.into()), path_role: Some("source".into()), ..Fail::code(code) })
}

/// Where a clip of a search comes from: the footage list, or the disk (again: the list had it too).
#[derive(Clone, Copy, PartialEq)]
enum From {
    List,
    Disk,
    DiskAgain,
}

/// A clip's header being read ahead (header_codec's answer).
type Reading = std::sync::mpsc::Receiver<Option<String>>;

/// takeReadSlot: originals read in full at once, for the whole service
pub struct ReadSlot(Arc<(Mutex<usize>, Condvar)>);

impl Drop for ReadSlot {
    fn drop(&mut self) {
        *self.0 .0.lock().unwrap() -= 1;
        self.0 .1.notify_all();
    }
}

impl Service {
    pub fn take_read_slot(&self, rt: &Runtime) -> SResult<ReadSlot> {
        let slots = self.0.reads.clone();
        let mut busy = slots.0.lock().unwrap();
        while *busy >= SOURCE_READS_AT_ONCE {
            if rt.aborted() {
                return Err(service_error("CANCELLED"));
            }
            busy = slots.1.wait_timeout(busy, LOOK_AGAIN).unwrap().0;
        }
        *busy += 1;
        drop(busy);
        Ok(ReadSlot(slots))
    }
}

/// createItemTiming: elapsed time charged to phases
pub struct Timing {
    phases: Vec<(&'static str, f64)>,
    started: Instant,
    last: Instant,
}

impl Timing {
    pub fn new() -> Timing {
        let now = Instant::now();
        Timing { phases: contracts::TIMING_PHASES.iter().map(|p| (*p, 0.0)).collect(), started: now, last: now }
    }
    pub fn mark(&mut self, phase: &str) {
        let now = Instant::now();
        if let Some(p) = self.phases.iter_mut().find(|(n, _)| *n == phase) {
            p.1 += (now - self.last).as_secs_f64() * 1000.0;
        }
        self.last = now;
    }
    pub fn result(&self) -> (Value, i64) {
        let mut m = Map::new();
        for (n, ms) in &self.phases {
            m.insert(n.to_string(), json!(contracts::js_round(*ms) as i64));
        }
        (Value::Object(m), contracts::js_round(self.started.elapsed().as_secs_f64() * 1000.0) as i64)
    }
}

/// runtime.js ensureContainedDestinationParent: the destination's folders
/// made inside its root, each proven (no symbolic link, the real path
/// expected) and proven again just before the save.
pub struct DestinationGuard {
    captured: Vec<(std::path::PathBuf, std::path::PathBuf, u64, u64)>,
}

impl DestinationGuard {
    pub fn revalidate(&self) -> SResult<()> {
        use std::os::unix::fs::MetadataExt;
        for (p, real, dev, ino) in &self.captured {
            let st = match std::fs::symlink_metadata(p) {
                Ok(s) => s,
                Err(e) => {
                    let code = super::super::owned::code_of(&e);
                    if ["ENOENT", "ENOTCONN", "ENETDOWN", "EHOSTUNREACH", "ECONNRESET", "ETIMEDOUT", "EIO"].contains(&code) {
                        return Err(Fail::code(code));
                    }
                    return Err(Fail::code("UNSAFE_DESTINATION_PATH"));
                }
            };
            let r = std::fs::canonicalize(p).map_err(|_| Fail::code("UNSAFE_DESTINATION_PATH"))?;
            if st.file_type().is_symlink() || !st.is_dir() || st.dev() != *dev || st.ino() != *ino || r != *real {
                return Err(Fail::code("UNSAFE_DESTINATION_PATH"));
            }
        }
        Ok(())
    }
}

/// a slot of a bounded counter, released when dropped
pub struct CheckSlot {
    rt: Arc<Runtime>,
    key: String,
}

impl Drop for CheckSlot {
    fn drop(&mut self) {
        let mut s = self.rt.lock();
        if let Some(n) = s.node_checks.get_mut(&self.key) {
            *n = n.saturating_sub(1);
        }
        drop(s);
        self.rt.cv.notify_all();
    }
}

pub struct FallbackSlot(Arc<(Mutex<usize>, Condvar)>);

impl Drop for FallbackSlot {
    fn drop(&mut self) {
        let (m, cv) = &*self.0;
        *m.lock().unwrap() -= 1;
        cv.notify_all();
    }
}

/// the memory a GPU encode (or a check) killed for lack of memory waits for before it runs again
const MEMORY_FOR_ANOTHER_ENCODE: u64 = 1 << 30;
/// at most this long, then it runs again anyway (OOM_RETRIES bounds the tries)
const MEMORY_WAIT: Duration = Duration::from_secs(10 * 60);

/// NODE_FALLBACK_AT_ONCE: clips a node gave back, encoded here at once
pub const NODE_FALLBACK_AT_ONCE: usize = 2;
/// NODE_CHECK_EXTRA: a node's clips checked here beyond its own number at once
pub const NODE_CHECK_EXTRA: usize = 2;
/// times a node that answered may be lost with the same clip before the clip fails
const NODE_LOST_RETRIES: u32 = 3;
/// A node that gave a clip back for being gone takes no other for this long, whatever the device
/// list says (it is up to DEVICE_LIST_TTL_MS old)
const NODE_LEFT_FOR: Duration = Duration::from_millis(super::super::devices::DEVICE_LIST_TTL_MS + 1_000);
/// look-ups in a row that do not list a node at all before it counts as removed
const NODE_GONE_LOOKS: u32 = 5;

/// See Service::node_can. `Away`: what it can is not known now.
#[derive(Clone, Copy, PartialEq)]
enum NodeCan {
    Encode,
    Away,
    Untested,
    Not,
}

/// A listed node's device encodes this codec, or that node's CPU does it instead.
fn encodes(d: &Value, codec: &str) -> bool {
    ["encoders", "cpuFallback"].iter().any(|k| d[*k][codec].as_str().is_some_and(|e| !e.is_empty()))
}

/// The node has not said yet whether this device encodes the codec: it still tests it.
fn not_tested(d: &Value, codec: &str) -> bool {
    d["encoders"].as_object().is_some_and(|e| !e.contains_key(codec))
}

impl Service {
    /// Waits for a node that cannot be reached, while every device of this server is set to
    /// Off: at least `delay` (doubled each time), then until the node is not listed offline.
    /// A pause, its row set to Off, a device here turned on or another node that can take it gives
    /// the clip back to the queue (NODE_WITHDRAWN: not a failure, not an attempt); a Cancel or stop
    /// ends the wait.
    /// (`away`: it cannot be reached. Else it is there and still tests its GPU: no one is told.)
    fn wait_for_node(&self, rt: &Arc<Runtime>, lane: &lanes::Lane, delay: &mut u64, away: bool) -> SResult<()> {
        let first = away && {
            let mut s = rt.lock();
            s.node_waits += 1;
            s.node_waits == 1
        };
        if first {
            super::super::say::warn_each("node-away", format!("[CONVERTER] {} cannot be reached and this server is set to Off: the conversion waits for it", lane.device["name"].as_str().unwrap_or(&lane.id)));
        }
        self.note_waiting(rt);
        let lane_id = Some(lane.id.clone());
        let given_up = |s: &RtState| -> Option<Fail> {
            if s.stopped() || s.recovery_required || rt.aborted() {
                Some(service_error("CANCELLED"))
            } else if s.pause_requested || !s.own_lanes_off() || s.lane_limit(&lane_id) == 0 {
                Some(service_error("NODE_WITHDRAWN"))
            } else {
                None
            }
        };
        let result = 'wait: loop {
            let until = Instant::now() + Duration::from_millis(*delay);
            *delay = (*delay * 2).min(self.0.o.backoff_max_ms).max(1);
            rt.wait_until(until, |s| given_up(s).is_some());
            if let Some(e) = given_up(&rt.lock()) {
                break 'wait Err(e);
            }
            if self.another_node_converts(rt, lane) {
                break Err(service_error("NODE_WITHDRAWN"));
            }
            let offline = self.0.o.resolve_device.as_ref().and_then(|f| f(&lane.id)).is_some_and(|d| d["online"] == json!(false));
            if !offline {
                break Ok(());
            }
        };
        if away {
            let mut s = rt.lock();
            s.node_waits = s.node_waits.saturating_sub(1);
        }
        self.note_waiting(rt);
        result
    }

    /// This lane's node is away (or removed), and another node of the job is there and has an
    /// encoder for it.
    fn another_node_converts(&self, rt: &Runtime, lane: &lanes::Lane) -> bool {
        if !lane.id.starts_with("node:") {
            return false;
        }
        let Some(find) = self.0.o.resolve_device.as_ref() else { return false };
        let key = |id: &str| contracts::node_key_of(id).unwrap_or(id).to_string();
        let own = key(&lane.id);
        let left = |s: &RtState, node: &str| s.nodes_left.get(node).is_some_and(|t| t.elapsed() < NODE_LEFT_FOR);
        let there = |id: &str| find(id).filter(|d| d["online"] != json!(false));
        // (asked for every clip, and nearly always so: the others are looked at only when it is not)
        if !left(&rt.lock(), &own) && there(&lane.id).is_some() {
            return false;
        }
        let (others, codec) = {
            let s = rt.lock();
            let others: Vec<String> = s.lane_plan.iter().flat_map(|p| p.limits.iter()).filter(|(id, n)| **n > 0 && id.starts_with("node:") && key(id) != own && !left(&s, &key(id))).map(|(id, _)| id.clone()).collect();
            (others, s.manifest.config()["codec"].as_str().unwrap_or("h265").to_string())
        };
        others.iter().any(|id| there(id).is_some_and(|d| encodes(&d, &codec)))
    }

    /// What a lane's node does with the job's clips while only nodes convert.
    fn node_can(&self, rt: &Runtime, id: &str, codec: &str) -> NodeCan {
        match self.0.o.resolve_device.as_ref().and_then(|f| f(id)) {
            // (not listed for a moment, or removed)
            None if rt.lock().gone_nodes.contains(id) => NodeCan::Not,
            None => NodeCan::Away,
            Some(d) if d["online"] == json!(false) => NodeCan::Away,
            Some(d) if encodes(&d, codec) => NodeCan::Encode,
            Some(d) if not_tested(&d, codec) => NodeCan::Untested,
            Some(_) => NodeCan::Not,
        }
    }

    /// Only nodes convert this job, and this lane's node is there and cannot encode its codec (or a
    /// clip waited in vain for its GPU test), but another lane can, or may: that one takes the clips,
    /// until this one can as well.
    fn left_to_another_lane(&self, rt: &Runtime, lane: &lanes::Lane) -> bool {
        let codec = {
            let s = rt.lock();
            if !lane.id.starts_with("node:") || !s.own_lanes_off() {
                return false;
            }
            s.manifest.config()["codec"].as_str().unwrap_or("h265").to_string()
        };
        let cannot = match self.node_can(rt, &lane.id, &codec) {
            NodeCan::Untested => rt.lock().test_overdue.contains(&lane.id),
            can => {
                rt.lock().test_overdue.remove(&lane.id);
                can == NodeCan::Not
            }
        };
        cannot && self.another_lane_may(rt, lane)
    }

    /// Whether another lane of the job can encode a clip this one could not, or may once its node is
    /// back or has tested its GPU. (Another device of the same node counts: they are not alike.)
    fn another_lane_may(&self, rt: &Runtime, lane: &lanes::Lane) -> bool {
        let (others, codec) = {
            let s = rt.lock();
            let others: Vec<String> = s.lane_plan.iter().flat_map(|p| p.limits.iter()).filter(|(id, n)| **n > 0 && id.starts_with("node:") && **id != lane.id).map(|(id, _)| id.clone()).collect();
            (others, s.manifest.config()["codec"].as_str().unwrap_or("h265").to_string())
        };
        // (two whose tests never end would hand a clip to each other for good)
        let waited_for_its_test = self.node_can(rt, &lane.id, &codec) == NodeCan::Untested;
        others.iter().any(|id| match self.node_can(rt, id, &codec) {
            NodeCan::Encode | NodeCan::Away => true,
            NodeCan::Untested => !waited_for_its_test,
            NodeCan::Not => false,
        })
    }

    /// localEncoder(codec, cpuOnly): this server's own encoder, never a node
    fn local_encoder(&self, codec: &str, cpu_only: bool) -> SResult<Selected> {
        if cpu_only {
            return self.0.o.tools.select_cpu_fallback(codec).map_err(Fail::from);
        }
        match self.0.o.tools.select(codec) {
            Ok(s) if !s.remote => Ok(s),
            _ => self.0.o.tools.select_cpu_fallback(codec).map_err(Fail::from),
        }
    }

    /// takeFallbackSlot(signal)
    fn take_fallback_slot(&self, rt: &Runtime) -> SResult<FallbackSlot> {
        let slots = self.0.fallbacks.clone();
        let (m, cv) = &*slots;
        let mut n = m.lock().unwrap();
        while *n >= NODE_FALLBACK_AT_ONCE {
            if rt.aborted() {
                return Err(service_error("CANCELLED"));
            }
            n = cv.wait_timeout(n, LOOK_AGAIN).unwrap().0;
        }
        if rt.aborted() {
            return Err(service_error("CANCELLED"));
        }
        *n += 1;
        drop(n);
        Ok(FallbackSlot(slots.clone()))
    }

    /// A place at the CPU gate (cpu_gate.rs) for a CPU encode of `class`: waits while as many
    /// run as fit the memory and CPUs, or there is no room for one more yet. A Cancel or
    /// Stop ends the wait.
    fn take_cpu_slot(&self, rt: &Arc<Runtime>, class: cpu_gate::CpuClass, front: bool) -> SResult<cpu_gate::Ticket> {
        let gate = self.0.cpu_gate.clone();
        let mut waiting = false;
        let result = loop {
            if rt.aborted() || rt.lock().stopped() {
                break Err(service_error("CANCELLED"));
            }
            let host = (self.0.o.read_host)();
            match gate.try_take(class, front, &host) {
                Ok(t) => break Ok(t),
                Err(why) => {
                    let memory = why == cpu_gate::Wait::Memory;
                    if memory != waiting {
                        waiting = memory;
                        self.note_memory_wait(rt, memory);
                    }
                    gate.wait(Duration::from_millis(250));
                }
            }
        };
        if waiting {
            self.note_memory_wait(rt, false);
        }
        result
    }

    /// waitingForMemory in the job's live progress: one more clip waits (or one fewer)
    fn note_memory_wait(&self, rt: &Arc<Runtime>, on: bool) {
        {
            let mut s = rt.lock();
            s.memory_waits = if on { s.memory_waits + 1 } else { s.memory_waits.saturating_sub(1) };
        }
        self.note_waiting(rt);
    }

    /// After an encode (or a check) was killed for lack of memory or by another SIGKILL: up to
    /// OOM_RETRIES more times, after a pause that doubles each time and, for an encode outside
    /// the CPU gate, until the memory it needs is free (at most MEMORY_WAIT); then the clip fails
    /// with out-of-memory (or encoder-killed), which Retry failed runs again.
    fn after_kill(&self, rt: &Arc<Runtime>, item: &Item_, oom: bool, retries: &mut u32, class: Option<cpu_gate::CpuClass>) -> SResult<()> {
        let code = if oom { "OUT_OF_MEMORY" } else { "ENCODER_KILLED" };
        *retries += 1;
        if *retries > cpu_gate::OOM_RETRIES {
            super::super::say::warn_each("killed", format!("[CONVERTER] Not converted: {:?} was {} {} times; Retry failed runs it again", item.s("relativePath"), if oom { "stopped for lack of memory" } else { "killed" }, *retries));
            return Err(Fail { code: Some(code.into()), retryable: true, ..Default::default() });
        }
        super::super::say::warn_each("out-of-memory", format!("[CONVERTER] Encoding {:?} again once there is memory for it (retry {} of {})", item.s("relativePath"), *retries, cpu_gate::OOM_RETRIES));
        let pause = Duration::from_millis(self.0.o.backoff_initial_ms.saturating_mul(1 << (*retries - 1)).min(self.0.o.backoff_max_ms.max(self.0.o.backoff_initial_ms)));
        self.note_memory_wait(rt, true);
        let started = std::time::Instant::now();
        let result = loop {
            if rt.aborted() || rt.lock().stopped() {
                break Err(service_error("CANCELLED"));
            }
            if started.elapsed() >= pause {
                // (a CPU encode's room is checked at the gate itself)
                let host = (self.0.o.read_host)();
                let need = if class.is_some() { 0 } else { MEMORY_FOR_ANOTHER_ENCODE };
                if host.available == 0 || host.available >= need || started.elapsed() >= pause + MEMORY_WAIT {
                    break Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        self.note_memory_wait(rt, false);
        result
    }

    /// takeCheckSlot(runtime, lane, signal): this server's own limit over all nodes (room.rs), and
    /// inside it, where the pictures are compared, one per node. In this order: whoever has a place
    /// in the first waits for no other.
    fn take_check_slot(&self, rt: &Arc<Runtime>, lane: Option<&super::lanes::Lane>, pictures: bool) -> SResult<(Option<CheckSlot>, room::Check)> {
        let of_node = pictures.then(|| self.take_node_check_slot(rt, lane)).transpose()?;
        let place = self.0.checks.take(pictures, &*self.0.o.read_host, &|| if rt.aborted() || rt.lock().stopped() { Err(service_error("CANCELLED")) } else { Ok(()) })?;
        Ok((of_node, place))
    }

    /// Per node, its own number plus NODE_CHECK_EXTRA
    fn take_node_check_slot(&self, rt: &Arc<Runtime>, lane: Option<&super::lanes::Lane>) -> SResult<CheckSlot> {
        let lane_id = lane.map(|l| l.id.clone()).unwrap_or_else(|| "node".into());
        let key = contracts::node_key_of(&lane_id).map(str::to_string).unwrap_or(lane_id);
        let mut s = rt.lock();
        loop {
            let own: usize = s.lane_plan.as_ref().map(|p| p.base.iter().filter(|(id, _)| contracts::node_key_of(id).map_or(id.as_str() == key, |k| k == key)).map(|(_, n)| *n).sum()).unwrap_or(0);
            let limit = own.max(1) + NODE_CHECK_EXTRA;
            if rt.aborted() {
                return Err(service_error("CANCELLED"));
            }
            let busy = s.node_checks.get(&key).copied().unwrap_or(0);
            if busy < limit {
                s.node_checks.insert(key.clone(), busy + 1);
                return Ok(CheckSlot { rt: rt.clone(), key });
            }
            s = rt.cv.wait_timeout(s, LOOK_AGAIN).unwrap_or_else(|p| p.into_inner()).0;
        }
    }
}

pub fn ensure_destination_parent(root: &str, destination: &str) -> SResult<DestinationGuard> {
    use std::os::unix::fs::MetadataExt;
    let unsafe_ = || Fail::code("UNSAFE_DESTINATION_PATH");
    if !root.starts_with('/') || !destination.starts_with('/') {
        return Err(unsafe_());
    }
    let root = super::super::owned::resolve(Path::new(root));
    let parent = super::super::owned::resolve(Path::new(destination)).parent().map(Path::to_path_buf).ok_or_else(unsafe_)?;
    if !parent.starts_with(&root) {
        return Err(unsafe_());
    }
    let mut existing = root.clone();
    loop {
        match std::fs::symlink_metadata(&existing) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(next) = existing.parent().map(Path::to_path_buf).filter(|n| *n != existing) else { return Err(Fail::code("ENOENT")) };
                existing = next;
            }
            Err(e) => return Err(Fail::code(super::super::owned::code_of(&e))),
        }
    }
    if !parent.starts_with(&existing) {
        return Err(unsafe_());
    }
    let dir_stat = |p: &Path| -> SResult<std::fs::Metadata> {
        let st = std::fs::symlink_metadata(p).map_err(|e| Fail::code(super::super::owned::code_of(&e)))?;
        if st.file_type().is_symlink() || !st.is_dir() {
            return Err(unsafe_());
        }
        Ok(st)
    };
    let st = dir_stat(&existing)?;
    let real_existing = std::fs::canonicalize(&existing).map_err(|e| Fail::code(super::super::owned::code_of(&e)))?;
    let mut captured = vec![(existing.clone(), real_existing.clone(), st.dev(), st.ino())];
    let mut current = existing.clone();
    let mut expected_real = real_existing.clone();
    for c in parent.strip_prefix(&existing).unwrap().components() {
        current.push(c);
        expected_real.push(c);
        let st = match dir_stat(&current) {
            Ok(s) => s,
            Err(e) if e.is("ENOENT") => {
                if let Err(e) = std::fs::create_dir(&current) {
                    if e.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(Fail::code(super::super::owned::code_of(&e)));
                    }
                }
                dir_stat(&current)?
            }
            Err(e) => return Err(e),
        };
        let real = std::fs::canonicalize(&current).map_err(|e| Fail::code(super::super::owned::code_of(&e)))?;
        if real != expected_real || !real.starts_with(&real_existing) {
            return Err(unsafe_());
        }
        captured.push((current.clone(), real, st.dev(), st.ino()));
    }
    Ok(DestinationGuard { captured })
}

/// A verifier source-changed: the bytes read from the clip are not the size
/// it was stat'ed at (observed != recorded).
fn verify_source_detail(details: &Value) -> String {
    let n = |k: &str| details.get(k).map_or_else(|| "none".to_string(), |v| v.to_string());
    format!("verify-source: bytes read {} != size {} (stat)", n("readBytes"), n("statBytes"))
}

#[cfg(test)]
pub(super) fn verify_source_detail_for_test(read: u64, stat: u64) -> String {
    verify_source_detail(&json!({ "statBytes": stat, "readBytes": read }))
}

/// A clip's relativePath and sourcePath as one 128-bit key (SHA-256 of both, cut to 128 bits):
/// clips with a different pair share a key by chance only (about once in 2^128).
fn clip_identity(relative: &str, source: &str) -> u128 {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update((relative.len() as u64).to_le_bytes());
    h.update(relative.as_bytes());
    h.update(source.as_bytes());
    u128::from_le_bytes(h.finalize()[..16].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_is_raised_when_it_is_due_and_one_thread_raises_them_all() {
        let all = Timeouts::new(Duration::from_millis(200));
        for _ in 0..2 {
            let t = Instant::now();
            let flags: Vec<_> = (0..50).map(|_| all.flag()).collect();
            drop(all.flag());
            assert!(flags.iter().all(|f| !f.load(Ordering::SeqCst)) || t.elapsed() >= Duration::from_millis(200));
            while !flags.iter().all(|f| f.load(Ordering::SeqCst)) {
                assert!(t.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(t.elapsed() >= Duration::from_millis(200));
            // (none left: its thread ends, and the next one asked for has one again)
            while !all.due().is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
