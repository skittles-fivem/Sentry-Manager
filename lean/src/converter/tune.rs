//! The speed tuner: finds, on this server's own GPU (or CPU) and on the user's own clips, the
//! quickest encoder settings that keep what Constant quality gives today.
//!
//! No list of "fast settings" is right for every GPU: a preset that halves the time on one card
//! changes nothing on another, and each gives another size and picture at the same quality
//! number. So the benchmark tries a few ([`recipes`]) on short stretches of real clips. Each one's
//! quality number is moved until its pictures measure as good as today's (SSIM and XPSNR against
//! the original, clip by clip), and it is kept only when it is then at least [`MIN_SPEEDUP`] as
//! quick and at most [`MAX_GROWTH`] the size. Nothing found: everything stays as it is.
//!
//! What was found is kept per device, encoder and quality level ([`Store`]), and used only for
//! clips of a picture size that was measured, and only with the ffmpeg it was measured with. The
//! encode is verified like any other; one that fails is encoded again with today's settings.

use super::planner::{self, EncodeArgs, Selected};
use super::process::{RunOptions, Runner};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// a setting is kept only when it takes at most 1/MIN_SPEEDUP of today's time
pub const MIN_SPEEDUP: f64 = 1.10;
/// ... and its files are at most this much of today's size, all clips together (never bigger:
/// what is converted is kept for years, the time is spent once)
pub const MAX_GROWTH: f64 = 1.0;
/// Encodes timed at once on a GPU, the clips in turn. Several share its one or two decoders, and
/// a conversion runs that many: with one encode per clip a preset looked up to 1.28 times as fast
/// that gained 1.14 in a conversion, and 1.17 where it gained 1.03 (RTX 4070 Ti, 8 at once).
const GPU_AT_ONCE: usize = 8;
/// how far below today's the pictures may measure: all clips' mean, then any one clip
const MEAN_SLACK: Quality = Quality { ssim: 0.0005, xpsnr: 0.05 };
const CLIP_SLACK: Quality = Quality { ssim: 0.002, xpsnr: 0.25 };
/// a clip whose encode measures below this is not lined up with its original: left out
const LINED_UP: Quality = Quality { ssim: 0.7, xpsnr: 15.0 };
/// quality numbers tried for one recipe
const TRIES: usize = 5;
/// clips measured, and the seconds of each (a CPU is many times slower)
pub const CLIPS: usize = 3;
const GPU_SECONDS: u32 = 20;
const CPU_SECONDS: u32 = 8;
const RUN_TIMEOUT_MS: u64 = 5 * 60_000;

// ---- the settings ---------------------------------------------------------------

/// What to encode with in place of a quality level's own arguments.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Setting {
    /// a [`recipes`] id; "" = the quality level's own arguments
    pub recipe: String,
    /// its quality number (CQ, QP, CRF or global_quality)
    pub q: i64,
    /// Intel QSV: the decoded frames stay on the GPU (planner::qsv_on_gpu_decode)
    pub on_gpu: bool,
}

/// The recipes tried for an encoder, by id. Presets and modes only: each is an option of the
/// encoder's own, and one a GPU refuses is left out by its failed encode.
pub fn recipes(encoder: &str) -> &'static [&'static str] {
    match encoder {
        "hevc_nvenc" | "av1_nvenc" => &["p1", "p2", "p3", "p1-lookahead"],
        // vdenc: the fixed-function encoder. Before Arc, Intel's H.265 runs on the shader
        // cores unless it is asked for, and there it takes a QP, not a global_quality
        "hevc_qsv" => &["veryfast", "faster", "vdenc", "vdenc-slow"],
        "av1_qsv" => &["veryfast", "faster"],
        // (Mesa's own default is AMD's quickest already: no recipe there gets past the encode)
        "hevc_vaapi" => &["low-power"],
        "libsvtav1" => &["9", "10", "11"],
        "libx265" => &["superfast", "ultrafast"],
        _ => &[],
    }
}

