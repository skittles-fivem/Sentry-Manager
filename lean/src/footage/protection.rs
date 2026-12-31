//! Which files of a vehicle the owner protected (Footage), for work that asks about many of them or
//! right before it touches one: the Encoder, which never replaces a protected recording's clips.

use super::inventory::{basename, dirname};
use super::mdb::DbResult;
use super::vehicles::Vehicle;
use crate::app::App;
use std::collections::{HashMap, HashSet};

/// The protected files of a vehicle, read once: asking about one reads nothing.
#[derive(Default)]
pub struct Protected {
    /// the files protected, and the others of their recordings
    files: HashSet<String>,
    /// what a vehicle on the same share protects, in lower case (Vehicles::protected_beside)
    beside: HashSet<String>,
    /// the event folders with a protected file: one recording each, also for a file no scan saw yet
    events: HashSet<String>,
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

/// What `vehicle` has protected now. `only`: asked about this one file alone, so of the recordings
/// only those of its folder are looked at. An error when it cannot be read.
pub fn protected(app: &App, vehicle: &Vehicle, only: Option<&str>) -> DbResult<Protected> {
    let mut p = Protected { files: app.core.db().protected_set(&vehicle.id)?, beside: app.vehicles.protected_beside(&vehicle.id)?, ..Default::default() };
    if p.files.is_empty() && p.beside.is_empty() {
        return Ok(p);
    }
    // (the recordings of the footage the vehicle has now, not of a folder it had before)
    let state = app.state_of(&vehicle.id).filter(|s| s.scanned && s.root == vehicle.source_key());
    if state.is_none() {
        for rel in &p.files {
            p.unscanned.entry(basename(rel).to_string()).or_default().push(rel.clone());
        }
    }
    let mut more: Vec<String> = Vec::new();
    for r in state.iter().flat_map(|s| s.recordings.iter()).filter(|r| only.is_none_or(|rel| r.folder == dirname(rel))) {
        // (as inventory::mark_protected: one of its files is enough. Its own mark may be a moment old,
        // and has what a scan could not keep in the database)
        if r.protected || r.files().any(|(rel, _)| p.files.contains(rel) || p.is_beside(rel)) {
            more.extend(r.files().map(|(rel, _)| rel.to_string()));
        }
    }
    p.files.extend(more);
    p.events = p.files.iter().filter_map(|rel| event_dir(rel)).map(str::to_string).collect();
    Ok(p)
}

impl Protected {
    fn is_beside(&self, rel: &str) -> bool {
        !self.beside.is_empty() && self.beside.contains(&rel.to_lowercase())
    }

    /// Whether the file at `rel`, its path below the vehicle's folder, is protected.
    pub fn holds(&self, rel: &str) -> bool {
        self.files.contains(rel) || self.is_beside(rel) || (!self.events.is_empty() && event_dir(rel).is_some_and(|dir| self.events.contains(dir))) || (!self.unscanned.is_empty() && self.moved(rel))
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
