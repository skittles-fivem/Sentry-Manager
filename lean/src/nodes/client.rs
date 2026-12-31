//! nodes.js connectPinned and request: a TLS connection used only when the
//! node presents its pinned certificate, then HTTP/1.1 requests over it, one
//! after the other. A request always settles: an idle timeout, an overall
//! deadline, a cancel, and at most 64 KiB of an answer read into memory.
//!
//! A connection to a paired node is kept open for a while after its request
//! (`kept`), so the next one needs no new TCP and TLS connection. It is kept
//! under the pin it was checked against: a changed pin or address never uses it.

use super::cancel::Cancel;
use super::pin::{pin_matches, Pin};
use super::{cert_fingerprint, NodeError};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const REQUEST_TIMEOUT_MS: u64 = 30_000;
const MAX_ANSWER: usize = 64 * 1024;
/// Node's maxHeaderSize
const MAX_HEADER: usize = 16 * 1024;
/// The longest a connection is waited for, and its TLS handshake's next bytes: an upload may
/// pause for a minute, but a node that is off must not hold its clip that long.
const CONNECT_MS: u64 = 10_000;
const HANDSHAKE_MS: u64 = 15_000;
/// TLS sessions are remembered for this many nodes, so a new connection to any of them is a short
/// handshake (the library remembers 32 and forgets the oldest: with more nodes, nearly each one)
const SESSIONS: usize = 1024;

/// Accepts whatever is presented (the pin is checked after the handshake,
/// as Node's rejectUnauthorized: false + getPeerCertificate), but still
/// checks the handshake's signatures: the node must hold the key.
#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn config() -> Arc<ClientConfig> {
    static C: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    C.get_or_init(|| {
        let provider = crate::core::tls::crypto_provider();
        let mut c = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .expect("TLS 1.2 and 1.3")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
            .with_no_client_auth();
        c.alpn_protocols = vec![b"http/1.1".to_vec()];
        // (it keeps 8 of each server)
        c.resumption = Resumption::in_memory_sessions(8 * SESSIONS);
        Arc::new(c)
    })
    .clone()
}

/// The name Node gives an io error (err.code).
pub fn errno_name(e: &io::Error) -> String {
    let named = match e.raw_os_error() {
        Some(libc::ECONNREFUSED) => "ECONNREFUSED",
        Some(libc::ECONNRESET) => "ECONNRESET",
        Some(libc::EPIPE) => "EPIPE",
        Some(libc::ETIMEDOUT) => "ETIMEDOUT",
        Some(libc::EHOSTUNREACH) => "EHOSTUNREACH",
        Some(libc::ENETUNREACH) => "ENETUNREACH",
        Some(libc::EADDRNOTAVAIL) => "EADDRNOTAVAIL",
        Some(libc::ECONNABORTED) => "ECONNABORTED",
        Some(libc::EACCES) => "EACCES",
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EEXIST) => "EEXIST",
        Some(libc::ENOSPC) => "ENOSPC",
        _ => match e.kind() {
            io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
            io::ErrorKind::ConnectionReset => "ECONNRESET",
            io::ErrorKind::BrokenPipe => "EPIPE",
            io::ErrorKind::UnexpectedEof => "ECONNRESET",
            io::ErrorKind::InvalidData => "EPROTO",
            _ => "",
        },
    };
    if named.is_empty() {
        e.to_string()
    } else {
        named.to_string()
    }
}

fn timeout() -> NodeError {
    NodeError::new("The node did not answer.", 504, "NODE_TIMEOUT")
}

/// The request's overall deadline passed.
const PAST_DEADLINE: &str = "past the deadline";

fn past_deadline() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, PAST_DEADLINE)
}

