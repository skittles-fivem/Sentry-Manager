//! Many clips on many nodes: connections kept, one request for all of a
//! node's clips, transfers that are tried again, nodes that go away. The
//! nodes here speak the protocol over real TLS and encode nothing; the same
//! ones also stand in for a node of an older version, which knows none of the
//! newer requests. They need openssl; without it they say "skipped".

use super::client::{kept, Options, Target};
use super::main_side::{EncodeRequest, Nodes, FORGOT_LINE, LOST_LINE, UNREACHABLE_LINE};
use super::pin::Pin;
use super::serve::{serve, Handler, Server};
use super::tests::{certs, Material, MemCtx};
use super::worker::{NodeWorker, ReplyBody, WorkerOptions, WorkerReply, WorkerRequest};
use super::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RESULT: &[u8] = b"an encoded clip";

fn openssl() -> bool {
    let there = std::process::Command::new("openssl").arg("version").output().is_ok_and(|o| o.status.success());
    if !there {
        eprintln!("skipped: needs openssl");
    }
    there
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lean-fleet-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("clip.mp4"), vec![7u8; 100_000]).unwrap();
    d
}

/// A node that encodes nothing: its clips wait until `works` says how many of them (the oldest
/// first) are being encoded, and `done` how many have ended.
#[derive(Default)]
struct Pretend {
    /// a node of the version before this one: it answers the newer requests with 404
    older: AtomicBool,
    jobs: Mutex<Vec<String>>,
    works: AtomicUsize,
    done: AtomicUsize,
    /// downloads that end without an answer, before one is sent
    drops: AtomicUsize,
    slots: Mutex<Vec<Value>>,
    asked: Mutex<HashMap<&'static str, usize>>,
    /// each clip that was asked for by itself, and how often
    polled: Mutex<HashMap<String, usize>>,
}

impl Pretend {
    fn count(&self, what: &'static str) -> usize {
        self.asked.lock().unwrap().get(what).copied().unwrap_or(0)
    }

    fn told(&self, id: &str) -> Option<Value> {
        let jobs = self.jobs.lock().unwrap();
        let at = jobs.iter().position(|j| j == id)?;
        let state = if at < self.done.load(Ordering::SeqCst) { "done" } else if at < self.works.load(Ordering::SeqCst) { "encoding" } else { "queued" };
        Some(json!({ "id": id, "state": state, "outTimeUs": if state == "queued" { Value::Null } else { json!(1_000_000) }, "fps": 100, "speed": 5, "encoder": if state == "queued" { Value::Null } else { json!("hevc_nvenc") } }))
    }

    fn handle(&self, r: &mut WorkerRequest) -> WorkerReply {
        let mut body = Vec::new();
        let _ = r.body.read_to_end(&mut body);
        let what = match (r.method, r.path) {
            ("GET", "/node/v1/info") => "info",
            ("POST", "/node/v1/slots") => "slots",
            ("POST", "/node/v1/jobs") => "upload",
            ("GET", "/node/v1/jobs") => "all",
            ("DELETE", _) => "delete",
            ("GET", p) if p.ends_with("/output") => "output",
            _ => "poll",
        };
        *self.asked.lock().unwrap().entry(what).or_default() += 1;
        let id = r.path.trim_start_matches("/node/v1/jobs/").trim_end_matches("/output").to_string();
        let gone = || WorkerReply::json(404, &json!({ "error": "No such job." }));
        match what {
            "info" => WorkerReply::json(200, &json!({ "name": "pretend", "slots": 8, "busy": 0, "encoders": { "h265": "hevc_nvenc" } })),
            "slots" => {
                self.slots.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
                WorkerReply::json(200, &json!({}))
            }
            "upload" => {
                let id = hex(&random_bytes(16));
                self.jobs.lock().unwrap().push(id.clone());
                WorkerReply::json(200, &json!({ "id": id }))
            }
            "all" if self.older.load(Ordering::SeqCst) => gone(),
            "all" => WorkerReply::json(200, &json!({ "jobs": r.header("x-node-jobs").unwrap_or("").split(',').filter_map(|id| self.told(id)).collect::<Vec<_>>() })),
            "output" => {
                if self.drops.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                    // (the connection is gone before a byte of it)
                    let mut a = WorkerReply::json(200, &Value::Null);
                    a.headers = vec![("Content-Length".into(), RESULT.len().to_string()), ("Connection".into(), "close".into())];
                    a.body = ReplyBody::Close;
                    return a;
                }
                let mut a = WorkerReply::json(200, &Value::Null);
                a.headers = vec![("Content-Length".into(), RESULT.len().to_string())];
                a.body = ReplyBody::Bytes(RESULT.to_vec());
                a
            }
            "delete" => WorkerReply::json(200, &json!({ "ok": true })),
            _ => {
                *self.polled.lock().unwrap().entry(id.clone()).or_default() += 1;
                self.told(&id).map_or_else(gone, |v| WorkerReply::json(200, &v))
            }
        }
    }
}

