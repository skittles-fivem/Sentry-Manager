//! The converter's side of the helper servers (test/nodes.test.js and
//! test/nodePriority.test.js, the job service's part): a node lane's clip is
//! encoded there, checked here (pictures unless trusted, then verified) and
//! saved here; a node that fails, sends other pictures or an encode that does
//! not verify gives the clip to this server's own GPU first; with this
//! server set to Off the clip fails instead; a node lane is sent 15 clips
//! ahead; a row set lower takes back the clips waiting in its queue.

use super::lanes::{NodeLanes, RemoteEncode};
use super::lanes_tests::{cpu, until, uhd, Harness, HarnessOptions};
use crate::nodes::main_side::{ChildEvent, EncodeRequest};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const NODE: &str = "node:abcdefabcdef";

fn node_device(slots: i64) -> Value {
    json!({ "id": NODE, "kind": "node", "name": "pc (node)", "encoders": { "h265": "hevc_nvenc", "av1": null }, "online": true, "slots": slots })
}

/// A node: each encode waits (queued) until released, then writes the target
/// (or fails: 'fail'; other pictures: 'bad').
#[derive(Default)]
struct FakeNode {
    hold: AtomicBool,
    behaviour: Mutex<String>,
    sent: Mutex<Vec<EncodeRequest>>,
    running: AtomicUsize,
    release: Arc<AtomicBool>,
    trusted: AtomicBool,
    slots: Mutex<Vec<Value>>,
    killed: AtomicUsize,
    /// so many of the encodes held stay when the others are released
    stay: AtomicUsize,
    released: AtomicUsize,
    /// only this lane's encodes are held
    hold_on: Mutex<Option<String>>,
    /// this lane's encodes held stay when the others are released
    keep: Mutex<Option<String>>,
    /// lanes whose node is gone: their encodes end as lost
    gone: Mutex<Vec<String>>,
    /// it was restarted once: the first so many clips it was sent are forgotten, later ones are not
    forgets: AtomicUsize,
}

impl FakeNode {
    /// Whether one that was released stays (it is counted out when it does not).
    fn stays(&self) -> bool {
        self.released.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n + self.stay.load(Ordering::SeqCst) < self.sent.lock().unwrap().len()).then_some(n + 1)).is_err()
    }
}

impl NodeLanes for Arc<FakeNode> {
    fn list(&self) -> Vec<Value> {
        vec![node_device(8)]
    }
    fn encode(&self, r: EncodeRequest) -> Result<RemoteEncode, String> {
        let (tx, rx) = mpsc::channel();
        let me = self.clone();
        let (target, cpu_too, device) = (r.target.clone(), r.cpu_too, r.device.clone());
        let nth = {
            let mut sent = self.sent.lock().unwrap();
            sent.push(r);
            sent.len()
        };
        let gone = Arc::new(AtomicBool::new(false));
        let g2 = gone.clone();
        self.running.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let is_gone = || me.gone.lock().unwrap().contains(&device);
            if me.hold.load(Ordering::SeqCst) || me.hold_on.lock().unwrap().as_ref() == Some(&device) {
                let _ = tx.send(ChildEvent::Stdout("queued=1\n".into()));
                while (!me.release.load(Ordering::SeqCst) || me.keep.lock().unwrap().as_ref() == Some(&device) || me.stays()) && !g2.load(Ordering::SeqCst) && !is_gone() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            me.running.fetch_sub(1, Ordering::SeqCst);
            if g2.load(Ordering::SeqCst) {
                // (a kill: the close carries the signal, as nodes' RemoteKill sends it)
                let _ = tx.send(ChildEvent::Close { code: None, signal: Some("SIGTERM".into()) });
                return;
            }
            let b = if is_gone() { "lost".into() } else { me.behaviour.lock().unwrap().clone() };
            if let Some(why) = b.strip_prefix("refused: ") {
                // (as nodes' encode ends when the node does not take the clip)
                let _ = tx.send(ChildEvent::Stdout(format!("{}{why}\n", crate::nodes::main_side::WHY_LINE)));
                let _ = tx.send(ChildEvent::Close { code: Some(1), signal: None });
                return;
            }
            if b == "unreachable" || b == "lost" {
                // (as nodes' encode ends when the node does not answer)
                let line = if b == "lost" { crate::nodes::main_side::LOST_LINE } else { crate::nodes::main_side::UNREACHABLE_LINE };
                let _ = tx.send(ChildEvent::Stdout(format!("{line}\n{}The node connection failed (ECONNRESET).\n", crate::nodes::main_side::WHY_LINE)));
                let _ = tx.send(ChildEvent::Close { code: Some(1), signal: None });
                return;
            }
            if b == "forgot" || nth <= me.forgets.load(Ordering::SeqCst) {
                // (it was restarted: it has none of the clips it took before)
                let _ = tx.send(ChildEvent::Stdout(format!("{}\n{}No such job.\n", crate::nodes::main_side::FORGOT_LINE, crate::nodes::main_side::WHY_LINE)));
                let _ = tx.send(ChildEvent::Close { code: Some(1), signal: None });
                return;
            }
            if b == "waited" {
                // (it waited there for long, and nothing moved)
                let _ = tx.send(ChildEvent::Stdout(format!("{}\n{}The node stopped converting the clips waiting on it.\n", crate::nodes::main_side::WAITED_LINE, crate::nodes::main_side::WHY_LINE)));
                let _ = tx.send(ChildEvent::Close { code: Some(1), signal: None });
                return;
            }
            if b == "its gpu again" {
                let _ = tx.send(ChildEvent::Stdout(format!("{}hevc_nvenc\n", crate::nodes::main_side::ENCODER_LINE)));
            }
            if b == "fail unless asked" && !cpu_too {
                let _ = tx.send(ChildEvent::Close { code: Some(1), signal: None });
                return;
            }
            if b == "its cpu" || b == "fail unless asked" {
                // (its GPU could not, its CPU did)
                for e in ["hevc_nvenc", "libx265"] {
                    let _ = tx.send(ChildEvent::Stdout(format!("{}{e}\n", crate::nodes::main_side::ENCODER_LINE)));
                }
            }
            let _ = tx.send(ChildEvent::Stdout("out_time_us=1000\nfps=50\nprogress=end\n".into()));
            if b == "fail" {
                let _ = tx.send(ChildEvent::Close { code: Some(1), signal: None });
                return;
            }
            std::fs::write(&target, if b == "bad" { "bad" } else { "node-encoded" }).unwrap();
            let _ = tx.send(ChildEvent::Close { code: Some(0), signal: None });
        });
        let me = self.clone();
        let (tx2, rx2) = (Arc::new(Mutex::new(None::<()>)), rx);
        let _ = tx2;
        Ok(RemoteEncode {
            events: rx2,
            kill: Arc::new(move |_s: &str| {
                if !gone.swap(true, Ordering::SeqCst) {
                    me.killed.fetch_add(1, Ordering::SeqCst);
                }
            }),
        })
    }
    fn trusted(&self, _d: &str) -> bool {
        self.trusted.load(Ordering::SeqCst)
    }
    fn set_slots(&self, d: &str, s: &Value) -> Result<(), String> {
        self.slots.lock().unwrap().push(json!([d, s]));
        Ok(())
    }
    fn priorities(&self) -> Value {
        json!({})
    }
}

struct Rig {
    h: Harness,
    node: Arc<FakeNode>,
    compared: Arc<Mutex<Vec<String>>>,
}

fn rig(clips: usize, mut devices: Vec<Value>, pictures_ok: bool) -> Rig {
    devices.push(super::lanes_tests::arc());
    let node = Arc::new(FakeNode::default());
    let compared = Arc::new(Mutex::new(vec![]));
    let c2 = compared.clone();
    let compare: Arc<dyn Fn(&str, &str, &Arc<AtomicBool>, Option<f64>) -> Value + Send + Sync> = Arc::new(move |_s: &str, cand: &str, _c: &Arc<AtomicBool>, _d: Option<f64>| {
        c2.lock().unwrap().push(cand.to_string());
        let bad = std::fs::read(cand).map_or(true, |b| b == b"bad");
        json!({ "ok": pictures_ok && !bad, "reason": if bad { "frames-missing" } else { "x" } })
    });
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let h = Harness::new(HarnessOptions { clips, devices, hold: false, verify_ok: true, nodes: Some(nodes), compare: Some(compare), ..Default::default() });
    Rig { h, node, compared }
}