/// A recipe's arguments at quality number `q` (None: not a recipe of this encoder)
pub fn recipe_args(encoder: &str, recipe: &str, q: i64) -> Option<Vec<String>> {
    if !recipes(encoder).contains(&recipe) || !(1..=q_max(encoder)).contains(&q) {
        return None;
    }
    let q = q.to_string();
    let a: Vec<&str> = match (encoder, recipe) {
        (e, r) if e.ends_with("_nvenc") => {
            let mut a = vec!["-preset", &r[..2], "-tune", "hq", "-rc", "vbr", "-cq", &q, "-b:v", "0"];
            if r.ends_with("-lookahead") {
                a.extend(["-rc-lookahead", "20", "-spatial-aq", "1"]);
            }
            a
        }
        ("hevc_qsv", "vdenc") => vec!["-low_power", "1", "-preset", "medium", "-q:v", &q, "-i_qfactor", "1", "-i_qoffset", "0"],
        ("hevc_qsv", "vdenc-slow") => vec!["-low_power", "1", "-preset", "veryslow", "-q:v", &q, "-i_qfactor", "1", "-i_qoffset", "0"],
        (e, r) if e.ends_with("_qsv") => vec!["-preset", r, "-global_quality", &q],
        ("hevc_vaapi", _) => vec!["-low_power", "1", "-rc_mode", "CQP", "-qp", &q],
        // (their -preset stands elsewhere in the arguments: recipe_preset)
        _ => vec!["-crf", &q],
    };
    Some(a.into_iter().map(str::to_string).collect())
}

/// The preset of a CPU encoder's recipe
pub fn recipe_preset<'a>(encoder: &str, s: &'a Setting) -> Option<&'a str> {
    (encoder.starts_with("lib") && !s.recipe.is_empty()).then_some(s.recipe.as_str())
}

fn q_max(encoder: &str) -> i64 {
    if encoder == "av1_nvenc" || encoder == "libsvtav1" { 63 } else { 51 }
}

// ---- measuring ------------------------------------------------------------------

/// How close an encode's pictures are to the original's (higher is closer; xpsnr in dB)
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Quality {
    pub ssim: f64,
    pub xpsnr: f64,
}

/// One setting tried on every clip.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Trial {
    pub seconds: f64,
    pub bytes: u64,
    /// clip by clip
    pub quality: Vec<Quality>,
}

fn mean(q: &[Quality]) -> Quality {
    let n = q.len().max(1) as f64;
    Quality { ssim: q.iter().map(|x| x.ssim).sum::<f64>() / n, xpsnr: q.iter().map(|x| x.xpsnr).sum::<f64>() / n }
}

/// The pictures measure as good as today's: together, and none much worse by itself
pub fn as_good(today: &Trial, t: &Trial) -> bool {
    let near = |b: Quality, q: Quality, slack: Quality| q.ssim >= b.ssim - slack.ssim && q.xpsnr >= b.xpsnr - slack.xpsnr;
    today.quality.len() == t.quality.len()
        && !t.quality.is_empty()
        && near(mean(&today.quality), mean(&t.quality), MEAN_SLACK)
        && today.quality.iter().zip(&t.quality).all(|(b, q)| near(*b, *q, CLIP_SLACK))
}

/// Encodes and measures one setting. Err(CANCELLED) ends the search; any other error is a
/// setting this device cannot do.
pub trait Lab {
    fn trial(&self, s: &Setting) -> Result<Trial, String>;
}

/// What the search found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Found {
    /// None: today's settings are the quickest that keep the quality and the size
    pub setting: Option<Setting>,
    pub speedup: f64,
    /// size against today's (1.0: the same)
    pub size: f64,
    pub before: Quality,
    pub after: Quality,
    /// settings that encoded
    pub tried: usize,
    /// the picture sizes it was measured on
    pub pictures: Vec<(u32, u32)>,
}

const CANCELLED: &str = "CANCELLED";

