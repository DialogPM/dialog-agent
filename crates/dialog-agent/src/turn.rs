//! A TURN client (RFC 8656), only what a call needs: one relayed address on a TURN server of
//! the server's list (`GET /v1/calls/ice`), so that a call connects where UDP is blocked or
//! both sides are behind NATs that nothing else gets through.
//!
//! - Allocate with the long-term credential (401 gives realm and nonce, then every request
//!   carries MESSAGE-INTEGRITY; a 438 "stale nonce" is retried once with the new nonce). The
//!   relay is always UDP toward the peer (REQUESTED-TRANSPORT 17), whatever carries our side.
//! - To the TURN server: UDP, then TCP (`?transport=tcp`), then TLS (`turns:`), started a
//!   little apart and the first that allocates wins (the others release theirs), so that a
//!   network that blocks UDP costs a few hundred milliseconds, not a timeout per transport.
//! - Data goes through channels (ChannelBind, then ChannelData), not Send/Data indications: a
//!   ChannelData header is 4 bytes against about 36, which matters at 50 voice packets a
//!   second, and a ChannelBind also installs (and, repeated, refreshes) the permission for the
//!   peer's address, so no separate CreatePermission is needed. A peer is bound when ICE first
//!   sends to it; what ICE sends meanwhile waits in a short queue.
//! - Refresh before the lifetime ends; channels (and with them the permissions) are bound
//!   again every 4 minutes; the allocation is released (Refresh, lifetime 0) when the call
//!   ends.
//! - Safety: responses count only with a valid MESSAGE-INTEGRITY under our key (401 and 438,
//!   which carry none, only lead to one retry); data is taken only from peers we bound;
//!   queues and buffers are capped; the credential is never logged.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use sha1::Sha1;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;

pub(crate) const MAGIC: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

pub(crate) const BINDING: u16 = 0x001;
pub(crate) const ALLOCATE: u16 = 0x003;
pub(crate) const REFRESH: u16 = 0x004;
pub(crate) const SEND: u16 = 0x006;
pub(crate) const DATA: u16 = 0x007;
pub(crate) const CREATE_PERMISSION: u16 = 0x008;
pub(crate) const CHANNEL_BIND: u16 = 0x009;

pub(crate) const REQUEST: u16 = 0x000;
pub(crate) const INDICATION: u16 = 0x010;
pub(crate) const SUCCESS: u16 = 0x100;
pub(crate) const ERROR: u16 = 0x110;

pub(crate) const A_USERNAME: u16 = 0x0006;
pub(crate) const A_MESSAGE_INTEGRITY: u16 = 0x0008;
pub(crate) const A_ERROR_CODE: u16 = 0x0009;
pub(crate) const A_CHANNEL_NUMBER: u16 = 0x000C;
pub(crate) const A_LIFETIME: u16 = 0x000D;
pub(crate) const A_XOR_PEER_ADDRESS: u16 = 0x0012;
pub(crate) const A_DATA: u16 = 0x0013;
pub(crate) const A_REALM: u16 = 0x0014;
pub(crate) const A_NONCE: u16 = 0x0015;
pub(crate) const A_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub(crate) const A_REQUESTED_TRANSPORT: u16 = 0x0019;
pub(crate) const A_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Channel numbers a client may bind (RFC 8656 §12).
pub(crate) const CHANNELS: std::ops::RangeInclusive<u16> = 0x4000..=0x4FFF;
/// The lifetime we ask for, and the one assumed when the server does not say.
const LIFETIME: u32 = 600;
/// Channels (and the permissions they install, which last 5 minutes) are bound again this often.
const CHANNEL_REFRESH: Duration = Duration::from_secs(240);
/// Peers (remote candidates) bound at most on one allocation.
const MAX_PEERS: usize = 32;
/// Packets for a peer that waits for its channel: more are dropped (ICE sends again).
const MAX_WAITING: usize = 8;
/// Packets queued between the call and the client, each way.
pub(crate) const MAX_QUEUED: usize = 256;
/// A UDP request is sent again after this, doubling, until it has been sent this many times.
const RTO: Duration = Duration::from_millis(250);
const MAX_SENDS: u32 = 5;
/// Over TCP or TLS a request without an answer after this is given up.
const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
/// The next transport is tried this long after the previous one started.
const STAGGER: Duration = Duration::from_millis(300);
/// How long the release of an allocation may take when the call ends.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
/// The largest message we take from a stream: a whole STUN message or ChannelData.
const MAX_FRAME: usize = 4 + 65535 + 3;

// ---------------------------------------------------------------------------------------------
// Messages

/// A STUN message: method, class, transaction id and attributes in order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Msg {
    pub method: u16,
    pub class: u16,
    pub id: [u8; 12],
    pub attrs: Vec<(u16, Vec<u8>)>,
}

fn msg_type(method: u16, class: u16) -> u16 {
    (method & 0x000F) | ((method & 0x0070) << 1) | ((method & 0x0F80) << 2) | class
}

fn split_type(t: u16) -> (u16, u16) {
    ((t & 0x000F) | ((t >> 1) & 0x0070) | ((t >> 2) & 0x0F80), t & 0x0110)
}

fn pad4(n: usize) -> usize {
    n.div_ceil(4) * 4
}

impl Msg {
    pub fn new(method: u16, class: u16, id: [u8; 12]) -> Msg {
        Msg { method, class, id, attrs: Vec::new() }
    }

    /// A request with a new transaction id.
    pub fn request(method: u16) -> Msg {
        Msg::new(method, REQUEST, rand::random())
    }

    pub fn with(mut self, kind: u16, value: impl Into<Vec<u8>>) -> Msg {
        self.attrs.push((kind, value.into()));
        self
    }

    pub fn attr(&self, kind: u16) -> Option<&[u8]> {
        self.attrs.iter().find(|(k, _)| *k == kind).map(|(_, v)| v.as_slice())
    }

    pub fn addr(&self, kind: u16) -> Option<SocketAddr> {
        decode_xor_addr(self.attr(kind)?, &self.id)
    }

    pub fn lifetime(&self) -> Option<u32> {
        self.attr(A_LIFETIME).and_then(|v| Some(u32::from_be_bytes(v.get(..4)?.try_into().ok()?)))
    }

    /// The code of an error response (401, 438...).
    pub fn error_code(&self) -> Option<u16> {
        let v = self.attr(A_ERROR_CODE)?;
        (v.len() >= 4).then(|| (v[2] & 0x07) as u16 * 100 + v[3] as u16)
    }