fn ffmpeg_on() -> bool {
    std::process::Command::new("ffmpeg").arg("-version").output().is_ok_and(|o| o.status.success())
}

fn states(job: &Value) -> Vec<String> {
    job["items"].as_array().unwrap().iter().map(|i| format!("{}:{}", i["state"].as_str().unwrap_or(""), i["resultCode"].as_str().unwrap_or(""))).collect()
}

#[test]
fn a_node_lane_encodes_there_its_pictures_are_checked_here_and_the_clip_is_saved() {
    if !ffmpeg_on() {
        return;
    }
    let r = rig(3, vec![node_device(8), uhd(), cpu()], true);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    let job = r.h.finish_job(&id);
    assert_eq!(job["state"], "completed");
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
    assert_eq!(r.node.sent.lock().unwrap().len(), 3, "every clip encoded on the node");
    assert!(r.node.sent.lock().unwrap().iter().all(|s| s.device == NODE && s.codec == "h265"));
    assert_eq!(r.compared.lock().unwrap().len(), 3, "each one's pictures checked");
    assert!(r.h.spawned().is_empty(), "nothing encoded here");
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["encoder"] == "hevc_nvenc"));
    // a node marked trusted: no picture check
    r.node.trusted.store(true, Ordering::SeqCst);
    r.compared.lock().unwrap().clear();
    std::fs::remove_dir_all(r.h.dir.path().join("out")).unwrap();
    std::fs::create_dir_all(r.h.dir.path().join("out")).unwrap();
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    assert_eq!(r.h.finish_job(&id)["state"], "completed");
    assert!(r.compared.lock().unwrap().is_empty());
}

/// "Use N at once" pressed after a job ended: Retry failed goes on with the new number.
#[test]
fn a_retry_uses_the_number_the_owner_set_since_the_job_ended() {
    if !ffmpeg_on() {
        return;
    }
    for (at, want) in [(1_i64, 2), (4_000_000_000_000, 4)] {
        let mut device = node_device(8);
        device["atOnce"] = json!({ "count": 4, "at": at });
        let r = rig(2, vec![device, uhd(), cpu()], true);
        *r.node.behaviour.lock().unwrap() = "fail".into();
        let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 2 }] }))).unwrap();
        let job = r.h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s.starts_with("failed:")), "{:?}", states(&job));
        *r.node.behaviour.lock().unwrap() = String::new();
        r.h.service().retry_failed(&id).unwrap();
        let job = r.h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
        assert_eq!((&job["config"]["lanes"], &job["config"]["concurrency"]), (&json!([{ "device": NODE, "concurrency": want }]), &json!(want)));
        assert_eq!(r.node.slots.lock().unwrap().last(), Some(&json!([NODE, want])));
    }
}

/// A clip whose original has a zero-length frame is encoded here, its
/// zero-length frame left out by this server's encode: a node is not told
/// which pictures to leave out.
#[test]
fn a_clip_with_a_zero_length_frame_is_encoded_here_not_on_a_node() {
    if !ffmpeg_on() {
        return;
    }
    let clip = crate::converter::testutil::with_zero_length(&std::fs::read(crate::reference::dir().join("job-clip.mp4")).unwrap(), &[10]);
    let timeline = crate::converter::timeline::extract(&clip).unwrap();
    assert_eq!(timeline.undecodable.zero_length, vec![10]);
    for own_lane in [true, false] {
        let node = Arc::new(FakeNode::default());
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let h = Harness::new(HarnessOptions { clips: 2, devices: vec![node_device(8), other_node(), uhd(), cpu(), super::lanes_tests::arc()], hold: false, verify_ok: true, nodes: Some(nodes), timeline: Some(timeline.clone()), ..Default::default() });
        let lanes = if own_lane { json!([{ "device": NODE, "concurrency": 1 }, { "device": super::lanes_tests::arc()["id"], "concurrency": 1 }]) } else { json!([{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }]) };
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        let job = h.finish_job(&id);
        assert!(node.sent.lock().unwrap().is_empty(), "nothing sent to the node");
        if !own_lane {
            // this server set to Off: the clip fails (no other node is given it either), nothing is
            // encoded anywhere
            assert!(states(&job).iter().all(|s| s == "failed:node-no-encoder"), "{:?}", states(&job));
            assert!(h.spawned().is_empty());
            continue;
        }
        assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
        let spawned = h.spawned();
        assert_eq!(spawned.len(), 2, "both encoded here");
        for s in &spawned {
            assert!(s.args.windows(2).any(|w| w[0] == "-vf" && w[1] == "select=not(eq(n\\,10))"), "{:?}", s.args);
            assert!(!s.args.iter().any(|a| a == "-hwaccel_output_format"), "system-memory frames: {:?}", s.args);
        }
    }
}

#[test]
fn a_node_that_fails_or_sends_other_pictures_hands_its_clip_to_this_servers_gpu() {
    if !ffmpeg_on() {
        return;
    }
    for behaviour in ["fail", "bad"] {
        let r = rig(2, vec![node_device(8), uhd(), cpu()], true);
        *r.node.behaviour.lock().unwrap() = behaviour.into();
        let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }, { "device": super::lanes_tests::arc()["id"], "concurrency": 1 }] }))).unwrap();
        let job = r.h.finish_job(&id);
        assert!(!r.node.sent.lock().unwrap().is_empty(), "{behaviour}: the node was tried");
        assert!(states(&job).iter().all(|s| s == "completed:converted"), "{behaviour}: {:?}", states(&job));
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["encoder"] == "hevc_qsv"), "{behaviour}: this server's GPU encoder, not libx265");
    }
}

#[test]
fn this_server_set_to_off_a_nodes_failed_or_mismatched_clip_fails_and_nothing_is_encoded_here() {
    if !ffmpeg_on() {
        return;
    }
    for (behaviour, code) in [("fail", "node-encode-failed"), ("bad", "node-picture-mismatch")] {
        let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
        *r.node.behaviour.lock().unwrap() = behaviour.into();
        let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
        let job = r.h.finish_job(&id);
        assert_eq!(states(&job), vec![format!("failed:{code}")], "{behaviour}");
        assert!(r.h.spawned().is_empty(), "{behaviour}: nothing encoded here");
    }
}

/// The clip's failure carries what the node said, so the page can say it ("the encode failed" was
/// all it had); a retry that works leaves nothing of it.
#[test]
fn a_clip_a_node_did_not_convert_says_why() {
    if !ffmpeg_on() {
        return;
    }
    let disk = "This node is short of disk space.";
    for (behaviour, why) in [(format!("refused: {disk}"), disk), ("lost".into(), "The node connection failed (ECONNRESET)."), ("fail".into(), super::NODE_GAVE_NO_REASON), ("refused: ".into(), super::NODE_GAVE_NO_REASON)] {
        let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
        *r.node.behaviour.lock().unwrap() = behaviour.clone();
        let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
        let job = r.h.finish_job(&id);
        assert_eq!(job["items"][0]["failure"], json!({ "code": "node-encode-failed", "retryable": false, "detail": why }), "{behaviour}");
        r.node.behaviour.lock().unwrap().clear();
        r.h.service().retry_failed(&id).unwrap();
        let job = r.h.finish_job(&id);
        assert_eq!(states(&job), vec!["completed:converted"], "{behaviour}");
        assert!(job["items"][0].get("failure").is_none_or(Value::is_null), "{behaviour}: {}", job["items"][0]);
    }
    // this server's own GPU on: it takes the clip, and no reason is left on it
    let r = rig(2, vec![node_device(8), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = format!("refused: {disk}");
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }, { "device": uhd()["id"], "concurrency": 1 }] }))).unwrap();
    let job = r.h.finish_job(&id);
    assert_eq!(states(&job), vec!["completed:converted"; 2]);
    assert!(!r.node.sent.lock().unwrap().is_empty(), "the node was asked");
    assert!(job["items"].as_array().unwrap().iter().all(|i| i.get("failure").is_none_or(Value::is_null)), "{job}");
}

