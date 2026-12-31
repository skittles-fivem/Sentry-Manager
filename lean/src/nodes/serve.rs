//! A small HTTPS/1.1 server for `/node/v1/*`: what the tests and the parity
//! runs serve the worker with, and an example of what core does with it
//! (core serves the worker from its own HTTPS server: build a
//! `WorkerRequest` with the served certificate, write the `WorkerReply`,
//! call `delivered()` once the answer is all written).

use super::worker::{ReplyBody, WorkerReply, WorkerRequest};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub type Handler = Arc<dyn Fn(&mut WorkerRequest) -> WorkerReply + Send + Sync>;

pub struct Server {
    pub port: u16,
    stop: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<Arc<Open>>>>,
    /// connections accepted so far
    pub accepted: Arc<AtomicUsize>,
}

/// A connection kept open for the main's next request.
struct Open {
    tcp: TcpStream,
    /// it waits for a request (one being answered is let through)
    idle: Mutex<bool>,
}

impl Server {
    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        for o in self.open.lock().unwrap().drain(..) {
            if *o.idle.lock().unwrap() {
                let _ = o.tcp.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.close();
    }
}

/// Handshakes served: full, and resumed (the load simulator's count).
#[cfg(test)]
pub static HANDSHAKES: [std::sync::atomic::AtomicU64; 2] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// Serves `handler` on 127.0.0.1:`port` (0: any free port) with the PEM certificate and key.
pub fn serve(cert_pem: &[u8], key_pem: &[u8], port: u16, handler: Handler) -> io::Result<Server> {
    serve_at("127.0.0.1", cert_pem, key_pem, port, handler)
}

/// serve, on a loopback address of its own
pub fn serve_at(ip: &str, cert_pem: &[u8], key_pem: &[u8], port: u16, handler: Handler) -> io::Result<Server> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem).collect::<Result<_, _>>().map_err(io::Error::other)?;
    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(io::Error::other)?;
    let served = certs.first().map(|c| c.as_ref().to_vec()).unwrap_or_default();
    let provider = crate::core::tls::crypto_provider();
    let mut config = ServerConfig::builder_with_provider(provider).with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12]).map_err(io::Error::other)?
        .with_no_client_auth().with_single_cert(certs, key).map_err(io::Error::other)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let config = Arc::new(config);
    let listener = TcpListener::bind((ip, port))?;
    let port = listener.local_addr()?.port();
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let served = Arc::new(served);
    let open: Arc<Mutex<Vec<Arc<Open>>>> = Arc::default();
    let opened = open.clone();
    let accepted: Arc<AtomicUsize> = Arc::default();
    let count = accepted.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            if s.load(Ordering::SeqCst) {
                break;
            }
            let Ok(tcp) = conn else { continue };
            // (as core's server: a small answer leaves at once)
            let _ = tcp.set_nodelay(true);
            count.fetch_add(1, Ordering::SeqCst);
            let Ok(again) = tcp.try_clone() else { continue };
            let o = Arc::new(Open { tcp: again, idle: Mutex::new(false) });
            opened.lock().unwrap().push(o.clone());
            let (config, handler, served, opened, s) = (config.clone(), handler.clone(), served.clone(), opened.clone(), s.clone());
            std::thread::spawn(move || {
                let _ = connection(tcp, config, handler, &served, &o, &s);
                opened.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &o));
            });
        }
    });
    Ok(Server { port, stop, open, accepted })
}

/// The requests of one connection, one after the other, until the main says "Connection: close",
/// is silent for 2 minutes, or the server closes.
fn connection(tcp: TcpStream, config: Arc<ServerConfig>, handler: Handler, served: &[u8], open: &Open, stop: &AtomicBool) -> io::Result<()> {
    let address = tcp.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let address = address.strip_prefix("::ffff:").unwrap_or(&address).to_string();
    tcp.set_read_timeout(Some(std::time::Duration::from_secs(120)))?;
    let conn = ServerConnection::new(config).map_err(io::Error::other)?;
    let mut r = BufReader::new(StreamOwned::new(conn, tcp));
    let mut more = one(&mut r, &handler, served, &address, open, stop)?;
    #[cfg(test)]
    HANDSHAKES[matches!(r.get_ref().conn.handshake_kind(), Some(rustls::HandshakeKind::Resumed)) as usize].fetch_add(1, Ordering::Relaxed);
    while more {
        more = one(&mut r, &handler, served, &address, open, stop)?;
    }
    Ok(())
}

/// One request; whether the connection stays open for another.
fn one(r: &mut BufReader<StreamOwned<ServerConnection, TcpStream>>, handler: &Handler, served: &[u8], address: &str, open: &Open, stop: &AtomicBool) -> io::Result<bool> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(false);
    }
    *open.idle.lock().unwrap() = false;
    let mut parts = line.trim_end().splitn(3, ' ');
    let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            return Ok(false);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let length: u64 = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let path = target.split('?').next().unwrap_or("").to_string();
    let mut body = Read::take(&mut *r, length);
    let reply = {
        let mut req = WorkerRequest { method: &method, path: &path, headers: &headers, address, served_cert: Some(served), body: &mut body };
        handler(&mut req)
    };
    // what was not read of the body is drained (closing with it unread resets the
    // connection, and the main would never see the answer)
    let began = std::time::Instant::now();
    let mut sink = [0u8; 64 * 1024];
    while began.elapsed() < std::time::Duration::from_secs(5) {
        match body.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let whole = body.limit() == 0;
    // (a chunked body: the worker asks for its length and never reads it; skip it)
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")) {
        loop {
            let mut size = String::new();
            if r.read_line(&mut size)? == 0 {
                break;
            }
            let n = u64::from_str_radix(size.trim().split(';').next().unwrap_or(""), 16).unwrap_or(0);
            if n == 0 {
                let mut end = String::new();
                r.read_line(&mut end)?;
                break;
            }
            io::copy(&mut Read::take(&mut *r, n + 2), &mut io::sink())?;
        }
    }
    if matches!(reply.body, ReplyBody::Close) {
        return Ok(false);
    }
    let ends = !whole || stop.load(Ordering::SeqCst) || headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close"));
    let tls = r.get_mut();
    let mut head = format!("HTTP/1.1 {} {}\r\n{}", reply.status, reason(reply.status), if ends { "Connection: close\r\n" } else { "" });
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut reply = reply;
    let written = (|| -> io::Result<()> {
        tls.write_all(head.as_bytes())?;
        match &mut reply.body {
            ReplyBody::Bytes(b) => tls.write_all(b)?,
            ReplyBody::File(f, _) => {
                io::copy(f, tls)?;
            }
            ReplyBody::Close => {}
        }
        tls.flush()?;
        if ends {
            tls.conn.send_close_notify();
            tls.flush()?;
        }
        Ok(())
    })();
    let ok = written.is_ok();
    if ok {
        reply.delivered();
    }
    // (under its lock: a server that closes now either sees it idle, or is seen here)
    let mut idle = open.idle.lock().unwrap();
    *idle = ok && !ends && !stop.load(Ordering::SeqCst);
    Ok(*idle)
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "",
    }
}

