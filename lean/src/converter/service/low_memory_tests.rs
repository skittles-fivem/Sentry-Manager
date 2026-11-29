//! Low memory (crate::low_memory) in conversions: one clip encoded and verified at once over
//! every job and worker while it is on (super::super::gate), as before while it is off, the
//! switch taking effect at the next clip, a waiting worker stopping on a Cancel, and the same
//! output bytes either way. Each test holds low_memory::TEST_LOCK and gives its own threads
//! their setting (low_memory::test_scope), so no other test sees it on.

use super::*;
use crate::low_memory::{self, test_scope};
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

fn lock() -> MutexGuard<'static, ()> {
    low_memory::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// An ffmpeg that marks each encode in `<dir>/running` while it runs (after a short wait, so
/// clips running at once are seen at once), waits while `<dir>/hold` is there, appends a line to
/// `<dir>/log`, and touches `<dir>/overlap` when an encode that started after `<dir>/strict`
/// appeared saw another one running.
fn counting_ffmpeg(dir: &Path) -> String {
    fs::create_dir_all(dir.join("running")).unwrap();
    let d = dir.to_string_lossy();
    let p = dir.join("ffmpeg-counting.sh");
    fs::write(
        &p,
        format!(
            r#"#!/bin/sh
D="{d}"
case "$*" in *-progress*)
  s=0; [ -f "$D/strict" ] && s=1
  m="$D/running/$$"
  touch "$m"
  echo "$$" >> "$D/log"
  while [ -f "$D/hold" ]; do sleep 0.05; done
  sleep 0.4
  [ "$s" = 1 ] && [ "$(ls "$D/running" | wc -l)" -gt 1 ] && touch "$D/overlap"
  ffmpeg "$@"; rc=$?
  [ "$s" = 1 ] && [ "$(ls "$D/running" | wc -l)" -gt 1 ] && touch "$D/overlap"
  rm -f "$m"
  exit $rc;;
esac
exec ffmpeg "$@"
"#
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p.to_string_lossy().to_string()
}

fn running(dir: &Path) -> usize {
    fs::read_dir(dir.join("running")).map(|d| d.count()).unwrap_or(0)
}

fn encodes(dir: &Path) -> usize {
    fs::read_to_string(dir.join("log")).map(|s| s.lines().count()).unwrap_or(0)
}

fn all_converted(job: &Value, n: usize) {
    assert_eq!(job["state"], "completed", "{job}");
    let items = job["items"].as_array().unwrap();
    assert_eq!(items.len(), n);
    for i in items {
        assert_eq!(i["resultCode"], "converted", "{}", i["relativePath"]);
    }
}

/// Two jobs (two converters in this process), each two clips at once: two at once in all
/// while it is off (as always), one at a time while it is on.
fn two_jobs(on: bool) -> (bool, usize) {
    let tag = if on { "lowmem-on" } else { "lowmem-off" };
    let dir = fixtures().dir.join(format!("{tag}-{}", super::super::super::jobstore::random_uuid().unwrap()));
    let ffmpeg = counting_ffmpeg(&dir);
    fs::write(dir.join("strict"), b"").unwrap();
    let (a, b) = (make_base(&format!("{tag}-a"), 2), make_base(&format!("{tag}-b"), 2));
    let (ca, cb) = (open(&a, &ffmpeg, "ffprobe", None), open(&b, &ffmpeg, "ffprobe", None));
    ca.start().unwrap();
    cb.start().unwrap();
    let ia = ca.service.start(&config(&a, "separate", "direct", 2)).unwrap();
    let ib = cb.service.start(&config(&b, "separate", "direct", 2)).unwrap();
    all_converted(&ca.service.when_idle(&ia).unwrap(), 2);
    all_converted(&cb.service.when_idle(&ib).unwrap(), 2);
    ca.shutdown();
    cb.shutdown();
    let overlap = dir.join("overlap").exists();
    let n = encodes(&dir);
    for d in [&a, &b, &dir] {
        fs::remove_dir_all(d).unwrap();
    }
    (overlap, n)
}

#[test]
fn on_one_clip_at_a_time_over_two_jobs_and_their_workers() {
    if !available() {
        eprintln!("skipped: needs ffmpeg with libx265");
        return;
    }
    let _l = lock();
    let _s = test_scope::setting(true);
    let (overlap, n) = two_jobs(true);
    assert_eq!(n, 4, "every clip encoded once");
    assert!(!overlap, "two clips were encoded at once with Low memory on");
}

#[test]
fn off_the_clips_run_at_once_as_before() {
    if !available() {
        eprintln!("skipped: needs ffmpeg with libx265");
        return;
    }
    let _l = lock();
    let _s = test_scope::setting(false);
    let (overlap, n) = two_jobs(false);
    assert_eq!(n, 4);
    assert!(overlap, "off: the job's clips (and the other job's) run at once, as they always did");
}

#[test]
fn turned_on_mid_job_the_next_clip_waits_for_the_running_ones() {
    if !available() {
        eprintln!("skipped: needs ffmpeg with libx265");
        return;
    }
    let _l = lock();
    let setting = test_scope::setting(false);
    let dir = fixtures().dir.join(format!("lowmem-switch-{}", super::super::super::jobstore::random_uuid().unwrap()));
    let ffmpeg = counting_ffmpeg(&dir);
    fs::write(dir.join("hold"), b"").unwrap();
    let base = make_base("lowmem-switch", 4);
    let c = open(&base, &ffmpeg, "ffprobe", None);
    c.start().unwrap();
    let id = c.service.start(&config(&base, "separate", "direct", 2)).unwrap();
    assert!(until(|| running(&dir) == 2, 60_000), "off: two clips encode at once");
    // on now: the two running clips finish; each clip after them runs alone
    setting.set(true);
    fs::write(dir.join("strict"), b"").unwrap();
    fs::remove_file(dir.join("hold")).unwrap();
    all_converted(&c.service.when_idle(&id).unwrap(), 4);
    assert_eq!(encodes(&dir), 4);
    assert!(!dir.join("overlap").exists(), "a clip started after the switch ran beside another");
    // and off again: a waiting worker goes at once
    setting.set(false);
    c.shutdown();
    fs::remove_dir_all(&base).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_worker_waiting_for_its_turn_stops_on_cancel_and_pause() {
    if !available() {
        eprintln!("skipped: needs ffmpeg with libx265");
        return;
    }
    let _l = lock();
    let _s = test_scope::setting(true);
    let dir = fixtures().dir.join(format!("lowmem-cancel-{}", super::super::super::jobstore::random_uuid().unwrap()));
    let ffmpeg = counting_ffmpeg(&dir);
    fs::write(dir.join("hold"), b"").unwrap();
    let (a, b, p) = (make_base("lowmem-holder", 1), make_base("lowmem-waiter", 2), make_base("lowmem-paused", 1));
    let (ca, cb, cp) = (open(&a, &ffmpeg, "ffprobe", None), open(&b, &ffmpeg, "ffprobe", None), open(&p, &ffmpeg, "ffprobe", None));
    for c in [&ca, &cb, &cp] {
        c.start().unwrap();
    }
    let ia = ca.service.start(&config(&a, "separate", "direct", 1)).unwrap();
    assert!(until(|| running(&dir) == 1, 60_000), "the first job's clip holds the one place");
    let ib = cb.service.start(&config(&b, "separate", "direct", 2)).unwrap();
    let ip = cp.service.start(&config(&p, "separate", "direct", 1)).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(encodes(&dir), 1, "the other jobs wait their turn");
    // a pause while it waits: the job parks (its clip back in the queue, not begun)
    cp.service.pause(&ip).unwrap();
    assert!(until(|| cp.service.get(&ip).unwrap()["state"] == "paused", 10_000), "paused while waiting: {}", cp.service.get(&ip).unwrap());
    // a cancel while they wait: the job ends at once, the clip that holds the place runs on
    let t = Instant::now();
    let job = cb.service.cancel(&ib).unwrap();
    assert!(t.elapsed() < Duration::from_secs(10), "the cancel took {:?}", t.elapsed());
    assert_eq!(job["state"], "cancelled");
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["state"] == "cancelled"), "{job}");
    assert_eq!(running(&dir), 1, "the first job's clip still encoding");
    fs::remove_file(dir.join("hold")).unwrap();
    all_converted(&ca.service.when_idle(&ia).unwrap(), 1);
    cp.service.resume(&ip).unwrap();
    all_converted(&cp.service.when_idle(&ip).unwrap(), 1);
    for c in [ca, cb, cp] {
        c.shutdown();
    }
    for d in [&a, &b, &p, &dir] {
        fs::remove_dir_all(d).unwrap();
    }
}