#[test]
fn a_node_lane_is_sent_15_clips_ahead_and_a_lower_row_takes_the_waiting_ones_back() {
    if !ffmpeg_on() {
        return;
    }
    let r = rig(24, vec![node_device(8), uhd(), cpu()], true);
    r.node.hold.store(true, Ordering::SeqCst);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 2 }] }))).unwrap();
    assert!(until(|| r.node.running.load(Ordering::SeqCst) == 17), "2 converting there and 15 sent ahead: {}", r.node.running.load(Ordering::SeqCst));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(r.node.running.load(Ordering::SeqCst), 17);
    assert_eq!(r.node.slots.lock().unwrap().first(), Some(&json!([NODE, 2])), "the node is told its number");
    assert_eq!(r.h.service().slots_of(&id), Some(2), "the clips sent ahead are not converting");
    // its row set lower: the clips waiting in its queue come back, none fails
    r.h.service().set_lanes(&id, &json!([{ "device": NODE, "concurrency": 1 }])).unwrap();
    assert!(until(|| r.node.killed.load(Ordering::SeqCst) >= 1), "taken back");
    r.node.release.store(true, Ordering::SeqCst);
    let job = r.h.finish_job(&id);
    assert_eq!(job["state"], "completed");
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "a try taken back is not counted");
}

/// "Use N at once" under Nodes while a job runs there: the job follows, and goes on with it.
#[test]
fn a_nodes_number_set_by_the_owner_is_used_by_the_job_under_way() {
    if !ffmpeg_on() {
        return;
    }
    let r = rig(24, vec![node_device(8), uhd(), cpu()], true);
    r.node.hold.store(true, Ordering::SeqCst);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 2 }] }))).unwrap();
    assert!(until(|| r.node.running.load(Ordering::SeqCst) == 17));
    r.h.service().set_node_count(&[NODE.to_string()], 4);
    assert!(until(|| r.node.running.load(Ordering::SeqCst) == 19), "4 converting there and 15 sent ahead");
    let config = r.h.service().get(&id).unwrap()["config"].clone();
    assert_eq!((&config["lanes"], &config["concurrency"]), (&json!([{ "device": NODE, "concurrency": 4 }]), &json!(4)));
    assert_eq!(r.node.slots.lock().unwrap().last(), Some(&json!([NODE, 4])), "the node is told the new number, not the old one");
    r.node.release.store(true, Ordering::SeqCst);
    let job = r.h.finish_job(&id);
    assert_eq!(job["state"], "completed");
    r.h.service().set_node_count(&[NODE.to_string()], 1);
    assert_eq!(r.h.service().get(&id).unwrap()["config"]["lanes"], config["lanes"], "an ended job stays as it was");
}

/// Only nodes convert (this server set to Off): a node that cannot be reached is waited for. Every
/// clip of a large run failed in seconds before.
#[test]
fn this_server_set_to_off_the_clips_wait_for_a_node_that_cannot_be_reached() {
    if !ffmpeg_on() {
        return;
    }
    let r = rig(3, vec![node_device(8), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = "unreachable".into();
    let config = r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }));
    let id = r.h.service().start(&config).unwrap();
    assert!(until(|| r.node.sent.lock().unwrap().len() >= 8), "tried again and again");
    let now = r.h.service().get(&id).unwrap();
    assert!(states(&now).iter().all(|s| !s.starts_with("failed")), "{:?}", states(&now));
    r.node.behaviour.lock().unwrap().clear();
    let job = r.h.finish_job(&id);
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "the wait is not an attempt");
    assert!(r.h.spawned().is_empty(), "nothing encoded here");
    // a node that answers and is then lost with the same clip again and again: the clip fails
    let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = "lost".into();
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    assert_eq!(states(&r.h.finish_job(&id)), vec!["failed:node-encode-failed"]);
    // a Cancel ends the wait
    let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = "unreachable".into();
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    assert!(until(|| !r.node.sent.lock().unwrap().is_empty()));
    assert_eq!(r.h.service().cancel(&id).unwrap()["state"], "cancelled");
}

/// A node offline when the job starts (or this server does) has no encoder in the device list: it is
/// looked up again, and converts once it is back.
#[test]
fn a_node_offline_at_the_start_converts_once_it_is_back() {
    if !ffmpeg_on() {
        return;
    }
    let node = Arc::new(FakeNode::default());
    node.trusted.store(true, Ordering::SeqCst);
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let away = Arc::new(AtomicBool::new(true));
    let h = Harness::new(HarnessOptions { clips: 2, devices: vec![node_device(8), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), nodes_away: Some(away.clone()), ..Default::default() });
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(node.sent.lock().unwrap().is_empty());
    let now = h.service().get(&id).unwrap();
    assert!(states(&now).iter().all(|s| !s.starts_with("failed")), "{:?}", states(&now));
    away.store(false, Ordering::SeqCst);
    let job = h.finish_job(&id);
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
    assert_eq!(node.sent.lock().unwrap().len(), 2, "both on the node");
    assert!(h.spawned().is_empty(), "nothing encoded here");
}

/// That node is then removed on the Nodes page: its clips fail instead of waiting for ever.
#[test]
fn the_clips_waiting_for_a_node_that_is_removed_fail() {
    if !ffmpeg_on() {
        return;
    }
    // (the second time the other node of the job cannot encode the codec, and was waiting for this one)
    for lanes in [json!([{ "device": NODE, "concurrency": 1 }]), json!([{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }])] {
        let node = Arc::new(FakeNode::default());
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let removed = Arc::new(AtomicBool::new(false));
        let away = Arc::new(Mutex::new(vec![NODE.to_string()]));
        let h = Harness::new(HarnessOptions { clips: 3, devices: vec![node_device(8), other_node(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), away, unable: Arc::new(Mutex::new(vec![OTHER.into()])), nodes_removed: Some(removed.clone()), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let now = h.service().get(&id).unwrap();
        assert!(states(&now).iter().all(|s| !s.starts_with("failed")), "{:?}", states(&now));
        removed.store(true, Ordering::SeqCst);
        let job = h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s == "failed:node-no-encoder"), "{:?}", states(&job));
        assert!(node.sent.lock().unwrap().is_empty() && h.spawned().is_empty());
    }
}

const OTHER: &str = "node:bbbbbbbbbbbb";

fn other_node() -> Value {
    let mut other = node_device(8);
    other["id"] = json!(OTHER);
    other
}

/// Two nodes and this server set to Off. One was off at Start and is back, without an encoder for the
/// codec: the other one does every clip, also when that one is off itself for now or still tests its
/// GPU. Once the first can encode it too, its lane takes clips again.
#[test]
fn a_node_that_cannot_encode_the_codec_leaves_the_clips_to_one_that_can() {
    if !ffmpeg_on() {
        return;
    }
    let lanes = json!([{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }]);
    let none_failed = |h: &Harness, id: &str| {
        let now = states(&h.service().get(id).unwrap());
        assert!(now.iter().all(|s| !s.starts_with("failed")), "{now:?}");
    };
    for case in ["there", "off", "tests its gpu", "able later"] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        node.hold.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let (away, unable) = (Arc::new(Mutex::new(vec![NODE.to_string()])), Arc::new(Mutex::new(vec![NODE.to_string()])));
        let untested = Arc::new(AtomicBool::new(case == "tests its gpu"));
        if case == "off" {
            away.lock().unwrap().push(OTHER.into());
        }
        let h = Harness::new(HarnessOptions { clips: 40, devices: vec![node_device(8), other_node(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), away: away.clone(), unable: unable.clone(), untested: Some(untested.clone()), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        away.lock().unwrap().retain(|a| a != NODE);
        std::thread::sleep(Duration::from_millis(700));
        none_failed(&h, &id);
        away.lock().unwrap().clear();
        untested.store(false, Ordering::SeqCst);
        let on = |id: &str| node.sent.lock().unwrap().iter().filter(|s| s.device == id).count();
        assert!(until(|| on(OTHER) == 16), "{case}: {}", on(OTHER));
        assert_eq!(on(NODE), 0, "{case}");
        if case == "able later" {
            unable.lock().unwrap().clear();
            assert!(until(|| on(NODE) == 16), "{}", on(NODE));
        }
        node.release.store(true, Ordering::SeqCst);
        let job = h.finish_job(&id);
        assert_eq!(states(&job), vec!["completed:converted"; 40], "{case}");
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "left to the other is not an attempt");
        assert!(case == "able later" || on(NODE) == 0, "{case}");
        assert!(h.spawned().is_empty(), "nothing encoded here");
    }
}

/// Two nodes and this server set to Off, and one never gets its GPU tested. The clips it holds go to
/// the other one once they waited long enough, also when that one's workers had nothing left to do and
/// have ended.
#[test]
fn the_clips_of_a_node_that_never_tests_its_gpu_go_to_one_whose_workers_had_ended() {
    if !ffmpeg_on() {
        return;
    }
    let node = Arc::new(FakeNode::default());
    node.trusted.store(true, Ordering::SeqCst);
    node.hold.store(true, Ordering::SeqCst);
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let mut never = node_device(8);
    never["encoders"] = json!({});
    let h = Harness::new(HarnessOptions { clips: 20, devices: vec![never, other_node(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), ..Default::default() });
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }] }))).unwrap();
    // (each lane has 16 workers: held, the able one takes no more than that of the 20)
    assert!(until(|| states(&h.service().get(&id).unwrap()).iter().filter(|s| !s.starts_with("queued")).count() == 20), "{:?}", states(&h.service().get(&id).unwrap()));
    let first = node.sent.lock().unwrap().len();
    assert!(first < 20, "{first}");
    node.release.store(true, Ordering::SeqCst);
    let done = |job: &Value| states(job).iter().filter(|s| *s == "completed:converted").count();
    assert!(until(|| done(&h.service().get(&id).unwrap()) == 20), "{:?}", states(&h.service().get(&id).unwrap()));
    let job = h.finish_job(&id);
    assert_eq!(job["state"], "completed");
    assert!(node.sent.lock().unwrap().iter().all(|s| s.device == OTHER));
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "left to the other is not an attempt");
    assert!(h.spawned().is_empty(), "nothing encoded here");
}

