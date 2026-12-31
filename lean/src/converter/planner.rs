//! src/main/converter/encoderPlanner.js: the ffmpeg arguments of an encode
//! (GPU and CPU encoders, constant quality or bitrate, lead-in hold, device
//! choice), GPU decode arguments, the probe that proves an encoder works,
//! the planner that picks one (VAAPI / QSV / NVENC / AMF, then the CPU), and
//! the bitrate rules.

use super::process::{RunOptions, Runner};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SAFE_FLOOR_H265: i64 = 250_000;
pub const SAFE_FLOOR_AV1: i64 = 200_000;
pub const DEFAULT_PROBE_BITRATE: f64 = 500_000.0;
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 10_000;
pub const CPU_PROBE_TIMEOUT_MS: u64 = 45_000;

pub fn hardware_candidates(family: &str, platform: &str) -> &'static [&'static str] {
    match (family, platform) {
        ("h265", "win32") => &["hevc_nvenc", "hevc_qsv", "hevc_amf"],
        ("h265", "darwin") => &["hevc_videotoolbox"],
        ("h265", "linux") => &["hevc_nvenc", "hevc_qsv", "hevc_amf", "hevc_vaapi"],
        ("av1", "win32") => &["av1_nvenc", "av1_qsv", "av1_amf"],
        ("av1", "darwin") => &["av1_videotoolbox"],
        ("av1", "linux") => &["av1_nvenc", "av1_qsv", "av1_amf", "av1_vaapi"],
        _ => &[],
    }
}

pub fn cpu_candidates(family: &str) -> &'static [&'static str] {
    match family {
        "h265" => &["libx265"],
        "av1" => &["libsvtav1", "libaom-av1"],
        _ => &[],
    }
}

fn require_family(codec: &str) -> Result<(), String> {
    if codec == "h265" || codec == "av1" {
        Ok(())
    } else {
        Err(format!("Unsupported encoder family: {codec}"))
    }
}

pub fn bitrate_floor(codec: &str) -> i64 {
    if codec == "av1" {
        SAFE_FLOOR_AV1
    } else {
        SAFE_FLOOR_H265
    }
}

pub fn encoder_belongs_to_family(codec: &str, encoder: &str) -> bool {
    cpu_candidates(codec).contains(&encoder) || ["win32", "darwin", "linux"].iter().any(|p| hardware_candidates(codec, p).contains(&encoder))
}

/// cpuPresetFrom(CPU_ENCODER_PRESET): (x265 preset, svt-av1 preset, aom cpu-used)
pub fn cpu_preset(value: Option<&str>) -> (&'static str, &'static str, &'static str) {
    match value.unwrap_or("").trim().to_lowercase().as_str() {
        "fast" => ("fast", "9", "7"),
        "faster" => ("faster", "10", "8"),
        _ => ("medium", "8", "6"),
    }
}

fn quality_value(table: &str, level: &str) -> &'static str {
    let i = match level {
        "high" => 0,
        "balanced" => 1,
        _ => 2,
    };
    match table {
        "hw51" => ["24", "28", "32"][i],
        "hw255" => ["96", "112", "128"][i],
        "videotoolbox" => ["65", "55", "45"][i],
        "x265" => ["22", "26", "30"][i],
        _ => ["30", "36", "42"][i],
    }
}

/// The number an encoder gets for a quality level (quality_rate_args): where the speed tuner starts
pub fn quality_number(codec: &str, encoder: &str, level: &str) -> i64 {
    let table = match encoder {
        "libx265" => "x265",
        "libsvtav1" | "libaom-av1" => "av1crf",
        e if codec == "av1" && (e.ends_with("_amf") || e.ends_with("_vaapi")) => "hw255",
        _ => "hw51",
    };
    quality_value(table, level).parse().unwrap_or(1)
}

fn v(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

pub fn quality_rate_args(codec: &str, encoder: &str, level: &str) -> Result<Vec<String>, String> {
    if !["high", "balanced", "small"].contains(&level) {
        return Err(format!("Unknown quality level: {level}"));
    }
    let p = |t| quality_value(t, level);
    Ok(if encoder.ends_with("_nvenc") {
        v(&["-rc", "vbr", "-cq", p("hw51"), "-b:v", "0"])
    } else if encoder.ends_with("_qsv") {
        v(&["-global_quality", p("hw51")])
    } else if encoder.ends_with("_amf") {
        let qp = if codec == "av1" { p("hw255") } else { p("hw51") };
        v(&["-rc", "cqp", "-qp_i", qp, "-qp_p", qp])
    } else if encoder.ends_with("_vaapi") {
        if codec == "av1" {
            v(&["-rc_mode", "CQP", "-global_quality", p("hw255")])
        } else {
            v(&["-rc_mode", "CQP", "-qp", p("hw51")])
        }
    } else if encoder.ends_with("_videotoolbox") {
        v(&["-q:v", p("videotoolbox")])
    } else if encoder == "libx265" {
        v(&["-crf", p("x265")])
    } else if encoder == "libaom-av1" {
        v(&["-crf", p("av1crf"), "-b:v", "0"])
    } else {
        v(&["-crf", p("av1crf")])
    })
}

fn js_round(x: f64) -> i64 {
    super::contracts::js_round(x) as i64
}

pub fn bitrate_args(encoder: &str, bitrate: f64) -> Vec<String> {
    let r = js_round(bitrate);
    if encoder == "hevc_nvenc" {
        return vec!["-rc".into(), "vbr".into(), "-b:v".into(), r.to_string(), "-maxrate".into(), r.to_string(), "-bufsize".into(), (2 * r).to_string()];
    }
    vec!["-b:v".into(), r.to_string()]
}

/// An encoding device (encodeDevices.js), as far as the planner needs it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Device {
    pub id: String,
    pub kind: String,
    pub vendor: Option<String>,
    pub node: Option<String>,
    pub index: Option<i64>,
    pub name: Option<String>,
    /// a node's own encoders per family
    pub encoders: HashMap<String, String>,
}

fn device_node(d: &Device) -> Result<String, String> {
    match &d.node {
        Some(n) if !n.is_empty() => Ok(n.clone()),
        _ => Err("device.node must be a non-empty path".into()),
    }
}

fn device_index(d: &Device) -> Result<String, String> {
    match d.index {
        Some(i) if i >= 0 => Ok(i.to_string()),
        _ => Err("device.index must be a non-negative integer".into()),
    }
}

/// above any CPU number a kernel gives (Node and Rust then count the same)
const CPU_ID_LIMIT: u64 = 1 << 22;

/// String.prototype.trim
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// "0-3,8,10-11" -> 7; 0 when it is not a CPU list (cpuListCount)
pub fn cpu_list_count(list: &str) -> usize {
    let num = |t: &str| if !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit()) { Some(t.parse::<u64>().unwrap_or(u64::MAX)) } else { None };
    let mut n = 0u64;
    for part in list.split(',') {
        let part = js_trim(part);
        let (lo, hi) = match part.split_once('-') {
            Some((a, b)) => match (num(a), num(b)) {
                (Some(a), Some(b)) => (a, b),
                _ => return 0,
            },
            None => match num(part) {
                Some(a) => (a, a),
                None => return 0,
            },
        };
        if hi < lo || hi >= CPU_ID_LIMIT {
            return 0;
        }
        n += hi - lo + 1;
    }
    n as usize
}

/// This process's path in one cgroup hierarchy (/proc/self/cgroup lines are
/// "id:controllers:path"), "" when it is not listed (cgroupPath)
fn cgroup_path<'a>(file: &'a str, wanted: impl Fn(&str, &str) -> bool) -> &'a str {
    for raw in file.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let Some(a) = line.find(':') else { continue };
        let Some(b) = line[a + 1..].find(':').map(|i| a + 1 + i) else { continue };
        let path = &line[b + 1..];
        if path.starts_with('/') && wanted(&line[..a], &line[a + 1..b]) {
            return path;
        }
    }
    ""
}

/// root, then each folder down to this process's cgroup under it (cgroupDirs)
fn cgroup_dirs(root: &str, path: &str) -> Vec<String> {
    let mut dirs = vec![root.to_string()];
    let mut dir = root.to_string();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        dir = format!("{dir}/{part}");
        dirs.push(dir.clone());
    }
    dirs
}