/// The same clip converted with the setting off and on (libx265 on one frame thread, a Full
/// verify): the same bytes, verified both times, and on, the original and the converted copy
/// decoded on one thread (the only options it changes).
#[test]
fn on_or_off_the_output_is_the_same_bytes_and_verified() {
    if !available() {
        eprintln!("skipped: needs ffmpeg with libx265");
        return;
    }
    let _l = lock();
    let setting = test_scope::setting(false);
    let mut out = vec![];
    for on in [false, true] {
        setting.set(on);
        let base = make_base(if on { "lowmem-bytes-on" } else { "lowmem-bytes-off" }, 1);
        // (a copy of its own: the fixture's records its runs in "$0.args")
        let ffmpeg = base.join("ffmpeg-one-frame-thread");
        fs::copy(&fixtures().ffmpeg, &ffmpeg).unwrap();
        let c = open(&base, ffmpeg.to_str().unwrap(), "ffprobe", None);
        c.start().unwrap();
        let mut cfg = config(&base, "separate", "direct", 1);
        cfg["lanes"] = json!([{ "device": "cpu", "concurrency": 1 }]);
        cfg["verifyMode"] = json!("full");
        let id = c.service.start(&cfg).unwrap();
        let job = c.service.when_idle(&id).unwrap();
        c.shutdown();
        all_converted(&job, 1);
        let ran = ffmpeg_calls(&ffmpeg, &base);
        let threads_before_input = |c: &Vec<String>| c.windows(2).position(|w| w[0] == "-threads" && w[1] == "1").is_some_and(|t| c.iter().position(|a| a == "-i").is_some_and(|i| t < i));
        let encode = ran.iter().find(|c| c.windows(2).any(|w| w[0] == "-i" && w[1].starts_with("<base>/")) && c.iter().any(|a| a == "libx265")).expect("the encode");
        let decode = ran.iter().find(|c| c.iter().any(|a| a == "null") && c.iter().any(|a| a == "-xerror")).expect("the verify's full decode");
        assert_eq!(threads_before_input(encode), on, "{encode:?}");
        assert_eq!(threads_before_input(decode), on, "{decode:?}");
        // (the encoder's own options are the same)
        let after_input = |c: &Vec<String>| c[c.iter().position(|a| a == "-i").unwrap()..].to_vec();
        out.push((sha(&output_of(&base, "separate", &clip_name(0))), after_input(encode)));
        fs::remove_dir_all(&base).unwrap();
    }
    setting.set(false);
    assert_eq!(out[0].1, out[1].1, "the encode's arguments after its input");
    assert_eq!(out[0].0, out[1].0, "the same output bytes off and on");
}