/// No node of the job can encode the codec, which shows once the last one is back: the clips fail, and
/// say why, and the job ends.
#[test]
fn clips_no_node_of_the_job_can_encode_fail_and_the_job_ends() {
    if !ffmpeg_on() {
        return;
    }
    let node = Arc::new(FakeNode::default());
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let both = || Arc::new(Mutex::new(vec![NODE.to_string(), OTHER.to_string()]));
    let away = both();
    let h = Harness::new(HarnessOptions { clips: 40, devices: vec![node_device(8), other_node(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), away: away.clone(), unable: both(), ..Default::default() });
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }] }))).unwrap();
    away.lock().unwrap().retain(|a| a != NODE);
    std::thread::sleep(Duration::from_millis(500));
    let now = states(&h.service().get(&id).unwrap());
    assert!(now.iter().all(|s| !s.starts_with("failed")), "{now:?}");
    away.lock().unwrap().clear();
    let job = h.finish_job(&id);
    assert_eq!((states(&job), &job["state"]), (vec!["failed:node-no-encoder".to_string(); 40], &json!("completed")));
    assert!(node.sent.lock().unwrap().is_empty() && h.spawned().is_empty());
}

/// Two nodes and this server set to Off: the clips go to the node that is there, whichever it is,
/// instead of waiting for the one that is away.
#[test]
fn a_node_that_is_there_converts_the_clips_of_one_that_is_away() {
    if !ffmpeg_on() {
        return;
    }
    const OTHER: &str = "node:bbbbbbbbbbbb";
    let mut other = node_device(8);
    other["id"] = json!(OTHER);
    let lanes = json!([{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }]);
    let all = || vec![NODE.to_string(), OTHER.to_string()];
    for (first, then) in [(vec![NODE.to_string()], OTHER), (all(), OTHER), (all(), NODE)] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let away = Arc::new(Mutex::new(first.clone()));
        let h = Harness::new(HarnessOptions { clips: 20, devices: vec![node_device(8), other.clone(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), away: away.clone(), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        if first.len() == 2 {
            // both away: the clips wait
            std::thread::sleep(Duration::from_millis(300));
            assert!(node.sent.lock().unwrap().is_empty());
            away.lock().unwrap().retain(|a| a != then);
        }
        let job = h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
        assert!(node.sent.lock().unwrap().iter().all(|s| s.device == then), "each on the node that is there");
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "the wait is not an attempt");
        assert!(h.spawned().is_empty(), "nothing encoded here");
    }
}

/// A node dies with its clips while this server converts too: they go to the node that is still
/// there, not all to this server's own encoder.
#[test]
fn the_clips_of_a_lost_node_go_to_another_node_also_while_this_server_converts() {
    if !ffmpeg_on() {
        return;
    }
    const OTHER: &str = "node:bbbbbbbbbbbb";
    let mut other = node_device(8);
    other["id"] = json!(OTHER);
    let node = Arc::new(FakeNode::default());
    node.trusted.store(true, Ordering::SeqCst);
    *node.hold_on.lock().unwrap() = Some(NODE.into());
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let away = Arc::new(Mutex::new(vec![]));
    // (this server's own GPU holds the one clip it takes: what is encoded here besides is seen)
    let h = Harness::new(HarnessOptions { clips: 40, devices: vec![node_device(8), other, super::lanes_tests::arc(), cpu()], hold: true, verify_ok: true, nodes: Some(nodes), away: away.clone(), ..Default::default() });
    let lanes = json!([{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }, { "device": super::lanes_tests::arc()["id"], "concurrency": 1 }]);
    let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) >= 5 && h.held().len() == 1), "clips wait at the first node");
    let there = node.sent.lock().unwrap().iter().filter(|s| s.device == NODE).count();
    // (the device list shows it for a moment longer)
    node.gone.lock().unwrap().push(NODE.into());
    std::thread::sleep(Duration::from_millis(300));
    away.lock().unwrap().push(NODE.into());
    let done = || states(&h.service().get(&id).unwrap()).iter().filter(|s| *s == "completed:converted").count();
    assert!(until(|| done() == 39), "{:?}", states(&h.service().get(&id).unwrap()));
    assert_eq!(h.spawned().len(), 1, "none of its {there} clips was encoded here");
    assert!(node.sent.lock().unwrap().iter().filter(|s| s.device == NODE).count() <= there + 16, "and it was not asked again and again");
    h.finish(&h.held()[0]);
    let job = h.finish_job(&id);
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "a lost node is not an attempt");
}

/// A clip that brings down each node it is sent to does not go through all of them: after
/// NODE_LOST_RETRIES this server's own encoder takes it.
#[test]
fn a_clip_whose_nodes_are_always_lost_ends_at_this_servers_own_encoder() {
    if !ffmpeg_on() {
        return;
    }
    let ids: Vec<String> = (0..10).map(|i| format!("node:aaaaaaaaaaa{i}")).collect();
    let mut devices: Vec<Value> = ids.iter().map(|id| {
        let mut d = node_device(8);
        d["id"] = json!(id);
        d
    }).collect();
    devices.extend([super::lanes_tests::arc(), cpu()]);
    let node = Arc::new(FakeNode::default());
    *node.behaviour.lock().unwrap() = "lost".into();
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let h = Harness::new(HarnessOptions { clips: 1, devices, hold: false, verify_ok: true, nodes: Some(nodes), ..Default::default() });
    let mut lanes: Vec<Value> = ids.iter().map(|id| json!({ "device": id, "concurrency": 1 })).collect();
    lanes.push(json!({ "device": super::lanes_tests::arc()["id"], "concurrency": 1 }));
    let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
    let job = h.finish_job(&id);
    assert_eq!(states(&job), vec!["completed:converted"]);
    assert!(node.sent.lock().unwrap().len() <= 4, "{}", node.sent.lock().unwrap().len());
}

/// A node that was restarted has none of its clips, but it is there: they go back to the queue and to
/// it again, also when it is the only one, and with this server set to Off or not.
#[test]
fn the_clips_a_restarted_node_forgot_are_converted_by_the_nodes_again() {
    if !ffmpeg_on() {
        return;
    }
    let node_only = json!([{ "device": NODE, "concurrency": 1 }]);
    let both = json!([{ "device": NODE, "concurrency": 1 }, { "device": super::lanes_tests::arc()["id"], "concurrency": 1 }]);
    // (this server's own GPU holds the one clip it takes)
    for (lanes, own, clips, there) in [(node_only.clone(), false, 6, 6), (both.clone(), true, 20, 16)] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        node.hold.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let h = Harness::new(HarnessOptions { clips, devices: vec![node_device(8), super::lanes_tests::arc(), cpu()], hold: true, verify_ok: true, nodes: Some(nodes), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        assert!(until(|| node.running.load(Ordering::SeqCst) == there && h.held().len() == usize::from(own)));
        // (just those it had: one that stayed forgetful until this thread looked again could lose a
        // clip more often than NODE_LOST_RETRIES on a slow machine)
        node.forgets.store(there, Ordering::SeqCst);
        node.release.store(true, Ordering::SeqCst);
        let done = || states(&h.service().get(&id).unwrap()).iter().filter(|s| *s == "completed:converted").count();
        assert!(until(|| done() == clips - usize::from(own)), "{:?}", states(&h.service().get(&id).unwrap()));
        assert_eq!(h.spawned().len(), usize::from(own), "none of them was encoded here");
        assert_eq!(node.sent.lock().unwrap().len(), clips - usize::from(own) + there, "each clip it forgot was sent once more");
        let job = h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "not an attempt");
    }
    // a node that goes down each time with the same clip does not get it for ever
    for (lanes, end) in [(node_only, "failed:node-encode-failed"), (both, "completed:converted")] {
        let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
        *r.node.behaviour.lock().unwrap() = "forgot".into();
        let id = r.h.service().start(&r.h.config(json!({ "lanes": lanes }))).unwrap();
        assert_eq!(states(&r.h.finish_job(&id)), vec![end]);
        assert!(r.node.sent.lock().unwrap().len() <= 4, "{}", r.node.sent.lock().unwrap().len());
    }
}