/// The smallest CPU limit (compose cpus: 2.5 -> 2.5) of this process's cgroup
/// and every cgroup above it that it can see, or None: cgroup v2 cpu.max, v1
/// cfs quota (cgroupCpuLimit; work_limits::cgroup_cpus reads only this one and the root)
pub fn cgroup_cpu_limit(read: &dyn Fn(&str) -> String) -> Option<f64> {
    use crate::viewer::js::number_str;
    let file = read("/proc/self/cgroup");
    let mut found = Vec::new();
    for d in cgroup_dirs("/sys/fs/cgroup", cgroup_path(&file, |id, controllers| id == "0" && controllers.is_empty())) {
        let v = read(&format!("{d}/cpu.max"));
        let mut parts = js_trim(&v).split_whitespace();
        let (q, p) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if !q.is_empty() && q != "max" && number_str(q) > 0.0 && number_str(p) > 0.0 {
            found.push(number_str(q) / number_str(p));
        }
    }
    let v1 = cgroup_path(&file, |id, controllers| id != "0" && controllers.split(',').any(|c| c == "cpu"));
    for root in ["/sys/fs/cgroup/cpu", "/sys/fs/cgroup/cpu,cpuacct"] {
        for d in cgroup_dirs(root, v1) {
            let num = |f: &str| {
                let v = read(&format!("{d}/{f}"));
                let v = js_trim(&v);
                if v.is_empty() { f64::NAN } else { number_str(v) }
            };
            let (q, p) = (num("cpu.cfs_quota_us"), num("cpu.cfs_period_us"));
            if q > 0.0 && p > 0.0 {
                found.push(q / p);
            }
        }
    }
    found.into_iter().filter(|n| n.is_finite() && *n < 9_007_199_254_740_992.0).reduce(f64::min)
}

/// Cpus_allowed_list in /proc/self/status: the CPUs this process may run on (allowedCpus)
fn allowed_cpus(status: &str) -> usize {
    for line in status.split('\n') {
        let Some(list) = line.strip_prefix("Cpus_allowed_list:") else { continue };
        let list = js_trim(list);
        return if !list.is_empty() && !list.contains(char::is_whitespace) { cpu_list_count(list) } else { 0 };
    }
    0
}

/// The CPUs this process may use: its CPU affinity (a cpuset) and its
/// cgroup CPU limit rounded up, whichever is smaller; 0 when unknown (usableCpus)
pub fn usable_cpus(read: &dyn Fn(&str) -> String) -> usize {
    let allowed = allowed_cpus(&read("/proc/self/status"));
    match cgroup_cpu_limit(read) {
        None => allowed,
        Some(limit) => {
            let capped = (limit.ceil() as usize).max(1);
            if allowed > 0 { allowed.min(capped) } else { capped }
        }
    }
}

/// libavcodec's own decoder thread count when left to choose (threads auto): one more than
/// the CPUs in this process's affinity, at most 16 (MAX_AUTO_THREADS). It does not see a
/// cgroup CPU limit (compose `cpus:`), so in a container limited to 2 of 16 CPUs it starts 16
/// frame threads, each holding frames of its own, that can never run at once.
const FFMPEG_MAX_AUTO_THREADS: usize = 16;

/// The `-threads` for a CPU decode: Some(the CPU limit rounded up, plus one, as ffmpeg's own
/// rule counts) only when a cgroup CPU limit is below what ffmpeg would count from the
/// affinity; None (ffmpeg's own choice, unchanged) otherwise. A decoder's frames are the same
/// at any thread count; past the limit the extra threads only wait, holding memory.
pub fn decode_threads_within_limit(read: &dyn Fn(&str) -> String) -> Option<usize> {
    let allowed = allowed_cpus(&read("/proc/self/status"));
    let limit = cgroup_cpu_limit(read)?;
    if allowed == 0 || !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let ffmpeg_own = (allowed + 1).min(FFMPEG_MAX_AUTO_THREADS);
    let within = ((limit.ceil() as usize).max(1) + 1).min(FFMPEG_MAX_AUTO_THREADS);
    (within < ffmpeg_own).then_some(within)
}

/// decode_threads_within_limit for this process
pub fn decode_threads_here() -> Option<usize> {
    decode_threads_within_limit(&read_trimmed)
}

fn read_trimmed(p: &str) -> String {
    std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// libx265 sizes its thread pool with libnuma (defaultX265Pools). Docker's
/// default seccomp profile blocks the calls libnuma makes (unless the
/// container has SYS_NICE), so x265 finds no CPUs and encodes without a pool,
/// about 3x slower. On Linux the pool is given: one thread per CPU this
/// process may use. 0: x265's own choice.
pub fn default_x265_pools(platform: &str, cpus: usize) -> usize {
    if platform == "linux" { cpus } else { 0 }
}

/// Smallest (CPU only) in AV1: SVT-AV1's preset and CRF. Against the H.265 one, on 24
/// ten-second clips (12 of an HW3 car, 12 of an HW4 one, day and night, front and other cameras):
/// 41% smaller on HW3 and 11 to 12% on HW4, at about the same mean VMAF, in about half the time.
/// (CRF 36 matched it on HW3 night clips only: HW4's came out 11 to 14% bigger.)
pub const SMALLEST_AV1: (&str, &str) = ("9", "39");
/// ... and SVT-AV1's level of parallelism. Left to itself it sizes its buffers by every online
/// CPU (3.9 GiB for an HW4 front clip at 32). At 4 one clip alone is as quick, takes 1.9 GiB, and
/// so more of them run at once (cpu_gate::CpuClass::Av1Smallest).
pub const SMALLEST_AV1_PARALLEL: u32 = 4;

/// The Smallest (CPU only) profile: libx265 veryfast at CRF 27 with B-frames, or
/// SVT-AV1 (SMALLEST_AV1), peaks capped at maxrate bit/s (None: no cap)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Smallest {
    pub maxrate: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct EncodeArgs<'a> {
    pub codec: &'a str,
    pub encoder: &'a str,
    pub bitrate: Option<f64>,
    pub quality: Option<&'a str>,
    pub vaapi_device: Option<&'a str>,
    pub hw_frames: bool,
    pub device: Option<&'a Device>,
    pub hold_frames: i64,
    pub cpu_preset: Option<&'a str>,
    /// Smallest (CPU only): its CRF, or a retry's bitrate under the original's
    pub smallest: Option<Smallest>,
    /// a clip given back the original's own timing (lead-in frames or
    /// samples no decoder outputs) is encoded without reordering
    pub keep_order: bool,
    /// libx265's thread pool size (None: this machine's, default_x265_pools)
    pub x265_pools: Option<usize>,
    /// pictures left out, as the decoder shows them (lead_in::filtered_frames:
    /// the original's zero-length frames), in order
    pub drop_frames: &'a [usize],
    /// what the speed tuner found for this device, in place of the quality level's own
    /// arguments (tune::Setting; only with a quality level)
    pub tuned: Option<&'a super::tune::Setting>,
}

/// The frames of a VA-API decode handed to QSV on the GPU, instead of through memory
const VAAPI_TO_QSV: &str = "hwmap=derive_device=qsv,format=qsv";