/// What a timed out read or write says: the node was silent, or it trickled past the deadline.
fn timed_out(e: &io::Error) -> NodeError {
    if e.to_string() == PAST_DEADLINE {
        NodeError::new("The node took too long.", 504, "NODE_TIMEOUT")
    } else {
        timeout()
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

/// One TLS connection to a node, with the limits of the request it is used for now.
pub struct Connection {
    tls: ClientConnection,
    pub tcp: Arc<TcpStream>,
    pub fingerprint: String,
    pub raw: Vec<u8>,
    /// a read or write waits no longer than this
    idle: Duration,
    /// and never past this
    until: Instant,
    /// the timeout the socket has now
    set: Duration,
    /// a write that waited its time out (true: past `until`)
    stuck: Option<bool>,
}

impl Connection {
    pub(super) fn limit(&mut self, idle: Duration, until: Instant) {
        (self.idle, self.until, self.stuck) = (idle, until, None);
    }

    /// The TLS library keeps a write that fails for the next one: with a node that stopped reading,
    /// each write after it, and the answer, waited their time out again.
    fn told<T>(&self, r: io::Result<T>) -> io::Result<T> {
        match self.stuck {
            Some(true) => Err(past_deadline()),
            Some(false) => Err(io::Error::from(io::ErrorKind::TimedOut)),
            None => r,
        }
    }

    fn parts(&mut self) -> (&mut ClientConnection, Deadlined<'_>) {
        (&mut self.tls, Deadlined { sock: &self.tcp, idle: self.idle, until: self.until, set: &mut self.set, stuck: &mut self.stuck })
    }

    /// Whether it can take another request: the node has not closed it, or sent anything unasked.
    fn alive(&mut self) -> bool {
        if self.tcp.set_nonblocking(true).is_err() {
            return false;
        }
        let alive = loop {
            match self.tls.read_tls(&mut &*self.tcp) {
                Ok(0) => break false,
                Ok(_) => match self.tls.process_new_packets() {
                    Ok(s) if !s.peer_has_closed() && s.plaintext_bytes_to_read() == 0 => {}
                    _ => break false,
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break false,
            }
        };
        self.tcp.set_nonblocking(false).is_ok() && alive
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (tls, mut sock) = self.parts();
        rustls::Stream::new(tls, &mut sock).read(buf)
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.told(Ok(()))?;
        let (tls, mut sock) = self.parts();
        let r = rustls::Stream::new(tls, &mut sock).write(buf);
        self.told(r)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.told(Ok(()))?;
        let (tls, mut sock) = self.parts();
        let r = rustls::Stream::new(tls, &mut sock).flush();
        self.told(r)
    }
}

fn resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    (host, port).to_socket_addrs().map(|a| a.collect()).map_err(|_| io::Error::other("ENOTFOUND"))
}

/// A socket whose every read and write waits no longer than the idle timeout and
/// never past `until`: the TLS handshake, and each request, as a whole stay bounded.
struct Deadlined<'a> {
    sock: &'a TcpStream,
    idle: Duration,
    until: Instant,
    set: &'a mut Duration,
    stuck: &'a mut Option<bool>,
}

impl Deadlined<'_> {
    fn ready(&mut self) -> io::Result<()> {
        let left = self.until.saturating_duration_since(Instant::now()).min(self.idle);
        if left.is_zero() {
            return Err(past_deadline());
        }
        if *self.set != left {
            self.sock.set_read_timeout(Some(left))?;
            self.sock.set_write_timeout(Some(left))?;
            *self.set = left;
        }
        Ok(())
    }
    fn why<T>(&self, r: io::Result<T>) -> io::Result<T> {
        r.map_err(|e| if is_timeout(&e) && Instant::now() >= self.until { past_deadline() } else { e })
    }
}

impl Read for Deadlined<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.ready()?;
        let r = (&mut &*self.sock).read(buf);
        self.why(r)
    }
}