/// Twenty nodes of which two are off: their places look for work again and again, and none of them
/// starts the other nodes' workers a second time (each start did, for a moment, until the system had
/// no room for another thread and the server ended). With fewer workers than the lanes ask for, each
/// lane has as many as the others.
#[test]
fn a_fleet_with_nodes_that_are_off_starts_each_worker_once() {
    if !ffmpeg_on() {
        return;
    }
    let id_of = |n: usize| format!("node:{n:012}");
    let devices: Vec<Value> = (0..20).map(|n| { let mut d = node_device(8); d["id"] = json!(id_of(n)); d }).chain([uhd(), cpu()]).collect();
    let lanes: Value = (0..20).map(|n| json!({ "device": id_of(n), "concurrency": 8 })).collect();
    for (most, each) in [(None, 23), (Some(100), 5)] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        node.hold.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let h = Harness::new(HarnessOptions { clips: 500, devices: devices.clone(), hold: false, verify_ok: true, nodes: Some(nodes), away: Arc::new(Mutex::new(vec![id_of(3), id_of(11)])), most_workers: most, ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        assert!(until(|| node.running.load(Ordering::SeqCst) == 18 * each), "{}", node.running.load(Ordering::SeqCst));
        std::thread::sleep(Duration::from_millis(300));
        let rt = h.service().0.jobs.lock().unwrap()[&id].clone();
        assert_eq!((rt.lock().live_workers, h.service().0.workers.load(Ordering::SeqCst)), (20 * each, 20 * each));
        // (each worker there ever was, but for the one waited for)
        assert!(rt.lock().workers.len() <= 20 * each, "{} workers were started", rt.lock().workers.len());
        let sent = node.sent.lock().unwrap().iter().fold(std::collections::HashMap::<String, usize>::new(), |mut m, s| { *m.entry(s.device.clone()).or_default() += 1; m });
        assert!(sent.len() == 18 && sent.values().all(|n| *n == each), "{sent:?}");
        node.release.store(true, Ordering::SeqCst);
        let job = h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s == "completed:converted"));
        assert!(until(|| h.service().0.workers.load(Ordering::SeqCst) == 0), "all counted back");
    }
}

/// A job tells its nodes how many clips at once all at the same time, and knows which did not take it.
#[test]
fn many_nodes_are_told_their_number_at_the_same_time() {
    let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let list: Vec<usize> = (0..60).collect();
    let results = super::lanes::at_the_same_time(&list, |n| {
        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        now.fetch_sub(1, Ordering::SeqCst);
        if n % 7 == 0 { Err(n.to_string()) } else { Ok(()) }
    });
    assert!(most.load(Ordering::SeqCst) >= 8, "{most:?} at once");
    let failed: Vec<String> = results.into_iter().filter_map(Result::err).collect();
    assert_eq!(failed, ["0", "7", "14", "21", "28", "35", "42", "49", "56"], "each result is its own node's");
}

/// The lanes of 128 nodes are looked up in one list, not in a copy of it each.
#[test]
fn the_device_list_is_shared_by_every_lookup() {
    use crate::converter::devices::{Discovery, Registry};
    use crate::converter::planner::Planner;
    let made = Arc::new(AtomicUsize::new(0));
    let planner = Arc::new(Planner::new(Arc::new(super::lanes_tests::FakeProbe { works: super::lanes_tests::desktop_works(), calls: AtomicUsize::new(0), advertised: None }), "linux", "ffmpeg"));
    let mut disc = Discovery::new(None);
    disc.fixed = Some(Arc::new(|| vec![cpu()]));
    let mut r = Registry::new(disc, planner);
    let m2 = made.clone();
    r.remote_nodes = Some(Arc::new(move || {
        m2.fetch_add(1, Ordering::SeqCst);
        Ok((0..256).map(|i| {
            let mut d = node_device(8);
            d["id"] = json!(format!("node:aaaaaaaaa{i:03}"));
            d
        }).collect())
    }));
    let (a, b) = (r.recent().unwrap(), r.recent().unwrap());
    assert!(Arc::ptr_eq(&a, &b) && a.len() == 257);
    for i in 0..256 {
        let id = format!("node:aaaaaaaaa{i:03}");
        assert_eq!(r.resolve_device(&id).unwrap()["id"], json!(id));
    }
    assert_eq!(made.load(Ordering::SeqCst), 1);
}

/// A node whose GPU cannot encode the codec now, and what its CPU would use ("" for an older node).
fn node_without_gpu(cpu: &str) -> Value {
    let mut d = node_device(8);
    d["encoders"] = json!({ "h265": null, "av1": null });
    if !cpu.is_empty() {
        d["cpuFallback"] = json!({ "h265": cpu, "av1": "libsvtav1" });
    }
    d
}

/// Only nodes convert (this server set to Off) and a node's GPU cannot: that node's CPU does it.
/// With a device of this server on, the clip is encoded here, as before.
#[test]
fn a_node_whose_gpu_cannot_encodes_on_its_cpu_only_while_this_server_is_set_to_off() {
    if !ffmpeg_on() {
        return;
    }
    let only_node = json!([{ "device": NODE, "concurrency": 1 }]);
    let and_here = json!([{ "device": NODE, "concurrency": 1 }, { "device": uhd()["id"], "concurrency": 1 }]);
    // known before the clip is sent
    let r = rig(2, vec![node_without_gpu("libx265"), uhd(), cpu()], true);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": only_node }))).unwrap();
    let job = r.h.finish_job(&id);
    assert_eq!(states(&job), vec!["completed:converted"; 2]);
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["encoder"] == "libx265"), "{job}");
    assert_eq!(r.node.sent.lock().unwrap().iter().map(|s| (s.device.clone(), s.cpu_too)).collect::<Vec<_>>(), vec![(NODE.to_string(), true); 2]);
    assert!(r.h.spawned().is_empty(), "nothing encoded here");
    let r = rig(2, vec![node_without_gpu("libx265"), uhd(), cpu()], true);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": and_here }))).unwrap();
    let job = r.h.finish_job(&id);
    assert_eq!(states(&job), vec!["completed:converted"; 2]);
    assert!(r.node.sent.lock().unwrap().is_empty(), "this server's GPU takes them");
    // an older node cannot be asked for its CPU
    let r = rig(1, vec![node_without_gpu(""), uhd(), cpu()], true);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": only_node }))).unwrap();
    assert_eq!(states(&r.h.finish_job(&id)), vec!["failed:node-no-encoder"]);
    // found out by the node, with the clip there: what encoded it is what the clip says
    for (lanes, asked) in [(&only_node, true), (&and_here, false)] {
        let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
        *r.node.behaviour.lock().unwrap() = "its cpu".into();
        let id = r.h.service().start(&r.h.config(json!({ "lanes": lanes }))).unwrap();
        let job = r.h.finish_job(&id);
        assert_eq!(states(&job), vec!["completed:converted"]);
        let sent: Vec<bool> = r.node.sent.lock().unwrap().iter().map(|s| s.cpu_too).collect();
        assert!(sent.iter().all(|c| *c == asked), "{sent:?}");
        if asked {
            assert_eq!((sent.len(), &job["items"][0]["encoder"]), (1, &json!("libx265")));
        }
    }
}