fn listen(m: &Material, port: u16, n: &Arc<Pretend>) -> Server {
    let n = n.clone();
    let handler: Handler = Arc::new(move |r| n.handle(r));
    for _ in 0..100 {
        if let Ok(s) = serve(&m.cert, &m.key, port, handler.clone()) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("port {port} stays taken");
}

fn row(id: &str, port: u16, m: &Material) -> Value {
    let fp = cert_fingerprint(&super::pin::der_of(&m.cert).unwrap()).unwrap();
    json!({ "id": id, "name": id, "host": "127.0.0.1", "port": port, "token": "t".repeat(43), "pin": { "fingerprint": fp, "authority": null }, "pairedAt": 1 })
}

fn main_with(dir: &Path, rows: Vec<Value>) -> (Nodes, Arc<MemCtx>) {
    let ctx = MemCtx::new(dir);
    ctx.set("nodes", Value::Array(rows));
    (Nodes::new(ctx.clone(), Some("main".into()), Some(50)), ctx)
}

fn a_clip(dir: &Path, node: &str, n: usize) -> EncodeRequest {
    EncodeRequest { device: format!("node:{node}"), source: dir.join("clip.mp4"), target: dir.join(format!("{node}-{n}.mp4")), codec: "h265".into(), bitrate: Some(400_000.0), quality: None, hold_frames: 0, duration_us: Some(2e6), benchmark: false, cpu_too: false }
}

/// Clips sent to a node, each on a thread that says how it ended, and when.
type Ends = Vec<std::thread::JoinHandle<(Option<i32>, String, Instant)>>;
fn send(nodes: &Nodes, dir: &Path, node: &str, count: usize) -> Ends {
    (0..count).map(|n| {
        let child = nodes.encode(a_clip(dir, node, n)).unwrap();
        std::thread::spawn(move || {
            let mut said = String::new();
            let (code, _) = child.wait_with(|s| said.push_str(s));
            (code, said, Instant::now())
        })
    }).collect()
}

fn until(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_nodes_connection_is_kept_between_requests_and_only_for_the_certificate_it_was_checked_against() {
    if !openssl() {
        return;
    }
    let dir = tmp("kept");
    let (m, other) = (certs(&dir, "a"), certs(&dir, "b"));
    let node = Arc::new(Pretend::default());
    let server = listen(&m, 0, &node);
    let port = server.port;
    let (nodes, ctx) = main_with(&dir, vec![row("aaaaaaaaaaaa", port, &m)]);
    for _ in 0..10 {
        assert!(nodes.refresh("aaaaaaaaaaaa").unwrap().online);
    }
    assert_eq!((node.count("info"), server.accepted.load(Ordering::SeqCst)), (10, 1), "ten requests, one connection");
    // the pin it is kept under is another one now: the open connection is not used, and the node refused
    let mut changed = row("aaaaaaaaaaaa", port, &other);
    ctx.set("nodes", json!([changed.clone()]));
    let info = nodes.refresh("aaaaaaaaaaaa").unwrap();
    assert!(!info.online && info.error.as_deref().unwrap().contains("different certificate"), "{:?}", info.error);
    assert_eq!(node.count("info"), 10, "it was not asked anything");
    // the node restarts: the connections kept are closed, and the next request makes its own
    ctx.set("nodes", json!([row("aaaaaaaaaaaa", port, &m)]));
    assert!(nodes.refresh("aaaaaaaaaaaa").unwrap().online);
    assert_eq!(kept::count("127.0.0.1", port), 1);
    drop(server);
    let server = listen(&m, port, &node);
    let info = nodes.refresh("aaaaaaaaaaaa").unwrap();
    assert!(info.online, "{:?}", info.error);
    // it comes back with another certificate: refused, whatever was open before
    drop(server);
    let server = listen(&other, port, &node);
    let info = nodes.refresh("aaaaaaaaaaaa").unwrap();
    assert!(info.error.as_deref().unwrap().contains("different certificate"), "{:?}", info.error);
    // unpaired: nothing stays open
    changed["id"] = json!("bbbbbbbbbbbb");
    ctx.set("nodes", json!([changed]));
    assert!(nodes.refresh("bbbbbbbbbbbb").unwrap().online);
    assert_eq!(kept::count("127.0.0.1", port), 1);
    nodes.remove("bbbbbbbbbbbb").unwrap();
    assert_eq!(kept::count("127.0.0.1", port), 0);
    // without a pin (pairing) none is kept
    let t = Target { host: "127.0.0.1".into(), port, token: None, pin: None };
    super::client::request(&t, Options::get("/node/v1/info", 5000)).unwrap();
    assert_eq!(kept::count("127.0.0.1", port), 0);
    drop(server);
    let _ = std::fs::remove_dir_all(dir);
}

/// A server on every loopback address, with one certificate, that answers one request per connection.
fn on_every_address(m: &Material) -> u16 {
    use rustls::pki_types::pem::PemObject;
    use std::io::{Read, Write};
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> = rustls::pki_types::CertificateDer::pem_slice_iter(&m.cert).collect::<Result<_, _>>().unwrap();
    let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(&m.key).unwrap();
    let mut cfg = rustls::ServerConfig::builder_with_provider(crate::core::tls::crypto_provider()).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(certs, key).unwrap();
    // (as many sessions as the test has nodes, twice: the server's store is not what is tested)
    cfg.session_storage = rustls::server::ServerSessionMemoryCache::new(4096);
    let cfg = Arc::new(cfg);
    let l = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let cfg = cfg.clone();
            std::thread::spawn(move || {
                let mut t = rustls::StreamOwned::new(rustls::ServerConnection::new(cfg).unwrap(), s);
                let mut buf = [0u8; 4096];
                let _ = t.read(&mut buf);
                let resumed = matches!(t.conn.handshake_kind(), Some(rustls::HandshakeKind::Resumed));
                let body = json!({ "resumed": resumed }).to_string();
                let _ = t.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).and_then(|_| t.flush());
            });
        }
    });
    port
}