impl Write for Deadlined<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let r = self.ready().and_then(|_| (&mut &*self.sock).write(buf));
        let r = self.why(r);
        if r.as_ref().is_err_and(is_timeout) {
            *self.stuck = Some(Instant::now() >= self.until);
        }
        r
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// connectPinned({ host, port, pin, timeoutMs }): pin None (pairing) accepts
/// whatever is presented and reports it.
pub fn connect_pinned(host: &str, port: u16, pin: Option<&Pin>, timeout_ms: u64) -> Result<Connection, NodeError> {
    let unreachable = |e: &io::Error| NodeError::new(format!("Could not reach the node ({}).", errno_name(e)), 502, "NODE_UNREACHABLE");
    let t = Duration::from_millis(timeout_ms.clamp(1, CONNECT_MS));
    let addrs = resolve(host, port).map_err(|e| unreachable(&e))?;
    let mut last = io::Error::other("ENOTFOUND");
    let mut tcp = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, t) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = e,
        }
    }
    let tcp = match tcp {
        Some(s) => s,
        None if is_timeout(&last) => return Err(timeout()),
        None => return Err(unreachable(&last)),
    };
    let _ = tcp.set_nodelay(true);
    let t = Duration::from_millis(timeout_ms.clamp(1, HANDSHAKE_MS));
    let name = match host.parse::<IpAddr>() {
        Ok(ip) => ServerName::IpAddress(ip.into()),
        Err(_) => ServerName::try_from(host.to_string()).map_err(|_| NodeError::new("Could not reach the node (ERR_INVALID_ARG_VALUE).", 502, "NODE_UNREACHABLE"))?,
    };
    let tls = ClientConnection::new(config(), name).map_err(|e| NodeError::new(format!("Could not reach the node ({e})."), 502, "NODE_UNREACHABLE"))?;
    // the whole handshake has a deadline too, so a peer that trickles it can't hold us
    let mut c = Connection { tls, tcp: Arc::new(tcp), fingerprint: String::new(), raw: vec![], idle: t, until: Instant::now() + t * 2, set: Duration::ZERO, stuck: None };
    while c.tls.is_handshaking() {
        let (tls, mut sock) = c.parts();
        if let Err(e) = tls.complete_io(&mut sock) {
            if is_timeout(&e) {
                return Err(timeout());
            }
            return Err(unreachable(&e));
        }
    }
    c.raw = c.tls.peer_certificates().and_then(|c| c.first()).map(|c| c.as_ref().to_vec()).unwrap_or_default();
    let Some(fingerprint) = cert_fingerprint(&c.raw) else {
        let _ = c.tcp.shutdown(Shutdown::Both);
        return Err(NodeError::new("The node presented no certificate.", 502, "NODE_CERT"));
    };
    c.fingerprint = fingerprint;
    if let Some(p) = pin {
        if !pin_matches(p, &c.raw, &c.fingerprint, super::now_ms()) {
            let _ = c.tcp.shutdown(Shutdown::Both);
            return Err(NodeError::new("The node presented a different certificate than when it was paired. If you reset it, remove and pair it again.", 502, "NODE_CERT_CHANGED"));
        }
    }
    Ok(c)
}

/// Connections to the paired nodes, open and in use by no request.
pub mod kept {
    use super::*;
    use std::collections::HashMap;

    /// Kept no longer than this (a node closes one that is silent for 2 minutes)
    pub const KEPT_FOR: Duration = Duration::from_secs(45);
    /// A request that cannot be sent again (a clip) uses only one that was in use this lately
    pub(super) const LATELY: Duration = Duration::from_secs(5);
    /// and no more than this many of each node
    pub const PER_NODE: usize = 4;

    struct Kept {
        pin: Pin,
        since: Instant,
        c: Connection,
    }

    #[derive(Default)]
    struct All {
        of: HashMap<(String, u16), Vec<Kept>>,
        /// a thread closes the old ones (there is none while nothing is kept)
        swept: bool,
    }