/// A node that has just started has not tested its GPU yet: its clips wait for that instead of
/// failing for good, but not for ever.
#[test]
fn this_server_set_to_off_the_clips_wait_while_a_node_tests_its_gpu() {
    if !ffmpeg_on() {
        return;
    }
    for ends in [true, false] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let unlisted = Arc::new(AtomicBool::new(false));
        let untested = Arc::new(AtomicBool::new(true));
        let h = Harness::new(HarnessOptions { clips: 2, devices: vec![node_device(8), other_node(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), untested: Some(untested.clone()), nodes_removed: Some(unlisted.clone()), ..Default::default() });
        // (two that never know do not hand the clips to each other for ever)
        let lanes = if ends { json!([{ "device": NODE, "concurrency": 1 }]) } else { json!([{ "device": NODE, "concurrency": 1 }, { "device": OTHER, "concurrency": 1 }]) };
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(node.sent.lock().unwrap().is_empty());
        let now = h.service().get(&id).unwrap();
        assert!(states(&now).iter().all(|s| !s.starts_with("failed")), "{:?}", states(&now));
        if ends {
            // (started once more, it lists no devices for a moment)
            unlisted.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(250));
            unlisted.store(false, Ordering::SeqCst);
            untested.store(false, Ordering::SeqCst);
        }
        let job = h.finish_job(&id);
        let want = if ends { "completed:converted" } else { "failed:node-no-encoder" };
        assert_eq!(states(&job), vec![want; 2]);
        assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "the wait is not an attempt");
        assert!(h.spawned().is_empty(), "nothing encoded here");
    }
}

/// The main server expected the node's CPU, but the node's GPU works again: the clip says so.
#[test]
fn a_clip_says_the_nodes_gpu_encoded_it_when_that_works_again() {
    if !ffmpeg_on() {
        return;
    }
    let r = rig(1, vec![node_without_gpu("libx265"), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = "its gpu again".into();
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    let job = r.h.finish_job(&id);
    assert_eq!((states(&job), &job["items"][0]["encoder"]), (vec!["completed:converted".to_string()], &json!("hevc_nvenc")));
}

/// Clips already at the node when this server is set to Off were sent without leave for its CPU:
/// one its GPU fails on goes there once more with it. The other way round, a clip that waits for
/// the node's CPU comes back when a device here is turned on.
#[test]
fn a_row_changed_while_clips_are_at_a_node_changes_what_its_cpu_may_take() {
    if !ffmpeg_on() {
        return;
    }
    let only_node = json!([{ "device": NODE, "concurrency": 1 }]);
    let and_here = json!([{ "device": NODE, "concurrency": 1 }, { "device": uhd()["id"], "concurrency": 1 }]);
    let mut gpu_and_cpu = node_device(8);
    gpu_and_cpu["cpuFallback"] = json!({ "h265": "libx265", "av1": "libsvtav1" });
    let r = rig(1, vec![gpu_and_cpu, cpu()], true);
    r.node.hold.store(true, Ordering::SeqCst);
    *r.node.behaviour.lock().unwrap() = "fail unless asked".into();
    let with_cpu = json!([{ "device": NODE, "concurrency": 1 }, { "device": "cpu", "concurrency": 1 }]);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": with_cpu }))).unwrap();
    if until(|| r.node.running.load(Ordering::SeqCst) == 1) {
        r.h.service().set_lanes(&id, &only_node).unwrap();
        r.node.release.store(true, Ordering::SeqCst);
        let job = r.h.finish_job(&id);
        assert_eq!(states(&job), vec!["completed:converted"]);
        let sent: Vec<bool> = r.node.sent.lock().unwrap().iter().map(|s| s.cpu_too).collect();
        assert_eq!((sent, &job["items"][0]["encoder"]), (vec![false, true], &json!("libx265")));
    }

    let r = rig(1, vec![node_without_gpu("libx265"), uhd(), cpu()], true);
    r.node.hold.store(true, Ordering::SeqCst);
    let id = r.h.service().start(&r.h.config(json!({ "lanes": only_node }))).unwrap();
    assert!(until(|| r.node.running.load(Ordering::SeqCst) == 1));
    std::thread::sleep(Duration::from_millis(300));
    r.h.service().set_lanes(&id, &and_here).unwrap();
    let job = r.h.finish_job(&id);
    assert_eq!((states(&job), r.node.killed.load(Ordering::SeqCst)), (vec!["completed:converted".to_string()], 1));
    assert_eq!((r.h.spawned().len(), r.node.sent.lock().unwrap().len()), (1, 1), "encoded here");
}

/// Clips that waited at the node for very long are sent again, not failed for good.
#[test]
fn this_server_set_to_off_a_clip_that_only_waited_at_the_node_is_sent_again() {
    if !ffmpeg_on() {
        return;
    }
    let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = "waited".into();
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    assert!(until(|| r.node.sent.lock().unwrap().len() >= 2));
    r.node.behaviour.lock().unwrap().clear();
    let job = r.h.finish_job(&id);
    assert_eq!(states(&job), vec!["completed:converted"]);
    assert!(job["items"][0]["attempts"].as_i64().unwrap_or(0) <= 1);
    // but not for ever
    let r = rig(1, vec![node_device(8), uhd(), cpu()], true);
    *r.node.behaviour.lock().unwrap() = "waited".into();
    let id = r.h.service().start(&r.h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 1 }] }))).unwrap();
    assert_eq!(states(&r.h.finish_job(&id)), vec!["failed:node-encode-failed"]);
    assert_eq!(r.node.sent.lock().unwrap().len(), 4);
}

/// An encode bigger than its original, asked for a size: the same node is asked again for less, by how
/// much it missed. One that never gets smaller keeps its original, and is no failure.
#[test]
fn an_encode_bigger_than_its_original_is_asked_for_less_then_left_as_it_is() {
    if !ffmpeg_on() {
        return;
    }
    const SIZE: u64 = 2_000_000;
    for stubborn in [false, true] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let outcome: super::lanes_tests::Outcome = Arc::new(move |_: &str, n: usize| (stubborn || n == 0).then_some(("not-smaller", SIZE * 5 / 4)));
        let h = Harness::new(HarnessOptions { clips: 1, devices: vec![node_device(8), uhd(), cpu(), super::lanes_tests::arc()], hold: false, verify_ok: true, nodes: Some(nodes), outcome: Some(outcome), ..Default::default() });
        for e in std::fs::read_dir(h.dir.path().join("footage/RecentClips")).unwrap() {
            std::fs::write(e.unwrap().path(), vec![0u8; SIZE as usize]).unwrap();
        }
        let mut config = h.config(json!({ "profileId": "balanced", "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true, "lanes": [{ "device": NODE, "concurrency": 1 }, { "device": super::lanes_tests::arc()["id"], "concurrency": 0 }] }));
        config.as_object_mut().unwrap().remove("bitrateKbps");
        config["lanes"] = json!([{ "device": NODE, "concurrency": 1 }]);
        let id = h.service().start(&config).unwrap();
        let job = h.finish_job(&id);
        let asked: Vec<f64> = node.sent.lock().unwrap().iter().map(|r| r.bitrate.unwrap()).collect();
        assert!(asked.len() >= 2 && asked.windows(2).all(|w| w[1] < w[0]), "less each time: {asked:?}");
        // (2 MB in 2 s; 80% of it, and a GPU is asked for 7% less; it missed by 25% over the original)
        assert!((asked[1] / asked[0] - 0.8 / 1.25).abs() < 0.01, "{asked:?}");
        assert!(h.spawned().is_empty(), "not encoded once more here");
        assert_eq!(states(&job), vec![if stubborn { "skipped:no-savings" } else { "completed:converted" }], "{asked:?}");
        assert!(asked.len() <= 4);
    }
}

/// Three helper servers and this one, 28 at once: with those sent ahead 73 clips are in hand, more
/// than the most a job may convert at once (64). Each clip over that failed with "staging busy".
#[test]
fn more_clips_in_hand_than_a_job_converts_at_once_do_not_fail() {
    if !ffmpeg_on() {
        return;
    }
    let ids = ["node:aaaaaaaaaaaa", "node:bbbbbbbbbbbb", "node:cccccccccccc"];
    let mut devices: Vec<Value> = ids.iter().map(|id| json!({ "id": id, "kind": "node", "name": id, "encoders": { "h265": "hevc_nvenc", "av1": null }, "online": true, "slots": 8 })).collect();
    devices.extend([uhd(), cpu()]);
    let r = rig(100, devices, true);
    r.node.hold.store(true, Ordering::SeqCst);
    std::fs::write(r.h.ctl.join("hold"), "").unwrap();
    let at_once = [8, 8, 8];
    let mut lanes: Vec<Value> = ids.iter().zip(at_once).map(|(id, n)| json!({ "device": id, "concurrency": n })).collect();
    lanes.push(json!({ "device": uhd()["id"], "concurrency": 4 }));
    let id = r.h.service().start(&r.h.config(json!({ "lanes": lanes }))).unwrap();
    let there = 24 + 3 * 15;
    let all = until(|| r.node.running.load(Ordering::SeqCst) == there && r.h.held().len() == 4);
    std::thread::sleep(Duration::from_millis(300));
    let failed = states(&r.h.service().get(&id).unwrap()).iter().filter(|s| s.starts_with("failed")).count();
    assert!(all && failed == 0, "{} of {there} on the nodes, {} here, {failed} failed", r.node.running.load(Ordering::SeqCst), r.h.held().len());
    r.node.release.store(true, Ordering::SeqCst);
    let job = r.h.finish_job(&id);
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
}

/// Clips sent ahead to nodes take room on this server's temp disk: no more are in hand than fit, and
/// the others wait instead of failing.
#[test]
fn clips_that_do_not_fit_the_temp_disk_wait_for_the_others() {
    if !ffmpeg_on() {
        return;
    }
    let node = Arc::new(FakeNode::default());
    node.trusted.store(true, Ordering::SeqCst);
    node.hold.store(true, Ordering::SeqCst);
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    // (each clip is 4000 bytes, and 256 MB stay free)
    let h = Harness::new(HarnessOptions { clips: 12, devices: vec![node_device(8), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), temp_free: Some((256 << 20) + 5 * 4000 + 100), ..Default::default() });
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 2 }] }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 5));
    std::thread::sleep(Duration::from_millis(1300));
    assert_eq!(node.running.load(Ordering::SeqCst), 5, "only what fits");
    assert_eq!(h.service().0.space.promised(), (5 * 4000, 5));
    // paused, those that wait go back to the queue; resumed, they wait again
    h.service().pause(&id).unwrap();
    node.release.store(true, Ordering::SeqCst);
    assert!(until(|| h.service().get(&id).unwrap()["state"] == "paused"), "{}", h.service().get(&id).unwrap());
    assert_eq!(h.service().0.space.promised(), (0, 0));
    h.service().resume(&id).unwrap();
    let job = h.finish_job(&id);
    assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
    assert!(job["items"].as_array().unwrap().iter().all(|i| i["attempts"].as_i64().unwrap_or(0) <= 1), "a wait is no attempt");
    // no room at all, and a cancel: one goes on, and nothing is kept
    let node = Arc::new(FakeNode::default());
    node.hold.store(true, Ordering::SeqCst);
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let h = Harness::new(HarnessOptions { clips: 6, devices: vec![node_device(8), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), temp_free: Some(0), ..Default::default() });
    let id = h.service().start(&h.config(json!({ "lanes": [{ "device": NODE, "concurrency": 2 }] }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 1));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(node.running.load(Ordering::SeqCst), 1);
    assert_eq!(h.service().cancel(&id).unwrap()["state"], "cancelled");
    h.service().when_idle(&id).unwrap();
    assert_eq!(h.service().0.space.promised(), (0, 0));
}

