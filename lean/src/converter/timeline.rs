//! src/main/converter/telemetryTimeline.js: every Tesla SEI record of an
//! H.264 original with its sample and time, and their mapping onto the
//! encoded file's samples (ordinal where the frame counts allow it, else by
//! nearest timestamp within one frame).

use super::error::{CError, CResult};
use super::frame_num::{undecodable_frames, FrameNumScanner, Undecodable};
use super::lead_in::{self, LeadIn};
use super::mp4w::{self, be32, to_number, Tree};
use super::tesla_sei::fingerprint;
use std::collections::HashSet;

fn terr(code: &str, m: impl Into<String>) -> CError {
    CError::new(if code.is_empty() { "INVALID_H264" } else { code }, m)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeiRecord {
    pub nal: Vec<u8>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct TimelineSample {
    pub sample_index: usize,
    pub pts_us: i64,
    pub duration_us: i64,
    pub has_telemetry: bool,
    pub sei_nals: Vec<SeiRecord>,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub source_sample_index: usize,
    pub source_pts_us: i64,
    pub nal: Vec<u8>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct Timeline {
    pub timescale: u32,
    pub length_size: usize,
    pub samples: Vec<TimelineSample>,
    pub events: Vec<Event>,
    pub lead_in: LeadIn,
    pub undecodable: Undecodable,
    /// the file has more than its video track (sound, text): the encode takes the pictures alone,
    /// and Tesla's own files have nothing else
    pub other_tracks: bool,
}

#[derive(Debug, Clone)]
pub struct MappedSample {
    pub pts_us: f64,
    pub picture_marker: bool,
    pub sei_nals: Vec<SeiRecord>,
}

/// A timeline kept while its clip is encoded somewhere else. As it is used it is about 1.5 MB for a
/// minute of footage (each record twice, with its fingerprint as text), and thousands of clips can wait
/// at the nodes of one job: packed, each record is there once, and its fingerprint is worked out again
/// from the same bytes. What `open` gives is the timeline that was packed, field for field.
#[derive(Debug, Clone)]
pub enum Kept {
    Whole(Timeline),
    Packed(Box<Packed>),
}

#[derive(Debug, Clone)]
pub struct Packed {
    /// without its samples and events
    rest: Timeline,
    /// each sample's time and duration
    times: Box<[(i64, i64)]>,
    /// the records one after the other, and the sample and length of each
    nals: Box<[u8]>,
    of: Box<[(u32, u32)]>,
}

impl Kept {
    pub fn packed(self) -> Kept {
        match self {
            Kept::Whole(t) => match Packed::of(&t) {
                Some(p) => Kept::Packed(Box::new(p)),
                None => Kept::Whole(t),
            },
            packed => packed,
        }
    }

    pub fn open(&self) -> std::borrow::Cow<'_, Timeline> {
        match self {
            Kept::Whole(t) => std::borrow::Cow::Borrowed(t),
            Kept::Packed(p) => std::borrow::Cow::Owned(p.open()),
        }
    }
}

impl Packed {
    /// None: a timeline that would not be the same again (one `extract` does not make).
    fn of(t: &Timeline) -> Option<Packed> {
        let records = || t.samples.iter().flat_map(|s| s.sei_nals.iter().map(move |r| (s, r)));
        let size: usize = records().map(|(_, r)| r.nal.len()).sum();
        let plain = t.samples.len() <= u32::MAX as usize
            && size <= u32::MAX as usize
            && t.samples.iter().enumerate().all(|(i, s)| s.sample_index == i && s.has_telemetry != s.sei_nals.is_empty())
            && t.events.len() == records().count()
            && t.events.iter().zip(records()).all(|(e, (s, r))| e.source_sample_index == s.sample_index && e.source_pts_us == s.pts_us && e.nal == r.nal && e.fingerprint == r.fingerprint)
            && records().all(|(_, r)| timeline_tesla_payload(&r.nal).is_some_and(|p| fingerprint(&p) == r.fingerprint));
        if !plain {
            return None;
        }
        let mut nals = Vec::with_capacity(size);
        let of = records().map(|(s, r)| {
            nals.extend_from_slice(&r.nal);
            (s.sample_index as u32, r.nal.len() as u32)
        }).collect();
        let rest = Timeline { timescale: t.timescale, length_size: t.length_size, samples: vec![], events: vec![], lead_in: t.lead_in.clone(), undecodable: t.undecodable.clone(), other_tracks: t.other_tracks };
        Some(Packed { rest, times: t.samples.iter().map(|s| (s.pts_us, s.duration_us)).collect(), nals: nals.into(), of })
    }

    fn open(&self) -> Timeline {
        let mut samples: Vec<TimelineSample> = self.times.iter().enumerate().map(|(i, &(pts_us, duration_us))| TimelineSample { sample_index: i, pts_us, duration_us, has_telemetry: false, sei_nals: vec![] }).collect();
        let mut events = Vec::with_capacity(self.of.len());
        let mut at = 0;
        for &(i, len) in &self.of {
            let nal = self.nals[at..at + len as usize].to_vec();
            at += len as usize;
            let fingerprint = timeline_tesla_payload(&nal).map(|p| fingerprint(&p)).unwrap_or_default();
            let s = &mut samples[i as usize];
            s.has_telemetry = true;
            events.push(Event { source_sample_index: i as usize, source_pts_us: s.pts_us, nal: nal.clone(), fingerprint: fingerprint.clone() });
            s.sei_nals.push(SeiRecord { nal, fingerprint });
        }
        Timeline { samples, events, ..self.rest.clone() }
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        std::mem::size_of::<Packed>() + self.times.len() * 16 + self.nals.len() + self.of.len() * 8
    }
}

/// parseH264Nals with the length-prefixed format
pub fn parse_length_prefixed(buf: &[u8], ls: usize) -> CResult<Vec<&[u8]>> {
    if ![1, 2, 4].contains(&ls) {
        return Err(terr("UNSUPPORTED_AVC", "AVC NAL length size must be 1, 2, or 4 bytes"));
    }
    let mut out = Vec::new();
    let mut c = 0;
    while c < buf.len() {
        if buf.len() - c < ls {
            return Err(terr("", "Truncated NAL length prefix"));
        }
        let mut size = 0usize;
        for k in 0..ls {
            size = (size << 8) | buf[c + k] as usize;
        }
        c += ls;
        if size == 0 {
            return Err(terr("", "Zero-length NAL unit is not valid AVC"));
        }
        if size > buf.len() - c {
            return Err(terr("", "NAL length exceeds sample boundary"));
        }
        out.push(&buf[c..c + size]);
        c += size;
    }
    Ok(out)
}

fn start_code(b: &[u8], o: usize) -> usize {
    if o + 3 < b.len() && b[o] == 0 && b[o + 1] == 0 && b[o + 2] == 0 && b[o + 3] == 1 {
        return 4;
    }
    if o + 2 < b.len() && b[o] == 0 && b[o + 1] == 0 && b[o + 2] == 1 {
        return 3;
    }
    0
}

/// parseH264Nals with the Annex-B format
pub fn parse_annex_b(buf: &[u8]) -> CResult<Vec<&[u8]>> {
    if buf.is_empty() {
        return Ok(vec![]);
    }
    let mut starts = Vec::new();
    let mut c = 0;
    while c < buf.len() {
        let w = start_code(buf, c);
        if w > 0 {
            starts.push((c, c + w));
            c += w;
        } else {
            c += 1;
        }
    }
    if starts.is_empty() || buf[..starts[0].0].iter().any(|&b| b != 0) {
        return Err(terr("", "Annex-B sample is missing an initial start code"));
    }
    let mut out = Vec::new();
    for (i, &(_, ns)) in starts.iter().enumerate() {
        let mut end = if i + 1 < starts.len() { starts[i + 1].0 } else { buf.len() };
        if i == starts.len() - 1 {
            while end > ns && buf[end - 1] == 0 {
                end -= 1;
            }
        }
        if end == ns {
            return Err(terr("", "Zero-length Annex-B NAL unit is not valid AVC"));
        }
        out.push(&buf[ns..end]);
    }
    Ok(out)
}

fn read_ordinary_box(b: &[u8], c: usize, end: usize, ctx: &str) -> CResult<([u8; 4], usize, usize)> {
    if end - c < 8 {
        return Err(terr("", format!("Truncated {ctx} box header")));
    }
    let size = be32(b, c) as usize;
    let mut t = [0u8; 4];
    t.copy_from_slice(&b[c + 4..c + 8]);
    if size < 8 || c + size > end {
        return Err(terr("", format!("Invalid {ctx} box size: {}", mp4w::type_str(&t))));
    }
    Ok((t, c + 8, c + size))
}

/// readAvcConfig: (NAL length size, avcC record)
pub(super) fn read_avc_config<'a>(tree: &Tree<'a>, track: usize) -> CResult<(usize, &'a [u8])> {
    let b = tree.find(track, b"stsd");
    if b.len() != 1 {
        return Err(terr("UNSUPPORTED_CONTAINER", "Video track must contain exactly one stsd box"));
    }
    let n = tree.node(b[0]);
    let (s, e) = (to_number(n.content, "stsd start").map_err(|_| terr("UNSUPPORTED_CONTAINER", "stsd start cannot be represented safely"))?, n.end as usize);
    let buf = tree.buf;
    if e - s < 8 {
        return Err(terr("", "Truncated stsd box"));
    }
    if buf[s] != 0 {
        return Err(terr("UNSUPPORTED_CONTAINER", "Unsupported stsd version"));
    }
    if be32(buf, s + 4) != 1 {
        return Err(terr("UNSUPPORTED_CONTAINER", "Exactly one AVC sample description is required"));
    }
    let (t, cs, ce) = read_ordinary_box(buf, s + 8, e, "sample description")?;
    if &t != b"avc1" && &t != b"avc3" {
        return Err(terr("UNSUPPORTED_CODEC", format!("Unsupported video sample description: {}", mp4w::type_str(&t))));
    }
    let child = cs + 78;
    if child > ce {
        return Err(terr("", format!("Truncated {} sample entry", mp4w::type_str(&t))));
    }
    let mut configs = Vec::new();
    let mut c = child;
    while c < ce {
        let (ct, ccs, cce) = read_ordinary_box(buf, c, ce, &format!("{} child", mp4w::type_str(&t)))?;
        if &ct == b"avcC" {
            configs.push((ccs, cce));
        }
        c = cce;
    }
    if configs.len() != 1 {
        return Err(terr("UNSUPPORTED_CONTAINER", "AVC sample description must contain exactly one avcC box"));
    }
    let (a, ae) = configs[0];
    if ae - a < 5 || buf[a] != 1 {
        return Err(terr("", "Invalid avcC configuration record"));
    }
    let lsm1 = buf[a + 4] & 3;
    if lsm1 == 2 {
        return Err(terr("UNSUPPORTED_AVC", "avcC declares the reserved 3-byte NAL length size"));
    }
    Ok((lsm1 as usize + 1, &buf[a..ae]))
}

/// The lenient unescape of telemetryTimeline.js (every 00 00 03 drops the 03).
fn unescape_lenient(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        out.push(x);
        zeros = if x == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// telemetryTimeline.js teslaPayload: any SEI NAL, any message in it.
pub fn timeline_tesla_payload(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.len() < 5 || nal[0] & 0x1f != 6 {
        return None;
    }
    let rbsp = unescape_lenient(&nal[1..]);
    let mut c = 0;
    while c < rbsp.len() && rbsp[c] != 0x80 {
        let t = super::tesla_sei::read_sei_field(&rbsp, &mut c);
        let s = super::tesla_sei::read_sei_field(&rbsp, &mut c);
        let (Some(t), Some(s)) = (t, s) else { return None };
        if s > rbsp.len() - c {
            return None;
        }
        let p = &rbsp[c..c + s];
        c += s;
        if t != 5 {
            continue;
        }
        let mut m = 0;
        while m < p.len() && p[m] == 0x42 {
            m += 1;
        }
        if m == 0 || m >= p.len() || p[m] != 0x69 {
            continue;
        }
        return Some(p[m + 1..].to_vec());
    }
    None
}

pub fn ticks_to_us(ticks: i128, timescale: u32) -> CResult<i64> {
    let scaled = ticks * 1_000_000;
    let d = timescale as i128;
    let r = if scaled >= 0 { (scaled + d / 2) / d } else { -((-scaled + d / 2) / d) };
    if r.abs() > mp4w::MAX_SAFE as i128 {
        return Err(terr("UNSUPPORTED_CONTAINER", "Sample timestamp cannot be represented safely"));
    }
    Ok(r as i64)
}

/// extractH264TelemetryTimeline(mp4Buffer)
pub fn extract(buf: &[u8]) -> CResult<Timeline> {
    extract_seen(buf, None)
}

/// Where each sample lies in the file, and how many of them last some time or are not the last
/// (what `frame_num::FrameNumScanner::describe_seen` counts as the clip's own).
pub fn sample_offsets(buf: &[u8]) -> CResult<(Vec<u64>, usize)> {
    let tree = mp4w::parse(buf)?;
    let (track, _) = mp4w::select_video_track(&tree)?;
    let samples = mp4w::build_sample_index(&tree, track)?;
    let tail = usize::from(samples.last().is_some_and(|s| s.duration == 0));
    Ok((samples.iter().map(|s| s.offset as u64).collect(), samples.len() - tail))
}

/// `extract`; `skipped`: the samples FFmpeg's decoder was seen not to show, for a clip whose
/// zero-length frames the model is not sure of (it is asked only then).
pub fn extract_seen(buf: &[u8], skipped: Option<&[usize]>) -> CResult<Timeline> {
    let tree = mp4w::parse_boxes(buf)?;
    let other_tracks = mp4w::tracks_with_unique_ids(&tree)?.len() > 1;
    // (what such a file cannot be converted for is most likely what wrote the other track)
    timeline_of(buf, &tree, skipped).map(|t| Timeline { other_tracks, ..t }).map_err(|e| if other_tracks && e.code == "UNSUPPORTED_CONTAINER" { terr(OTHER_TRACKS, e.message) } else { e })
}

/// A file with another track beside its video, made in a way the timeline cannot be read of.
pub const OTHER_TRACKS: &str = "EXTRA_TRACK";

fn timeline_of(buf: &[u8], tree: &Tree, skipped: Option<&[usize]>) -> CResult<Timeline> {
    mp4w::validate_edit_lists(tree)?;
    let (track, _) = mp4w::select_video_track(tree)?;
    let samples = mp4w::build_sample_index(tree, track)?;
    let timescale = mp4w::track_timescale(tree, track, |c, m| terr(c, m))?;
    let (ls, avcc) = read_avc_config(tree, track)?;
    let mut frames = FrameNumScanner::new(avcc);
    let mut out = Vec::with_capacity(samples.len());
    let mut events = Vec::new();
    for s in &samples {
        let start = to_number(s.offset, "Sample offset").map_err(|_| terr("UNSUPPORTED_CONTAINER", "Sample offset cannot be represented safely"))?;
        let au = &buf[start..start + s.size as usize];
        let nals = parse_length_prefixed(au, ls)?;
        frames.add(&nals);
        let mut seis = Vec::new();
        for n in &nals {
            if let Some(p) = timeline_tesla_payload(n) {
                seis.push(SeiRecord { nal: n.to_vec(), fingerprint: fingerprint(&p) });
            }
        }
        let pts = ticks_to_us(s.pts, timescale)?;
        let dur = ticks_to_us(s.duration as i128, timescale)?;
        for r in &seis {
            events.push(Event { source_sample_index: s.index, source_pts_us: pts, nal: r.nal.clone(), fingerprint: r.fingerprint.clone() });
        }
        out.push(TimelineSample { sample_index: s.index, pts_us: pts, duration_us: dur, has_telemetry: !seis.is_empty(), sei_nals: seis });
    }
    let lead = lead_in::describe(tree, track, &samples, timescale);
    let mut undecodable = frames.describe(&samples, timescale, &lead);
    if let Some(skipped) = skipped.filter(|_| undecodable.reason.as_deref() == Some("frame-num")) {
        undecodable = frames.describe_seen(&samples, timescale, &lead, skipped);
    }
    Ok(Timeline { timescale, length_size: ls, samples: out, events, lead_in: lead, undecodable, other_tracks: false })
}

/// An output sample for mapping: its time and (when known) duration, in µs.
#[derive(Debug, Clone, Copy)]
pub struct OutputSample {
    pub pts_us: f64,
    pub duration_us: Option<f64>,
}

fn nearest_output(unique: &[(f64, usize)], target: f64) -> Option<(f64, usize)> {
    let (mut lo, mut hi) = (0, unique.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if unique[mid].0 < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut c = Vec::new();
    if lo < unique.len() {
        c.push(unique[lo]);
    }
    if lo > 0 {
        c.push(unique[lo - 1]);
    }
    c.sort_by(|a, b| {
        let d = (a.0 - target).abs() - (b.0 - target).abs();
        let d = if d != 0.0 { d } else if a.0 != b.0 { a.0 - b.0 } else { a.1 as f64 - b.1 as f64 };
        d.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    c.first().copied()
}

fn nearest_distance(sorted: &[f64], target: f64) -> f64 {
    let (mut lo, mut hi) = (0, sorted.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if sorted[mid] < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut d = f64::INFINITY;
    if lo < sorted.len() {
        d = (sorted[lo] - target).abs();
    }
    if lo > 0 {
        d = d.min((sorted[lo - 1] - target).abs());
    }
    d
}

fn copy(r: &SeiRecord) -> SeiRecord {
    SeiRecord { nal: r.nal.clone(), fingerprint: r.fingerprint.clone() }
}

/// mapTimelineToOutput(sourceTimeline, outputSamples)
/// The output samples in the order their pictures are shown (by time; equal
/// times keep file order). With B-frames an encoder stores a frame before the
/// ones shown ahead of it, so the n-th frame shown is not the n-th sample.
fn display_order(outputs: &[OutputSample]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..outputs.len()).collect();
    order.sort_by(|&a, &b| outputs[a].pts_us.partial_cmp(&outputs[b].pts_us).unwrap().then(a.cmp(&b)));
    order
}

pub fn map_to_output(src: &Timeline, outputs: &[OutputSample]) -> CResult<Vec<MappedSample>> {
    for o in outputs {
        if !o.pts_us.is_finite() {
            return Err(CError::type_error("Every output sample must have a finite ptsUs"));
        }
    }
    let mut mapped: Vec<MappedSample> = outputs.iter().map(|o| MappedSample { pts_us: o.pts_us, picture_marker: true, sei_nals: vec![] }).collect();
    let shown = display_order(outputs);
    let ss = &src.samples;
    let tail = if ss.last().is_some_and(|s| s.duration_us == 0) { 1 } else { 0 };
    if undecodable_frames(Some(&src.undecodable)) > 0 {
        let dropped: HashSet<usize> = src.undecodable.samples.iter().copied().collect();
        if dropped.iter().all(|&i| i < ss.len() - tail) && ss.len() - tail - dropped.len() == outputs.len() {
            let mut out: isize = -1;
            for (i, s) in ss.iter().enumerate() {
                if i < ss.len() - tail && !dropped.contains(&i) {
                    out += 1;
                }
                for r in &s.sei_nals {
                    if out < 0 {
                        // mapped[-1] throws in Node (a dropped sample is never
                        // the first): refuse the same way
                        return Err(CError::type_error("Cannot read properties of undefined (reading 'seiNals')"));
                    }
                    mapped[shown[out as usize]].sei_nals.push(copy(r));
                }
            }
            return Ok(mapped);
        }
    }
    let ordinal = if ss.len() == outputs.len() && ss.len() > 10 {
        outputs.len()
    } else if ss.len() == outputs.len() + 1 && ss.last().is_some_and(|s| s.duration_us == 0) {
        outputs.len()
    } else {
        0
    };
    if ordinal > 0 {
        for i in 0..ordinal {
            for r in &ss[i].sei_nals {
                mapped[shown[i]].sei_nals.push(copy(r));
            }
        }
        if ss.len() == ordinal + 1 && ss.last().unwrap().duration_us == 0 {
            let last = shown[shown.len() - 1];
            for r in &ss.last().unwrap().sei_nals {
                mapped[last].sei_nals.push(copy(r));
            }
        }
        return Ok(mapped);
    }
    // outputTimingIndex
    let mut sorted: Vec<(f64, usize)> = outputs.iter().enumerate().map(|(i, o)| (o.pts_us, i)).collect();
    sorted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then(a.1.cmp(&b.1)));
    let mut unique: Vec<(f64, usize)> = Vec::new();
    for (k, s) in sorted.iter().enumerate() {
        if k == 0 || s.0 != sorted[k - 1].0 {
            unique.push(*s);
        }
    }
    let mut inferred = 0.0;
    for k in 1..unique.len() {
        let d = unique[k].0 - unique[k - 1].0;
        if d > 0.0 && (inferred == 0.0 || d < inferred) {
            inferred = d;
        }
    }
    let durations: Vec<f64> = outputs.iter().map(|o| match o.duration_us { Some(d) if d.is_finite() && d > 0.0 => d, _ => inferred }).collect();
    let mut gaps: Vec<f64> = ss.iter().filter(|s| !s.has_telemetry).map(|s| s.pts_us as f64).collect();
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    for ev in &src.events {
        let t = ev.source_pts_us as f64;
        let best = nearest_output(&unique, t);
        let Some(best) = best else { continue };
        let ed = (best.0 - t).abs();
        let gd = nearest_distance(&gaps, best.0);
        if ed <= durations[best.1] && gd > ed {
            mapped[best.1].sei_nals.push(SeiRecord { nal: ev.nal.clone(), fingerprint: ev.fingerprint.clone() });
        }
    }
    Ok(mapped)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn rec(n: u8) -> SeiRecord {
        SeiRecord { nal: vec![6, n], fingerprint: format!("f{n}") }
    }
    fn timeline(samples: Vec<(i64, i64, Vec<SeiRecord>)>) -> Timeline {
        let mut events = vec![];
        let ss = samples
            .into_iter()
            .enumerate()
            .map(|(i, (pts, dur, seis))| {
                for r in &seis {
                    events.push(Event { source_sample_index: i, source_pts_us: pts, nal: r.nal.clone(), fingerprint: r.fingerprint.clone() });
                }
                TimelineSample { sample_index: i, pts_us: pts, duration_us: dur, has_telemetry: !seis.is_empty(), sei_nals: seis }
            })
            .collect();
        Timeline {
            timescale: 1000,
            length_size: 4,
            samples: ss,
            events,
            lead_in: LeadIn { frames: Some(0), hold: 0, sync_sample_index: Some(0), reason: None, timescale: None, duration_ticks: None },
            undecodable: Undecodable { frames: Some(0), samples: vec![], reason: None, timescale: None, duration_ticks: None, zero_length: vec![], seen_skipped: None },
            other_tracks: false,
        }
    }
    /// A front camera's `n` pictures: a record with each, two or none with some.
    pub fn with_telemetry(n: i64) -> Timeline {
        use super::super::tesla_sei::build_sei;
        let sei = |n: u32| {
            let payload: Vec<u8> = (0..140u32).map(|k| (n.wrapping_mul(2_654_435_761).rotate_left(k % 32) >> 7) as u8).collect();
            let nal = build_sei(&payload);
            SeiRecord { fingerprint: fingerprint(&timeline_tesla_payload(&nal).unwrap()), nal }
        };
        timeline((0..n).map(|i| {
            let k = i as u32;
            (i * 27_777, if i == n - 1 { 0 } else { 27_777 }, match i % 50 { 7 => vec![], 9 => vec![sei(k), sei(k + 9999)], _ => vec![sei(k)] })
        }).collect())
    }
    #[test]
    fn a_packed_timeline_is_the_same_again_and_much_smaller() {
        let made = with_telemetry;
        let same = |a: &Timeline, b: &Timeline| assert_eq!(format!("{a:?}"), format!("{b:?}"));
        let mut t = made(2160);
        t.undecodable.zero_length = vec![4];
        t.undecodable.samples = vec![4, 5];
        t.other_tracks = true;
        let whole: usize = t.samples.iter().map(|s| 64 + s.sei_nals.iter().map(|r| 2 * (48 + r.nal.len() + 64 + 32) + 16).sum::<usize>()).sum();
        let kept = Kept::Whole(t.clone()).packed().packed();
        same(&kept.open(), &t);
        let Kept::Packed(p) = &kept else { panic!("it is packed") };
        println!("a timeline of 2160 pictures: about {} KB, packed {} KB", whole / 1024, p.bytes() / 1024);
        assert!(p.bytes() * 3 < whole, "{} of {whole}", p.bytes());
        for t in [made(0), made(1)] {
            same(&Kept::Whole(t.clone()).packed().open(), &t);
        }
        // one that would not come back as it was stays as it is
        let mut odd = [made(20), made(20), made(20), made(20)];
        odd[0].events.pop();
        odd[1].samples[3].has_telemetry = false;
        odd[2].samples[5].sample_index = 6;
        odd[3].samples[5].sei_nals[0].fingerprint = "f".repeat(64);
        odd[3].events[5].fingerprint = "f".repeat(64);
        for t in odd {
            let kept = Kept::Whole(t.clone()).packed();
            assert!(matches!(kept, Kept::Whole(_)));
            same(&kept.open(), &t);
        }
    }

    #[test]
    fn a_track_beside_the_video_is_seen() {
        let dir = super::super::testutil::tempdir().unwrap();
        for (name, sound) in [("plain", false), ("sound", true)] {
            let file = dir.path().join(format!("{name}.mp4"));
            let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=12:duration=0.5"];
            if sound {
                args.extend(["-f", "lavfi", "-i", "sine=duration=0.5", "-c:a", "aac"]);
            }
            args.extend(["-c:v", "libx264", "-bf", "0", "-pix_fmt", "yuv420p", "-use_editlist", "0"]);
            let r = std::process::Command::new("ffmpeg").args(&args).arg(&file).output().unwrap();
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
            assert_eq!(extract(&std::fs::read(&file).unwrap()).unwrap().other_tracks, sound, "{name}");
            // (sound that starts before the pictures, as ffmpeg writes it by default: said to be that)
            if sound {
                let made = std::process::Command::new("ffmpeg").args(["-v", "error", "-y", "-i"]).arg(&file).args(["-f", "lavfi", "-i", "sine=duration=0.5", "-map", "0:v", "-map", "1:a", "-c:v", "copy", "-c:a", "aac"]).arg(dir.path().join("edit.mp4")).status().unwrap();
                assert!(made.success());
                assert_eq!(extract(&std::fs::read(dir.path().join("edit.mp4")).unwrap()).unwrap_err().code, OTHER_TRACKS);
            }
        }
    }
    fn outs(n: usize) -> Vec<OutputSample> {
        (0..n).map(|i| OutputSample { pts_us: i as f64 * 33_333.0, duration_us: Some(33_333.0) }).collect()
    }

    #[test]
    fn zero_duration_tail_goes_to_the_last_picture() {
        let t = timeline(vec![(0, 33_333, vec![rec(1)]), (33_333, 33_333, vec![rec(2)]), (66_666, 0, vec![rec(3)])]);
        let m = map_to_output(&t, &outs(2)).unwrap();
        assert_eq!(m[0].sei_nals, vec![rec(1)]);
        assert_eq!(m[1].sei_nals, vec![rec(2), rec(3)]);
    }

    #[test]
    fn dropped_sample_records_go_to_the_frame_before() {
        let mut t = timeline((0..5).map(|i| (i * 33_333, 33_333, vec![rec(i as u8)])).collect());
        t.undecodable = Undecodable { frames: Some(1), samples: vec![2], reason: None, timescale: Some(1000), duration_ticks: Some(vec![33, 67, 33, 33]), zero_length: vec![], seen_skipped: None };
        let m = map_to_output(&t, &outs(4)).unwrap();
        assert_eq!(m[1].sei_nals, vec![rec(1), rec(2)]);
        assert_eq!(m[2].sei_nals, vec![rec(3)]);
    }

    // B-frames: the encoder stores pictures 0 3 1 2 6 4 5 ... (each P before
    // the B pictures shown ahead of it), so sample n is not the n-th picture shown
    fn reordered(shown_at: &[usize]) -> Vec<OutputSample> {
        shown_at.iter().map(|&k| OutputSample { pts_us: k as f64 * 33_333.0, duration_us: Some(33_333.0) }).collect()
    }

    #[test]
    fn each_record_goes_to_the_picture_shown_in_its_place() {
        let order = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 11, 10];
        let t = timeline((0..12).map(|i| (i * 33_333, 33_333, vec![rec(i as u8)])).collect());
        let m = map_to_output(&t, &reordered(&order)).unwrap();
        for (sample, &k) in order.iter().enumerate() {
            assert_eq!(m[sample].sei_nals, vec![rec(k as u8)], "sample {sample} is the picture shown {k}th");
        }
        let mut tail = timeline((0..13).map(|i| (i * 33_333, if i == 12 { 0 } else { 33_333 }, vec![rec(i as u8)])).collect());
        tail.samples[12].pts_us = 12 * 33_333;
        let m = map_to_output(&tail, &reordered(&order)).unwrap();
        assert_eq!(m[10].sei_nals, vec![rec(11), rec(12)], "the zero-duration tail goes to the last picture shown, not the last sample");
        assert_eq!(m[11].sei_nals, vec![rec(10)]);
    }

    #[test]
    fn a_zero_length_samples_records_go_to_the_frame_before() {
        // sample 2 lasts no time (sample 3 starts at its time): left out like a skipped frame
        let mut t = timeline(vec![(0, 33_333, vec![rec(0)]), (33_333, 33_333, vec![rec(1)]), (66_666, 0, vec![rec(2)]), (66_666, 33_333, vec![rec(3)]), (99_999, 33_333, vec![])]);
        t.undecodable = Undecodable { frames: Some(1), samples: vec![2], reason: None, timescale: Some(1000), duration_ticks: Some(vec![33, 33, 33, 33]), zero_length: vec![2], seen_skipped: None };
        let m = map_to_output(&t, &outs(4)).unwrap();
        assert_eq!(m[0].sei_nals, vec![rec(0)]);
        assert_eq!(m[1].sei_nals, vec![rec(1), rec(2)]);
        assert_eq!(m[2].sei_nals, vec![rec(3)]);
        assert!(m[3].sei_nals.is_empty());
        // and two together, the second record of the pair after the first
        let mut t = timeline(vec![(0, 33_333, vec![rec(0)]), (33_333, 0, vec![rec(1)]), (33_333, 0, vec![rec(2)]), (33_333, 33_333, vec![rec(3)])]);
        t.undecodable = Undecodable { frames: Some(2), samples: vec![1, 2], reason: None, timescale: Some(1000), duration_ticks: Some(vec![33, 33]), zero_length: vec![1, 2], seen_skipped: None };
        let m = map_to_output(&t, &outs(2)).unwrap();
        assert_eq!(m[0].sei_nals, vec![rec(0), rec(1), rec(2)]);
        assert_eq!(m[1].sei_nals, vec![rec(3)]);
    }

    #[test]
    fn a_dropped_sample_goes_to_the_picture_shown_before_it() {
        let mut t = timeline((0..13).map(|i| (i * 33_333, 33_333, vec![rec(i as u8)])).collect());
        t.undecodable = Undecodable { frames: Some(1), samples: vec![4], reason: None, timescale: Some(1000), duration_ticks: None, zero_length: vec![], seen_skipped: None };
        let order = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 11, 10];
        let m = map_to_output(&t, &reordered(&order)).unwrap();
        assert_eq!(m[1].sei_nals, vec![rec(3), rec(4)], "sample 1 is the 4th picture shown");
        assert_eq!(m[5].sei_nals, vec![rec(5)]);
        assert_eq!(m[4].sei_nals, vec![rec(7)]);
    }

    #[test]
    fn timestamp_mapping_within_one_frame_and_not_nearer_a_gap() {
        // 3 samples, 2 outputs: not ordinal
        let t = timeline(vec![(0, 33_333, vec![rec(1)]), (33_333, 33_333, vec![]), (500_000, 33_333, vec![rec(3)])]);
        let m = map_to_output(&t, &outs(2)).unwrap();
        assert_eq!(m[0].sei_nals, vec![rec(1)]);
        assert!(m[1].sei_nals.is_empty(), "too far, and the gap sample is as near");
    }
}