/// The quickest setting of `encoder` that keeps today's quality and size.
pub fn search(lab: &dyn Lab, encoder: &str, start: i64, progress: &dyn Fn(usize, usize)) -> Result<Found, String> {
    let today = Setting::default();
    let list = recipes(encoder);
    let steps = list.len() + 2;
    let mut tried = 0usize;
    // (a setting the device refuses is no error of the search)
    let run = |s: &Setting, tried: &mut usize| -> Result<Option<Trial>, String> {
        match lab.trial(s) {
            Ok(t) => {
                *tried += 1;
                Ok(Some(t))
            }
            Err(e) if e == CANCELLED => Err(e),
            Err(_) => Ok(None),
        }
    };
    progress(1, steps);
    let Some(base) = run(&today, &mut tried)? else { return Err("TODAY_FAILED".into()) };
    let mut best: Option<(Setting, Trial)> = None;
    let mut on_gpu = false;
    if encoder.ends_with("_qsv") {
        let s = Setting { on_gpu: true, ..today.clone() };
        if let Some(t) = run(&s, &mut tried)?.filter(|t| as_good(&base, t) && t.bytes as f64 <= base.bytes as f64 * MAX_GROWTH && t.seconds < base.seconds) {
            on_gpu = true;
            best = Some((s, t));
        }
    }
    let quick_enough = |t: &Trial| t.seconds * MIN_SPEEDUP <= base.seconds;
    let small_enough = |t: &Trial| t.bytes as f64 <= base.bytes as f64 * MAX_GROWTH;
    for (i, recipe) in list.iter().enumerate() {
        progress(i + 2, steps);
        let mut q = start.clamp(1, q_max(encoder));
        // the highest number whose pictures held, and the lowest whose did not
        let mut held: Option<(i64, Trial)> = None;
        let mut lost: Option<i64> = None;
        for _ in 0..TRIES {
            let s = Setting { recipe: recipe.to_string(), q, on_gpu };
            let Some(t) = run(&s, &mut tried)? else { break };
            if !quick_enough(&t) {
                // (a lower number is not quicker; a higher one was as good, only slower to try)
                break;
            }
            if as_good(&base, &t) {
                held = Some((q, t));
                q += 1;
            } else {
                lost = Some(lost.map_or(q, |l| l.min(q)));
                // too big already: a lower number is bigger still
                if !small_enough(&t) {
                    break;
                }
                let short = mean(&base.quality).xpsnr - mean(&t.quality).xpsnr;
                q -= ((short / 0.35).ceil() as i64).clamp(1, 4);
                if let Some((h, _)) = &held {
                    q = q.max(h + 1);
                }
            }
            if q < 1 || q > q_max(encoder) || lost.is_some_and(|l| q >= l) || held.as_ref().is_some_and(|(h, _)| q <= *h) {
                break;
            }
        }
        if let Some((q, t)) = held.filter(|(_, t)| small_enough(t)) {
            // the quicker one; as quick (within 3%), the smaller one
            let better = best.as_ref().map_or(true, |(_, b)| t.seconds < b.seconds * 0.97 || (t.seconds <= b.seconds * 1.03 && t.bytes < b.bytes));
            if better {
                best = Some((Setting { recipe: recipe.to_string(), q, on_gpu }, t));
            }
        }
    }
    progress(steps, steps);
    let before = mean(&base.quality);
    let mut found = Found { setting: None, speedup: 1.0, size: 1.0, before, after: before, tried, pictures: vec![] };
    let Some((setting, trial)) = best else { return Ok(found) };
    // once more, one after the other: a busy moment must not pick a winner
    let (Some(b), Some(t)) = (run(&today, &mut tried)?, run(&setting, &mut tried)?) else { return Ok(found) };
    found.tried = tried;
    let speedup = (b.seconds.min(base.seconds) / t.seconds.max(trial.seconds).max(0.001) * 100.0).round() / 100.0;
    if speedup < MIN_SPEEDUP || !as_good(&base, &t) || !small_enough(&t) {
        return Ok(found);
    }
    found.speedup = speedup;
    found.size = t.bytes as f64 / base.bytes.max(1) as f64;
    found.after = mean(&t.quality);
    found.setting = Some(setting);
    Ok(found)
}