/// buildEncodeArgs (cpuPreset defaults to CPU_ENCODER_PRESET, as in Node)
pub fn build_encode_args(a: &EncodeArgs) -> Result<Vec<String>, String> {
    let from_env = std::env::var("CPU_ENCODER_PRESET").ok();
    let (x265, svt, aom) = cpu_preset(a.cpu_preset.or(from_env.as_deref()));
    require_family(a.codec)?;
    if let Some(s) = a.smallest {
        if !matches!((a.codec, a.encoder), ("h265", "libx265") | ("av1", "libsvtav1")) || a.quality.is_some() {
            return Err("Smallest (CPU only) is libx265 or libsvtav1 without a quality level".into());
        }
        if s.maxrate.is_some_and(|m| m == 0 || m > 9_007_199_254_740_991) {
            return Err("maxrate must be a positive safe integer or null".into());
        }
        if a.bitrate.is_some_and(|b| !(b.is_finite() && b > 0.0)) {
            return Err("bitrate must be a positive finite number".into());
        }
    } else if a.quality.is_none() && !a.bitrate.is_some_and(|b| b.is_finite() && b > 0.0) {
        return Err("bitrate must be a positive finite number".into());
    }
    if !encoder_belongs_to_family(a.codec, a.encoder) {
        return Err(format!("Encoder {} is not a {} candidate", a.encoder, a.codec));
    }
    if a.hold_frames < 0 {
        return Err("holdFrames must be a non-negative integer".into());
    }
    if a.hold_frames > 0 && a.hw_frames {
        return Err("Held lead-in frames need system-memory frames".into());
    }
    if !a.drop_frames.is_empty() && a.hw_frames {
        return Err("Frames left out need system-memory frames".into());
    }
    if a.drop_frames.len() > super::frame_num::MAX_ZERO_LENGTH_FRAMES || a.drop_frames.windows(2).any(|w| w[1] <= w[0]) {
        return Err("dropFrames must be at most 600 increasing frame numbers".into());
    }
    // the pictures left out first (counted as decoded), then the held lead-in
    let mut hold: Vec<String> = vec![];
    if !a.drop_frames.is_empty() {
        let each: Vec<String> = a.drop_frames.iter().map(|n| format!("eq(n\\,{n})")).collect();
        hold.push(format!("select=not({})", each.join("+")));
    }
    if a.hold_frames > 0 {
        hold.push(format!("tpad=start={}:start_mode=clone", a.hold_frames));
    }
    let mut args: Vec<String> = Vec::new();
    let enc = a.encoder;
    let tuned = a.tuned.filter(|_| a.quality.is_some());
    let recipe_preset = tuned.and_then(|t| super::tune::recipe_preset(enc, t));
    let from_vaapi = a.hw_frames && enc.ends_with("_qsv") && tuned.is_some_and(|t| t.on_gpu);
    if enc.ends_with("_vaapi") && !a.hw_frames {
        let node = match a.device {
            Some(d) => device_node(d)?,
            None => a.vaapi_device.unwrap_or("/dev/dri/renderD128").to_string(),
        };
        if node.is_empty() {
            return Err("vaapiDevice must be a non-empty path".into());
        }
        let mut chain = hold.clone();
        chain.push("format=nv12,hwupload".into());
        args.extend(["-vaapi_device".into(), node, "-vf".into(), chain.join(",")]);
    } else if from_vaapi {
        args.extend(["-vf".into(), VAAPI_TO_QSV.into()]);
    } else if !hold.is_empty() {
        args.extend(["-vf".into(), hold.join(",")]);
    }
    if let Some(d) = a.device {
        if enc.ends_with("_qsv") && !from_vaapi {
            args.extend(["-init_hw_device".into(), format!("qsv=qsvenc:hw_any,child_device={}", device_node(d)?)]);
        }
    }
    args.extend(["-c:v".into(), enc.into()]);
    if let Some(d) = a.device {
        if enc.ends_with("_nvenc") {
            args.extend(["-gpu".into(), device_index(d)?]);
        }
    }
    match (a.smallest, a.quality, a.bitrate) {
        (Some(s), _, None) => {
            args.extend(v(&["-crf", if enc == "libsvtav1" { SMALLEST_AV1.1 } else { "27" }]));
            if let Some(m) = s.maxrate {
                args.extend(["-maxrate".into(), m.to_string(), "-bufsize".into(), (2 * m).to_string()]);
            }
        }
        (Some(_), _, Some(b)) => args.extend(bitrate_args(enc, b)),
        (None, Some(q), _) => args.extend(match tuned.filter(|t| !t.recipe.is_empty()) {
            Some(t) => super::tune::recipe_args(enc, &t.recipe, t.q).ok_or("Unknown tuned setting")?,
            None => quality_rate_args(a.codec, enc, q)?,
        }),
        (None, None, b) => args.extend(bitrate_args(enc, b.unwrap())),
    }
    if a.hw_frames {
    } else if enc.ends_with("_qsv") {
        args.extend(v(&["-pix_fmt", "nv12"]));
    } else if !enc.ends_with("_vaapi") {
        args.extend(v(&["-pix_fmt", "yuv420p"]));
    }
    if enc.ends_with("_amf") && a.quality.is_none() {
        args.extend(v(&["-rc", "vbr_peak"]));
    }
    args.extend(v(&["-force_key_frames", "expr:gte(t,n_forced*2)"]));
    if enc.ends_with("_nvenc") {
        args.extend(v(&["-forced-idr", "1"]));
    }
    if enc.ends_with("_qsv") {
        args.extend(v(&["-forced_idr", "1"]));
    }
    if enc == "libsvtav1" {
        let parallel = if a.smallest.is_some() { format!(":lp={SMALLEST_AV1_PARALLEL}") } else { String::new() };
        args.extend(["-svtav1-params".into(), format!("keyint=2s{parallel}")]);
    }
    if enc == "libx265" {
        args.extend(["-preset".into(), (if a.smallest.is_some() { "veryfast" } else { recipe_preset.unwrap_or(x265) }).into()]);
        let pools = a.x265_pools.unwrap_or_else(|| default_x265_pools(std::env::consts::OS, usable_cpus(&read_trimmed)));
        if pools > 0 {
            args.extend(["-x265-params".into(), format!("pools={pools}")]);
        }
    }
    if enc == "libsvtav1" {
        args.extend(["-preset".into(), (if a.smallest.is_some() { SMALLEST_AV1.0 } else { recipe_preset.unwrap_or(svt) }).into()]);
    }
    if enc == "libaom-av1" {
        args.extend(["-cpu-used".into(), aom.into(), "-row-mt".into(), "1".into()]);
    }
    // B-frames only for Smallest (CPU only): shown at the original's own times
    // (its time base), with composition offsets that may be negative (ctts
    // version 1) and no edit list
    // (SVT-AV1 stores its frames in the order they are shown: only the time base)
    let reorder = a.smallest.is_some() && a.codec == "h265" && !a.keep_order;
    let own_times = reorder || (a.smallest.is_some() && a.codec == "av1" && !a.keep_order);
    if a.codec == "h265" && !reorder {
        args.extend(v(&["-bf", "0"]));
    }
    args.extend(["-tag:v".into(), (if a.codec == "h265" { "hvc1" } else { "av01" }).into()]);
    args.extend(v(&["-fps_mode", "passthrough"]));
    if own_times {
        args.extend(v(&["-enc_time_base", "demux"]));
    }
    args.extend(v(&["-start_at_zero"]));
    if !reorder {
        args.extend(v(&["-avoid_negative_ts", "make_zero"]));
    }
    args.extend(v(&["-use_editlist", "0"]));
    if reorder {
        args.extend(v(&["-movflags", "+negative_cts_offsets"]));
    }
    Ok(args)
}

/// The original's decoder threads when the CPU decodes it for a CPU encoder (input
/// options, before its -i). ffmpeg's own choice is a frame thread per CPU and one more,
/// each holding frames of its own: on 4 CPUs about 55 MB more than two threads for a
/// 2896x1876 HW4 front camera's encode (995 MB against 941 MB with ffmpeg 8), about
/// 13 MB for a 1448x938 one. The decoder gives the same frames on any number of
/// threads, so the encode's bytes are the same; the encoder's own threads, after -i,
/// are not changed. Two threads decode a front camera over ten times faster than
/// libx265 or SVT-AV1 encode it, with the same CPU time in all, so the encode is not
/// held back. (GPU encoders, many times quicker, keep ffmpeg's own.)
pub const CPU_DECODE_THREADS: &str = "2";

pub fn cpu_decode_args() -> [String; 2] {
    ["-threads".into(), CPU_DECODE_THREADS.into()]
}