    /// The bytes on the wire; with `key`, MESSAGE-INTEGRITY last.
    pub fn encode(&self, key: Option<&[u8]>) -> Vec<u8> {
        let mut b = Vec::with_capacity(64);
        b.extend(msg_type(self.method, self.class).to_be_bytes());
        b.extend([0, 0]);
        b.extend(MAGIC);
        b.extend(self.id);
        for (kind, value) in &self.attrs {
            b.extend(kind.to_be_bytes());
            b.extend((value.len() as u16).to_be_bytes());
            b.extend(value);
            b.resize(pad4(b.len()), 0);
        }
        if let Some(key) = key {
            // The length covers MESSAGE-INTEGRITY itself while the HMAC is computed.
            let len = (b.len() - 20 + 24) as u16;
            b[2..4].copy_from_slice(&len.to_be_bytes());
            let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes any key");
            mac.update(&b);
            let sum = mac.finalize().into_bytes();
            b.extend(A_MESSAGE_INTEGRITY.to_be_bytes());
            b.extend(20u16.to_be_bytes());
            b.extend(sum);
        }
        let len = (b.len() - 20) as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
        b
    }

    /// A whole STUN message, or None.
    pub fn decode(b: &[u8]) -> Option<Msg> {
        if b.len() < 20 || b[0] & 0xC0 != 0 || b[4..8] != MAGIC {
            return None;
        }
        let len = u16::from_be_bytes([b[2], b[3]]) as usize;
        if !len.is_multiple_of(4) || b.len() != 20 + len {
            return None;
        }
        let (method, class) = split_type(u16::from_be_bytes([b[0], b[1]]));
        let mut m = Msg::new(method, class, b[8..20].try_into().ok()?);
        let mut rest = &b[20..];
        while !rest.is_empty() {
            let kind = u16::from_be_bytes([*rest.first()?, *rest.get(1)?]);
            let n = u16::from_be_bytes([*rest.get(2)?, *rest.get(3)?]) as usize;
            m.attrs.push((kind, rest.get(4..4 + n)?.to_vec()));
            rest = rest.get(4 + pad4(n)..)?;
        }
        Some(m)
    }
}

/// The key of the long-term credential: MD5("username:realm:password").
pub(crate) fn long_term_key(username: &str, realm: &[u8], password: &str) -> [u8; 16] {
    let mut h = Md5::new();
    h.update(username.as_bytes());
    h.update(b":");
    h.update(realm);
    h.update(b":");
    h.update(password.as_bytes());
    h.finalize().into()
}

/// Whether the message `raw` carries a MESSAGE-INTEGRITY that `key` made. Attributes after it
/// (FINGERPRINT) are left out of the check, as the RFC says.
pub(crate) fn integrity_ok(raw: &[u8], key: &[u8]) -> bool {
    if Msg::decode(raw).is_none() {
        return false;
    }
    let mut at = 20;
    while at + 4 <= raw.len() {
        let kind = u16::from_be_bytes([raw[at], raw[at + 1]]);
        let n = u16::from_be_bytes([raw[at + 2], raw[at + 3]]) as usize;
        if kind == A_MESSAGE_INTEGRITY {
            if n != 20 || at + 24 > raw.len() {
                return false;
            }
            let mut head = raw[..at].to_vec();
            head[2..4].copy_from_slice(&((at + 24 - 20) as u16).to_be_bytes());
            let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes any key");
            mac.update(&head);
            return mac.verify_slice(&raw[at + 4..at + 24]).is_ok();
        }
        at += 4 + pad4(n);
    }
    false
}

pub(crate) fn encode_xor_addr(a: SocketAddr, id: &[u8; 12]) -> Vec<u8> {
    let port = a.port() ^ 0x2112;
    match a.ip() {
        IpAddr::V4(ip) => {
            let mut v = vec![0, 1];
            v.extend(port.to_be_bytes());
            v.extend(ip.octets().iter().zip(MAGIC).map(|(x, m)| x ^ m));
            v
        }
        IpAddr::V6(ip) => {
            let mut v = vec![0, 2];
            v.extend(port.to_be_bytes());
            let mask: Vec<u8> = MAGIC.iter().chain(id.iter()).copied().collect();
            v.extend(ip.octets().iter().zip(mask).map(|(x, m)| x ^ m));
            v
        }
    }
}

pub(crate) fn decode_xor_addr(v: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    let port = u16::from_be_bytes([*v.get(2)?, *v.get(3)?]) ^ 0x2112;
    match v.get(1)? {
        1 if v.len() == 8 => {
            let o: [u8; 4] = std::array::from_fn(|i| v[4 + i] ^ MAGIC[i]);
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(o)), port))
        }
        2 if v.len() == 20 => {
            let mask: Vec<u8> = MAGIC.iter().chain(id.iter()).copied().collect();
            let o: [u8; 16] = std::array::from_fn(|i| v[4 + i] ^ mask[i]);
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), port))
        }
        _ => None,
    }
}

pub(crate) fn error_attr(code: u16, reason: &str) -> Vec<u8> {
    let mut v = vec![0, 0, (code / 100) as u8, (code % 100) as u8];
    v.extend(reason.as_bytes());
    v
}

/// A ChannelData message; over TCP and TLS it is padded to a multiple of 4 bytes.
pub(crate) fn channel_data(channel: u16, data: &[u8], padded: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + pad4(data.len()));
    b.extend(channel.to_be_bytes());
    b.extend((data.len() as u16).to_be_bytes());
    b.extend(data);
    if padded {
        b.resize(pad4(b.len()), 0);
    }
    b
}

/// The channel and data of a ChannelData message (padding after the data is ignored).
pub(crate) fn parse_channel_data(b: &[u8]) -> Option<(u16, &[u8])> {
    let channel = u16::from_be_bytes([*b.first()?, *b.get(1)?]);
    if !CHANNELS.contains(&channel) {
        return None;
    }
    let n = u16::from_be_bytes([*b.get(2)?, *b.get(3)?]) as usize;
    Some((channel, b.get(4..4 + n)?))
}

/// Bytes read from a stream (TCP or TLS) cut into whole messages: a STUN message is 20 bytes
/// and the length of its header; a ChannelData is 4 and its length, padded to 4.
#[derive(Default)]
pub(crate) struct Framer {
    buf: Vec<u8>,
}

impl Framer {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next whole message; Err when the stream carries something else (it is closed).
    pub fn next(&mut self) -> Result<Option<Vec<u8>>, ()> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
        let whole = match self.buf[0] >> 6 {
            0 if len.is_multiple_of(4) => 20 + len,
            1 => 4 + pad4(len),
            _ => return Err(()),
        };
        // A STUN message carries the magic cookie: anything else (TLS bytes on a TCP port)
        // is not waited for.
        if whole > MAX_FRAME || (self.buf[0] >> 6 == 0 && self.buf.len() >= 8 && self.buf[4..8] != MAGIC) {
            return Err(());
        }
        if self.buf.len() < whole {
            return Ok(None);
        }
        let rest = self.buf.split_off(whole);
        Ok(Some(std::mem::replace(&mut self.buf, rest)))
    }
}