// ---- the real thing ----------------------------------------------------------------

/// The settings tried with ffmpeg on stretches of real clips (only read).
pub struct FfmpegLab<'a> {
    pub runner: &'a dyn Runner,
    pub ffmpeg: &'a str,
    pub codec: &'a str,
    pub encoder: &'a Selected,
    pub level: &'a str,
    /// (with its picture size)
    pub clips: Vec<(PathBuf, (u32, u32))>,
    /// the decode's arguments, quickest first; the CPU's come after them
    pub decodes: Vec<Vec<String>>,
    /// an own, empty folder
    pub folder: &'a Path,
    pub cancel: Arc<AtomicBool>,
    /// encodes run at once on a GPU: GPU_AT_ONCE, or one per clip where the GPU refuses that many
    /// (0: not found out yet, see tune())
    pub at_once: usize,
}

/// The clips to measure: one of every picture size first, then the largest, at most CLIPS
pub fn pick_clips(clips: &[(PathBuf, (u32, u32))]) -> Vec<(PathBuf, (u32, u32))> {
    let mut out: Vec<(PathBuf, (u32, u32))> = vec![];
    for c in clips {
        if !out.iter().any(|o| o.1 == c.1) {
            out.push(c.clone());
        }
    }
    for c in clips {
        if !out.iter().any(|o| o.0 == c.0) {
            out.push(c.clone());
        }
    }
    out.truncate(CLIPS);
    out
}

fn number_after(text: &str, mark: &str) -> Option<f64> {
    let rest = text[text.rfind(mark)? + mark.len()..].trim_start();
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
    // (the same pictures: "inf")
    if rest.starts_with("inf") { Some(100.0) } else { rest[..end].parse().ok() }
}

/// The ssim and xpsnr filters' last lines
pub fn parse_quality(stderr: &str) -> Option<Quality> {
    let x = &stderr[stderr.rfind("XPSNR")?..];
    Some(Quality { ssim: number_after(stderr, "SSIM Y:")?, xpsnr: number_after(x, "y:")? })
}

impl FfmpegLab<'_> {
    fn seconds(&self) -> String {
        (if self.encoder.hardware { GPU_SECONDS } else { CPU_SECONDS }).to_string()
    }

    fn run(&self, args: &[String]) -> Result<super::process::ProcResult, String> {
        let r = self.runner.run(self.ffmpeg, args, &RunOptions { timeout_ms: Some(RUN_TIMEOUT_MS), cancel: Some(self.cancel.clone()), cwd: None })?;
        if self.cancel.load(Ordering::SeqCst) || r.aborted {
            return Err(CANCELLED.into());
        }
        if r.status != Some(0) || r.timed_out || r.error.is_some() {
            return Err("FAILED".into());
        }
        Ok(r)
    }

    fn encode(&self, clip: &Path, out: &Path, s: &Setting, decode: &[String]) -> Result<(), String> {
        let enc = planner::build_encode_args(&EncodeArgs {
            codec: self.codec,
            encoder: &self.encoder.codec,
            quality: Some(self.level),
            hw_frames: decode.iter().any(|a| a == "-hwaccel_output_format"),
            device: self.encoder.device.as_ref().filter(|_| self.encoder.hardware),
            tuned: Some(s),
            ..Default::default()
        })?;
        let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-y"].map(String::from).to_vec();
        args.extend(decode.iter().cloned());
        if !self.encoder.hardware {
            args.extend(planner::cpu_decode_args());
        }
        args.extend(["-t".into(), self.seconds(), "-i".into(), clip.to_string_lossy().into_owned()]);
        args.extend(enc);
        args.extend(["-an", "-sn", "-dn", "-f", "mp4"].map(String::from));
        args.push(out.to_string_lossy().into_owned());
        self.run(&args).map(|_| ())
    }

    /// Every clip encoded: on a GPU at_once of them together, the clips in turn (as a conversion
    /// runs them, so its start-up and the decode are weighed as they count there), one after
    /// another on the CPU
    fn encode_all(&self, s: &Setting, decode: &[String]) -> Result<f64, String> {
        let started = Instant::now();
        let one = |(i, (clip, _)): (usize, &(PathBuf, (u32, u32)))| self.encode(clip, &self.out(i), s, decode);
        let n = self.at_once.max(self.clips.len());
        if self.encoder.hardware {
            std::thread::scope(|scope| {
                let all: Vec<_> = self.clips.iter().cycle().take(n).enumerate().map(|c| scope.spawn(move || one(c))).collect();
                all.into_iter().map(|t| t.join().unwrap_or_else(|_| Err("FAILED".into()))).collect::<Vec<_>>().into_iter().collect::<Result<Vec<()>, String>>()
            })?;
        } else {
            self.clips.iter().enumerate().try_for_each(one)?;
        }
        Ok(started.elapsed().as_secs_f64())
    }

    fn out(&self, i: usize) -> PathBuf {
        self.folder.join(format!("{i}.mp4"))
    }

    fn quality(&self, clip: &Path, out: &Path) -> Result<Quality, String> {
        let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-nostats", "-i"].map(String::from).to_vec();
        args.push(out.to_string_lossy().into_owned());
        args.extend(["-t".into(), self.seconds(), "-i".into(), clip.to_string_lossy().into_owned()]);
        // (frame n against frame n, whatever the times)
        let g = "[0:v]settb=1/1000,setpts=N,split[a][b];[1:v]settb=1/1000,setpts=N,split[c][d];[a][c]ssim[x];[b][d]xpsnr[y]";
        args.extend(["-lavfi", g, "-map", "[x]", "-map", "[y]", "-f", "null", "-"].map(String::from));
        parse_quality(&self.run(&args)?.stderr).ok_or_else(|| "NO_METRIC".into())
    }
}