    fn all() -> std::sync::MutexGuard<'static, All> {
        static A: OnceLock<Mutex<All>> = OnceLock::new();
        A.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The one used last that is still good for this pin.
    pub(super) fn take(host: &str, port: u16, pin: &Pin, age: Duration) -> Option<Connection> {
        loop {
            let mut k = {
                let mut g = all();
                let l = g.of.get_mut(&(host.to_string(), port))?;
                // (one checked against another pin is of no use to anybody any more)
                l.retain(|k| k.pin == *pin && k.since.elapsed() < KEPT_FOR);
                if l.last()?.since.elapsed() >= age {
                    return None;
                }
                l.pop()?
            };
            // (the certificate it presented is checked again: one that has expired since is refused)
            if k.c.alive() && pin_matches(pin, &k.c.raw, &k.c.fingerprint, crate::nodes::now_ms()) {
                return Some(k.c);
            }
        }
    }

    pub(super) fn put(host: &str, port: u16, pin: &Pin, c: Connection) {
        let mut g = all();
        let l = g.of.entry((host.to_string(), port)).or_default();
        if l.len() >= PER_NODE {
            l.remove(0);
        }
        l.push(Kept { pin: pin.clone(), since: Instant::now(), c });
        if !g.swept {
            g.swept = std::thread::Builder::new().name("node connections".into()).stack_size(128 * 1024).spawn(sweep).is_ok();
        }
    }

    fn sweep() {
        loop {
            std::thread::sleep(KEPT_FOR / 3);
            let mut g = all();
            for l in g.of.values_mut() {
                l.retain(|k| k.since.elapsed() < KEPT_FOR);
            }
            g.of.retain(|_, l| !l.is_empty());
            if g.of.is_empty() {
                g.swept = false;
                return;
            }
        }
    }

    /// The node is unpaired or has moved: its connections are closed.
    pub fn forget(host: &str, port: u16) {
        all().of.remove(&(host.to_string(), port));
    }

    #[cfg(test)]
    pub fn count(host: &str, port: u16) -> usize {
        all().of.get(&(host.to_string(), port)).map_or(0, Vec::len)
    }
}

/// Where a request goes.
#[derive(Debug, Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub pin: Option<Pin>,
}

pub enum Body<'a> {
    None,
    Bytes(Vec<u8>),
    /// a stream of a known length; `on_end` runs once it was read to its end
    Reader { reader: Box<dyn Read + Send + 'a>, on_end: Option<Box<dyn FnOnce() + Send + 'a>> },
}

/// The head of a 200 answer handed to `on_response`.
pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub type OnResponse<'a> = Box<dyn FnOnce(&Head, &mut dyn Read) -> Result<u64, NodeError> + 'a>;

pub struct Options<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub headers: Vec<(String, String)>,
    pub body: Body<'a>,
    /// None: the target's own pin; Some(None) is never used (pairing passes its probe's)
    pub pin: Option<Pin>,
    pub timeout_ms: u64,
    pub deadline_ms: Option<u64>,
    pub on_response: Option<OnResponse<'a>>,
    pub cancel: Option<&'a Cancel>,
}

impl<'a> Options<'a> {
    pub fn get(path: &'a str, timeout_ms: u64) -> Options<'a> {
        Options { method: "GET", path, headers: vec![], body: Body::None, pin: None, timeout_ms, deadline_ms: None, on_response: None, cancel: None }
    }
}

#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    /// the answer as JSON (Null when it was not JSON)
    pub json: Value,
    /// what on_response returned for a 200
    pub value: Option<u64>,
    pub fingerprint: String,
}

impl Answer {
    /// The answer without what it says (one that says something of several clips is shared out).
    pub fn clone_head(&self) -> Answer {
        Answer { status: self.status, json: Value::Null, value: None, fingerprint: self.fingerprint.clone() }
    }
}

/// Reads an answer's body: by Content-Length, chunked, or up to the close.
enum Framing {
    Length(u64),
    Chunked { left: u64, done: bool },
    Close,
}