/// decodeAccelArgs(encoder, { platform, vaapiDevice, zeroCopy, device })
pub fn decode_accel_args(encoder: &str, platform: &str, vaapi_device: Option<&str>, zero_copy: bool, device: Option<&Device>) -> Result<Option<Vec<String>>, String> {
    let cuda = || -> Result<Vec<String>, String> { Ok(match device { Some(d) => vec!["-hwaccel_device".into(), device_index(d)?], None => vec![] }) };
    let vaapi = || -> Result<Vec<String>, String> {
        let node = match device { Some(d) => device_node(d)?, None => vaapi_device.unwrap_or("/dev/dri/renderD128").to_string() };
        Ok(vec!["-hwaccel".into(), "vaapi".into(), "-hwaccel_device".into(), node])
    };
    if zero_copy {
        if encoder.ends_with("_nvenc") {
            let mut a = v(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
            a.extend(cuda()?);
            return Ok(Some(a));
        }
        if encoder.ends_with("_vaapi") {
            let mut a = vaapi()?;
            a.extend(v(&["-hwaccel_output_format", "vaapi"]));
            return Ok(Some(a));
        }
        return Ok(None);
    }
    if encoder.ends_with("_nvenc") {
        let mut a = v(&["-hwaccel", "cuda"]);
        a.extend(cuda()?);
        return Ok(Some(a));
    }
    if encoder.ends_with("_videotoolbox") {
        return Ok(Some(v(&["-hwaccel", "videotoolbox"])));
    }
    if encoder.ends_with("_vaapi") {
        return Ok(Some(vaapi()?));
    }
    if encoder.ends_with("_qsv") || encoder.ends_with("_amf") {
        if platform == "win32" {
            return Ok(Some(v(&["-hwaccel", "d3d11va"])));
        }
        if platform == "linux" {
            return Ok(Some(vaapi()?));
        }
    }
    Ok(None)
}

/// The decode of an Intel QSV encode whose frames stay on the GPU: VA-API decode (ffmpeg's own
/// H.264 parser, as in the tier through memory), its frames mapped to QSV (VAAPI_TO_QSV). Used
/// only where the speed tuner has compared its pictures on that GPU (tune::Setting::on_gpu).
pub fn qsv_on_gpu_decode(device: Option<&Device>) -> Result<Vec<String>, String> {
    let node = match device { Some(d) => device_node(d)?, None => "/dev/dri/renderD128".to_string() };
    Ok(vec!["-hwaccel".into(), "vaapi".into(), "-hwaccel_device".into(), node, "-hwaccel_output_format".into(), "vaapi".into()])
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proof {
    pub codec: String,
    pub hardware: bool,
    pub usable: bool,
    pub reason: Option<String>,
    pub details: Option<String>,
    pub probe_args: Option<Vec<String>>,
}

fn process_failure(r: &super::process::ProcResult) -> Option<&'static str> {
    if r.timed_out {
        return Some("timeout");
    }
    if r.error.is_some() {
        return Some("runner error result");
    }
    if r.status != Some(0) {
        return Some("non-zero status");
    }
    None
}

/// probeCandidate: a short real MP4 encode with the encoder's own arguments.
pub fn probe_candidate(runner: &dyn Runner, ffmpeg: &str, platform: &str, family: &str, codec: &str, hardware: bool, timeout_ms: u64, vaapi_device: Option<&str>, device: Option<&Device>) -> Result<Proof, String> {
    require_family(family)?;
    let fail = |reason: &str, details: Option<String>| Proof { codec: codec.into(), hardware, usable: false, reason: Some(reason.into()), details, probe_args: None };
    let enc = match build_encode_args(&EncodeArgs { codec: family, encoder: codec, bitrate: Some(DEFAULT_PROBE_BITRATE), vaapi_device, device, ..Default::default() }) {
        Ok(a) => a,
        Err(e) => {
            if device.is_none() {
                return Err(e);
            }
            return Ok(fail("invalid device", Some(e)));
        }
    };
    let out = if platform == "win32" { "NUL" } else { "/dev/null" };
    let mut args = v(&["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=duration=0.5:size=640x360:rate=8", "-an", "-frames:v", "4"]);
    args.extend(enc);
    args.extend(["-f".into(), "mp4".into(), out.into()]);
    match runner.run(ffmpeg, &args, &RunOptions { timeout_ms: Some(timeout_ms), ..Default::default() }) {
        Ok(r) => {
            if let Some(reason) = process_failure(&r) {
                let d = if r.stderr.is_empty() { r.error.clone() } else { Some(r.stderr.clone()) };
                return Ok(fail(reason, d));
            }
            Ok(Proof { codec: codec.into(), hardware, usable: true, reason: None, details: None, probe_args: Some(args) })
        }
        Err(e) => Ok(fail("runner error", Some(e))),
    }
}

/// encoderIsAdvertised: the name as a whole word in `ffmpeg -encoders`.
pub fn encoder_is_advertised(output: &str, codec: &str) -> bool {
    output.lines().any(|l| l.split_whitespace().any(|w| w == codec))
}

pub fn device_candidates(family: &str, d: &Device, platform: &str) -> Vec<String> {
    if platform != "linux" {
        return vec![];
    }
    let p = if family == "h265" { "hevc" } else { "av1" };
    match (d.kind.as_str(), d.vendor.as_deref()) {
        ("dri", Some("intel")) => vec![format!("{p}_qsv"), format!("{p}_vaapi")],
        ("dri", Some("amd")) => vec![format!("{p}_vaapi")],
        ("nvidia", _) => vec![format!("{p}_nvenc")],
        _ => vec![],
    }
}

/// The first line of what a failed test printed, short enough for one line of the log.
fn first_words(details: &str) -> Option<String> {
    let line = details.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.chars().filter(|c| !c.is_control()).take(160).collect())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selected {
    pub family: String,
    pub codec: String,
    pub hardware: bool,
    pub remote: bool,
    pub timed_out: bool,
    pub device: Option<Device>,
}

impl Selected {
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("family".into(), json!(self.family));
        m.insert("codec".into(), json!(self.codec));
        m.insert("hardware".into(), json!(self.hardware));
        if self.remote {
            m.insert("remote".into(), json!(true));
        }
        if let Some(d) = &self.device {
            m.insert("device".into(), json!({ "id": d.id, "kind": d.kind }));
        }
        if self.timed_out {
            m.insert("timedOut".into(), json!(true));
        }
        Value::Object(m)
    }
}

/// An encoder whose test failed is tested again this much later (its GPU may still have been
/// starting, or had all its encode sessions in use), then after twice as long each time
pub const RETEST_FIRST: Duration = Duration::from_secs(60);
/// and at most this much later (many GPUs cannot encode AV1 at all)
pub const RETEST_MAX: Duration = Duration::from_secs(30 * 60);

/// An encoder's last test, and when it failed.
#[derive(Clone)]
struct Tested {
    proof: Proof,
    /// how often in a row it failed (0: it works), and when it is tested again
    fails: u32,
    again: Option<Instant>,
}

/// createEncoderPlanner
pub struct Planner<R: Runner> {
    pub runner: R,
    pub platform: String,
    pub ffmpeg: String,
    pub timeout_ms: u64,
    pub vaapi_device: String,
    /// RETEST_FIRST and RETEST_MAX (tests: shorter)
    pub retest: (Duration, Duration),
    advertised: Mutex<Option<String>>,
    proofs: Mutex<HashMap<String, Tested>>,
    /// each choice, and when to choose again (None: it is the best there is)
    selections: Mutex<HashMap<String, (Selected, Option<Instant>)>>,
    cpu_warned: Mutex<HashSet<String>>,
}

impl<R: Runner> Planner<R> {
    pub fn new(runner: R, platform: &str, ffmpeg: &str) -> Planner<R> {
        Planner { runner, platform: platform.into(), ffmpeg: ffmpeg.into(), timeout_ms: DEFAULT_PROBE_TIMEOUT_MS, vaapi_device: "/dev/dri/renderD128".into(), retest: (RETEST_FIRST, RETEST_MAX), advertised: Mutex::new(None), proofs: Mutex::new(HashMap::new()), selections: Mutex::new(HashMap::new()), cpu_warned: Mutex::new(HashSet::new()) }
    }

    fn advertised_encoders(&self) -> Result<String, String> {
        if let Some(a) = self.advertised.lock().unwrap().clone() {
            return Ok(a);
        }
        let r = self.runner.run(&self.ffmpeg, &v(&["-hide_banner", "-encoders"]), &RunOptions { timeout_ms: Some(self.timeout_ms), ..Default::default() }).map_err(|e| format!("Encoder discovery failed: {e}"))?;
        if let Some(reason) = process_failure(&r) {
            return Err(format!("Encoder discovery failed: {reason}"));
        }
        let out = format!("{}\n{}", r.stdout, r.stderr);
        *self.advertised.lock().unwrap() = Some(out.clone());
        Ok(out)
    }