impl Lab for FfmpegLab<'_> {
    fn trial(&self, s: &Setting) -> Result<Trial, String> {
        let mut decodes = self.decodes.clone();
        if s.on_gpu {
            decodes = vec![planner::qsv_on_gpu_decode(self.encoder.device.as_ref())?];
        } else {
            decodes.push(vec![]);
        }
        let mut seconds = Err("FAILED".to_string());
        for d in &decodes {
            seconds = self.encode_all(s, d);
            if seconds.is_ok() || seconds.as_ref().is_err_and(|e| e == CANCELLED) {
                break;
            }
        }
        let mut t = Trial { seconds: seconds?, ..Default::default() };
        for (i, (clip, _)) in self.clips.iter().enumerate() {
            let out = self.out(i);
            t.bytes += std::fs::metadata(&out).map_err(|_| "FAILED")?.len();
            t.quality.push(self.quality(clip, &out)?);
        }
        Ok(t)
    }
}

/// Tunes one encoder at one quality level on real clips. Ok(None): nothing to try for it.
pub fn tune(lab: FfmpegLab, progress: &dyn Fn(usize, usize)) -> Result<Option<Found>, String> {
    let mut lab = lab;
    if recipes(&lab.encoder.codec).is_empty() || lab.clips.is_empty() {
        return Ok(None);
    }
    // (this first encode also wakes the GPU and fills the file cache: search times it again)
    // a clip that does not line up with its own encode (frames before its first keyframe, say)
    // measures nothing: left out
    lab.at_once = if lab.encoder.hardware { GPU_AT_ONCE } else { 0 };
    let today = match lab.trial(&Setting::default()) {
        // (some GPUs and drivers allow only a few encodes at once: one per clip there)
        Err(e) if e != CANCELLED && lab.encoder.hardware => {
            lab.at_once = 0;
            lab.trial(&Setting::default())?
        }
        t => t?,
    };
    let lined_up: Vec<bool> = today.quality.iter().map(|q| q.ssim >= LINED_UP.ssim && q.xpsnr >= LINED_UP.xpsnr).collect();
    let mut keep = lined_up.iter();
    lab.clips.retain(|_| *keep.next().unwrap_or(&false));
    if lab.clips.is_empty() {
        return Err("NO_CLIP_TO_MEASURE".into());
    }
    let start = planner::quality_number(lab.codec, &lab.encoder.codec, lab.level);
    let encoder = lab.encoder.codec.clone();
    // (the sizes measured: not those of a clip left out)
    let pictures = lab.clips.iter().map(|c| c.1).collect();
    search(&lab, &encoder, start, progress).map(|f| Some(Found { pictures, ..f }))
}