struct BodyReader<'r, R: BufRead> {
    inner: &'r mut R,
    framing: Framing,
}

impl<R: BufRead> BodyReader<'_, R> {
    /// All of it was read, and the connection is where the next answer begins.
    fn ended(&self) -> bool {
        matches!(self.framing, Framing::Length(0) | Framing::Chunked { done: true, .. })
    }
}

fn premature() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "aborted")
}

fn read_line<R: BufRead>(r: &mut R, limit: usize) -> io::Result<String> {
    let mut buf = Vec::new();
    loop {
        let avail = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => &[][..],
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            return Err(premature());
        }
        if let Some(i) = avail.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&avail[..i]);
            r.consume(i + 1);
            break;
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        r.consume(n);
        if buf.len() > limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HPE_HEADER_OVERFLOW"));
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

impl<R: BufRead> Read for BodyReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            match &mut self.framing {
                Framing::Length(0) => return Ok(0),
                Framing::Length(left) => {
                    let want = (*left).min(out.len() as u64) as usize;
                    let n = match self.inner.read(&mut out[..want]) {
                        Ok(n) => n,
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => 0,
                        Err(e) => return Err(e),
                    };
                    if n == 0 {
                        return Err(premature());
                    }
                    *left -= n as u64;
                    return Ok(n);
                }
                Framing::Chunked { done: true, .. } => return Ok(0),
                Framing::Chunked { left: 0, done } => {
                    let line = read_line(self.inner, 1024)?;
                    let size = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HPE_INVALID_CHUNK_SIZE"))?;
                    if size == 0 {
                        // the trailers, up to the empty line
                        while !read_line(self.inner, MAX_HEADER)?.is_empty() {}
                        *done = true;
                        return Ok(0);
                    }
                    self.framing = Framing::Chunked { left: size, done: false };
                }
                Framing::Chunked { left, .. } => {
                    let want = (*left).min(out.len() as u64) as usize;
                    let n = match self.inner.read(&mut out[..want]) {
                        Ok(n) => n,
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => 0,
                        Err(e) => return Err(e),
                    };
                    if n == 0 {
                        return Err(premature());
                    }
                    *left -= n as u64;
                    if *left == 0 {
                        read_line(self.inner, 16)?;
                    }
                    return Ok(n);
                }
                Framing::Close => {
                    return match self.inner.read(out) {
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                        r => r,
                    };
                }
            }
        }
    }
}

fn failed(e: io::Error) -> NodeError {
    if is_timeout(&e) {
        return timed_out(&e);
    }
    NodeError::new(format!("The node connection failed ({}).", errno_name(&e)), 502, "NODE_UNREACHABLE")
}

/// The connection a request is using, for its cancel: shut at once, and only while it is that
/// request's (afterwards the connection may be another's).
#[derive(Default)]
struct InUse {
    tcp: Option<Arc<TcpStream>>,
    cancelled: bool,
}

/// How an exchange left its connection.
#[derive(Default)]
struct Left {
    /// it ended before a byte of the answer came
    unanswered: bool,
    /// everything was sent and read, and the node keeps it open
    reusable: bool,
}