/// Temp folder and originals on one disk, and a node that sends back faster than this server saves:
/// the encodes and the replacements beside the originals share the room, and no clip fails for it.
#[test]
fn on_one_disk_the_clips_wait_for_room_to_be_replaced_in() {
    if !ffmpeg_on() {
        return;
    }
    const KEPT: u64 = 512 << 20;
    let replace = |lanes: Value| json!({ "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true, "lanes": lanes });
    let rig = |clips: usize, free: u64, outcome: Option<super::lanes_tests::Outcome>| {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let h = Harness::new(HarnessOptions { clips, devices: vec![node_device(8), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), one_disk: Some(free), outcome, ..Default::default() });
        (node, h)
    };
    let lane = json!([{ "device": NODE, "concurrency": 8 }]);
    // (each clip has 8000 bytes promised: its encode and its replacement)
    let slow: super::lanes_tests::Outcome = Arc::new(|_: &str, _| { std::thread::sleep(Duration::from_millis(20)); None });
    let (node, h) = rig(40, KEPT + 5 * 8000 + 100, Some(slow));
    node.hold.store(true, Ordering::SeqCst);
    let id = h.service().start(&h.config(replace(lane.clone()))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 5));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(node.running.load(Ordering::SeqCst), 5);
    node.release.store(true, Ordering::SeqCst);
    let job = h.finish_job(&id);
    assert_eq!(states(&job), vec!["completed:converted"; 40]);
    assert_eq!(h.service().0.space.promised(), (0, 0));
    // room for one clip alone, while others are in hand: the next waits for it, and none fails
    let (_, h) = rig(6, KEPT + 4000 * 2, None);
    let id = h.service().start(&h.config(replace(lane.clone()))).unwrap();
    assert_eq!(states(&h.finish_job(&id)), vec!["completed:converted"; 6]);
    // none for even one: said at once, as before
    let (node, h) = rig(6, KEPT, None);
    let id = h.service().start(&h.config(replace(lane))).unwrap();
    assert_eq!(states(&h.finish_job(&id)), vec!["failed:insufficient-replacement-space"; 6]);
    assert!(node.sent.lock().unwrap().is_empty());
}

/// The disk of the originals fills up while clips are at the node: those that come back wait while
/// others are saved, and once none is left that could give room back, the clips fail one by one and
/// their originals are as they were.
#[test]
fn an_encode_waits_for_room_beside_its_original_instead_of_being_thrown_away() {
    if !ffmpeg_on() {
        return;
    }
    for comes_free in [true, false] {
        let node = Arc::new(FakeNode::default());
        node.trusted.store(true, Ordering::SeqCst);
        node.hold.store(true, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let free = Arc::new(AtomicU64::new(1 << 40));
        let h = Harness::new(HarnessOptions { clips: 5, devices: vec![node_device(8), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), beside_free: Some(free.clone()), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true, "lanes": [{ "device": NODE, "concurrency": 2 }] }))).unwrap();
        assert!(until(|| node.running.load(Ordering::SeqCst) == 5));
        free.store(0, Ordering::SeqCst);
        // (one stays at the node: it is in hand, and may give room back)
        node.stay.store(1, Ordering::SeqCst);
        node.release.store(true, Ordering::SeqCst);
        assert!(until(|| node.running.load(Ordering::SeqCst) == 1));
        std::thread::sleep(Duration::from_millis(1500));
        let now = states(&h.service().get(&id).unwrap());
        assert!(now.iter().all(|s| s.starts_with("processing")), "{now:?}");
        if comes_free {
            free.store(1 << 40, Ordering::SeqCst);
        }
        node.stay.store(0, Ordering::SeqCst);
        let job = h.finish_job(&id);
        assert_eq!(states(&job), vec![if comes_free { "completed:converted" } else { "failed:insufficient-replacement-space" }; 5]);
        assert_eq!(node.sent.lock().unwrap().len(), 5, "each encoded once");
        let left: Vec<_> = std::fs::read_dir(h.dir.path().join("footage/RecentClips")).unwrap().map(|e| std::fs::read(e.unwrap().path()).unwrap()).collect();
        assert!(left.len() == 5 && left.iter().all(|b| (*b == vec![0u8; 4000]) != comes_free), "nothing is left beside the originals");
        assert_eq!(h.service().0.space.promised(), (0, 0));
    }
}

