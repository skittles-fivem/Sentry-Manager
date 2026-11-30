//! Small helpers for the converter's tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A scratch folder removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn tempdir() -> std::io::Result<TempDir> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!("lean-conv-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d)?;
    Ok(TempDir(std::fs::canonicalize(&d)?))
}

/// A copy of an MP4 (one video track) whose given samples last no time, as
/// in a car's file where two frames got the same time: their stts durations
/// are set to 0 and every other sample keeps its own (so the ones after move
/// earlier). Box sizes, stco/co64 offsets (moov before mdat) and the
/// mdhd/tkhd/mvhd durations are kept consistent; nothing else changes.
pub fn with_zero_length(mp4: &[u8], zero: &[usize]) -> Vec<u8> {
    fn be32(b: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
    }
    fn be64(b: &[u8], at: usize) -> u64 {
        u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
    }
    /// (start, size) of each box on the path, the last one the box itself
    fn find(b: &[u8], path: &[&[u8; 4]]) -> Option<Vec<(usize, usize)>> {
        let (mut o, mut e) = (0, b.len());
        let mut chain = vec![];
        for (depth, want) in path.iter().enumerate() {
            let mut hit = None;
            while o + 8 <= e {
                let size = be32(b, o) as usize;
                assert!(size >= 8 && o + size <= e, "plain 32-bit box sizes only");
                if &b[o + 4..o + 8] == *want {
                    hit = Some((o, size));
                    break;
                }
                o += size;
            }
            let (bo, bs) = hit?;
            chain.push((bo, bs));
            if depth + 1 < path.len() {
                o = bo + 8;
                e = bo + bs;
            }
        }
        Some(chain)
    }
    let mut b = mp4.to_vec();
    let stbl: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];
    let at = |name: &'static [u8; 4]| -> Vec<&'static [u8; 4]> { let mut p: Vec<&[u8; 4]> = stbl.to_vec(); p.push(name); p };
    let chain = find(&b, &at(b"stts")).expect("stts");
    let (so, ss) = *chain.last().unwrap();
    let mut durations: Vec<u32> = vec![];
    for i in 0..be32(&b, so + 12) as usize {
        let (c, d) = (be32(&b, so + 16 + 8 * i), be32(&b, so + 20 + 8 * i));
        durations.extend(std::iter::repeat(d).take(c as usize));
    }
    let before: u64 = durations.iter().map(|&d| d as u64).sum();
    for &k in zero {
        durations[k] = 0;
    }
    let mut entries: Vec<(u32, u32)> = vec![];
    for &d in &durations {
        match entries.last_mut() {
            Some(l) if l.1 == d => l.0 += 1,
            _ => entries.push((1, d)),
        }
    }
    let mut stts = vec![];
    stts.extend_from_slice(&((16 + 8 * entries.len()) as u32).to_be_bytes());
    stts.extend_from_slice(b"stts");
    stts.extend_from_slice(&[0, 0, 0, 0]);
    stts.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (c, d) in &entries {
        stts.extend_from_slice(&c.to_be_bytes());
        stts.extend_from_slice(&d.to_be_bytes());
    }
    let delta = stts.len() as i64 - ss as i64;
    let moov = chain[0].0;
    let mdat = find(&b, &[b"mdat"]).expect("mdat")[0].0;
    b.splice(so..so + ss, stts);
    for &(bo, bs) in &chain[..chain.len() - 1] {
        b[bo..bo + 4].copy_from_slice(&((bs as i64 + delta) as u32).to_be_bytes());
    }
    if moov < mdat && delta != 0 {
        if let Some(c) = find(&b, &at(b"stco")) {
            let co = c.last().unwrap().0;
            for i in 0..be32(&b, co + 12) as usize {
                let p = co + 16 + 4 * i;
                let v = (be32(&b, p) as i64 + delta) as u32;
                b[p..p + 4].copy_from_slice(&v.to_be_bytes());
            }
        }
        if let Some(c) = find(&b, &at(b"co64")) {
            let co = c.last().unwrap().0;
            for i in 0..be32(&b, co + 12) as usize {
                let p = co + 16 + 8 * i;
                let v = (be64(&b, p) as i64 + delta) as u64;
                b[p..p + 8].copy_from_slice(&v.to_be_bytes());
            }
        }
    }
    // the durations: mdhd in the track's time, tkhd and mvhd in the movie's
    let total: u64 = durations.iter().map(|&d| d as u64).sum();
    let header = |b: &[u8], path: &[&[u8; 4]]| find(b, path).unwrap().last().unwrap().0;
    let mdhd = header(&b, &[b"moov", b"trak", b"mdia", b"mdhd"]);
    let mvhd = header(&b, &[b"moov", b"mvhd"]);
    let tkhd = header(&b, &[b"moov", b"trak", b"tkhd"]);
    let wide = |b: &[u8], o: usize| b[o + 8] == 1;
    let ts = if wide(&b, mdhd) { be32(&b, mdhd + 28) } else { be32(&b, mdhd + 20) } as u64;
    let mts = if wide(&b, mvhd) { be32(&b, mvhd + 28) } else { be32(&b, mvhd + 20) } as u64;
    let movie = (total * mts + ts / 2) / ts;
    let mut put = |o: usize, v0: usize, v1: usize, v: u64| {
        if b[o + 8] == 1 {
            b[o + v1..o + v1 + 8].copy_from_slice(&v.to_be_bytes());
        } else {
            b[o + v0..o + v0 + 4].copy_from_slice(&(v as u32).to_be_bytes());
        }
    };
    put(mdhd, 24, 32, total);
    put(mvhd, 24, 32, movie);
    put(tkhd, 28, 36, movie);
    // an edit list showing the whole track (one that leaves out a zero-length
    // last frame) is shortened by the time taken out
    if let Some(c) = find(&b, &[b"moov", b"trak", b"edts", b"elst"]) {
        let e = c.last().unwrap().0;
        assert_eq!(be32(&b, e + 12), 1, "one edit");
        let removed = ((before - total) * mts + ts / 2) / ts;
        if b[e + 8] == 1 {
            let v = be64(&b, e + 16) - removed;
            b[e + 16..e + 24].copy_from_slice(&v.to_be_bytes());
        } else {
            let v = be32(&b, e + 16) as u64 - removed;
            b[e + 16..e + 20].copy_from_slice(&(v as u32).to_be_bytes());
        }
    }
    b
}