// ---------------------------------------------------------------------------------------------
// The server's list

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Transport {
    Udp,
    Tcp,
    Tls,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Udp => "udp",
            Transport::Tcp => "tcp",
            Transport::Tls => "tls",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TurnUrl {
    pub transport: Transport,
    pub host: String,
    pub port: u16,
}

/// `turn:host[:port][?transport=udp|tcp]` and `turns:host[:port][?transport=tcp]` (TLS);
/// hosts may be names, IPv4 or `[IPv6]`. Anything else (`stun:`, DTLS) is None.
pub(crate) fn parse_url(u: &str) -> Option<TurnUrl> {
    let (secure, rest) = if let Some(r) = u.strip_prefix("turns:") {
        (true, r)
    } else {
        (false, u.strip_prefix("turn:")?)
    };
    let (hostport, query) = rest.split_once('?').unwrap_or((rest, ""));
    let transport = query.split('&').find_map(|p| p.strip_prefix("transport=")).unwrap_or(if secure { "tcp" } else { "udp" });
    let transport = match (secure, transport) {
        (false, "udp") => Transport::Udp,
        (false, "tcp") => Transport::Tcp,
        (true, "tcp") => Transport::Tls,
        _ => return None,
    };
    let default_port = if secure { 5349 } else { 3478 };
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        (h.parse::<Ipv6Addr>().ok()?.to_string(), port)
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (hostport.to_string(), default_port),
        }
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    Some(TurnUrl { transport, host, port })
}

/// A TURN server of the list, with its credential.
#[derive(Clone, PartialEq)]
pub(crate) struct TurnServer {
    pub url: TurnUrl,
    pub username: String,
    pub credential: String,
}

impl std::fmt::Debug for TurnServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the credential, nor the username (it names an expiry the server chose).
        f.debug_struct("TurnServer").field("url", &self.url).finish_non_exhaustive()
    }
}

/// The TURN servers of the list (`GET /v1/calls/ice`) that come with a credential, at most one
/// per transport, in the order they are tried: UDP, TCP, TLS.
pub(crate) fn turn_servers(ice_servers: &serde_json::Value) -> Vec<TurnServer> {
    let mut out: Vec<TurnServer> = Vec::new();
    for server in ice_servers["ice_servers"].as_array().into_iter().flatten() {
        let (Some(username), Some(credential)) = (server["username"].as_str(), server["credential"].as_str()) else { continue };
        if username.is_empty() || credential.is_empty() {
            continue;
        }
        let urls: Vec<&str> = match &server["urls"] {
            serde_json::Value::String(u) => vec![u.as_str()],
            serde_json::Value::Array(a) => a.iter().filter_map(|u| u.as_str()).collect(),
            _ => vec![],
        };
        for url in urls.into_iter().filter_map(parse_url) {
            if !out.iter().any(|s| s.url.transport == url.transport) {
                out.push(TurnServer { url, username: username.into(), credential: credential.into() });
            }
        }
    }
    out.sort_by_key(|s| s.url.transport);
    out
}

/// When to refresh an allocation granted for `lifetime`: a minute before it ends, or halfway
/// through a short one.
pub(crate) fn refresh_after(lifetime: Duration) -> Duration {
    if lifetime > Duration::from_secs(120) {
        lifetime - Duration::from_secs(60)
    } else {
        (lifetime / 2).max(Duration::from_secs(1))
    }
}

/// The certificate authorities `turns:` servers are checked against (the same list chat-core's
/// HTTPS and WebSocket clients trust).
pub(crate) fn default_roots() -> Arc<rustls::RootCertStore> {
    static ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    ROOTS.get_or_init(|| Arc::new(rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() })).clone()
}

/// rustls with ring, as chat-core's HTTP client (reqwest) builds it. rustls 0.23.48 marks this
/// deprecated for its lack of post-quantum key exchange, which only aws-lc-rs offers; enabling
/// that in rustls here would give the whole tree two providers. The media of a call is
/// end-to-end encrypted by DTLS-SRTP inside this anyway; TLS only gets it past firewalls.
#[allow(deprecated)]
pub(crate) fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

// ---------------------------------------------------------------------------------------------
// The connection to the TURN server

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// What we send to the TURN server on. What comes back is read by a task of its own (see
/// [`connect`]) and arrives as whole messages.
enum Writer {
    Udp(Arc<UdpSocket>),
    Stream(WriteHalf<Box<dyn Io>>),
}

impl Writer {
    fn stream(&self) -> bool {
        matches!(self, Writer::Stream(_))
    }

    async fn send(&mut self, b: &[u8]) -> std::io::Result<()> {
        match self {
            Writer::Udp(s) => s.send(b).await.map(|_| ()),
            Writer::Stream(w) => {
                // A server that stops reading must not stall the call.
                tokio::time::timeout(Duration::from_secs(2), async {
                    w.write_all(b).await?;
                    w.flush().await
                })
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the TURN server does not read"))?
            }
        }
    }
}

