use super::*;
use std::cell::RefCell;

/// An encoder on paper: each recipe's seconds, its bytes and XPSNR at quality number 30, and
/// what one number less adds to both.
struct Paper {
    rows: Vec<(&'static str, f64, f64, f64)>,
    asked: RefCell<Vec<Setting>>,
    cancel_at: Option<&'static str>,
}

impl Paper {
    fn new(rows: &[(&'static str, f64, f64, f64)]) -> Paper {
        Paper { rows: rows.to_vec(), asked: RefCell::default(), cancel_at: None }
    }
}

impl Lab for Paper {
    fn trial(&self, s: &Setting) -> Result<Trial, String> {
        self.asked.borrow_mut().push(s.clone());
        if self.cancel_at == Some(s.recipe.as_str()) {
            return Err("CANCELLED".into());
        }
        let name = if s.on_gpu && s.recipe.is_empty() { "on-gpu" } else { &s.recipe };
        let (_, seconds, bytes, xpsnr) = *self.rows.iter().find(|r| r.0 == name).ok_or("FAILED")?;
        let less = if s.recipe.is_empty() { 0.0 } else { (30 - s.q) as f64 };
        let xpsnr = xpsnr + less * 0.35;
        let q = Quality { ssim: 0.93 + (xpsnr - 30.0) * 0.005, xpsnr };
        Ok(Trial { seconds, bytes: (bytes * 1.08f64.powf(less)) as u64, quality: vec![q, q] })
    }
}

fn find(p: &Paper, encoder: &str) -> Found {
    search(p, encoder, 30, &|_, _| {}).unwrap()
}

#[test]
fn the_quickest_setting_that_keeps_quality_and_size_wins() {
    // p1 is the quickest but too big once its pictures are as good; p2 holds both; p3 is slower
    let p = Paper::new(&[("", 10.0, 1e6, 30.0), ("p1", 3.0, 1e6, 28.6), ("p2", 4.0, 0.92e6, 29.7), ("p3", 7.0, 1e6, 30.0)]);
    let f = find(&p, "hevc_nvenc");
    assert_eq!(f.setting, Some(Setting { recipe: "p2".into(), q: 29, on_gpu: false }));
    assert_eq!(f.speedup, 2.5);
    assert!(f.size <= MAX_GROWTH && f.after.xpsnr >= f.before.xpsnr - 0.05, "{f:?}");
}

#[test]
fn a_better_picture_is_given_back_as_a_smaller_file() {
    let p = Paper::new(&[("", 10.0, 1e6, 30.0), ("p1", 5.0, 1e6, 30.8)]);
    let f = find(&p, "hevc_nvenc");
    // two numbers more: 0.1 dB above today's still, and about a seventh smaller
    assert_eq!(f.setting.unwrap().q, 32);
    assert!(f.size < 0.9);
}

#[test]
fn without_a_gain_everything_stays_as_it_is() {
    for rows in [
        // quicker, but never enough
        vec![("", 10.0, 1e6, 30.0), ("p1", 9.5, 1e6, 30.0)],
        // much quicker, but far worse
        vec![("", 10.0, 1e6, 30.0), ("p1", 2.0, 1e6, 20.0)],
        // as good only when it is bigger
        vec![("", 10.0, 1e6, 30.0), ("p1", 2.0, 1.2e6, 30.0)],
        // nothing else encodes on this GPU
        vec![("", 10.0, 1e6, 30.0)],
    ] {
        let f = find(&Paper::new(&rows), "hevc_nvenc");
        assert_eq!((f.setting, f.speedup, f.size), (None, 1.0, 1.0), "{rows:?}");
    }
    assert_eq!(search(&Paper::new(&[]), "hevc_nvenc", 30, &|_, _| {}).unwrap_err(), "TODAY_FAILED");
}

#[test]
fn a_moment_of_luck_does_not_win() {
    struct Lucky(RefCell<u32>);
    impl Lab for Lucky {
        fn trial(&self, s: &Setting) -> Result<Trial, String> {
            // quick the first time only
            let n = if s.recipe == "p1" { *self.0.borrow_mut() += 1; *self.0.borrow() } else { 9 };
            Ok(Trial { seconds: if n == 1 { 2.0 } else { 10.0 }, bytes: 1_000_000, quality: vec![Quality { ssim: 0.9, xpsnr: if s.q > 30 { 20.0 } else { 30.0 } }] })
        }
    }
    assert_eq!(search(&Lucky(RefCell::new(0)), "hevc_nvenc", 30, &|_, _| {}).unwrap().setting, None);
}

#[test]
fn one_bad_clip_is_enough_to_refuse() {
    let q = |x: f64| Quality { ssim: 0.93, xpsnr: x };
    let t = |a: f64, b: f64| Trial { quality: vec![q(a), q(b)], ..Default::default() };
    assert!(as_good(&t(30.0, 30.0), &t(30.0, 30.1)));
    assert!(!as_good(&t(30.0, 30.0), &t(31.0, 29.5)), "the mean is better, one clip is not");
    assert!(!as_good(&t(30.0, 30.0), &Trial::default()));
}

#[test]
fn intel_frames_stay_on_the_gpu_only_when_the_pictures_match() {
    let good = Paper::new(&[("", 10.0, 1e6, 30.0), ("on-gpu", 8.0, 1e6, 30.0), ("vdenc", 4.0, 1e6, 30.0)]);
    let f = find(&good, "hevc_qsv");
    assert_eq!(f.setting, Some(Setting { recipe: "vdenc".into(), q: 30, on_gpu: true }));
    // (a mapping that shifts the picture)
    let bad = Paper::new(&[("", 10.0, 1e6, 30.0), ("on-gpu", 5.0, 1e6, 18.0), ("vdenc", 4.0, 1e6, 30.0)]);
    assert!(!find(&bad, "hevc_qsv").setting.unwrap().on_gpu);
    assert!(!Paper::new(&[]).asked.borrow().iter().any(|s| s.on_gpu));
}

#[test]
fn a_cancel_ends_the_search() {
    let p = Paper { cancel_at: Some("p2"), ..Paper::new(&[("", 10.0, 1e6, 30.0), ("p1", 5.0, 1e6, 30.0)]) };
    assert_eq!(search(&p, "hevc_nvenc", 30, &|_, _| {}).unwrap_err(), "CANCELLED");
}

fn args(encoder: &str, s: Option<&Setting>, quality: Option<&str>, hw_frames: bool) -> Vec<String> {
    let codec = if encoder.contains("av1") { "av1" } else { "h265" };
    let device = planner::Device { id: "d".into(), node: Some("/dev/dri/renderD129".into()), index: Some(0), ..Default::default() };
    planner::build_encode_args(&EncodeArgs { codec, encoder, quality, bitrate: quality.is_none().then_some(1e6), hw_frames, device: Some(&device), tuned: s, cpu_preset: Some(""), ..Default::default() }).unwrap()
}

#[test]
fn a_setting_changes_only_the_quality_arguments() {
    let after = |a: &[String], k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].clone());
    for e in ["hevc_nvenc", "av1_nvenc", "hevc_qsv", "av1_qsv", "hevc_vaapi", "libsvtav1", "libx265"] {
        for r in recipes(e) {
            let s = Setting { recipe: r.to_string(), q: 29, on_gpu: false };
            let a = args(e, Some(&s), Some("small"), false);
            assert_eq!(a.iter().filter(|x| *x == "-preset").count(), usize::from(e != "hevc_vaapi"), "{e} {r}: {a:?}");
            for keep in ["-force_key_frames", "-fps_mode", "-tag:v", "-use_editlist"] {
                assert_eq!(after(&a, keep), after(&args(e, None, Some("small"), false), keep), "{e} {r}");
            }
            // (a retry at a set bitrate is encoded as ever)
            assert_eq!(args(e, Some(&s), None, false), args(e, None, None, false), "{e} {r}");
            assert!(recipe_args(e, r, 0).is_none() && recipe_args(e, r, 64).is_none());
        }
        assert_eq!(args(e, Some(&Setting::default()), Some("small"), false), args(e, None, Some("small"), false), "{e}");
        assert!(recipe_args(e, "p9", 30).is_none());
    }
    assert_eq!(after(&args("libsvtav1", Some(&Setting { recipe: "10".into(), q: 39, on_gpu: false }), Some("small"), false), "-preset").as_deref(), Some("10"));
    // frames kept on an Intel GPU: mapped, not copied, and no second QSV device
    let a = args("hevc_qsv", Some(&Setting { on_gpu: true, ..Default::default() }), Some("small"), true);
    assert_eq!(after(&a, "-vf").as_deref(), Some("hwmap=derive_device=qsv,format=qsv"));
    assert!(!a.iter().any(|x| x == "-init_hw_device" || x == "-pix_fmt"), "{a:?}");
}

#[test]
fn the_filters_lines_are_read() {
    let text = "[Parsed_ssim_3 @ 0x1] SSIM Y:0.936842 (11.99) U:0.98 (17) V:0.98 (17) All:0.95 (13)\n[Parsed_xpsnr_4 @ 0x2] XPSNR  y: 30.4417  u: 41.1  v: 42.0  (minimum: 30.4417)\n";
    assert_eq!(parse_quality(text), Some(Quality { ssim: 0.936842, xpsnr: 30.4417 }));
    assert_eq!(parse_quality("SSIM Y:1.000000 (inf)\nXPSNR  y: inf  u: inf"), Some(Quality { ssim: 1.0, xpsnr: 100.0 }));
    assert_eq!(parse_quality("no such filter"), None);
}

#[test]
fn every_picture_size_is_measured_first() {
    let c = |n: &str, s: (u32, u32)| (PathBuf::from(n), s);
    let (a, b) = ((2896, 1876), (1448, 938));
    let picked = pick_clips(&[c("1", a), c("2", a), c("3", a), c("4", b)]);
    assert_eq!(picked, vec![c("1", a), c("4", b), c("2", a)]);
}

#[test]
fn a_kept_setting_is_used_only_where_it_was_measured() {
    let dir = crate::converter::testutil::tempdir().unwrap();
    let file = dir.path().join("in/speed-tune.json");
    let on = |v: &'static str, gpu: Option<&'static str>| Store::open(file.clone(), Box::new(move |()| Some(v.to_string())), Box::new(move |_| gpu.map(String::from)));
    let open = || on("ffmpeg 8", Some("card A"));
    let s = |recipe: &str| Setting { recipe: recipe.into(), q: 30, on_gpu: false };
    let (hw3, hw4) = ((1280, 960), (2896, 1876));
    let k = key(Some("pci:0000:01:00.0"), "hevc_nvenc", "small");
    let found = |recipe: Option<&str>, picture| Found { setting: recipe.map(s), speedup: 2.0, size: 1.01, pictures: vec![picture, picture], ..Default::default() };
    let recipe = |store: &Store, key: &str, picture| store.get(key, picture).map(|g| g.1.recipe);
    open().keep(&k, &found(Some("p1"), hw3)).unwrap();
    let store = open();
    assert_eq!(store.get(&k, hw3).unwrap().1, s("p1"), "after a restart too");
    assert_eq!(recipe(&store, &k, hw4), None, "another picture size");
    assert_eq!(recipe(&store, &key(None, "hevc_nvenc", "small"), hw3), None, "another device");
    assert_eq!(recipe(&store, &key(Some("pci:0000:01:00.0"), "hevc_nvenc", "high"), hw3), None, "another level");
    assert_eq!(recipe(&on("ffmpeg 9", Some("card A")), &k, hw3), None, "another ffmpeg");
    assert_eq!(recipe(&on("ffmpeg 8", Some("card B")), &k, hw3), None, "another card in its slot");
    assert_eq!(recipe(&on("ffmpeg 8", None), &k, hw3), None, "a card not known");
    let saved = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, saved.replace("-cq", "-qp")).unwrap();
    assert_eq!(recipe(&open(), &k, hw3), None, "other usual settings than it was compared with");
    std::fs::write(&file, saved).unwrap();
    // three clips in a row that fail with it
    let name = store.get(&k, hw3).unwrap().0;
    for (ok, used) in [(false, true), (false, true), (true, true), (false, true), (false, true), (false, false)] {
        store.note(&name, ok);
        assert_eq!(store.get(&k, hw3).is_some(), used);
    }
    assert!(on("ffmpeg 8", None).keep(&k, &found(Some("p1"), hw3)).is_err(), "never kept without its card's name");
    // another car's clips: each size keeps its own, and only what was measured is replaced
    store.keep(&k, &found(Some("p2"), hw4)).unwrap();
    assert_eq!((recipe(&open(), &k, hw3), recipe(&open(), &k, hw4)), (Some("p1".into()), Some("p2".into())));
    // a later search that finds nothing puts today's settings back
    store.keep(&k, &found(None, hw3)).unwrap();
    assert_eq!((recipe(&open(), &k, hw3), recipe(&open(), &k, hw4)), (None, Some("p2".into())));
    std::fs::write(&file, b"{broken").unwrap();
    assert_eq!(recipe(&open(), &k, hw4), None);
}