/// request(node, { method, path, headers, body, pin, timeoutMs, deadlineMs, onResponse, signal })
pub fn request(node: &Target, o: Options) -> Result<Answer, NodeError> {
    let Options { method, path, headers, mut body, pin, timeout_ms, deadline_ms, mut on_response, cancel } = o;
    if cancel.is_some_and(|c| c.aborted()) {
        return Err(NodeError::cancelled());
    }
    // (pairing brings a pin of its own, and has a connection of its own)
    let keep = pin.is_none() && node.pin.is_some();
    let pin = pin.or_else(|| node.pin.clone());
    let head = head_of(node, method, path, &headers, &body, keep);
    // (a clip is never sent twice: a connection that turns out to be closed fails the request)
    let once = matches!(body, Body::Reader { .. });
    let mut old = pin.as_ref().filter(|_| keep).and_then(|p| kept::take(&node.host, node.port, p, if once { kept::LATELY } else { kept::KEPT_FOR }));
    loop {
        let was_kept = old.is_some();
        let mut c = match old.take() {
            Some(c) => c,
            None => connect_pinned(&node.host, node.port, pin.as_ref(), timeout_ms)?,
        };
        // the overall deadline (twice the idle timeout unless given)
        c.limit(Duration::from_millis(timeout_ms.max(1)), Instant::now() + Duration::from_millis(deadline_ms.unwrap_or(timeout_ms * 2)));
        let in_use = Arc::new(Mutex::new(InUse { tcp: Some(c.tcp.clone()), cancelled: false }));
        let listener = cancel.map(|c| {
            let in_use = in_use.clone();
            c.on_abort(move || {
                let mut g = in_use.lock().unwrap();
                if let Some(t) = g.tcp.take() {
                    g.cancelled = true;
                    let _ = t.shutdown(Shutdown::Both);
                }
            })
        });
        let mut left = Left::default();
        let result = exchange(&mut c, &head, &mut body, &mut on_response, &mut left);
        if let (Some(c), Some(id)) = (cancel, listener) {
            c.remove(id);
        }
        let cancelled = {
            let mut g = in_use.lock().unwrap();
            g.tcp = None;
            g.cancelled
        };
        match (&pin, left.reusable && keep && !cancelled) {
            (Some(p), true) => kept::put(&node.host, node.port, p, c),
            _ => {
                let _ = c.tcp.shutdown(Shutdown::Both);
            }
        }
        return match result {
            Ok(a) => Ok(a),
            // (a cancel while it ran is the reason, whatever the connection said)
            Err(_) if cancelled => Err(NodeError::cancelled()),
            // (the node had closed the one kept: once more, on a new one)
            Err(_) if was_kept && left.unanswered && !once => continue,
            Err(e) => Err(e),
        };
    }
}