// ---- what was found, kept ------------------------------------------------------------

/// What a setting was measured with: it is not used once one of these is another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Measured {
    pub ffmpeg: String,
    /// the GPU's model (another card can be put in the same slot)
    pub gpu: String,
    /// today's settings it was compared with
    pub usual: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Kept {
    #[serde(flatten)]
    pub setting: Setting,
    pub speedup: f64,
    pub size: f64,
    pub with: Measured,
    /// the picture sizes it was measured on (another one: not used)
    pub pictures: Vec<(u32, u32)>,
}

type Ask<A> = Box<dyn Fn(A) -> Option<String> + Send + Sync>;

/// The settings found, in `<data>/converter-index/speed-tune.json`: for each device, encoder and
/// quality level, those of the picture sizes measured there.
pub struct Store {
    file: PathBuf,
    version: Ask<()>,
    gpu: Box<dyn Fn(&str) -> Option<String> + Send + Sync>,
    ffmpeg: Mutex<Option<String>>,
    /// (no card changes while the server runs)
    gpus: Mutex<HashMap<String, String>>,
    kept: Mutex<BTreeMap<String, Vec<Kept>>>,
    /// clips in a row that failed with a kept setting (in memory only)
    fails: Mutex<HashMap<String, u32>>,
}

/// After this many clips in a row failed with it, a kept setting is left out until a restart
const FAILS: u32 = 3;

/// (device: the GPU's id; None: the CPU)
pub fn key(device: Option<&str>, encoder: &str, level: &str) -> String {
    format!("{}|{encoder}|{level}", device.unwrap_or("cpu"))
}

/// A GPU's model by its id ("pci:<slot>"), as the kernel lists it
pub fn gpu_model(id: &str) -> Option<String> {
    let dir = Path::new("/sys/bus/pci/devices").join(id.strip_prefix("pci:").filter(|s| !s.contains('/'))?);
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Some([read("vendor")?, read("device")?, read("subsystem_device").unwrap_or_default()].join(":"))
}

impl Store {
    /// (version: the ffmpeg in use; gpu: a GPU's model by its id. Not known: nothing is used)
    pub fn open(file: PathBuf, version: Ask<()>, gpu: Box<dyn Fn(&str) -> Option<String> + Send + Sync>) -> Store {
        // (a file that cannot be read is nothing found: today's settings)
        let kept = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Store { file, version, gpu, ffmpeg: Mutex::new(None), gpus: Mutex::new(HashMap::new()), kept: Mutex::new(kept), fails: Mutex::new(HashMap::new()) }
    }

    fn measured(&self, key: &str) -> Option<Measured> {
        let ffmpeg = {
            let mut f = self.ffmpeg.lock().unwrap_or_else(|p| p.into_inner());
            if f.is_none() {
                *f = (self.version)(());
            }
            f.clone()?
        };
        let mut parts = key.split('|');
        let (device, encoder, level) = (parts.next()?, parts.next()?, parts.next()?);
        let codec = if encoder == "libx265" || encoder.starts_with("hevc") { "h265" } else { "av1" };
        let usual = planner::build_encode_args(&EncodeArgs { codec, encoder, quality: Some(level), ..Default::default() }).ok()?;
        let mut gpus = self.gpus.lock().unwrap_or_else(|p| p.into_inner());
        let gpu = match gpus.get(device) {
            Some(g) => g.clone(),
            None if device == "cpu" => device.into(),
            None => gpus.entry(device.into()).or_insert((self.gpu)(device)?).clone(),
        };
        Some(Measured { ffmpeg, gpu, usual: usual.join(" ") })
    }