struct Conn {
    writer: Writer,
    /// Whole messages from the server; closed when the connection is.
    frames: mpsc::Receiver<Vec<u8>>,
    reader: tokio::task::JoinHandle<()>,
    /// Our address on the connection to the server.
    local: SocketAddr,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn resolve(url: &TurnUrl) -> Result<SocketAddr, String> {
    let found: Vec<SocketAddr> = tokio::net::lookup_host((url.host.as_str(), url.port)).await.map_err(|e| format!("the TURN server's name: {e}"))?.collect();
    found.iter().find(|a| a.is_ipv4()).or(found.first()).copied().ok_or_else(|| "the TURN server's name has no address".into())
}

async fn connect(url: &TurnUrl, roots: Arc<rustls::RootCertStore>) -> Result<Conn, String> {
    let server = resolve(url).await?;
    let (tx, frames) = mpsc::channel(MAX_QUEUED);
    if url.transport == Transport::Udp {
        let unspecified: IpAddr = if server.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
        let socket = UdpSocket::bind((unspecified, 0)).await.map_err(|e| e.to_string())?;
        // Connected: the system drops datagrams from anyone but the server.
        socket.connect(server).await.map_err(|e| e.to_string())?;
        let local = socket.local_addr().map_err(|e| e.to_string())?;
        let socket = Arc::new(socket);
        let reading = socket.clone();
        let reader = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                match reading.recv(&mut buf).await {
                    Ok(n) => {
                        if tx.try_send(buf[..n].to_vec()).is_err() && tx.is_closed() {
                            return;
                        }
                    }
                    // An ICMP "unreachable" (Windows reports it on the next receive): keep going,
                    // the request timers decide.
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        });
        return Ok(Conn { writer: Writer::Udp(socket), frames, reader, local });
    }
    let tcp = TcpStream::connect(server).await.map_err(|e| format!("TCP to the TURN server: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let local = tcp.local_addr().map_err(|e| e.to_string())?;
    let io: Box<dyn Io> = if url.transport == Transport::Tls {
        let config = rustls::ClientConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(url.host.clone()).map_err(|e| format!("the TURN server's name: {e}"))?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(|e| format!("TLS to the TURN server: {e}"))?;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let (mut read, write) = tokio::io::split(io);
    let reader = tokio::spawn(async move {
        let mut framer = Framer::default();
        let mut buf = vec![0u8; 16384];
        loop {
            loop {
                match framer.next() {
                    Ok(Some(frame)) => {
                        if tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(()) => return,
                }
            }
            match read.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => framer.push(&buf[..n]),
            }
        }
    });
    Ok(Conn { writer: Writer::Stream(write), frames, reader, local })
}

/// Sends `req` and waits for its response (sent again over UDP until `MAX_SENDS`). Other
/// messages that arrive meanwhile are dropped: during the allocation nothing else is expected.
async fn transact(conn: &mut Conn, req: &[u8], id: [u8; 12]) -> Result<(Msg, Vec<u8>), String> {
    let mut rto = RTO;
    let mut sends = 1;
    conn.writer.send(req).await.map_err(|e| e.to_string())?;
    let mut again = tokio::time::Instant::now() + if conn.writer.stream() { STREAM_TIMEOUT } else { rto };
    loop {
        tokio::select! {
            got = conn.frames.recv() => {
                let raw = got.ok_or("the TURN server closed the connection")?;
                if let Some(m) = Msg::decode(&raw) {
                    if m.id == id && (m.class == SUCCESS || m.class == ERROR) {
                        return Ok((m, raw));
                    }
                }
            }
            _ = tokio::time::sleep_until(again) => {
                if conn.writer.stream() || sends >= MAX_SENDS {
                    return Err("the TURN server did not answer".into());
                }
                conn.writer.send(req).await.map_err(|e| e.to_string())?;
                sends += 1;
                rto *= 2;
                again = tokio::time::Instant::now() + rto;
            }
        }
    }
}

/// The long-term credential once the server named its realm and nonce.
struct Auth {
    username: String,
    password: String,
    realm: Vec<u8>,
    nonce: Vec<u8>,
    key: [u8; 16],
}

impl Auth {
    /// `m` with USERNAME, REALM, NONCE and MESSAGE-INTEGRITY.
    fn sign(&self, m: &Msg) -> Vec<u8> {
        let m = m.clone().with(A_USERNAME, self.username.as_bytes()).with(A_REALM, self.realm.clone()).with(A_NONCE, self.nonce.clone());
        m.encode(Some(&self.key))
    }

    /// A 401 or 438 that names a (new) nonce: take it and say whether to try again.
    fn renew(&mut self, err: &Msg) -> bool {
        let Some(nonce) = err.attr(A_NONCE) else { return false };
        if let Some(realm) = err.attr(A_REALM) {
            if realm != self.realm {
                self.realm = realm.to_vec();
                self.key = long_term_key(&self.username, &self.realm, &self.password);
            }
        }
        self.nonce = nonce.to_vec();
        true
    }
}

/// Sends `m` signed; on a 438 (or a 401 with a new nonce) once more with the new nonce. Only
/// responses whose integrity checks out are returned; an error response is returned as it is.
async fn signed_transact(conn: &mut Conn, auth: &mut Auth, m: &Msg) -> Result<Msg, String> {
    let mut m = m.clone();
    for attempt in 0..2 {
        let (resp, raw) = transact(conn, &auth.sign(&m), m.id).await?;
        if resp.class == SUCCESS {
            if !integrity_ok(&raw, &auth.key) {
                return Err("a response of the TURN server failed its integrity check".into());
            }
            return Ok(resp);
        }
        if attempt == 0 && matches!(resp.error_code(), Some(401 | 438)) && auth.renew(&resp) {
            m.id = rand::random();
            continue;
        }
        return Ok(resp);
    }
    Err("the TURN server refused the credential".into())
}

/// A relayed address on a TURN server, while the call lasts.
pub(crate) struct Relay {
    /// The relayed address: the candidate the other side sends to.
    pub addr: SocketAddr,
    /// Our address on the connection to the TURN server.
    pub local: SocketAddr,
    pub transport: Transport,
    /// Packets for a peer (its address, the bytes). Dropping the relay releases the
    /// allocation.
    pub tx: mpsc::Sender<(SocketAddr, Vec<u8>)>,
    /// Packets from peers we sent to.
    pub rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
}

/// Connects to `server` and allocates a relayed address. The client then runs on its own task
/// until the returned relay is dropped.
pub(crate) async fn allocate(server: &TurnServer, roots: Arc<rustls::RootCertStore>) -> Result<Relay, String> {
    let mut conn = connect(&server.url, roots).await?;
    let allocate = Msg::request(ALLOCATE).with(A_REQUESTED_TRANSPORT, [17u8, 0, 0, 0]).with(A_LIFETIME, LIFETIME.to_be_bytes());
    // First without the credential, for the realm and the nonce.
    let (first, _) = transact(&mut conn, &allocate.encode(None), allocate.id).await?;
    if first.class != ERROR || first.error_code() != Some(401) {
        // A server that allocates without authentication cannot be checked: not used.
        return Err(format!("the TURN server did not ask for the credential ({:?})", first.error_code()));
    }
    let (Some(realm), Some(nonce)) = (first.attr(A_REALM), first.attr(A_NONCE)) else {
        return Err("the TURN server sent no realm or nonce".into());
    };
    let mut auth = Auth { username: server.username.clone(), password: server.credential.clone(), realm: realm.to_vec(), nonce: nonce.to_vec(), key: long_term_key(&server.username, realm, &server.credential) };
    let mut req = allocate.clone();
    req.id = rand::random();
    let resp = signed_transact(&mut conn, &mut auth, &req).await?;
    if resp.class != SUCCESS {
        return Err(match resp.error_code() {
            Some(401) => "the TURN server refused the credential".into(),
            code => format!("the TURN server refused the allocation ({code:?})"),
        });
    }
    let addr = resp.addr(A_XOR_RELAYED_ADDRESS).filter(|a| !a.ip().is_unspecified() && a.port() != 0).ok_or("the TURN server gave no relayed address")?;
    let lifetime = Duration::from_secs(resp.lifetime().unwrap_or(LIFETIME) as u64);
    let (to_peer, from_call) = mpsc::channel(MAX_QUEUED);
    let (to_call, from_peer) = mpsc::channel(MAX_QUEUED);
    let local = conn.local;
    let now = Instant::now();
    let client = Client { conn, auth, peers: Peers::default(), pending: HashMap::new(), refresh_at: now + refresh_after(lifetime), expires: now + lifetime };
    tokio::spawn(client.run(from_call, to_call));
    Ok(Relay { addr, local, transport: server.url.transport, tx: to_peer, rx: from_peer })
}

/// Tries the servers (UDP, then TCP, then TLS, each `STAGGER` after the previous one started)
/// for at most `budget`: the first relay allocated, or None. Allocations that succeed after the
/// first are released at once.
pub(crate) async fn gather(servers: Vec<TurnServer>, budget: Duration, roots: Arc<rustls::RootCertStore>) -> Option<Relay> {
    if servers.is_empty() {
        return None;
    }
    let (tx, mut rx) = mpsc::channel::<Result<Relay, String>>(servers.len());
    let n = servers.len();
    for (i, server) in servers.into_iter().enumerate() {
        let (tx, roots) = (tx.clone(), roots.clone());
        let delay = STAGGER * i as u32;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if tx.is_closed() {
                return;
            }
            let got = match tokio::time::timeout(budget.saturating_sub(delay) + Duration::from_millis(100), allocate(&server, roots)).await {
                Ok(got) => got,
                Err(_) => Err("the TURN server did not answer in time".into()),
            };
            if let Err(e) = &got {
                log::debug!("call: no relay over {}: {e}", server.url.transport.name());
            }
            // Once a relay was chosen nobody receives: the relay is dropped here, released.
            let _ = tx.send(got).await;
        });
    }
    drop(tx);
    let found = tokio::time::timeout(budget, async {
        for _ in 0..n {
            match rx.recv().await {
                Some(Ok(relay)) => return Some(relay),
                Some(Err(_)) => {}
                None => break,
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    if let Some(r) = &found {
        log::debug!("call: relayed address over {}", r.transport.name());
    }
    found
}

// ---------------------------------------------------------------------------------------------
// The running client

/// The peers ICE sends to through the relay, and their channels.
#[derive(Default)]
pub(crate) struct Peers {
    by_addr: HashMap<SocketAddr, Peer>,
    by_channel: HashMap<u16, SocketAddr>,
}

struct Peer {
    channel: u16,
    /// The channel (and the permission) is in place.
    bound: bool,
    /// A ChannelBind for it waits for its answer.
    asking: bool,
    /// When it was last bound.
    bound_at: Option<Instant>,
    /// A ChannelBind failed: not asked again before this.
    retry_at: Option<Instant>,
    waiting: VecDeque<Vec<u8>>,
}

impl Peers {
    /// The peer's entry, made (with the next free channel) when there is room.
    fn entry(&mut self, peer: SocketAddr) -> Option<&mut Peer> {
        if !self.by_addr.contains_key(&peer) {
            if self.by_addr.len() >= MAX_PEERS {
                return None;
            }
            let channel = *CHANNELS.start() + self.by_addr.len() as u16;
            self.by_channel.insert(channel, peer);
            self.by_addr.insert(peer, Peer { channel, bound: false, asking: false, bound_at: None, retry_at: None, waiting: VecDeque::new() });
        }
        self.by_addr.get_mut(&peer)
    }

    /// The peer of a bound channel.
    pub fn of_channel(&self, channel: u16) -> Option<SocketAddr> {
        let peer = *self.by_channel.get(&channel)?;
        self.by_addr[&peer].bound.then_some(peer)
    }

    /// Whether data from `peer` (a Data indication) is taken: only from an address we hold a
    /// permission for, which is the IP address of a bound peer.
    pub fn permitted(&self, peer: SocketAddr) -> bool {
        self.by_addr.iter().any(|(a, p)| p.bound && a.ip() == peer.ip())
    }

    fn bound(&mut self, peer: SocketAddr, now: Instant) -> Vec<Vec<u8>> {
        match self.by_addr.get_mut(&peer) {
            Some(p) => {
                p.bound = true;
                p.asking = false;
                p.bound_at = Some(now);
                p.retry_at = None;
                p.waiting.drain(..).collect()
            }
            None => vec![],
        }
    }

    fn refused(&mut self, peer: SocketAddr, now: Instant) {
        if let Some(p) = self.by_addr.get_mut(&peer) {
            p.asking = false;
            p.waiting.clear();
            p.retry_at = Some(now + Duration::from_secs(5));
        }
    }
}

enum Purpose {
    Refresh,
    Bind(SocketAddr),
}

struct Pending {
    purpose: Purpose,
    /// Unsigned: it is signed again when sent with a new nonce.
    msg: Msg,
    sent: Vec<u8>,
    sends: u32,
    next: Instant,
    rto: Duration,
    /// Sent again once already after a 438 or 401.
    renewed: bool,
}

struct Client {
    conn: Conn,
    auth: Auth,
    peers: Peers,
    pending: HashMap<[u8; 12], Pending>,
    refresh_at: Instant,
    expires: Instant,
}

impl Client {
    async fn run(mut self, mut from_call: mpsc::Receiver<(SocketAddr, Vec<u8>)>, to_call: mpsc::Sender<(SocketAddr, Vec<u8>)>) {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                got = self.conn.frames.recv() => match got {
                    Some(raw) => self.on_message(&raw, &to_call).await,
                    None => {
                        log::debug!("call: the connection to the TURN server was lost");
                        return;
                    }
                },
                pkt = from_call.recv() => match pkt {
                    Some((peer, data)) => self.send_to(peer, data).await,
                    None => {
                        self.release().await;
                        return;
                    }
                },
                _ = tick.tick() => {
                    if Instant::now() >= self.expires {
                        log::debug!("call: the relayed address expired");
                        return;
                    }
                    if self.on_timer().await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn request(&mut self, purpose: Purpose, msg: Msg) -> std::io::Result<()> {
        let sent = self.auth.sign(&msg);
        self.conn.writer.send(&sent).await?;
        let rto = if self.conn.writer.stream() { STREAM_TIMEOUT } else { RTO };
        self.pending.insert(msg.id, Pending { purpose, msg, sent, sends: 1, next: Instant::now() + rto, rto, renewed: false });
        Ok(())
    }

    async fn send_to(&mut self, peer: SocketAddr, data: Vec<u8>) {
        let now = Instant::now();
        let stream = self.conn.writer.stream();
        let Some(p) = self.peers.entry(peer) else { return };
        if p.bound {
            let frame = channel_data(p.channel, &data, stream);
            let _ = self.conn.writer.send(&frame).await;
            return;
        }
        if p.retry_at.is_some_and(|t| now < t) {
            return;
        }
        if p.waiting.len() < MAX_WAITING {
            p.waiting.push_back(data);
        }
        if !p.asking {
            p.asking = true;
            let channel = p.channel;
            let _ = self.bind(peer, channel).await;
        }
    }

    async fn bind(&mut self, peer: SocketAddr, channel: u16) -> std::io::Result<()> {
        let m = Msg::request(CHANNEL_BIND);
        let id = m.id;
        let m = m.with(A_CHANNEL_NUMBER, [(channel >> 8) as u8, channel as u8, 0, 0]).with(A_XOR_PEER_ADDRESS, encode_xor_addr(peer, &id));
        self.request(Purpose::Bind(peer), m).await
    }

    async fn on_message(&mut self, raw: &[u8], to_call: &mpsc::Sender<(SocketAddr, Vec<u8>)>) {
        if raw.first().is_some_and(|b| b >> 6 == 1) {
            if let Some((channel, data)) = parse_channel_data(raw) {
                if let Some(peer) = self.peers.of_channel(channel) {
                    // A call that does not keep up loses packets, not the relay.
                    let _ = to_call.try_send((peer, data.to_vec()));
                }
            }
            return;
        }
        let Some(m) = Msg::decode(raw) else { return };
        if m.class == INDICATION && m.method == DATA {
            if let (Some(peer), Some(data)) = (m.addr(A_XOR_PEER_ADDRESS), m.attr(A_DATA)) {
                if self.peers.permitted(peer) {
                    let _ = to_call.try_send((peer, data.to_vec()));
                }
            }
            return;
        }
        if m.class != SUCCESS && m.class != ERROR {
            return;
        }
        if m.class == SUCCESS && !integrity_ok(raw, &self.auth.key) {
            // Not from the server we share the key with: as if nothing came.
            return;
        }
        let Some(p) = self.pending.remove(&m.id) else { return };
        let now = Instant::now();
        if m.class == ERROR {
            if !p.renewed && matches!(m.error_code(), Some(401 | 438)) && self.auth.renew(&m) {
                let mut msg = p.msg;
                msg.id = rand::random();
                if let Purpose::Bind(peer) = p.purpose {
                    // The peer address is XOR-ed with the transaction id.
                    msg.attrs.retain(|(k, _)| *k != A_XOR_PEER_ADDRESS);
                    msg.attrs.push((A_XOR_PEER_ADDRESS, encode_xor_addr(peer, &msg.id)));
                }
                let sent = self.auth.sign(&msg);
                if self.conn.writer.send(&sent).await.is_ok() {
                    let rto = if self.conn.writer.stream() { STREAM_TIMEOUT } else { RTO };
                    self.pending.insert(msg.id, Pending { purpose: p.purpose, msg, sent, sends: 1, next: now + rto, rto, renewed: true });
                }
                return;
            }
            log::debug!("call: the TURN server answered {:?}", m.error_code());
            if let Purpose::Bind(peer) = p.purpose {
                self.peers.refused(peer, now);
            }
            return;
        }
        match p.purpose {
            Purpose::Refresh => {
                let lifetime = Duration::from_secs(m.lifetime().unwrap_or(LIFETIME) as u64);
                self.expires = now + lifetime;
                self.refresh_at = now + refresh_after(lifetime);
            }
            Purpose::Bind(peer) => {
                let channel = self.peers.by_addr.get(&peer).map(|p| p.channel);
                let stream = self.conn.writer.stream();
                for data in self.peers.bound(peer, now) {
                    if let Some(channel) = channel {
                        let _ = self.conn.writer.send(&channel_data(channel, &data, stream)).await;
                    }
                }
            }
        }
    }

    async fn on_timer(&mut self) -> std::io::Result<()> {
        let now = Instant::now();
        // Requests without an answer: sent again (UDP) or given up.
        let due: Vec<[u8; 12]> = self.pending.iter().filter(|(_, p)| now >= p.next).map(|(id, _)| *id).collect();
        for id in due {
            let stream = self.conn.writer.stream();
            let p = self.pending.get_mut(&id).expect("listed");
            if stream || p.sends >= MAX_SENDS {
                let p = self.pending.remove(&id).expect("listed");
                if let Purpose::Bind(peer) = p.purpose {
                    self.peers.refused(peer, now);
                }
                continue;
            }
            p.sends += 1;
            p.rto *= 2;
            p.next = now + p.rto;
            let sent = p.sent.clone();
            self.conn.writer.send(&sent).await?;
        }
        if now >= self.refresh_at && !self.pending.values().any(|p| matches!(p.purpose, Purpose::Refresh)) {
            // Asked again in 30 s if this one gets no answer; a success sets the next time.
            self.refresh_at = now + Duration::from_secs(30);
            self.request(Purpose::Refresh, Msg::request(REFRESH).with(A_LIFETIME, LIFETIME.to_be_bytes())).await?;
        }
        let stale: Vec<(SocketAddr, u16)> = self.peers.by_addr.iter().filter(|(_, p)| p.bound && !p.asking && p.bound_at.is_some_and(|t| now.duration_since(t) >= CHANNEL_REFRESH)).map(|(a, p)| (*a, p.channel)).collect();
        for (peer, channel) in stale {
            if let Some(p) = self.peers.by_addr.get_mut(&peer) {
                p.asking = true;
            }
            self.bind(peer, channel).await?;
        }
        Ok(())
    }

    /// Refresh with lifetime 0: the server frees the relayed address now rather than when it
    /// expires.
    async fn release(&mut self) {
        let msg = Msg::request(REFRESH).with(A_LIFETIME, 0u32.to_be_bytes());
        self.pending.clear();
        let done = tokio::time::timeout(RELEASE_TIMEOUT, signed_transact(&mut self.conn, &mut self.auth, &msg)).await;
        log::debug!("call: relayed address released: {}", matches!(done, Ok(Ok(ref m)) if m.class == SUCCESS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_relay::TestRelay;
    use serde_json::json;

    #[test]
    fn messages_round_trip() {
        let id = [9u8; 12];
        let v4: SocketAddr = "203.0.113.9:40000".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::7]:3478".parse().unwrap();
        let m = Msg::new(CHANNEL_BIND, REQUEST, id)
            .with(A_USERNAME, b"abc".to_vec()) // 3 bytes: padded to 4
            .with(A_XOR_PEER_ADDRESS, encode_xor_addr(v4, &id))
            .with(A_XOR_RELAYED_ADDRESS, encode_xor_addr(v6, &id))
            .with(A_ERROR_CODE, error_attr(438, "Stale Nonce"));
        let raw = m.encode(None);
        assert_eq!(raw.len() % 4, 0);
        assert_eq!(&raw[..2], &[0x00, 0x09]);
        let back = Msg::decode(&raw).unwrap();
        assert_eq!(back, m);
        assert_eq!(back.addr(A_XOR_PEER_ADDRESS), Some(v4));
        assert_eq!(back.addr(A_XOR_RELAYED_ADDRESS), Some(v6));
        assert_eq!(back.error_code(), Some(438));
        // The class and method bits are interleaved in the type.
        assert_eq!(msg_type(ALLOCATE, ERROR), 0x0113);
        assert_eq!(msg_type(DATA, INDICATION), 0x0017);
        assert_eq!(split_type(0x0113), (ALLOCATE, ERROR));
        assert_eq!(split_type(msg_type(0x0ABC, SUCCESS)), (0x0ABC, SUCCESS));
        // Cut short, a bad length, not STUN.
        assert!(Msg::decode(&raw[..raw.len() - 1]).is_none());
        assert!(Msg::decode(&raw[..raw.len() - 4]).is_none());
        let mut bad = raw.clone();
        bad[0] = 0x40;
        assert!(Msg::decode(&bad).is_none());
        let mut bad = raw.clone();
        bad[3] = bad[3].wrapping_add(4);
        assert!(Msg::decode(&bad).is_none());
    }

    #[test]
    fn integrity() {
        // MD5("user:realm:pass").
        let key = long_term_key("user", b"realm", "pass");
        let mut h = Md5::new();
        h.update(b"user:realm:pass");
        assert_eq!(key, <[u8; 16]>::from(h.finalize()));
        let m = Msg::request(ALLOCATE).with(A_REQUESTED_TRANSPORT, [17u8, 0, 0, 0]).with(A_USERNAME, b"user".to_vec());
        let raw = m.encode(Some(&key));
        assert!(integrity_ok(&raw, &key));
        assert!(!integrity_ok(&raw, &long_term_key("user", b"realm", "other")), "another password");
        let mut tampered = raw.clone();
        tampered[25] ^= 1;
        assert!(!integrity_ok(&tampered, &key), "a byte changed");
        assert!(!integrity_ok(&m.encode(None), &key), "no integrity at all");
        // A FINGERPRINT after it is left out of the check.
        let mut with_fp = raw.clone();
        with_fp.extend([0x80, 0x28, 0, 4, 1, 2, 3, 4]);
        let len = (with_fp.len() - 20) as u16;
        with_fp[2..4].copy_from_slice(&len.to_be_bytes());
        assert!(integrity_ok(&with_fp, &key));
    }

    #[test]
    fn channel_data_and_stream_framing() {
        let cd = channel_data(0x4001, &[1, 2, 3, 4, 5], true);
        assert_eq!(cd.len(), 12, "padded over a stream");
        assert_eq!(parse_channel_data(&cd), Some((0x4001, &[1u8, 2, 3, 4, 5][..])));
        assert_eq!(channel_data(0x4001, &[1, 2, 3, 4, 5], false).len(), 9, "not over UDP");
        assert!(parse_channel_data(&channel_data(0x3FFF, &[1], false)).is_none(), "not a channel number");
        assert!(parse_channel_data(&[0x40, 0x01, 0, 9, 1]).is_none(), "cut short");

        let stun = Msg::request(REFRESH).with(A_LIFETIME, 600u32.to_be_bytes()).encode(Some(&[1; 16]));
        let mut wire = stun.clone();
        wire.extend(&cd);
        wire.extend(&stun);
        let mut f = Framer::default();
        let mut got = Vec::new();
        // Byte by byte: a message comes out only once whole.
        for b in &wire {
            f.push(&[*b]);
            while let Some(m) = f.next().unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got, vec![stun.clone(), cd.clone(), stun.clone()]);
        // All at once.
        f.push(&wire);
        assert_eq!((f.next().unwrap(), f.next().unwrap(), f.next().unwrap(), f.next().unwrap()), (Some(stun.clone()), Some(cd), Some(stun), None));
        // Something else (TLS bytes on a TCP port, an HTTP answer) closes the stream.
        f.push(&[0x16, 0x03, 0x01, 0x00, 0xF4, 0x01, 0x00, 0x00]);
        assert!(f.next().is_err(), "a TLS ClientHello");
        let mut f = Framer::default();
        f.push(&[0x80, 0, 0, 0]);
        assert!(f.next().is_err());
    }

    #[test]
    fn urls_of_the_list() {
        let u = |s: &str| parse_url(s).map(|u| (u.transport, u.host, u.port));
        assert_eq!(u("turn:turn.example.org:3478"), Some((Transport::Udp, "turn.example.org".into(), 3478)));
        assert_eq!(u("turn:turn.example.org"), Some((Transport::Udp, "turn.example.org".into(), 3478)));
        assert_eq!(u("turn:turn.example.org:3478?transport=udp"), Some((Transport::Udp, "turn.example.org".into(), 3478)));
        assert_eq!(u("turn:turn.example.org:3478?transport=tcp"), Some((Transport::Tcp, "turn.example.org".into(), 3478)));
        assert_eq!(u("turns:turn.example.org:443?transport=tcp"), Some((Transport::Tls, "turn.example.org".into(), 443)));
        assert_eq!(u("turns:turn.example.org"), Some((Transport::Tls, "turn.example.org".into(), 5349)));
        assert_eq!(u("turn:203.0.113.4:3479"), Some((Transport::Udp, "203.0.113.4".into(), 3479)));
        assert_eq!(u("turn:[2001:db8::1]:3478?transport=tcp"), Some((Transport::Tcp, "2001:db8::1".into(), 3478)));
        assert_eq!(u("turn:[2001:db8::1]"), Some((Transport::Udp, "2001:db8::1".into(), 3478)));
        for bad in ["stun:stun.example.org:3478", "turns:x:443?transport=udp", "turn:x:3478?transport=sctp", "turn:", "turn::3478", "turn:x:port", "turn:2001:db8::1", "turn:[nonsense]:1", "turn:x:0"] {
            assert_eq!(parse_url(bad), None, "{bad}");
        }
        let list = json!({"ice_servers": [
            {"urls": ["stun:stun.example.org:3478"]},
            {"urls": ["turns:t.example.org:443?transport=tcp", "turn:t.example.org:3478?transport=tcp", "turn:t.example.org:3478?transport=udp", "turn:u.example.org"], "username": "1700000000:abc", "credential": "secret"},
            {"urls": ["turn:no-credential.example.org"]}]});
        let servers = turn_servers(&list);
        assert_eq!(servers.iter().map(|s| (s.url.transport, s.url.host.as_str())).collect::<Vec<_>>(), vec![(Transport::Udp, "t.example.org"), (Transport::Tcp, "t.example.org"), (Transport::Tls, "t.example.org")]);
        assert_eq!(servers[0].credential, "secret");
        let shown = format!("{:?}", servers[0]);
        assert!(!shown.contains("secret") && !shown.contains("1700000000"), "never the credential: {shown}");
        assert!(turn_servers(&json!({"ice_servers": [{"urls": "turn:x", "username": "", "credential": ""}]})).is_empty());
        assert!(turn_servers(&json!({})).is_empty());
    }

    #[test]
    fn refresh_timing() {
        assert_eq!(refresh_after(Duration::from_secs(600)), Duration::from_secs(540));
        assert_eq!(refresh_after(Duration::from_secs(3600)), Duration::from_secs(3540));
        assert_eq!(refresh_after(Duration::from_secs(120)), Duration::from_secs(60));
        assert_eq!(refresh_after(Duration::from_secs(10)), Duration::from_secs(5));
        assert_eq!(refresh_after(Duration::ZERO), Duration::from_secs(1));
    }

    #[test]
    fn data_only_from_bound_peers() {
        let mut peers = Peers::default();
        let a: SocketAddr = "198.51.100.1:5000".parse().unwrap();
        let a_other_port: SocketAddr = "198.51.100.1:6000".parse().unwrap();
        let b: SocketAddr = "198.51.100.2:5000".parse().unwrap();
        let ch = peers.entry(a).unwrap().channel;
        peers.entry(a).unwrap().waiting.push_back(vec![1]);
        assert!(!peers.permitted(a), "not before the server confirmed the channel");
        assert_eq!(peers.of_channel(ch), None);
        assert_eq!(peers.bound(a, Instant::now()), vec![vec![1]], "what waited goes out");
        assert!(peers.permitted(a) && peers.permitted(a_other_port), "a permission is for the IP address");
        assert!(!peers.permitted(b));
        assert_eq!(peers.of_channel(ch), Some(a));
        assert_eq!(peers.of_channel(ch + 1), None);
        for i in 0..MAX_PEERS as u16 {
            peers.entry(SocketAddr::from(([10, 0, 0, 1], 1000 + i)));
        }
        assert!(peers.entry(SocketAddr::from(([10, 0, 0, 2], 1))).is_none(), "capped");
    }

    /// A plain UDP socket standing for the other side of the call.
    async fn peer() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a = s.local_addr().unwrap();
        (s, a)
    }

    async fn round_trip(relay: &mut Relay) {
        let (p, pa) = peer().await;
        relay.tx.send((pa, b"hello".to_vec())).await.unwrap();
        let mut buf = [0u8; 100];
        let (n, from) = tokio::time::timeout(Duration::from_secs(3), p.recv_from(&mut buf)).await.expect("the peer hears us").unwrap();
        assert_eq!((&buf[..n], from), (&b"hello"[..], relay.addr), "from the relayed address");
        p.send_to(b"hi back", relay.addr).await.unwrap();
        let (from, data) = tokio::time::timeout(Duration::from_secs(3), relay.rx.recv()).await.expect("we hear the peer").unwrap();
        assert_eq!((from, data.as_slice()), (pa, &b"hi back"[..]));
        // Many packets, in both directions (over a stream some come in one read).
        for i in 0..50u8 {
            relay.tx.send((pa, vec![i; 1 + i as usize])).await.unwrap();
        }
        for i in 0..50u8 {
            let (n, _) = tokio::time::timeout(Duration::from_secs(3), p.recv_from(&mut buf)).await.unwrap().unwrap();
            assert_eq!(&buf[..n], &vec![i; 1 + i as usize][..]);
        }
        for i in 0..50u8 {
            p.send_to(&vec![i; 1 + i as usize], relay.addr).await.unwrap();
        }
        for i in 0..50u8 {
            let (from, data) = tokio::time::timeout(Duration::from_secs(3), relay.rx.recv()).await.unwrap().unwrap();
            assert_eq!((from, data), (pa, vec![i; 1 + i as usize]));
        }
    }

    fn server(relay: &TestRelay, transport: Transport, password: &str) -> TurnServer {
        let port = if transport == Transport::Udp { relay.udp.port() } else { relay.tcp.port() };
        TurnServer { url: TurnUrl { transport, host: "127.0.0.1".into(), port }, username: "agent".into(), credential: password.into() }
    }

    #[tokio::test]
    async fn allocate_bind_and_release_over_udp_and_tcp() {
        let turn = TestRelay::start("agent", "secret").await;
        for transport in [Transport::Udp, Transport::Tcp] {
            let mut relay = allocate(&server(&turn, transport, "secret"), default_roots()).await.unwrap();
            assert_eq!(relay.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert_eq!(turn.active(), 1);
            round_trip(&mut relay).await;
            drop(relay);
            // Released: the server frees it at once.
            for _ in 0..50 {
                if turn.active() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(turn.active(), 0, "released over {transport:?}");
        }
        assert!(turn.relayed_packets() >= 2 * 102, "{}", turn.relayed_packets());
    }

    #[tokio::test]
    async fn refused_credential_and_stale_nonce() {
        let turn = TestRelay::start("agent", "secret").await;
        let started = Instant::now();
        let err = allocate(&server(&turn, Transport::Udp, "wrong"), default_roots()).await.err().unwrap();
        assert!(err.contains("refused the credential"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(500), "a refusal is quick");
        assert_eq!(turn.active(), 0);
        // gather: None, within its budget.
        assert!(gather(vec![server(&turn, Transport::Udp, "wrong"), server(&turn, Transport::Tcp, "wrong")], Duration::from_secs(1), default_roots()).await.is_none());
        // A stale nonce on the Allocate and on a later ChannelBind: taken, sent again.
        turn.stale_nonce_once();
        let mut relay = allocate(&server(&turn, Transport::Udp, "secret"), default_roots()).await.unwrap();
        turn.stale_nonce_once();
        round_trip(&mut relay).await;
    }

    #[tokio::test]
    async fn gather_prefers_udp_and_falls_back_to_tcp() {
        let turn = TestRelay::start("agent", "secret").await;
        let relay = gather(vec![server(&turn, Transport::Udp, "secret"), server(&turn, Transport::Tcp, "secret")], Duration::from_millis(1500), default_roots()).await.unwrap();
        assert_eq!(relay.transport, Transport::Udp);
        drop(relay);
        // UDP that never answers (a closed port eats datagrams): TCP after the stagger.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut udp = server(&turn, Transport::Udp, "secret");
        udp.url.port = silent.local_addr().unwrap().port();
        let started = Instant::now();
        let mut relay = gather(vec![udp, server(&turn, Transport::Tcp, "secret")], Duration::from_millis(1500), default_roots()).await.unwrap();
        assert_eq!(relay.transport, Transport::Tcp);
        assert!(started.elapsed() < Duration::from_millis(1000), "{:?}", started.elapsed());
        round_trip(&mut relay).await;
        // Nothing reachable: None after the budget, not later.
        let started = Instant::now();
        let mut dead = server(&turn, Transport::Udp, "secret");
        dead.url.port = silent.local_addr().unwrap().port();
        assert!(gather(vec![dead], Duration::from_millis(600), default_roots()).await.is_none());
        assert!(started.elapsed() < Duration::from_millis(900));
    }

    #[tokio::test]
    async fn refreshed_before_the_lifetime_ends() {
        let turn = TestRelay::start("agent", "secret").await;
        turn.set_lifetime(3);
        let mut relay = allocate(&server(&turn, Transport::Udp, "secret"), default_roots()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1800)).await;
        assert!(turn.refreshes() >= 1, "refreshed halfway through a 3 s lifetime");
        tokio::time::sleep(Duration::from_millis(2000)).await;
        // Past the first lifetime: still allocated and working.
        assert_eq!(turn.active(), 1);
        round_trip(&mut relay).await;
    }

    /// `turns:`: the same client over TLS, to a local listener with a self-signed certificate
    /// that the test trusts, in front of the test relay.
    #[tokio::test]
    async fn over_tls() {
        let turn = TestRelay::start("agent", "secret").await;
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_der = cert.der().clone();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(signing_key.serialize_der().into());
        let config = rustls::ServerConfig::builder_with_provider(tls_provider()).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(vec![cert_der.clone()], key).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = turn.handle();
        tokio::spawn(async move {
            while let Ok((tcp, from)) = listener.accept().await {
                if let Ok(tls) = acceptor.accept(tcp).await {
                    state.serve_stream(tls, from);
                }
            }
        });
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let tls = TurnServer { url: TurnUrl { transport: Transport::Tls, host: "localhost".into(), port }, username: "agent".into(), credential: "secret".into() };
        // The public roots do not know this certificate.
        assert!(allocate(&tls, default_roots()).await.err().unwrap().contains("TLS"));
        let mut relay = allocate(&tls, Arc::new(roots)).await.unwrap();
        assert_eq!(relay.transport, Transport::Tls);
        round_trip(&mut relay).await;
    }
}