/// Encodes of ffmpeg and its two measuring filters, as a runner tells them: the second clip does
/// not line up with its own encode.
#[test]
fn a_clip_left_out_does_not_count_its_picture_size() {
    struct Told;
    impl Runner for Told {
        fn run(&self, _c: &str, args: &[String], _o: &RunOptions) -> Result<crate::converter::process::ProcResult, String> {
            let measures = args.iter().any(|a| a == "-lavfi");
            if !measures {
                std::fs::write(args.last().unwrap(), b"encoded").unwrap();
            }
            let good = !args.iter().any(|a| a == "odd.mp4");
            let stderr = if !measures { String::new() } else if good { "SSIM Y:0.950000 (13.0)\nXPSNR  y: 40.0  u: 41.0".into() } else { "SSIM Y:0.300000 (1.5)\nXPSNR  y: 9.0  u: 41.0".into() };
            Ok(crate::converter::process::ProcResult { status: Some(0), stderr, ..Default::default() })
        }
    }
    let dir = crate::converter::testutil::tempdir().unwrap();
    let encoder = Selected { family: "h265".into(), codec: "hevc_nvenc".into(), hardware: true, remote: false, timed_out: false, device: None };
    let lab = |clips: &[(&str, (u32, u32))]| FfmpegLab { runner: &Told, ffmpeg: "ffmpeg", codec: "h265", encoder: &encoder, level: "small", clips: clips.iter().map(|c| (PathBuf::from(c.0), c.1)).collect(), decodes: vec![], folder: dir.path(), cancel: Default::default(), at_once: 0 };
    let f = tune(lab(&[("good.mp4", (1448, 938)), ("odd.mp4", (2896, 1876))]), &|_, _| {}).unwrap().unwrap();
    assert_eq!(f.pictures, vec![(1448, 938)]);
    assert_eq!(tune(lab(&[("odd.mp4", (2896, 1876))]), &|_, _| {}).unwrap_err(), "NO_CLIP_TO_MEASURE");
}

