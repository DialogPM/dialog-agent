//! A small TURN server for tests only: on 127.0.0.1, over UDP and TCP (and any stream a test
//! hands it, such as TLS), with the long-term credential, Allocate, Refresh, CreatePermission,
//! ChannelBind, Send/Data indications and ChannelData; relayed addresses are UDP sockets on
//! 127.0.0.1. It also answers STUN binding requests, as a TURN server does. It is not a TURN
//! server to run anywhere: no quotas, no expiry of permissions, one user.
//!
//! Used by the tests of the TURN client and of calls through a relay, and by the test mode
//! ([`crate::testing::Hub::with_relay`]).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinHandle;

use crate::turn::*;

const REALM: &str = "dialog.test";

pub(crate) struct State {
    username: String,
    key: [u8; 16],
    nonce: Mutex<String>,
    /// The next authenticated request gets a 438 and a new nonce.
    stale_next: AtomicBool,
    lifetime: AtomicU32,
    relayed: AtomicU64,
    refreshes: AtomicU64,
    active: AtomicUsize,
}

/// Where a relayed address may send to, and the channels bound on it.
#[derive(Default)]
struct Perms {
    ips: HashSet<IpAddr>,
    channels: HashMap<u16, SocketAddr>,
}

impl Perms {
    fn channel_of(&self, peer: SocketAddr) -> Option<u16> {
        self.channels.iter().find(|(_, p)| **p == peer).map(|(c, _)| *c)
    }
}

struct Alloc {
    relay: Arc<UdpSocket>,
    perms: Arc<Mutex<Perms>>,
    /// Over UDP: the task that forwards what peers send to the client.
    task: Option<JoinHandle<()>>,
}

impl Drop for Alloc {
    fn drop(&mut self) {
        if let Some(t) = &self.task {
            t.abort();
        }
    }
}