/// The disk of one job's originals is full beyond the clips it has in hand; another job's has plenty.
/// The other one goes on as if it were alone, and the first does not read its clips again with each one
/// of the other's that ends.
#[test]
fn a_full_disk_of_one_jobs_originals_does_not_hold_up_another_job() {
    use std::os::unix::fs::MetadataExt;
    let shm = std::path::Path::new("/dev/shm");
    let disk = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    if !ffmpeg_on() || disk(shm).is_none() || disk(shm) == disk(&std::env::temp_dir()) {
        return;
    }
    let Ok(full) = crate::converter::testutil::tempdir_in(shm) else { return };
    let looks = Arc::new(AtomicUsize::new(0));
    let has_room = Arc::new(AtomicBool::new(false));
    let beside: Arc<dyn Fn(&std::path::Path) -> u64 + Send + Sync> = {
        let (looks, has_room) = (looks.clone(), has_room.clone());
        // (room for the first clip alone)
        Arc::new(move |dir| if !dir.starts_with("/dev/shm") || looks.fetch_add(1, Ordering::SeqCst) == 0 || has_room.load(Ordering::SeqCst) { 1 << 40 } else { 0 })
    };
    let node = Arc::new(FakeNode::default());
    node.trusted.store(true, Ordering::SeqCst);
    node.hold.store(true, Ordering::SeqCst);
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let slow: super::lanes_tests::Outcome = Arc::new(|_: &str, _| { std::thread::sleep(Duration::from_millis(20)); None });
    let h = Harness::new(HarnessOptions { clips: 60, devices: vec![node_device(8), other_node(), uhd(), cpu()], hold: false, verify_ok: true, nodes: Some(nodes), beside_of: Some(beside), outcome: Some(slow), ..Default::default() });
    std::fs::create_dir_all(full.path().join("RecentClips")).unwrap();
    for e in std::fs::read_dir(h.dir.path().join("footage/RecentClips")).unwrap().take(30) {
        let e = e.unwrap();
        std::fs::copy(e.path(), full.path().join("RecentClips").join(e.file_name())).unwrap();
    }
    let replace = |over: Value| {
        let mut c = json!({ "autoConvert": true, "outputMode": "replace", "destinationRoot": null, "replacementConfirmed": true });
        c.as_object_mut().unwrap().extend(over.as_object().unwrap().clone());
        h.config(c)
    };
    let a = h.service().start(&replace(json!({ "sourceRoot": full.path(), "lanes": [{ "device": NODE, "concurrency": 8 }] }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 1 && looks.load(Ordering::SeqCst) > 1));
    let b = h.service().start(&replace(json!({ "lanes": [{ "device": OTHER, "concurrency": 8 }] }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 24), "{}", node.running.load(Ordering::SeqCst));
    // (one stays: the only one in hand on the full disk)
    *node.keep.lock().unwrap() = Some(NODE.into());
    let (before, t) = (looks.load(Ordering::SeqCst), std::time::Instant::now());
    node.release.store(true, Ordering::SeqCst);
    let job = h.finish_job(&b);
    let (tries, most) = (looks.load(Ordering::SeqCst) - before, 12 * (t.elapsed().as_secs() as usize + 2));
    assert_eq!(states(&job), vec!["completed:converted"; 60]);
    // (a few of its clips each second)
    assert!(tries <= most, "{tries} tries in {:?}", t.elapsed());
    has_room.store(true, Ordering::SeqCst);
    *node.keep.lock().unwrap() = None;
    let job = h.finish_job(&a);
    assert_eq!(states(&job), vec!["completed:converted"; 30]);
}

/// None of a job's lanes can be found (its nodes were removed): this server's own default device
/// does what was set for this server, not the sum of all nodes.
#[test]
fn a_job_whose_nodes_are_gone_does_not_run_their_number_here() {
    if !ffmpeg_on() {
        return;
    }
    let id_of = |n: usize| format!("node:{n:012}");
    let nodes_lanes = |n: usize| (0..n).map(|n| json!({ "device": id_of(n), "concurrency": 8 })).collect::<Vec<_>>();
    let with = |mut l: Vec<Value>, own: Value| { l.push(own); l };
    for (lanes, here) in [(nodes_lanes(32), 5), (with(nodes_lanes(4), json!({ "device": "pci:0000:99:00.0", "concurrency": 2 })), 2), (vec![json!({ "device": "pci:0000:99:00.0", "concurrency": 7 })], 7)] {
        let h = Harness::new(HarnessOptions { clips: 40, devices: vec![uhd(), cpu()], hold: true, verify_ok: true, ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes }))).unwrap();
        assert!(until(|| h.held().len() == here), "{}", h.held().len());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!((h.held().len(), h.service().slots_of(&id)), (here, Some(here)));
        assert_eq!(h.service().0.workers.load(Ordering::SeqCst), here);
        h.service().cancel(&id).unwrap();
        h.service().when_idle(&id).unwrap();
    }
}

/// A job that began while another one had most of the workers gets the rest when that one ends, also
/// when that one went on after a restart (within its recovery).
#[test]
fn a_job_gets_the_workers_another_one_no_longer_needs() {
    if !ffmpeg_on() {
        return;
    }
    a_job_gets_the_workers_of(false);
    a_job_gets_the_workers_of(true);
}

fn a_job_gets_the_workers_of(a_recovered_one: bool) {
    let ids = ["node:aaaaaaaaaaaa", "node:bbbbbbbbbbbb"];
    let devices: Vec<Value> = ids.iter().map(|id| { let mut d = node_device(8); d["id"] = json!(id); d }).chain([uhd(), cpu()]).collect();
    let node = Arc::new(FakeNode::default());
    node.trusted.store(true, Ordering::SeqCst);
    node.hold.store(true, Ordering::SeqCst);
    let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
    let h = Harness::new(HarnessOptions { clips: 60, devices, hold: false, verify_ok: true, nodes: Some(nodes), most_workers: Some(30), ..Default::default() });
    let other = h.dir.path().join("other");
    std::fs::create_dir_all(other.join("RecentClips")).unwrap();
    for e in std::fs::read_dir(h.dir.path().join("footage/RecentClips")).unwrap().take(40) {
        let e = e.unwrap();
        std::fs::copy(e.path(), other.join("RecentClips").join(e.file_name())).unwrap();
    }
    let lane = |id: &str| json!([{ "device": id, "concurrency": 8 }]);
    let a = h.service().start(&h.config(json!({ "autoConvert": true, "lanes": lane(ids[0]) }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 23));
    if a_recovered_one {
        // (stopped as the server stops, and put right as it does at its next start)
        h.service().shutdown();
        assert!(until(|| node.running.load(Ordering::SeqCst) == 0));
        h.service().0.shutting_down.store(false, Ordering::SeqCst);
        h.service().0.jobs.lock().unwrap().remove(&a);
        h.service().recover(&a, false).unwrap();
        assert!(until(|| node.running.load(Ordering::SeqCst) == 23));
        assert_eq!(h.service().0.jobs.lock().unwrap()[&a].lock().run_kind, Some("recovery"));
    }
    let out = h.dir.path().join("out2");
    std::fs::create_dir_all(&out).unwrap();
    let b = h.service().start(&h.config(json!({ "autoConvert": true, "sourceRoot": other, "destinationRoot": out, "lanes": lane(ids[1]) }))).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 30));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(node.running.load(Ordering::SeqCst), 30, "all there may be");
    h.service().cancel(&a).unwrap();
    assert!(until(|| node.running.load(Ordering::SeqCst) == 23), "{}", node.running.load(Ordering::SeqCst));
    node.release.store(true, Ordering::SeqCst);
    assert!(states(&h.finish_job(&b)).iter().all(|s| s == "completed:converted"));
}

/// What many nodes send back at once is checked only as many at a time as this server is good for,
/// trusted nodes or not.
#[test]
fn the_encodes_of_all_nodes_are_checked_a_few_at_a_time() {
    if !ffmpeg_on() {
        return;
    }
    let ids: Vec<String> = (0..6).map(|i| format!("node:aaaaaaaaaaa{i}")).collect();
    let lanes: Vec<Value> = ids.iter().map(|id| json!({ "device": id, "concurrency": 4 })).collect();
    for trusted in [true, false] {
        let devices: Vec<Value> = ids.iter().map(|id| {
            let mut d = node_device(8);
            d["id"] = json!(id);
            d
        }).chain([cpu()]).collect();
        let node = Arc::new(FakeNode::default());
        node.trusted.store(trusted, Ordering::SeqCst);
        let nodes: Arc<dyn NodeLanes> = Arc::new(node.clone());
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let looks = {
            let (now, most) = (now.clone(), most.clone());
            move || {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(15));
                now.fetch_sub(1, Ordering::SeqCst);
            }
        };
        let looks2 = looks.clone();
        let host = super::cpu_gate::Host { limit: None, total: 16 << 30, available: 12 << 30, app_rss: 0, online_cpus: 6, usable_cpus: 6 };
        let h = Harness::new(HarnessOptions { clips: 40, devices, hold: false, verify_ok: true, nodes: Some(nodes), host: Some(host),
            compare: Some(Arc::new(move |_, _, _, _| { looks2(); json!({ "ok": true }) })),
            outcome: Some(Arc::new(move |_, _| { looks(); None })), ..Default::default() });
        let id = h.service().start(&h.config(json!({ "lanes": lanes.clone() }))).unwrap();
        let job = h.finish_job(&id);
        assert!(states(&job).iter().all(|s| s == "completed:converted"), "{:?}", states(&job));
        assert_eq!(most.load(Ordering::SeqCst), 3, "trusted: {trusted}");
        assert_eq!(h.service().0.checks.now(), (0, 0));
    }
}
