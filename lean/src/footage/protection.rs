//! Which files of a vehicle the owner protected (Footage), for work that asks about many of them or
//! right before it touches one: the Encoder, which never replaces a protected recording's clips.

use super::inventory::{basename, build_recordings, dirname, Recording};
use super::scanner::FileList;
use super::vehicles::Vehicle;
use crate::app::App;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// How far from a protected drive a clip the last scan does not have may belong to it.
const LATE_S: i64 = 24 * 3600;

/// The protected files of a vehicle, read once: asking about one reads nothing.
#[derive(Default)]
pub struct Protected {
    /// the files protected, and the others of their recordings
    files: HashSet<String>,
    /// what a vehicle on the same share protects, in lower case (Vehicles::protected_beside)
    beside: HashSet<String>,
    /// the event folders with a protected file: one recording each, also for a file no scan saw yet
    events: HashSet<String>,
    /// the files the last scan has, and the first and last second of each protected drive by its
    /// folder (`late`)
    listed: Option<Arc<FileList>>,
    drives: HashMap<String, Vec<(i64, i64)>>,
    /// the protected files by name while the vehicle's folder is not scanned (`moved`)
    unscanned: HashMap<String, Vec<String>>,
}

/// The folder of a file in a Saved or Sentry event (inventory::build_recordings), None for another.
fn event_dir(rel: &str) -> Option<&str> {
    let dir = dirname(rel);
    if !dir.split('/').any(|d| d.eq_ignore_ascii_case("SavedClips") || d.eq_ignore_ascii_case("SentryClips")) {
        return None;
    }
    super::event_stamp(basename(dir), true).map(|_| dir)
}

/// A vehicle's recordings and files as its last scan before this start saved them, kept until the
/// first scan (footage::State::last_lists).
pub struct LastList {
    source: String,
    recordings: Arc<Vec<Recording>>,
    files: Arc<FileList>,
}

/// The recordings and files of a vehicle not scanned since the start, as last saved: read once.
/// None: no list of the footage it has now.
fn last_list(app: &App, vehicle: &Vehicle) -> Result<Option<(Arc<Vec<Recording>>, Arc<FileList>)>, String> {
    let source = vehicle.source_key();
    // (held while it is read: several clips ask at once)
    let mut lists = app.footage.last_lists.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(l) = lists.get(&vehicle.id).filter(|l| l.source == source) {
        return Ok(Some((l.recordings.clone(), l.files.clone())));
    }
    let Some(last) = app.catalog.resume(&vehicle.id, &source).map_err(|e| format!("the footage catalog: {e}"))? else { return Ok(None) };
    let recordings = Arc::new(build_recordings(&last.files, &vehicle.id));
    lists.insert(vehicle.id.clone(), LastList { source, recordings: recordings.clone(), files: last.files.clone() });
    Ok(Some((recordings, last.files)))
}

/// What `vehicle` has protected now. `only`: asked about this one file alone, so of the recordings
/// only those of its folder are looked at. An error when it cannot be read, or is not known before
/// the first scan (what the last one saw is not there either).
pub fn protected(app: &App, vehicle: &Vehicle, only: Option<&str>) -> Result<Protected, String> {
    let rows = app.core.db().protected_set(&vehicle.id).map_err(|e| e.to_string())?;
    let mut p = Protected { beside: app.vehicles.protected_beside(&vehicle.id).map_err(|e| e.to_string())?, ..Default::default() };
    if rows.is_empty() && p.beside.is_empty() {
        return Ok(p);
    }
    // (the recordings of the footage the vehicle has now, not of a folder it had before)
    let state = app.state_of(&vehicle.id).filter(|s| s.scanned && s.root == vehicle.source_key());
    let scanned = state.is_some();
    let (recordings, files) = match state {
        Some(s) => (s.recordings, s.file_list),
        None => last_list(app, vehicle)?.ok_or_else(|| format!("vehicle {} has protected clips, and its footage is not scanned yet", vehicle.name))?,
    };
    // (asked about one file the list has: no drive needs to be measured)
    let new = only.is_none_or(|rel| !files.contains_key(rel));
    let mut more: Vec<String> = Vec::new();
    for r in recordings.iter().filter(|r| only.is_none_or(|rel| r.folder == dirname(rel))) {
        // (as inventory::mark_protected: one of its files is enough. Its own mark may be a moment old,
        // and has what a scan could not keep in the database)
        if r.protected || r.files().any(|(rel, _)| rows.contains(rel) || p.is_beside(rel)) {
            more.extend(r.files().map(|(rel, _)| rel.to_string()));
            let times = || r.files().filter(|(rel, _)| event_dir(rel).is_none()).filter_map(|(rel, _)| seconds(rel));
            if let (true, Some(first), Some(last)) = (new, times().min(), times().max()) {
                p.drives.entry(r.folder.clone()).or_default().push((first, last));
            }
        }
    }
    // (a row whose file is gone protects nothing by itself, as in Footage; before the first scan
    // its file may have another name now)
    p.events = more.iter().chain(rows.iter().filter(|rel| !scanned || files.contains_key(rel))).filter_map(|rel| event_dir(rel)).map(str::to_string).collect();
    if !scanned {
        for rel in &rows {
            p.unscanned.entry(basename(rel).to_string()).or_default().push(rel.clone());
        }
    }
    p.listed = Some(files);
    p.files = rows;
    p.files.extend(more);
    Ok(p)
}

/// The second in a clip's name.
fn seconds(rel: &str) -> Option<i64> {
    super::ts_from(basename(rel)).map(super::key_seconds)
}

impl Protected {
    fn is_beside(&self, rel: &str) -> bool {
        !self.beside.is_empty() && self.beside.contains(&rel.to_lowercase())
    }

    /// Whether the file at `rel`, its path below the vehicle's folder, is protected.
    pub fn holds(&self, rel: &str) -> bool {
        self.files.contains(rel) || self.is_beside(rel) || (!self.events.is_empty() && event_dir(rel).is_some_and(|dir| self.events.contains(dir))) || (!self.unscanned.is_empty() && self.moved(rel)) || self.late(rel)
    }

    /// Whether a clip that came after the last scan (one before this start, too) may go on a protected
    /// drive, which only the next scan can tell for sure: in its folder, and not a day away from it.
    fn late(&self, rel: &str) -> bool {
        let (Some(listed), Some(drives)) = (&self.listed, self.drives.get(dirname(rel))) else { return false };
        !listed.contains_key(rel) && seconds(rel).is_some_and(|at| drives.iter().any(|(first, last)| (first - LATE_S..=last + LATE_S).contains(&at)))
    }

    /// Whether a protected file may be this one under another path (inventory::moved_protection), which
    /// only a scan can tell for sure: the vehicle's folder set a level up or down, or its event folder
    /// renamed.
    fn moved(&self, rel: &str) -> bool {
        let event = |rel: &str| event_dir(rel).and_then(|dir| super::event_stamp(basename(dir), true)).map(str::to_string);
        let ends = |long: &str, short: &str| long.strip_suffix(short).is_some_and(|front| front.ends_with('/'));
        self.unscanned.get(basename(rel)).into_iter().flatten().any(|old| ends(old, rel) || ends(rel, old) || (event(rel).is_some() && event(rel) == event(old)))
    }
}