    /// The setting for a clip of this picture size on this device, if one was found, with the
    /// name to note how it went under.
    pub fn get(&self, key: &str, picture: (u32, u32)) -> Option<(String, Setting)> {
        let kept = self.kept.lock().unwrap_or_else(|p| p.into_inner()).get(key)?.iter().find(|k| k.pictures.contains(&picture)).cloned()?;
        let name = format!("{key}|{}|{}", kept.setting.recipe, kept.setting.q);
        if self.fails.lock().unwrap_or_else(|p| p.into_inner()).get(&name).is_some_and(|n| *n >= FAILS) {
            return None;
        }
        (self.measured(key)? == kept.with).then_some((name, kept.setting))
    }

    /// A clip converted with a kept setting (by the name get() gave), or failed with it
    pub fn note(&self, name: &str, ok: bool) {
        let mut f = self.fails.lock().unwrap_or_else(|p| p.into_inner());
        if ok {
            f.remove(name);
        } else {
            *f.entry(name.to_string()).or_insert(0) += 1;
        }
    }

    /// What a search found in place of what was kept for the picture sizes it measured (nothing
    /// found: today's settings again for those). The other sizes keep theirs: another car's.
    pub fn keep(&self, key: &str, found: &Found) -> std::io::Result<()> {
        let with = self.measured(key);
        if found.setting.is_some() && with.is_none() {
            return Err(std::io::Error::other("the GPU or ffmpeg could not be named"));
        }
        let mut now = self.kept.lock().unwrap_or_else(|p| p.into_inner());
        let mut kept = now.clone();
        let mut all = kept.remove(key).unwrap_or_default();
        for k in &mut all {
            k.pictures.retain(|p| !found.pictures.contains(p));
        }
        all.retain(|k| !k.pictures.is_empty());
        if let (Some(s), Some(with)) = (&found.setting, with) {
            let mut pictures = found.pictures.clone();
            pictures.sort();
            pictures.dedup();
            all.push(Kept { setting: s.clone(), speedup: found.speedup, size: found.size, with, pictures });
        }
        if !all.is_empty() {
            kept.insert(key.into(), all);
        }
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let part = self.file.with_extension("json.partial");
        std::fs::write(&part, serde_json::to_vec_pretty(&kept)?)?;
        std::fs::rename(&part, &self.file)?;
        // (used once it is saved)
        *now = kept;
        self.fails.lock().unwrap_or_else(|p| p.into_inner()).retain(|name, _| !name.starts_with(&format!("{key}|")));
        Ok(())
    }
}

/// The first line of `ffmpeg -version`
pub fn ffmpeg_version(runner: &dyn Runner, ffmpeg: &str) -> Option<String> {
    let r = runner.run(ffmpeg, &["-version".to_string()], &RunOptions { timeout_ms: Some(10_000), ..Default::default() }).ok()?;
    r.stdout.lines().next().filter(|l| r.status == Some(0) && !l.is_empty()).map(|l| l.split(" Copyright").next().unwrap_or(l).to_string())
}

/// What the benchmark's answer says of a search
pub fn report(found: &Result<Option<Found>, String>) -> Value {
    let round = |x: f64, n: f64| (x * n).round() / n;
    match found {
        Ok(None) => Value::Null,
        Ok(Some(f)) => json!({
            "faster": f.setting.is_some(), "recipe": f.setting.as_ref().map(|s| s.recipe.clone()), "quality": f.setting.as_ref().map(|s| s.q),
            "onGpu": f.setting.as_ref().is_some_and(|s| s.on_gpu), "speedup": round(f.speedup, 100.0), "sizeChangePercent": round((f.size - 1.0) * 100.0, 10.0),
            "ssim": [round(f.before.ssim, 10_000.0), round(f.after.ssim, 10_000.0)], "xpsnr": [round(f.before.xpsnr, 100.0), round(f.after.xpsnr, 100.0)], "tried": f.tried
        }),
        Err(e) => json!({ "faster": false, "error": e }),
    }
}

#[cfg(test)]
mod tests;