fn head_of(node: &Target, method: &str, path: &str, headers: &[(String, String)], body: &Body, keep: bool) -> String {
    let host = if node.host.parse::<std::net::Ipv6Addr>().is_ok() { format!("[{}]:{}", node.host, node.port) } else { format!("{}:{}", node.host, node.port) };
    // (HTTP/1.1: without "close" the connection stays open)
    let mut head = format!("{method} {path} HTTP/1.1\r\n{}Host: {host}\r\n", if keep { "" } else { "Connection: close\r\n" });
    if let Some(t) = &node.token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    let has_length = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Body::Bytes(b) = body {
        if !has_length {
            head.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
    }
    head.push_str("\r\n");
    head
}

fn exchange(stream: &mut Connection, head: &str, body: &mut Body, on_response: &mut Option<OnResponse>, left: &mut Left) -> Result<Answer, NodeError> {
    let fingerprint = stream.fingerprint.clone();
    // a clip that grew or shrank since its length was told: what follows on the connection is not
    // the next request to the node
    let said = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))?.1.trim().parse::<u64>().ok());
    let (mut sent, mut as_said) = (0u64, !matches!(body, Body::Reader { .. }));
    // a write that fails (the node answered early and closed) still lets its answer be read
    let mut write_err: Option<io::Error> = None;
    let mut send = |s: &mut Connection, data: &[u8]| -> bool {
        if write_err.is_some() {
            return false;
        }
        match s.write_all(data) {
            Ok(()) => true,
            Err(e) => {
                write_err = Some(e);
                false
            }
        }
    };
    if send(stream, head.as_bytes()) {
        match body {
            Body::None => {}
            Body::Bytes(b) => {
                send(stream, b);
            }
            Body::Reader { reader, on_end } => {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            as_said = said == Some(sent);
                            if let Some(f) = on_end.take() {
                                f();
                            }
                            break;
                        }
                        Ok(n) => {
                            sent += n as u64;
                            if !send(stream, &buf[..n]) {
                                break;
                            }
                        }
                        Err(e) => {
                            // (the clip itself, not the connection)
                            return Err(NodeError::new(format!("This server could not read the clip ({}).", errno_name(&e)), 502, "NODE_UNREACHABLE"));
                        }
                    }
                }
            }
        }
    }
    if write_err.is_none() {
        if let Err(e) = stream.flush() {
            write_err = Some(e);
        }
    }
    // (it takes nothing more: no answer can be asked for either)
    if let Some(e) = write_err.take_if(|e| is_timeout(e)) {
        return Err(failed(e));
    }
    let mut r = BufReader::with_capacity(16 * 1024, stream);
    // the status line; closed before it answered: the node closed the connection
    let status_line = match read_line(&mut r, MAX_HEADER) {
        Ok(l) => l,
        Err(e) => {
            left.unanswered = !is_timeout(&e);
            if e.kind() == io::ErrorKind::ConnectionReset && e.to_string() == "aborted" {
                if let Some(w) = write_err {
                    return Err(failed(w));
                }
                return Err(NodeError::new("The node closed the connection.", 502, "NODE_UNREACHABLE"));
            }
            return Err(failed(e));
        }
    };
    let mut parts = status_line.splitn(3, ' ');
    let (proto, code) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let status: u16 = match (proto.starts_with("HTTP/1."), code.len() == 3, code.parse::<u16>()) {
        (true, true, Ok(s)) if s >= 100 => s,
        _ => return Err(NodeError::new("The node connection failed (HPE_INVALID_CONSTANT).", 502, "NODE_UNREACHABLE")),
    };
    let mut hdrs = Vec::new();
    let mut total = status_line.len();
    loop {
        let line = read_line(&mut r, MAX_HEADER).map_err(failed)?;
        total += line.len() + 2;
        if total > MAX_HEADER {
            return Err(NodeError::new("The node connection failed (HPE_HEADER_OVERFLOW).", 502, "NODE_UNREACHABLE"));
        }
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            hdrs.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let h = Head { status, headers: hdrs };
    let chunked = h.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let framing = if chunked {
        Framing::Chunked { left: 0, done: false }
    } else if let Some(n) = h.header("content-length") {
        Framing::Length(n.parse().map_err(|_| NodeError::new("The node connection failed (HPE_INVALID_CONTENT_LENGTH).", 502, "NODE_UNREACHABLE"))?)
    } else {
        Framing::Close
    };
    let stays_open = write_err.is_none() && as_said && proto == "HTTP/1.1" && !h.header("connection").is_some_and(|v| v.to_ascii_lowercase().contains("close"));
    let mut body = BodyReader { inner: &mut r, framing };
    if status == 200 {
        if let Some(f) = on_response.take() {
            let value = f(&h, &mut body)?;
            left.reusable = stays_open && body.ended() && r.buffer().is_empty();
            return Ok(Answer { status, json: Value::Null, value: Some(value), fingerprint });
        }
    }
    let mut data = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if data.len() + n > MAX_ANSWER {
                    return Err(NodeError::new("The node sent too much.", 502, "NODE_PROTOCOL"));
                }
                data.extend_from_slice(&buf[..n]);
            }
            Err(e) => return Err(failed(e)),
        }
    }
    left.reusable = stays_open && body.ended() && r.buffer().is_empty();
    let json = serde_json::from_str(&String::from_utf8_lossy(&data)).unwrap_or(Value::Null);
    Ok(Answer { status, json, value: None, fingerprint })
}

/// An io error inside on_response, as Node's pipeline reports it.
pub fn stream_error(e: io::Error) -> NodeError {
    if e.kind() == io::ErrorKind::ConnectionReset && e.to_string() == "aborted" {
        return NodeError::new("The node connection failed (ECONNRESET).", 502, "NODE_UNREACHABLE");
    }
    failed(e)
}