/// A GPU is timed with as many encodes at once as a conversion runs; one that refuses that many is
/// timed with one per clip.
#[test]
fn a_gpu_is_timed_under_a_conversions_load() {
    struct Gpu {
        most: usize,
        now: std::sync::Mutex<(usize, usize)>,
        at_once: std::sync::Mutex<Vec<usize>>,
    }
    impl Runner for Gpu {
        fn run(&self, _c: &str, args: &[String], _o: &RunOptions) -> Result<crate::converter::process::ProcResult, String> {
            if args.iter().any(|a| a == "-lavfi") {
                return Ok(crate::converter::process::ProcResult { status: Some(0), stderr: "SSIM Y:0.950000 (13.0)\nXPSNR  y: 40.0  u: 41.0".into(), ..Default::default() });
            }
            let refused = {
                let mut n = self.now.lock().unwrap();
                n.0 += 1;
                n.1 = n.1.max(n.0);
                n.0 > self.most
            };
            std::thread::sleep(std::time::Duration::from_millis(60));
            std::fs::write(args.last().unwrap(), b"encoded").unwrap();
            let mut n = self.now.lock().unwrap();
            n.0 -= 1;
            if n.0 == 0 {
                self.at_once.lock().unwrap().push(n.1);
                n.1 = 0;
            }
            Ok(crate::converter::process::ProcResult { status: Some(i32::from(refused)), ..Default::default() })
        }
    }
    let encoder = Selected { family: "h265".into(), codec: "hevc_nvenc".into(), hardware: true, remote: false, timed_out: false, device: None };
    let clips = vec![(PathBuf::from("a.mp4"), (1280, 960)), (PathBuf::from("b.mp4"), (1280, 960))];
    for (most, expected) in [(64, GPU_AT_ONCE), (3, 2)] {
        let gpu = Gpu { most, now: Default::default(), at_once: Default::default() };
        let dir = crate::converter::testutil::tempdir().unwrap();
        let lab = FfmpegLab { runner: &gpu, ffmpeg: "ffmpeg", codec: "h265", encoder: &encoder, level: "small", clips: clips.clone(), decodes: vec![], folder: dir.path(), cancel: Default::default(), at_once: 0 };
        tune(lab, &|_, _| {}).unwrap().unwrap();
        assert_eq!(gpu.at_once.lock().unwrap().last(), Some(&expected), "at most {most}");
    }
}