    /// Tests an encoder, once; one that failed again later (RETEST_FIRST). With when it is due.
    fn prove(&self, family: &str, codec: &str, hardware: bool, device: Option<&Device>) -> Result<(Proof, Option<Instant>), String> {
        let key = match device {
            Some(d) => format!("{family}:{codec}:{}", d.id),
            None => format!("{family}:{codec}"),
        };
        let mut fails = 0;
        if let Some(t) = self.proofs.lock().unwrap().get_mut(&key) {
            let now = Instant::now();
            if t.again.is_none_or(|at| now < at) {
                return Ok((t.proof.clone(), t.again));
            }
            // (tested by one caller, not by every lane at once: the others go on with the last answer)
            t.again = Some(now + self.retest_after(t.fails));
            fails = t.fails;
        }
        let t = if hardware { self.timeout_ms } else { self.timeout_ms.max(CPU_PROBE_TIMEOUT_MS) };
        let p = probe_candidate(&self.runner, &self.ffmpeg, &self.platform, family, codec, hardware, t, Some(&self.vaapi_device), device)?;
        // a probe that only ran out of time is tried again next time
        if p.reason.as_deref() == Some("timeout") {
            // (whoever chose the CPU for it looks again a few minutes later: such a test takes 10 s)
            return Ok((p, Some(Instant::now() + self.retest.0.saturating_mul(5).min(self.retest.1))));
        }
        let fails = if p.usable { 0 } else { fails.saturating_add(1) };
        let again = (!p.usable).then(|| Instant::now() + self.retest_after(fails));
        self.proofs.lock().unwrap().insert(key, Tested { proof: p.clone(), fails, again });
        Ok((p, again))
    }

    fn retest_after(&self, fails: u32) -> Duration {
        self.retest.0.saturating_mul(1 << fails.saturating_sub(1).min(16)).min(self.retest.1)
    }

    /// Keeps a choice until `until`. One made meanwhile that needs no other look (a GPU that works
    /// now) stays: this one was made from its older test.
    fn keep(&self, key: String, s: Selected, until: Option<Instant>) -> Selected {
        let mut all = self.selections.lock().unwrap();
        if let Some((best, None)) = all.get(&key).filter(|(b, _)| until.is_some() && b.hardware) {
            return best.clone();
        }
        all.insert(key, (s.clone(), until));
        s
    }

    /// The choice kept under `key`, unless an encoder it passed over is due for another test.
    fn kept(&self, key: &str) -> Option<Selected> {
        self.selections.lock().unwrap().get(key).filter(|(_, until)| until.is_none_or(|at| Instant::now() < at)).map(|(s, _)| s.clone())
    }

    /// The choice kept under `key`, however old (nothing is tested for it now).
    fn last(&self, key: &str) -> Option<Selected> {
        self.selections.lock().unwrap().get(key).map(|(s, _)| s.clone())
    }

    fn select_from(&self, family: &str, candidates: &[(&str, bool)], key: &str) -> Result<Selected, String> {
        require_family(family)?;
        if let Some(s) = self.kept(key) {
            return Ok(s);
        }
        let out = self.advertised_encoders()?;
        let mut until: Option<Instant> = None;
        for &(codec, hw) in candidates {
            if !encoder_is_advertised(&out, codec) {
                continue;
            }
            let (p, again) = self.prove(family, codec, hw, None)?;
            if p.usable {
                let s = Selected { family: family.into(), codec: codec.into(), hardware: hw, remote: false, timed_out: false, device: None };
                return Ok(self.keep(key.into(), s, until));
            }
            until = [until, again].into_iter().flatten().min();
        }
        Err(format!("No proven {family} encoder is available"))
    }

    pub fn select_cpu_fallback(&self, family: &str) -> Result<Selected, String> {
        let c: Vec<(&str, bool)> = cpu_candidates(family).iter().map(|c| (*c, false)).collect();
        self.select_from(family, &c, &format!("{family}:cpu"))
    }

    /// select(family, { probe })
    pub fn select(&self, family: &str, probe: bool) -> Result<Option<Selected>, String> {
        require_family(family)?;
        let key = format!("{family}:preferred");
        if !probe {
            return Ok(self.last(&key));
        }
        let mut c: Vec<(&str, bool)> = hardware_candidates(family, &self.platform).iter().map(|c| (*c, true)).collect();
        c.extend(cpu_candidates(family).iter().map(|c| (*c, false)));
        self.select_from(family, &c, &key).map(Some)
    }

    /// selectFor(family, device, { probe })
    pub fn select_for(&self, family: &str, d: &Device, probe: bool) -> Result<Option<Selected>, String> {
        require_family(family)?;
        let short = |id: &str, kind: &str| Device { id: id.into(), kind: kind.into(), ..Default::default() };
        if d.kind == "node" {
            return Ok(Some(match d.encoders.get(family).filter(|e| !e.is_empty()) {
                None => {
                    let cpu = self.select_cpu_fallback(family)?;
                    Selected { family: family.into(), codec: cpu.codec, hardware: false, remote: false, timed_out: false, device: Some(short(&d.id, "node")) }
                }
                Some(e) => Selected { family: family.into(), codec: e.clone(), hardware: true, remote: true, timed_out: false, device: Some(Device { name: Some(d.name.clone().unwrap_or(d.id.clone())), ..short(&d.id, "node") }) },
            }));
        }
        if d.kind == "cpu" {
            if !probe && !self.selections.lock().unwrap().contains_key(&format!("{family}:cpu")) {
                return Ok(None);
            }
            let cpu = self.select_cpu_fallback(family)?;
            return Ok(Some(Selected { family: family.into(), codec: cpu.codec, hardware: false, remote: false, timed_out: false, device: Some(short("cpu", "cpu")) }));
        }
        let key = format!("{family}:device:{}", d.id);
        if !probe {
            return Ok(self.last(&key));
        }
        if let Some(s) = self.kept(&key) {
            return Ok(Some(s));
        }
        let chosen = Device { id: d.id.clone(), kind: d.kind.clone(), node: d.node.clone(), index: d.index, ..Default::default() };
        let out = self.advertised_encoders()?;
        let mut timed_out = false;
        let mut until: Option<Instant> = None;
        let mut why: Option<String> = None;
        let shown = || d.name.clone().unwrap_or(d.id.clone());
        let label = if family == "h265" { "H.265" } else { "AV1" };
        for codec in device_candidates(family, d, &self.platform) {
            if !encoder_is_advertised(&out, &codec) {
                continue;
            }
            let (p, again) = self.prove(family, &codec, true, Some(&chosen))?;
            if p.usable {
                let warned = {
                    let mut w = self.cpu_warned.lock().unwrap();
                    w.remove(&key) | w.remove(&format!("{key}:slow"))
                };
                if warned {
                    super::say::warn(format!("[CONVERTER] {} encodes {label} now ({codec}).", shown()));
                }
                let s = Selected { family: family.into(), codec, hardware: true, remote: false, timed_out: false, device: Some(chosen) };
                return Ok(Some(self.keep(key, s, until)));
            }
            until = [until, again].into_iter().flatten().min();
            why = why.or_else(|| p.details.as_deref().and_then(first_words).map(|w| format!(" ({codec}: {w})")));
            if p.reason.as_deref() == Some("timeout") {
                timed_out = true;
            }
        }
        let cpu = self.select_cpu_fallback(family)?;
        if timed_out {
            if self.cpu_warned.lock().unwrap().insert(format!("{key}:slow")) {
                super::say::warn(format!("[CONVERTER] {} did not finish its {label} test in {} s. It is tested again later.", shown(), self.timeout_ms / 1000));
            }
            return Ok(Some(Selected { family: family.into(), codec: cpu.codec, hardware: false, remote: false, timed_out: true, device: Some(chosen) }));
        }
        if self.cpu_warned.lock().unwrap().insert(key.clone()) {
            super::say::warn(format!("[CONVERTER] {} cannot encode {label}; its conversions use the CPU encoder.{}{}", shown(), why.unwrap_or_default(), if until.is_some() { " It is tested again later." } else { "" }));
        }
        let s = Selected { family: family.into(), codec: cpu.codec, hardware: false, remote: false, timed_out: false, device: Some(chosen) };
        Ok(Some(self.keep(key, s, until)))
    }
}