#[test]
fn the_tls_sessions_of_128_nodes_are_all_kept() {
    if !openssl() {
        return;
    }
    let dir = tmp("sessions");
    let m = certs(&dir, "a");
    let port = on_every_address(&m);
    let fp = cert_fingerprint(&super::pin::der_of(&m.cert).unwrap());
    let ask = |n: usize| {
        let t = Target { host: format!("127.0.7.{}", n + 1), port, token: None, pin: Some(Pin { fingerprint: fp.clone(), authority: None }) };
        super::client::request(&t, Options::get("/node/v1/info", 10_000)).unwrap().json["resumed"] == json!(true)
    };
    assert_eq!((0..128).filter(|n| ask(*n)).count(), 0, "each one's first connection");
    assert_eq!((0..128).filter(|n| ask(*n)).count(), 128, "and its next one is a short handshake");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn one_request_asks_for_all_the_clips_of_a_node_and_each_gets_its_own_end() {
    if !openssl() {
        return;
    }
    let dir = tmp("all");
    let m = certs(&dir, "a");
    let node = Arc::new(Pretend::default());
    let server = listen(&m, 0, &node);
    let (nodes, _) = main_with(&dir, vec![row("aaaaaaaaaaaa", server.port, &m)]);
    let ends = send(&nodes, &dir, "aaaaaaaaaaaa", 20);
    until("all of them are there", || node.jobs.lock().unwrap().len() == 20);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(node.count("poll"), 0);
    let asked = node.count("all");
    assert!((2..40).contains(&asked), "{asked} questions for 20 clips in half a second or so, one each 50 ms");
    assert!(server.accepted.load(Ordering::SeqCst) < 60, "{} connections for {} requests", server.accepted.load(Ordering::SeqCst), node.asked.lock().unwrap().values().sum::<usize>());
    // the node restarts and has forgotten one of them: that one alone is lost
    let forgotten = node.jobs.lock().unwrap()[3].clone();
    node.jobs.lock().unwrap()[3] = "f".repeat(32);
    node.works.store(20, Ordering::SeqCst);
    until("it is told", || ends.iter().any(|h| h.is_finished()));
    node.done.store(20, Ordering::SeqCst);
    let ends: Vec<_> = ends.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(ends.iter().filter(|e| e.0 == Some(0)).count(), 19);
    let lost = ends.iter().find(|e| e.0 != Some(0)).unwrap();
    assert!(lost.1.contains("why=No such job."), "{forgotten}: {}", lost.1);
    assert!(lost.1.contains(FORGOT_LINE) && !lost.1.contains(LOST_LINE), "the node is there: {}", lost.1);
    assert!(ends.iter().filter(|e| e.0 == Some(0)).all(|e| e.1.contains("queued=1\n") && e.1.contains("encoder=hevc_nvenc\n") && e.1.contains("progress=end")), "each heard of its own clip");
    assert_eq!(std::fs::read_dir(&dir).unwrap().flatten().filter(|f| std::fs::read(f.path()).is_ok_and(|b| b == RESULT)).count(), 19);
    until("the thread that asks ends with the last clip", || node.count("delete") >= 19);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_older_node_is_asked_clip_by_clip_and_seldom_for_those_that_wait() {
    if !openssl() {
        return;
    }
    let dir = tmp("older");
    let m = certs(&dir, "a");
    let node = Arc::new(Pretend::default());
    node.older.store(true, Ordering::SeqCst);
    let server = listen(&m, 0, &node);
    let (nodes, _) = main_with(&dir, vec![row("aaaaaaaaaaaa", server.port, &m)]);
    node.works.store(2, Ordering::SeqCst);
    let ends = send(&nodes, &dir, "aaaaaaaaaaaa", 20);
    until("all of them are there", || node.jobs.lock().unwrap().len() == 20);
    let of = |i: usize| {
        let id = node.jobs.lock().unwrap()[i].clone();
        node.polled.lock().unwrap().get(&id).copied().unwrap_or(0)
    };
    until("the ones encoding: each time", || of(0) >= 30 && of(1) >= 30);
    assert_eq!(node.count("all"), 1, "it said once that it does not know that");
    // (and two of the 18 that wait: those next in line)
    let mut waits: Vec<usize> = (2..20).map(of).collect();
    waits.sort();
    let waits = waits[11];
    // (each a few times while the clips before it were still being sent)
    assert!(waits <= 8, "the others wait and are left alone ({waits})");
    // the line moves on: every clip is seen to begin and end
    for n in [5, 12, 20] {
        node.works.store(n, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        node.done.store(n, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
    }
    let t = Instant::now();
    for h in ends {
        let (code, said, _) = h.join().unwrap();
        assert_eq!(code, Some(0), "{said}");
    }
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert_eq!((node.count("upload"), node.count("output"), node.count("delete")), (20, 20, 20));
    // an older node has the same single number, and the same answer to it
    nodes.set_slots("aaaaaaaaaaaa", &json!(4)).unwrap();
    assert_eq!(*node.slots.lock().unwrap(), vec![json!({ "slots": 4 })]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_encoded_clip_that_does_not_arrive_is_fetched_again_not_encoded_again() {
    if !openssl() {
        return;
    }
    let dir = tmp("again");
    let m = certs(&dir, "a");
    let node = Arc::new(Pretend::default());
    node.drops.store(1, Ordering::SeqCst);
    node.done.store(1, Ordering::SeqCst);
    let server = listen(&m, 0, &node);
    let (nodes, _) = main_with(&dir, vec![row("aaaaaaaaaaaa", server.port, &m)]);
    let (code, said, _) = send(&nodes, &dir, "aaaaaaaaaaaa", 1).pop().unwrap().join().unwrap();
    assert_eq!(code, Some(0), "{said}");
    assert_eq!((node.count("upload"), node.count("output")), (1, 2));
    assert_eq!(std::fs::read(dir.join("aaaaaaaaaaaa-0.mp4")).unwrap(), RESULT);
    // a cancel while it waits to ask again ends it, and no file is left
    node.drops.store(100, Ordering::SeqCst);
    node.done.store(2, Ordering::SeqCst);
    let child = nodes.encode(a_clip(&dir, "aaaaaaaaaaaa", 7)).unwrap();
    until("the first try failed", || node.count("output") >= 3);
    std::thread::sleep(Duration::from_millis(300));
    let tried = node.count("output");
    child.kill("SIGTERM");
    assert_eq!(child.wait(), (None, Some("SIGTERM".into())));
    until("its job is deleted there", || node.count("delete") == 2);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(node.count("output"), tried);
    assert!(!dir.join("aaaaaaaaaaaa-7.mp4").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_lost_node_is_known_to_all_of_its_clips_at_once() {
    if !openssl() {
        return;
    }
    let dir = tmp("lost");
    let m = certs(&dir, "a");
    let (node, stays) = (Arc::new(Pretend::default()), Arc::new(Pretend::default()));
    let (server, other) = (listen(&m, 0, &node), listen(&m, 0, &stays));
    let (nodes, _) = main_with(&dir, vec![row("aaaaaaaaaaaa", server.port, &m), row("bbbbbbbbbbbb", other.port, &m)]);
    assert_eq!(nodes.list().len(), 2);
    let ends = send(&nodes, &dir, "aaaaaaaaaaaa", 12);
    let fine = send(&nodes, &dir, "bbbbbbbbbbbb", 3);
    until("all of them are there", || node.jobs.lock().unwrap().len() == 12 && stays.jobs.lock().unwrap().len() == 3);
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    drop(server);
    let ends: Vec<_> = ends.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(ends.iter().all(|e| e.0 == Some(1) && e.1.contains(LOST_LINE)));
    let (first, last) = (ends.iter().map(|e| e.2).min().unwrap(), ends.iter().map(|e| e.2).max().unwrap());
    assert!(last - first < Duration::from_millis(1500), "together: {:?}", last - first);
    assert!((Duration::from_secs(5)..Duration::from_secs(30)).contains(&(first - t)), "not for a short break: {:?}", first - t);
    // it is listed as off, and the next clip does not go through all that again
    let row = nodes.list().into_iter().find(|d| d["nodeId"] == "aaaaaaaaaaaa").unwrap();
    assert_eq!(row["online"], json!(false));
    let t = Instant::now();
    let (code, said, _) = send(&nodes, &dir, "aaaaaaaaaaaa", 1).pop().unwrap().join().unwrap();
    assert!(code == Some(1) && said.contains(UNREACHABLE_LINE), "{said}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    // the other node's clips never noticed
    stays.done.store(3, Ordering::SeqCst);
    assert!(fine.into_iter().all(|h| h.join().unwrap().0 == Some(0)));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_node_that_is_off_does_not_hold_a_job_up_and_gets_its_number_when_it_is_back() {
    if !openssl() {
        return;
    }
    let dir = tmp("owed");
    let m = certs(&dir, "a");
    let node = Arc::new(Pretend::default());
    let server = listen(&m, 0, &node);
    let port = server.port;
    let (nodes, _) = main_with(&dir, vec![row("aaaaaaaaaaaa", port, &m)]);
    drop(server);
    assert!(!nodes.refresh("aaaaaaaaaaaa").unwrap().online);
    let t = Instant::now();
    assert_eq!(nodes.set_job_slots("node:aaaaaaaaaaaa", &json!(3)).unwrap_err().code, "NODE_UNREACHABLE");
    assert_eq!(nodes.set_job_slots("node:aaaaaaaaaaaa", &json!(5)).unwrap_err().code, "NODE_UNREACHABLE");
    assert!(t.elapsed() < Duration::from_millis(200), "it was not asked: {:?}", t.elapsed());
    let _server = listen(&m, port, &node);
    assert!(nodes.refresh("aaaaaaaaaaaa").unwrap().online);
    assert_eq!(*node.slots.lock().unwrap(), vec![json!({ "slots": 5 })], "the number wanted last, once");
    nodes.refresh("aaaaaaaaaaaa").unwrap();
    assert_eq!(node.slots.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn nodes_nothing_is_known_of_are_asked_together_and_the_others_not_waited_for() {
    if !openssl() {
        return;
    }
    let dir = tmp("list");
    let m = certs(&dir, "a");
    let asked = Arc::new(AtomicUsize::new(0));
    let slow: Vec<Server> = (0..6).map(|_| {
        let asked = asked.clone();
        serve(&m.cert, &m.key, 0, Arc::new(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(500));
            WorkerReply::json(200, &json!({ "name": "slow", "slots": 2 }))
        })).unwrap()
    }).collect();
    let rows = slow.iter().enumerate().map(|(i, s)| row(&format!("aaaaaaaaaaa{i}"), s.port, &m)).collect();
    let (nodes, ctx) = main_with(&dir, rows);
    *ctx.clock.lock().unwrap() = Some(1_000_000_000);
    let t = Instant::now();
    assert_eq!(nodes.list().len(), 6);
    assert!(t.elapsed() < Duration::from_millis(2500), "together: {:?}", t.elapsed());
    // known, and asked again for what is new: the list does not wait for that
    *ctx.clock.lock().unwrap() = Some(1_000_000_000 + 60_000);
    let t = Instant::now();
    assert_eq!(nodes.list().len(), 6);
    assert!(t.elapsed() < Duration::from_millis(400), "{:?}", t.elapsed());
    until("they are asked again", || asked.load(Ordering::SeqCst) == 12);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_node_tells_its_main_only_of_the_clips_it_names_and_keeps_those() {
    let dir = tmp("worker");
    let ctx = MemCtx::new(&dir);
    let token = |c: char| c.to_string().repeat(43);
    let mains: Vec<Value> = ['x', 'y'].iter().map(|c| json!({ "id": c.to_string(), "name": "m", "tokenHash": sha256_hex(token(*c).as_bytes()) })).collect();
    ctx.set("nodeWorker", json!({ "enabled": true, "slots": 1, "mains": mains }));
    *ctx.clock.lock().unwrap() = Some(1_000_000_000);
    let w = NodeWorker::new(ctx.clone(), WorkerOptions { work_dir: dir.join("work"), name: None, spawn: None });
    let ask = |who: char, method: &str, path: &str, more: Vec<(String, String)>, body: &[u8]| {
        let mut headers = vec![("Authorization".to_string(), format!("Bearer {}", token(who)))];
        headers.extend(more);
        let mut b = body;
        let r = w.handle(&mut WorkerRequest { method, path, headers: &headers, address: "10.0.0.9", served_cert: None, body: &mut b }).unwrap();
        let (status, json) = (r.status, r.body_json());
        r.delivered();
        (status, json)
    };
    let mut mp4 = vec![0, 0, 0, 16];
    mp4.extend(b"ftypisom");
    mp4.extend([0u8; 100]);
    let upload = |who| {
        let (status, v) = ask(who, "POST", "/node/v1/jobs", vec![("X-Node-Job".into(), json!({ "codec": "h265", "bitrate": 400_000 }).to_string()), ("Content-Length".into(), mp4.len().to_string())], &mp4);
        assert_eq!(status, 200, "{v}");
        v["id"].as_str().unwrap().to_string()
    };
    let (mine, forgotten, theirs) = (upload('x'), upload('x'), upload('y'));
    let list = |who, ids: &str| ask(who, "GET", "/node/v1/jobs", vec![(super::follow::JOBS_HEADER.into(), ids.into())], b"");
    let ids = |v: &Value| v["jobs"].as_array().unwrap().iter().map(|j| j["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let (status, v) = list('x', &format!("{mine},{theirs},{},nonsense", "0".repeat(32)));
    assert_eq!((status, ids(&v)), (200, vec![mine.clone()]), "not another main's, and none that is not there");
    // each as it is told by itself
    until("they ended (there is no encoder here)", || ask('x', "GET", &format!("/node/v1/jobs/{mine}"), vec![], b"").1["state"] == "failed");
    assert_eq!(list('x', &mine).1["jobs"][0], ask('x', "GET", &format!("/node/v1/jobs/{mine}"), vec![], b"").1);
    assert_eq!(list('x', "").1, json!({ "jobs": [] }));
    // the clips named stay for as long as they are asked for; one its main forgot goes
    for minutes in [6, 12, 18] {
        *ctx.clock.lock().unwrap() = Some(1_000_000_000 + minutes * 60_000);
        assert_eq!(ids(&list('x', &mine).1), vec![mine.clone()]);
        w.sweep_now();
    }
    assert_eq!(ids(&list('x', &format!("{mine},{forgotten}")).1), vec![mine]);
    w.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_node_that_restarts_in_a_moment_says_so_of_each_of_its_clips() {
    if !openssl() {
        return;
    }
    let dir = tmp("restart");
    let m = certs(&dir, "a");
    let node = Arc::new(Pretend::default());
    let server = listen(&m, 0, &node);
    let port = server.port;
    let (nodes, _) = main_with(&dir, vec![row("aaaaaaaaaaaa", port, &m)]);
    // (one is encoded already, and only waits to be brought back)
    node.drops.store(1, Ordering::SeqCst);
    let ends = send(&nodes, &dir, "aaaaaaaaaaaa", 8);
    until("all of them are there", || node.jobs.lock().unwrap().len() == 8);
    std::thread::sleep(Duration::from_millis(200));
    drop(server);
    let node = Arc::new(Pretend::default());
    let _server = listen(&m, port, &node);
    let t = Instant::now();
    for h in ends {
        let (code, said, _) = h.join().unwrap();
        assert!(code == Some(1) && said.contains(FORGOT_LINE) && said.contains("why=No such job."), "{said}");
    }
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    // it takes them again at once
    assert!(nodes.refresh("aaaaaaaaaaaa").unwrap().online);
    node.done.store(1, Ordering::SeqCst);
    assert_eq!(send(&nodes, &dir, "aaaaaaaaaaaa", 1).pop().unwrap().join().unwrap().0, Some(0));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_lost_nodes_transfers_end_at_once_and_leave_their_places() {
    if !openssl() {
        return;
    }
    let dir = tmp("cut");
    let m = certs(&dir, "a");
    std::fs::write(dir.join("clip.mp4"), vec![7u8; 24 << 20]).unwrap();
    // it takes a clip's head, and then reads nothing more (as one whose cable was pulled)
    let (began, lets_go) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (b2, l2) = (began.clone(), lets_go.clone());
    let server = serve(&m.cert, &m.key, 0, Arc::new(move |r| {
        if r.method == "POST" {
            b2.fetch_add(1, Ordering::SeqCst);
            while !l2.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        WorkerReply::json(200, &json!({ "name": "gone", "slots": 8, "busy": 0 }))
    })).unwrap();
    // (an id of its own: all tests share the lines, and one that loses its node ends what stands
    // still on the way to any node of that id)
    let gone = row("cccccccccccc", server.port, &m);
    let (nodes, _) = main_with(&dir, vec![gone.clone()]);
    let ends = send(&nodes, &dir, "cccccccccccc", 2);
    until("both are on their way", || began.load(Ordering::SeqCst) == 2);
    std::thread::sleep(Duration::from_millis(3500));
    assert!(ends.iter().all(|h| !h.is_finished()));
    let t = Instant::now();
    nodes.lost(&gone, &NodeError::new("gone", 502, "NODE_UNREACHABLE"));
    for h in ends {
        let (code, said, _) = h.join().unwrap();
        // (it never had them: as a node that is away, not one lost with the clip)
        assert!(code == Some(1) && said.contains(UNREACHABLE_LINE), "{said}");
    }
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    lets_go.store(true, Ordering::SeqCst);
    // and without anybody finding the node gone: once a write waited its time out, whatever comes
    // after it on that connection does not wait again
    lets_go.store(false, Ordering::SeqCst);
    let pin = Pin { fingerprint: cert_fingerprint(&super::pin::der_of(&m.cert).unwrap()), authority: None };
    let mut c = super::client::connect_pinned("127.0.0.1", server.port, Some(&pin), 5000).unwrap();
    c.limit(Duration::from_millis(1000), Instant::now() + Duration::from_secs(60));
    use std::io::Write;
    c.write_all(b"POST /node/v1/jobs HTTP/1.1\r\nContent-Length: 1000000000\r\n\r\n").unwrap();
    let e = loop {
        if let Err(e) = c.write_all(&[7u8; 64 * 1024]) {
            break e;
        }
    };
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    let t = Instant::now();
    assert!(c.write_all(b"more").is_err() && c.flush().is_err());
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    lets_go.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refresh_that_no_thread_can_run_answers_and_the_next_one_works() {
    if !openssl() {
        return;
    }
    let dir = tmp("threadless");
    let m = certs(&dir, "a");
    let node = Arc::new(Pretend::default());
    let server = listen(&m, 0, &node);
    let (nodes, ctx) = main_with(&dir, vec![row("aaaaaaaaaaaa", server.port, &m)]);
    *ctx.clock.lock().unwrap() = Some(1_000_000_000);
    nodes.without_threads(true);
    // nothing is known of it: listed as off, and asked again for the next listing
    let t = Instant::now();
    assert_eq!(nodes.list()[0]["online"], json!(false));
    assert!(t.elapsed() < Duration::from_secs(2));
    nodes.without_threads(false);
    assert_eq!(nodes.list()[0]["online"], json!(true));
    // known: it stays as it was last
    *ctx.clock.lock().unwrap() = Some(1_000_000_000 + 60_000);
    nodes.without_threads(true);
    assert_eq!(nodes.list()[0]["online"], json!(true));
    let asked = node.count("info");
    // a clip whose node went meanwhile ends, though nobody can find out for it
    drop(server);
    let (code, said, _) = send(&nodes, &dir, "aaaaaaaaaaaa", 1).pop().unwrap().join().unwrap();
    assert!(code == Some(1) && said.contains(UNREACHABLE_LINE), "{said}");
    let _server = listen(&m, row_port(&nodes), &node);
    nodes.without_threads(false);
    nodes.list();
    until("it is asked again", || node.count("info") > asked);
    let _ = std::fs::remove_dir_all(dir);
}

fn row_port(nodes: &Nodes) -> u16 {
    nodes.stored().unwrap()[0]["port"].as_u64().unwrap() as u16
}