fn new_nonce() -> String {
    let b: [u8; 8] = rand::random();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What peers sent to a relayed address, as the client gets it: ChannelData on a bound
/// channel, else a Data indication; None without a permission for the peer.
fn from_peer(perms: &Mutex<Perms>, peer: SocketAddr, data: &[u8], stream: bool) -> Option<Vec<u8>> {
    let perms = perms.lock().unwrap();
    if !perms.ips.contains(&peer.ip()) {
        return None;
    }
    Some(match perms.channel_of(peer) {
        Some(ch) => channel_data(ch, data, stream),
        None => {
            let m = Msg::new(DATA, INDICATION, rand::random());
            let id = m.id;
            m.with(A_XOR_PEER_ADDRESS, encode_xor_addr(peer, &id)).with(A_DATA, data.to_vec()).encode(None)
        }
    })
}

impl State {
    fn error(&self, m: &Msg, code: u16, signed: bool) -> Vec<u8> {
        let r = Msg::new(m.method, ERROR, m.id).with(A_ERROR_CODE, error_attr(code, "")).with(A_REALM, REALM.as_bytes().to_vec()).with(A_NONCE, self.nonce.lock().unwrap().as_bytes().to_vec());
        r.encode(signed.then_some(&self.key[..]))
    }

    /// Handles one message from `client`; the reply goes back to it. `alloc` is the client's
    /// allocation (made here by an Allocate).
    async fn handle(&self, raw: &[u8], client: SocketAddr, alloc: &mut Option<Alloc>) -> Option<Vec<u8>> {
        if raw.first().is_some_and(|b| b >> 6 == 1) {
            let (ch, data) = parse_channel_data(raw)?;
            let a = alloc.as_ref()?;
            let peer = *a.perms.lock().unwrap().channels.get(&ch)?;
            if a.relay.send_to(data, peer).await.is_ok() {
                self.relayed.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }
        let m = Msg::decode(raw)?;
        if m.class == INDICATION {
            if m.method == SEND {
                let (a, peer, data) = (alloc.as_ref()?, m.addr(A_XOR_PEER_ADDRESS)?, m.attr(A_DATA)?);
                if a.perms.lock().unwrap().ips.contains(&peer.ip()) && a.relay.send_to(data, peer).await.is_ok() {
                    self.relayed.fetch_add(1, Ordering::Relaxed);
                }
            }
            return None;
        }
        if m.class != REQUEST {
            return None;
        }
        if m.method == BINDING {
            return Some(Msg::new(BINDING, SUCCESS, m.id).with(A_XOR_MAPPED_ADDRESS, encode_xor_addr(client, &m.id)).encode(None));
        }
        // The long-term credential.
        let (Some(user), Some(nonce)) = (m.attr(A_USERNAME), m.attr(A_NONCE)) else { return Some(self.error(&m, 401, false)) };
        if user != self.username.as_bytes() || !integrity_ok(raw, &self.key) {
            return Some(self.error(&m, 401, false));
        }
        if self.stale_next.swap(false, Ordering::SeqCst) {
            *self.nonce.lock().unwrap() = new_nonce();
            return Some(self.error(&m, 438, false));
        }
        if nonce != self.nonce.lock().unwrap().as_bytes() {
            return Some(self.error(&m, 438, false));
        }
        let ok = |r: Msg| Some(r.encode(Some(&self.key)));
        match m.method {
            ALLOCATE => {
                if alloc.is_some() {
                    return Some(self.error(&m, 437, true));
                }
                if m.attr(A_REQUESTED_TRANSPORT).and_then(|v| v.first()) != Some(&17) {
                    return Some(self.error(&m, 442, true));
                }
                let relay = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.ok()?);
                let addr = relay.local_addr().ok()?;
                *alloc = Some(Alloc { relay, perms: Default::default(), task: None });
                self.active.fetch_add(1, Ordering::SeqCst);
                let lifetime = self.lifetime.load(Ordering::Relaxed);
                ok(Msg::new(ALLOCATE, SUCCESS, m.id).with(A_XOR_RELAYED_ADDRESS, encode_xor_addr(addr, &m.id)).with(A_XOR_MAPPED_ADDRESS, encode_xor_addr(client, &m.id)).with(A_LIFETIME, lifetime.to_be_bytes()))
            }
            REFRESH => {
                if alloc.is_none() {
                    return Some(self.error(&m, 437, true));
                }
                self.refreshes.fetch_add(1, Ordering::Relaxed);
                let asked = m.lifetime().unwrap_or(600);
                let lifetime = if asked == 0 {
                    *alloc = None;
                    self.active.fetch_sub(1, Ordering::SeqCst);
                    0
                } else {
                    self.lifetime.load(Ordering::Relaxed)
                };
                ok(Msg::new(REFRESH, SUCCESS, m.id).with(A_LIFETIME, lifetime.to_be_bytes()))
            }
            CREATE_PERMISSION => {
                let Some(a) = alloc.as_ref() else { return Some(self.error(&m, 437, true)) };
                let peers: Vec<SocketAddr> = m.attrs.iter().filter(|(k, _)| *k == A_XOR_PEER_ADDRESS).filter_map(|(_, v)| decode_xor_addr(v, &m.id)).collect();
                if peers.is_empty() {
                    return Some(self.error(&m, 400, true));
                }
                a.perms.lock().unwrap().ips.extend(peers.iter().map(|p| p.ip()));
                ok(Msg::new(CREATE_PERMISSION, SUCCESS, m.id))
            }
            CHANNEL_BIND => {
                let Some(a) = alloc.as_ref() else { return Some(self.error(&m, 437, true)) };
                let ch = m.attr(A_CHANNEL_NUMBER).and_then(|v| Some(u16::from_be_bytes([*v.first()?, *v.get(1)?])));
                let (Some(ch), Some(peer)) = (ch.filter(|c| CHANNELS.contains(c)), m.addr(A_XOR_PEER_ADDRESS)) else { return Some(self.error(&m, 400, true)) };
                let mut perms = a.perms.lock().unwrap();
                if perms.channels.get(&ch).is_some_and(|p| *p != peer) || perms.channel_of(peer).is_some_and(|c| c != ch) {
                    return Some(self.error(&m, 400, true));
                }
                perms.channels.insert(ch, peer);
                perms.ips.insert(peer.ip());
                ok(Msg::new(CHANNEL_BIND, SUCCESS, m.id))
            }
            _ => Some(self.error(&m, 400, true)),
        }
    }

    async fn serve_udp(self: Arc<Self>, socket: Arc<UdpSocket>) {
        let mut allocs: HashMap<SocketAddr, Option<Alloc>> = HashMap::new();
        let mut buf = vec![0u8; 65536];
        loop {
            let Ok((n, client)) = socket.recv_from(&mut buf).await else { continue };
            let slot = allocs.entry(client).or_default();
            let had = slot.is_some();
            if let Some(reply) = self.handle(&buf[..n], client, slot).await {
                let _ = socket.send_to(&reply, client).await;
            }
            // A new allocation: a task forwards what peers send to it.
            if let Some(a) = slot.as_mut().filter(|a| !had && a.task.is_none()) {
                let (relay, perms, socket, state) = (a.relay.clone(), a.perms.clone(), socket.clone(), self.clone());
                a.task = Some(tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    while let Ok((n, peer)) = relay.recv_from(&mut buf).await {
                        if let Some(out) = from_peer(&perms, peer, &buf[..n], false) {
                            if socket.send_to(&out, client).await.is_ok() {
                                state.relayed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }));
            }
            if slot.is_none() {
                allocs.remove(&client);
            }
        }
    }

    async fn serve_conn<S: AsyncRead + AsyncWrite + Unpin>(self: Arc<Self>, mut io: S, client: SocketAddr) {
        let mut framer = Framer::default();
        let mut alloc: Option<Alloc> = None;
        let mut buf = vec![0u8; 16384];
        let mut peer_buf = vec![0u8; 65536];
        loop {
            while let Ok(Some(frame)) = framer.next() {
                if let Some(reply) = self.handle(&frame, client, &mut alloc).await {
                    if io.write_all(&reply).await.is_err() {
                        return self.closed(alloc);
                    }
                }
            }
            let relay = alloc.as_ref().map(|a| a.relay.clone());
            tokio::select! {
                got = io.read(&mut buf) => match got {
                    Ok(0) | Err(_) => return self.closed(alloc),
                    Ok(n) => framer.push(&buf[..n]),
                },
                got = async { relay.as_ref().unwrap().recv_from(&mut peer_buf).await }, if relay.is_some() => {
                    if let (Ok((n, peer)), Some(a)) = (got, alloc.as_ref()) {
                        if let Some(out) = from_peer(&a.perms, peer, &peer_buf[..n], true) {
                            if io.write_all(&out).await.is_err() {
                                return self.closed(alloc);
                            }
                            self.relayed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    fn closed(&self, alloc: Option<Alloc>) {
        if alloc.is_some() {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A handle on the state of a [`TestRelay`] that serves more connections (a test's TLS
/// listener hands it what it accepted).
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct RelayHandle(Arc<State>);

#[cfg(test)]
impl RelayHandle {
    pub fn serve_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(&self, io: S, client: SocketAddr) {
        tokio::spawn(self.0.clone().serve_conn(io, client));
    }
}

/// The running test server. Its tasks end when it is dropped.
pub(crate) struct TestRelay {
    pub udp: SocketAddr,
    pub tcp: SocketAddr,
    state: Arc<State>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for TestRelay {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl TestRelay {
    /// Listens on 127.0.0.1 (UDP and TCP, ports chosen by the system) for the user `username`.
    pub async fn start(username: &str, password: &str) -> TestRelay {
        let state = Arc::new(State {
            username: username.into(),
            key: long_term_key(username, REALM.as_bytes(), password),
            nonce: Mutex::new(new_nonce()),
            stale_next: AtomicBool::new(false),
            lifetime: AtomicU32::new(600),
            relayed: AtomicU64::new(0),
            refreshes: AtomicU64::new(0),
            active: AtomicUsize::new(0),
        });
        let udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("a UDP port on the loopback"));
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("a TCP port on the loopback");
        let (udp_addr, tcp_addr) = (udp.local_addr().unwrap(), tcp.local_addr().unwrap());
        let mut tasks = vec![tokio::spawn(state.clone().serve_udp(udp))];
        let st = state.clone();
        tasks.push(tokio::spawn(async move {
            let mut conns = Vec::new();
            while let Ok((io, client)) = tcp.accept().await {
                let _ = io.set_nodelay(true);
                conns.push(AbortOnDrop(tokio::spawn(st.clone().serve_conn(io, client))));
            }
        }));
        TestRelay { udp: udp_addr, tcp: tcp_addr, state, tasks }
    }

    #[cfg(test)]
    pub fn handle(&self) -> RelayHandle {
        RelayHandle(self.state.clone())
    }

    /// The list `GET /v1/calls/ice` would give for this server: TURN over UDP and TCP, with
    /// the credential `password` (the right one or not).
    pub fn ice_servers(&self, password: &str) -> Value {
        json!({"ice_servers": [{
            "urls": [format!("turn:{}?transport=udp", self.udp), format!("turn:{}?transport=tcp", self.tcp)],
            "username": self.state.username, "credential": password }]})
    }

    /// The list with only TURN over TCP.
    #[cfg(test)]
    pub fn ice_servers_tcp(&self, password: &str) -> Value {
        json!({"ice_servers": [{ "urls": [format!("turn:{}?transport=tcp", self.tcp)], "username": self.state.username, "credential": password }]})
    }

    /// Packets relayed so far, both ways.
    pub fn relayed_packets(&self) -> u64 {
        self.state.relayed.load(Ordering::Relaxed)
    }

    /// Allocations in place now.
    #[cfg(test)]
    pub fn active(&self) -> usize {
        self.state.active.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub fn refreshes(&self) -> u64 {
        self.state.refreshes.load(Ordering::Relaxed)
    }

    /// The next authenticated request is answered 438 (stale nonce), with a new nonce.
    #[cfg(test)]
    pub fn stale_nonce_once(&self) {
        self.state.stale_next.store(true, Ordering::SeqCst);
    }

    /// The lifetime granted from now on, in seconds.
    #[cfg(test)]
    pub fn set_lifetime(&self, secs: u32) {
        self.state.lifetime.store(secs, Ordering::Relaxed);
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