/// calculateInitialBitrate
pub fn calculate_initial_bitrate(codec: &str, target_bytes: f64, duration_seconds: f64, container_reserve: f64, telemetry_reserve: f64) -> Result<i64, String> {
    require_family(codec)?;
    for (n, x) in [("targetBytes", target_bytes), ("durationSeconds", duration_seconds)] {
        if !x.is_finite() || x <= 0.0 {
            return Err(format!("{n} must be a positive finite number"));
        }
    }
    for (n, x) in [("containerReserveBytes", container_reserve), ("telemetryReserveBytes", telemetry_reserve)] {
        if !x.is_finite() || x < 0.0 {
            return Err(format!("{n} must be a non-negative finite number"));
        }
    }
    let reserved = container_reserve + telemetry_reserve;
    if reserved >= target_bytes {
        return Err("Container and telemetry reserve must be smaller than targetBytes".into());
    }
    let calc = (((target_bytes - reserved) * 8.0) / duration_seconds).floor();
    Ok((bitrate_floor(codec) as f64).max(calc) as i64)
}

/// calculateRetryBitrate
pub fn calculate_retry_bitrate(current: f64, actual: f64, target: f64, codec: &str) -> Result<i64, String> {
    for (n, x) in [("currentBitrate", current), ("actualBytes", actual), ("targetBytes", target)] {
        if !x.is_finite() || x <= 0.0 {
            return Err(format!("{n} must be a positive finite number"));
        }
    }
    let calc = js_round(current * (target / actual));
    Ok(bitrate_floor(codec).max(calc))
}

/// decideSizeRetry: (retry, bitrate)
pub fn decide_size_retry(retry_count: i64, failure_reason: Option<&str>, codec: &str, encoder: &str, current: f64, actual: f64, target: f64) -> Result<(bool, Option<i64>), String> {
    if retry_count < 0 {
        return Err("retryCount must be a non-negative integer".into());
    }
    let limit = if encoder == "libaom-av1" { 2 } else { 1 };
    if failure_reason != Some("profile-size") || retry_count >= limit {
        return Ok((false, None));
    }
    Ok((true, Some(calculate_retry_bitrate(current, actual, target, codec)?)))
}

#[cfg(test)]
mod tests {
    //! test/leadIn.test.js (buildEncodeArgs and the hold), test/deviceArgs.test.js,
    //! and parity with the Node planner over every encoder and option.
    use super::*;
    use crate::converter::process::ProcResult;
    use std::sync::Arc;

    #[test]
    fn usable_cpus_cases() {
        // test/x265Pools.test.js checks the same cases against the Node planner
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("testdata/usableCpusCases.json")).unwrap();
        for c in &cases {
            let files = c["files"].as_object().unwrap();
            let read = |p: &str| files.get(p).and_then(|v| v.as_str()).unwrap_or("").to_string();
            assert_eq!(usable_cpus(&read), c["cpus"].as_u64().unwrap() as usize, "{}", c["name"]);
        }
        assert_eq!(["0-11", "5", "0-3,8,10-11", "", "3-1", "0-", "a", "0-3 5", "4194303", "4194304", "9007199254740993-9007199254740994"].map(cpu_list_count), [12, 1, 7, 0, 0, 0, 0, 0, 1, 0, 0]);
    }

    #[test]
    fn the_cpu_decode_of_an_encode_has_a_set_number_of_decoder_threads() {
        // (a set number, not ffmpeg's own 0: one per CPU and one more)
        let [opt, n] = cpu_decode_args();
        assert_eq!(opt, "-threads");
        assert!(n.parse::<u32>().is_ok_and(|n| n >= 1), "{n}");
        // (only input options: nothing of the encoder's own)
        assert!(!build_encode_args(&EncodeArgs { codec: "h265", encoder: "libx265", bitrate: Some(1e6), ..Default::default() }).unwrap().iter().any(|a| a == "-threads"));
    }

    #[test]
    fn a_cpu_decode_is_given_threads_only_past_a_cgroup_cpu_limit() {
        let files = |allowed: &str, max: &str| {
            let (a, m) = (format!("Name:\tx\nCpus_allowed_list:\t{allowed}\n"), max.to_string());
            move |p: &str| match p {
                "/proc/self/status" => a.clone(),
                "/proc/self/cgroup" => "0::/\n".to_string(),
                "/sys/fs/cgroup/cpu.max" => m.clone(),
                _ => String::new(),
            }
        };
        let t = |allowed: &str, max: &str| decode_threads_within_limit(&files(allowed, max));
        // no limit, or one ffmpeg's own count already keeps to: ffmpeg's choice
        assert_eq!((t("0-3", "max 100000"), t("0-3", ""), t("0-3", "400000 100000"), t("0-3", "350000 100000")), (None, None, None, None));
        // 2 of 16 CPUs: 3, not 16; 2.5 rounds up; 1 of 4: 2; 20 of 64: 16 (ffmpeg's cap) is already ffmpeg's own
        assert_eq!((t("0-15", "200000 100000"), t("0-15", "250000 100000"), t("0-3", "100000 100000"), t("0-63", "2000000 100000")), (Some(3), Some(4), Some(2), None));
        // 14 of 64: 15; an affinity it cannot read: ffmpeg's choice
        assert_eq!((t("0-63", "1400000 100000"), t("", "200000 100000")), (Some(15), None));
    }

    #[test]
    fn libx265_gets_a_thread_pool_of_the_usable_cpus_on_linux() {
        assert_eq!((default_x265_pools("linux", 12), default_x265_pools("macos", 12), default_x265_pools("windows", 8), default_x265_pools("linux", 0)), (12, 0, 0, 0));
        let args = |enc: &str, pools: Option<usize>| build_encode_args(&EncodeArgs { codec: if enc.starts_with("lib") && enc != "libx265" { "av1" } else { "h265" }, encoder: enc, bitrate: Some(1e6), x265_pools: pools, ..Default::default() }).unwrap();
        let x = args("libx265", Some(8));
        let p = x.iter().position(|a| a == "-preset").unwrap();
        assert_eq!(&x[p..p + 4], &["-preset", "medium", "-x265-params", "pools=8"]);
        assert!(!args("libx265", Some(0)).iter().any(|a| a == "-x265-params"));
        assert!(!args("hevc_vaapi", Some(8)).iter().any(|a| a == "-x265-params"));
        assert!(!args("libsvtav1", Some(8)).iter().any(|a| a == "-x265-params"));
        let here = default_x265_pools(std::env::consts::OS, usable_cpus(&read_trimmed));
        assert_eq!(args("libx265", None).iter().any(|a| a == &format!("pools={here}")), here > 0);
    }

    #[test]
    fn frames_left_out_are_one_select_before_the_held_lead_in() {
        let base = EncodeArgs { codec: "h265", encoder: "libx265", bitrate: Some(1e6), x265_pools: Some(1), ..Default::default() };
        let vf = |a: &[String]| a.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].clone());
        assert_eq!(vf(&build_encode_args(&base).unwrap()), None);
        let one = build_encode_args(&EncodeArgs { drop_frames: &[10], ..base.clone() }).unwrap();
        assert_eq!(vf(&one).as_deref(), Some("select=not(eq(n\\,10))"));
        let both = build_encode_args(&EncodeArgs { drop_frames: &[3, 9], hold_frames: 5, ..base.clone() }).unwrap();
        assert_eq!(vf(&both).as_deref(), Some("select=not(eq(n\\,3)+eq(n\\,9)),tpad=start=5:start_mode=clone"));
        // the rest of the arguments as without
        let without: Vec<String> = build_encode_args(&EncodeArgs { hold_frames: 5, ..base.clone() }).unwrap();
        let swapped: Vec<String> = without.iter().map(|a| if a.starts_with("tpad=") { vf(&both).unwrap() } else { a.clone() }).collect();
        assert_eq!(both, swapped);
        let vaapi = build_encode_args(&EncodeArgs { encoder: "hevc_vaapi", drop_frames: &[2], ..base.clone() }).unwrap();
        assert_eq!(vf(&vaapi).as_deref(), Some("select=not(eq(n\\,2)),format=nv12,hwupload"));
        assert!(build_encode_args(&EncodeArgs { encoder: "hevc_nvenc", hw_frames: true, drop_frames: &[2], ..base.clone() }).unwrap_err().contains("system-memory"));
        assert!(build_encode_args(&EncodeArgs { drop_frames: &[4, 4], ..base.clone() }).is_err());
        assert!(build_encode_args(&EncodeArgs { drop_frames: &[5, 2], ..base.clone() }).is_err());
        let many: Vec<usize> = (0..601).collect();
        assert!(build_encode_args(&EncodeArgs { drop_frames: &many, ..base }).is_err());
    }

    #[test]
    fn a_lead_in_adds_one_clone_pad_in_front() {
        let families = [("h265", vec!["libx265", "hevc_nvenc", "hevc_qsv", "hevc_amf", "hevc_vaapi", "hevc_videotoolbox"]), ("av1", vec!["libsvtav1", "libaom-av1", "av1_nvenc", "av1_qsv", "av1_amf", "av1_vaapi", "av1_videotoolbox"])];
        let pad = "tpad=start=17:start_mode=clone";
        let dev = Device { id: "pci:0000:01:00.0".into(), kind: "dri".into(), node: Some("/dev/dri/renderD129".into()), index: Some(1), ..Default::default() };
        for (codec, list) in families {
            for enc in list {
                for (q, d) in [(None, None), (Some("balanced"), None), (None, Some(&dev))] {
                    let base = EncodeArgs { codec, encoder: enc, bitrate: Some(1_000_000.0), quality: q, device: d, ..Default::default() };
                    let before = build_encode_args(&base).unwrap();
                    assert!(!before.iter().any(|a| a.contains("tpad")));
                    let held = build_encode_args(&EncodeArgs { hold_frames: 17, ..base.clone() }).unwrap();
                    assert_eq!(held.iter().filter(|a| *a == "-vf").count(), 1, "{enc}");
                    let chain = held[held.iter().position(|a| a == "-vf").unwrap() + 1].clone();
                    if enc.ends_with("_vaapi") {
                        assert_eq!(chain, format!("{pad},format=nv12,hwupload"));
                    } else {
                        assert_eq!(chain, pad);
                        let rest: Vec<String> = held.iter().enumerate().filter(|(i, a)| **a != chain && !(*a == "-vf" && held.get(i + 1) == Some(&chain))).map(|(_, a)| a.clone()).collect();
                        assert_eq!(rest, before);
                    }
                }
            }
        }
        assert!(build_encode_args(&EncodeArgs { codec: "h265", encoder: "hevc_nvenc", bitrate: Some(1e6), hw_frames: true, hold_frames: 3, ..Default::default() }).unwrap_err().contains("system-memory"));
        assert!(build_encode_args(&EncodeArgs { codec: "h265", encoder: "libx265", bitrate: Some(1e6), hold_frames: -1, ..Default::default() }).is_err());
        assert!(build_encode_args(&EncodeArgs { codec: "h265", encoder: "libsvtav1", bitrate: Some(1e6), ..Default::default() }).is_err());
    }

    struct Fake(Vec<&'static str>);
    impl Runner for Fake {
        fn run(&self, _c: &str, args: &[String], _o: &RunOptions) -> Result<ProcResult, String> {
            if args.iter().any(|a| a == "-encoders") {
                return Ok(ProcResult { status: Some(0), stdout: " V....D libx265 x265\n V....D hevc_vaapi H.265/HEVC (VAAPI)\n V....D libsvtav1 SVT\n".into(), ..Default::default() });
            }
            let enc = &args[args.iter().position(|a| a == "-c:v").unwrap() + 1];
            Ok(ProcResult { status: Some(if self.0.contains(&enc.as_str()) { 0 } else { 1 }), ..Default::default() })
        }
    }

    #[test]
    fn the_planner_proves_hardware_first_then_falls_back_to_the_cpu() {
        let p = Planner::new(Fake(vec!["libx265", "hevc_vaapi", "libsvtav1"]), "linux", "ffmpeg");
        let s = p.select("h265", true).unwrap().unwrap();
        assert_eq!((s.codec.as_str(), s.hardware), ("hevc_vaapi", true));
        assert_eq!(p.select("h265", false).unwrap().unwrap().codec, "hevc_vaapi");
        let p2 = Planner::new(Fake(vec!["libx265"]), "linux", "ffmpeg");
        assert_eq!(p2.select("h265", true).unwrap().unwrap().codec, "libx265", "the VA-API probe failed");
        let amd = Device { id: "pci:0000:03:00.0".into(), kind: "dri".into(), vendor: Some("amd".into()), node: Some("/dev/dri/renderD128".into()), ..Default::default() };
        let s = p2.select_for("h265", &amd, true).unwrap().unwrap();
        assert_eq!((s.codec.as_str(), s.hardware), ("libx265", false), "a GPU that cannot encodes on the CPU");
        assert!(p2.select_for("av1", &Device { id: "pci:0000:04:00.0".into(), kind: "dri".into(), ..Default::default() }, false).unwrap().is_none());
        let node = Device { id: "node:abcdef012345@cpu".into(), kind: "node".into(), encoders: [("h265".to_string(), "hevc_nvenc".to_string())].into_iter().collect(), ..Default::default() };
        let s = p2.select_for("h265", &node, true).unwrap().unwrap();
        assert!(s.remote && s.codec == "hevc_nvenc");
        assert!(Planner::new(Fake(vec![]), "linux", "ffmpeg").select("av1", true).is_err());
    }

    /// A GPU that fails its tests until `works`; each takes `takes`.
    #[derive(Default)]
    struct Gpu {
        works: Arc<std::sync::atomic::AtomicBool>,
        tests: Arc<Mutex<Vec<String>>>,
        takes: Duration,
    }
    impl Runner for Gpu {
        fn run(&self, _c: &str, args: &[String], _o: &RunOptions) -> Result<ProcResult, String> {
            if args.iter().any(|a| a == "-encoders") {
                return Ok(ProcResult { status: Some(0), stdout: " V....D libx265 x265\n V....D hevc_nvenc NVENC\n".into(), ..Default::default() });
            }
            let enc = args[args.iter().position(|a| a == "-c:v").unwrap() + 1].clone();
            let ok = enc == "libx265" || self.works.load(std::sync::atomic::Ordering::SeqCst);
            self.tests.lock().unwrap().push(enc);
            std::thread::sleep(self.takes);
            Ok(ProcResult { status: Some(if ok { 0 } else { 1 }), stderr: if ok { String::new() } else { "OpenEncodeSessionEx failed: out of memory (10)".into() }, ..Default::default() })
        }
    }

    /// The time of every failed test's next one has come.
    fn all_due(p: &Planner<Gpu>) {
        for t in p.proofs.lock().unwrap().values_mut().filter(|t| t.again.is_some()) {
            t.again = Some(Instant::now());
        }
        for (_, until) in p.selections.lock().unwrap().values_mut().filter(|(_, u)| u.is_some()) {
            *until = Some(Instant::now());
        }
    }

    #[test]
    fn a_gpu_that_failed_its_test_is_tested_again_and_used_once_it_works() {
        let (works, tests) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(Mutex::new(vec![])));
        let p = Planner::new(Gpu { works: works.clone(), tests: tests.clone(), ..Default::default() }, "linux", "ffmpeg");
        assert_eq!(p.retest, (Duration::from_secs(60), Duration::from_secs(1800)));
        assert_eq!([1, 2, 3, 5, 6, 90].map(|n| p.retest_after(n).as_secs()), [60, 120, 240, 960, 1800, 1800]);
        let gpu = Device { id: "nvidia:GPU-1".into(), kind: "nvidia".into(), index: Some(0), name: Some("RTX".into()), ..Default::default() };
        let on = |probe: bool| p.select_for("h265", &gpu, probe).unwrap().map(|s| (s.codec, s.hardware));
        let gpu_tests = || tests.lock().unwrap().iter().filter(|e| *e == "hevc_nvenc").count();
        assert_eq!(on(false), None, "not tested yet, and not now");
        assert_eq!((on(true), on(true)), (Some(("libx265".into(), false)), Some(("libx265".into(), false))));
        assert_eq!((p.select("h265", true).unwrap().unwrap().codec.as_str(), gpu_tests()), ("libx265", 2), "one test each: on that card, and on any");
        works.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!((on(true), gpu_tests()), (Some(("libx265".into(), false)), 2), "not at once");
        all_due(&p);
        assert_eq!((on(false), gpu_tests()), (Some(("libx265".into(), false)), 2), "nothing is tested when it was not asked for");
        assert_eq!(on(true), Some(("hevc_nvenc".into(), true)), "it works now");
        assert_eq!(p.select("h265", true).unwrap().unwrap().codec, "hevc_nvenc");
        assert_eq!(gpu_tests(), 4);
        // one that works is not tested again
        works.store(false, std::sync::atomic::Ordering::SeqCst);
        all_due(&p);
        assert_eq!((on(true), p.select("h265", true).unwrap().unwrap().codec.as_str(), gpu_tests()), (Some(("hevc_nvenc".into(), true)), "hevc_nvenc", 4));
    }

    #[test]
    fn a_gpu_due_for_another_test_is_tested_by_one_lane_not_by_all() {
        let tests = Arc::new(Mutex::new(vec![]));
        let p = Planner::new(Gpu { tests: tests.clone(), takes: Duration::from_millis(100), ..Default::default() }, "linux", "ffmpeg");
        let gpu = Device { id: "nvidia:GPU-1".into(), kind: "nvidia".into(), index: Some(0), ..Default::default() };
        assert_eq!(p.select_for("h265", &gpu, true).unwrap().unwrap().codec, "libx265");
        all_due(&p);
        let together = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    together.wait();
                    assert_eq!(p.select_for("h265", &gpu, true).unwrap().unwrap().codec, "libx265");
                });
            }
        });
        assert_eq!(tests.lock().unwrap().iter().filter(|e| *e == "hevc_nvenc").count(), 2);
    }

    /// Two lanes choose at once, and the one that saw the GPU's older test ends last.
    #[test]
    fn a_gpu_just_found_to_work_is_not_replaced_by_an_older_answer() {
        let p = Planner::new(Gpu::default(), "linux", "ffmpeg");
        let choice = |codec: &str, hardware: bool| Selected { codec: codec.into(), hardware, ..p.select("h265", true).unwrap().unwrap() };
        let later = Some(Instant::now() + Duration::from_secs(60));
        assert_eq!(p.keep("k".into(), choice("libx265", false), later).codec, "libx265");
        assert_eq!(p.keep("k".into(), choice("hevc_nvenc", true), None).codec, "hevc_nvenc");
        assert_eq!(p.keep("k".into(), choice("libx265", false), later).codec, "hevc_nvenc");
        assert_eq!(p.kept("k").map(|s| s.codec), Some("hevc_nvenc".into()));
    }

    #[test]
    fn bitrates() {
        assert_eq!(calculate_initial_bitrate("h265", 1_000_000.0, 10.0, 0.0, 0.0).unwrap(), 800_000);
        assert_eq!(calculate_initial_bitrate("h265", 100.0, 10.0, 0.0, 0.0).unwrap(), 250_000, "the floor");
        assert!(calculate_initial_bitrate("h265", 100.0, 10.0, 60.0, 40.0).is_err());
        assert_eq!(calculate_retry_bitrate(1_000_000.0, 2.0, 1.0, "av1").unwrap(), 500_000);
        assert_eq!(decide_size_retry(0, Some("profile-size"), "h265", "libx265", 1e6, 2.0, 1.0).unwrap(), (true, Some(500_000)));
        assert_eq!(decide_size_retry(1, Some("profile-size"), "h265", "libx265", 1e6, 2.0, 1.0).unwrap(), (false, None));
        assert_eq!(decide_size_retry(1, Some("profile-size"), "av1", "libaom-av1", 1e6, 2.0, 1.0).unwrap().0, true);
        assert_eq!(decide_size_retry(0, Some("not-smaller"), "h265", "libx265", 1e6, 2.0, 1.0).unwrap(), (false, None));
    }

    #[test]
    fn smallest_in_av1() {
        let args = |maxrate, bitrate, keep_order| build_encode_args(&EncodeArgs { codec: "av1", encoder: "libsvtav1", bitrate, smallest: Some(Smallest { maxrate }), keep_order, cpu_preset: Some("faster"), ..Default::default() });
        let a = args(Some(3_000_000), None, false).unwrap();
        let after = |a: &[String], k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].clone()).unwrap_or_default();
        assert_eq!(["-crf", "-preset", "-maxrate", "-bufsize", "-tag:v", "-svtav1-params"].map(|k| after(&a, k)), ["39", "9", "3000000", "6000000", "av01", "keyint=2s:lp=4"]);
        // (its frames are stored as shown: nothing to put back in order)
        assert!(!a.iter().any(|x| x == "-movflags"));
        // at the original's own times
        assert_eq!(after(&a, "-enc_time_base"), "demux");
        assert!(!args(Some(3_000_000), None, true).unwrap().iter().any(|x| x == "-enc_time_base"));
        // a clip that did not get smaller: the bitrate given
        let b = args(Some(3_000_000), Some(2_000_000.0), false).unwrap();
        assert_eq!((after(&b, "-b:v").as_str(), after(&b, "-crf").as_str()), ("2000000", ""));
        assert!(args(Some(0), None, false).is_err());
        for (codec, encoder) in [("av1", "av1_nvenc"), ("av1", "libaom-av1"), ("h265", "hevc_nvenc")] {
            assert!(build_encode_args(&EncodeArgs { codec, encoder, smallest: Some(Smallest::default()), ..Default::default() }).is_err(), "{encoder}");
        }
    }

    /// Every encoder, quality, device, hold and zero-copy choice against
    /// buildEncodeArgs / decodeAccelArgs of the Node planner
    /// (src/main/converter/encoderPlanner.js, removed), frozen in
    /// tests/fixtures/node-reference/planner-args.json with the script that asked it.
    #[test]
    fn arguments_match_node() {
        let node: Vec<Value> = serde_json::from_value(crate::reference::json("planner-args.json")["answers"].clone()).unwrap();
        let encs = [("h265", vec!["libx265", "hevc_nvenc", "hevc_qsv", "hevc_amf", "hevc_vaapi", "hevc_videotoolbox"]), ("av1", vec!["libsvtav1", "libaom-av1", "av1_nvenc", "av1_qsv", "av1_amf", "av1_vaapi", "av1_videotoolbox"])];
        let dev = Device { node: Some("/dev/dri/renderD129".into()), index: Some(1), ..Default::default() };
        let mut mine: Vec<Value> = vec![];
        for (codec, list) in &encs {
            for enc in list {
                for q in [None, Some("high"), Some("balanced"), Some("small")] {
                    for d in [None, Some(&dev)] {
                        for hw in [false, true] {
                            for hold in [0, 5] {
                                for preset in ["", "fast", "faster"] {
                                    let r = build_encode_args(&EncodeArgs { codec, encoder: enc, bitrate: Some(1_234_567.5), quality: q, device: d, hw_frames: hw, hold_frames: hold, cpu_preset: Some(preset), vaapi_device: None, smallest: None, keep_order: false, x265_pools: None, drop_frames: &[], tuned: None });
                                    mine.push(r.map(|a| json!(a)).unwrap_or(json!("error")));
                                }
                            }
                        }
                    }
                }
            }
        }
        for (_, list) in &encs {
            for enc in list {
                for platform in ["linux", "win32", "darwin"] {
                    for zc in [false, true] {
                        for d in [None, Some(&dev)] {
                            mine.push(json!(decode_accel_args(enc, platform, None, zc, d).unwrap()));
                        }
                    }
                }
            }
        }
        for (codec, enc, q) in [("h265", "libx265", None), ("h265", "libx265", Some("small")), ("h265", "hevc_vaapi", None), ("av1", "libsvtav1", None)] {
            for maxrate in [None, Some(0), Some(3_000_000)] {
                for bitrate in [None, Some(1_234_567.5), Some(0.0)] {
                    for keep_order in [false, true] {
                        for hold in [0, 5] {
                            for preset in ["", "faster"] {
                                // (Node had no Smallest in AV1: smallest_in_av1 checks it)
                                if codec == "av1" {
                                    mine.push(json!("error"));
                                    continue;
                                }
                                let r = build_encode_args(&EncodeArgs { codec, encoder: enc, bitrate, quality: q, hold_frames: hold, cpu_preset: Some(preset), smallest: Some(Smallest { maxrate }), keep_order, ..Default::default() });
                                mine.push(r.map(|a| json!(a)).unwrap_or(json!("error")));
                            }
                        }
                    }
                }
            }
        }
        for enc in &encs[0].1 {
            for pools in [0, 4, 64] {
                mine.push(json!(build_encode_args(&EncodeArgs { codec: "h265", encoder: enc, bitrate: Some(1_234_567.5), x265_pools: Some(pools), ..Default::default() }).unwrap()));
            }
        }
        assert_eq!(mine.len(), node.len());
        for (i, (a, b)) in mine.iter().zip(&node).enumerate() {
            assert_eq!(a, b, "case {i}");
        }
    }
}
