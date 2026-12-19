//! The media of a call: one WebRTC connection (ICE, DTLS-SRTP) that carries Opus audio.
//!
//! The apps leave this to the WebRTC of the browser or of the phone; an agent has neither, so
//! it runs the connection itself with `str0m` (the library of server-sfu) over one UDP socket
//! and codes the sound with libopus. What goes in and out of here is plain sound: 16-bit mono
//! samples at the rate the program asked for, in frames of 20 ms.
//!
//! Addresses (candidates), all gathered before the description is made, in parallel and for at
//! most about 1.5 s: the machine's own address, the one a STUN server sees, and a relayed
//! address on a TURN server (`turn.rs`), reached over UDP, TCP or TLS, so that a call connects
//! on networks that block UDP or behind NATs nothing else gets through. Which STUN and TURN
//! servers exist is the server's list (`GET /v1/calls/ice`), with its short-lived credential;
//! without a TURN server, or when it cannot be reached or refuses the credential, the call goes
//! on with the other addresses (and through the other side's relay when that side has one).
//! With [`MediaOptions::relay_only`] only the relayed address is offered, as the apps do with
//! their "relay calls" setting: the other side never learns ours. A relayed address that comes
//! after the description was made is not sent later (the agent does not trickle candidates).

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use crate::turn;

/// Sound travels in frames this long.
pub const FRAME_MS: u32 = 20;
/// Sound waiting to be sent: more than this and the oldest is dropped (a program that writes
/// faster than real time for a very long time).
const MAX_QUEUED_MS: u32 = 10 * 60 * 1000;
/// Received frames the program has not read yet: more than this and new ones are dropped.
pub const MAX_UNREAD_FRAMES: usize = 500;
/// A call that never connects ends after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that stays down this long is over.
const DOWN_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the STUN server gets to say what our address is.
const STUN_TIMEOUT: Duration = Duration::from_millis(700);
/// STUN servers asked at most.
const MAX_STUN_SERVERS: usize = 2;
/// How long the TURN server gets to give a relayed address (all its transports together); the
/// STUN questions run at the same time.
const RELAY_TIMEOUT: Duration = Duration::from_millis(1500);

/// The sample rates Opus takes and gives without resampling.
pub fn valid_rate(rate: u32) -> bool {
    matches!(rate, 8000 | 12000 | 16000 | 24000 | 48000)
}

/// Samples of one frame at `rate`.
pub fn frame_samples(rate: u32) -> usize {
    (rate * FRAME_MS / 1000) as usize
}

/// What the owner of a connection tells it.
pub enum Cmd {
    /// Candidates of the other side, as the `candidate` strings of its "ice" signals.
    Ice(Vec<String>),
    /// A new offer on the same connection (ICE restart, the peer's media changed): the answer.
    Offer(String, oneshot::Sender<Result<String, String>>),
    /// The answer to the offer this connection made.
    Answer(String),
    Close,
}

/// What a connection tells its owner.
#[derive(Debug)]
pub enum Out {
    Connected,
    /// One frame of the other side's voice.
    Audio(Vec<i16>),
    /// Over: "closed" (we closed it) or "failed".
    Ended(&'static str),
}

/// Sound waiting to be sent, shared with the call's handle.
#[derive(Default)]
pub struct Outgoing {
    q: Mutex<Queue>,
    /// Wakes `drained` when the queue empties (the last frame went out, a clear, the end).
    emptied: tokio::sync::Notify,
}

/// Both ends of the channel of `Call::audio_channels`.
type Channel = (mpsc::Sender<Vec<i16>>, mpsc::Receiver<Vec<i16>>);

#[derive(Default)]
struct Queue {
    samples: VecDeque<i16>,
    /// A frame was taken and is being encoded and sent (`take` .. `sent`).
    in_flight: bool,
    /// The connection is over: nothing more is sent.
    closed: bool,
    /// The channel of `Call::audio_channels`, emptied into `samples` under this lock: what
    /// was sent on it is counted as queued as soon as the sender's `send` returned.
    channel: Option<Channel>,
    rate: u32,
}

impl Queue {
    fn push(&mut self, pcm: &[i16], rate: u32) {
        self.samples.extend(pcm.iter().copied());
        let max = (rate as usize / 1000) * MAX_QUEUED_MS as usize;
        if self.samples.len() > max {
            let over = self.samples.len() - max;
            self.samples.drain(..over);
        }
    }

    /// Moves what waits in the channel to the queue.
    fn absorb(&mut self) {
        let rate = self.rate;
        let mut got = Vec::new();
        if let Some((_, rx)) = &mut self.channel {
            while let Ok(pcm) = rx.try_recv() {
                got.push(pcm);
            }
        }
        for pcm in got {
            self.push(&pcm, rate);
        }
    }

    fn drained(&self) -> bool {
        self.closed || (self.samples.is_empty() && !self.in_flight)
    }
}

impl Outgoing {
    pub fn push(&self, pcm: &[i16], rate: u32) {
        let mut q = self.q.lock().unwrap();
        if q.closed {
            return;
        }
        q.absorb();
        q.push(pcm, rate);
    }

    /// A sender whose sound is queued as by `push` (one channel per connection; every call
    /// returns a clone of the same sender). Once the connection is over, sending fails.
    pub fn sender(&self, rate: u32) -> mpsc::Sender<Vec<i16>> {
        let mut q = self.q.lock().unwrap();
        q.rate = rate;
        if let Some((tx, _)) = &q.channel {
            return tx.clone();
        }
        let (tx, rx) = mpsc::channel(MAX_UNREAD_FRAMES);
        if !q.closed {
            q.channel = Some((tx.clone(), rx));
        }
        tx
    }

    pub fn clear(&self) {
        let mut q = self.q.lock().unwrap();
        q.absorb();
        q.samples.clear();
        if q.drained() {
            self.emptied.notify_waiters();
        }
    }

    /// Samples waiting.
    pub fn queued(&self) -> usize {
        let mut q = self.q.lock().unwrap();
        q.absorb();
        q.samples.len()
    }

    /// Resolves when nothing waits and the last frame taken was sent, or the connection is
    /// over.
    pub async fn drained(&self) {
        loop {
            let emptied = self.emptied.notified();
            tokio::pin!(emptied);
            emptied.as_mut().enable();
            {
                let mut q = self.q.lock().unwrap();
                q.absorb();
                if q.drained() {
                    return;
                }
            }
            emptied.await;
        }
    }

    /// The connection is over: what waits is dropped, senders on the channel fail, and
    /// `drained` returns.
    fn close(&self) {
        let mut q = self.q.lock().unwrap();
        q.closed = true;
        q.channel = None;
        q.samples.clear();
        q.in_flight = false;
        self.emptied.notify_waiters();
    }

    /// One whole frame, or the rest padded with silence; None when nothing waits. A frame
    /// taken is in flight until `sent`.
    fn take(&self, n: usize) -> Option<Vec<i16>> {
        let mut q = self.q.lock().unwrap();
        q.absorb();
        if q.samples.is_empty() || q.closed {
            return None;
        }
        let have = q.samples.len().min(n);
        let mut frame: Vec<i16> = q.samples.drain(..have).collect();
        frame.resize(n, 0);
        q.in_flight = true;
        Some(frame)
    }

    /// The frame `take` gave was handed to the network (or dropped).
    fn sent(&self) {
        let mut q = self.q.lock().unwrap();
        q.in_flight = false;
        if q.drained() {
            self.emptied.notify_waiters();
        }
    }
}

/// Decoded sound cut into frames of exactly 20 ms: a packet may hold 10, 40 or 60 ms, and a
/// program that feeds a speech recognizer wants frames of one size.
pub struct Rechunk {
    n: usize,
    rest: Vec<i16>,
}

impl Rechunk {
    pub fn new(rate: u32) -> Self {
        Rechunk { n: frame_samples(rate), rest: Vec::new() }
    }

    /// The whole frames `pcm` completes; what is left waits for the next packet.
    pub fn push(&mut self, pcm: &[i16]) -> Vec<Vec<i16>> {
        let mut out = Vec::new();
        let mut pcm = pcm;
        if !self.rest.is_empty() {
            let need = self.n - self.rest.len();
            let take = need.min(pcm.len());
            self.rest.extend_from_slice(&pcm[..take]);
            pcm = &pcm[take..];
            if self.rest.len() < self.n {
                return out;
            }
            out.push(std::mem::take(&mut self.rest));
        }
        let mut chunks = pcm.chunks_exact(self.n);
        out.extend(chunks.by_ref().map(<[i16]>::to_vec));
        self.rest.extend_from_slice(chunks.remainder());
        out
    }
}

/// A running connection.
pub struct Media {
    pub cmd: mpsc::UnboundedSender<Cmd>,
    pub out: Arc<Outgoing>,
    pub events: mpsc::Receiver<Out>,
    /// The description to send to the other side: the answer to its offer, or our offer.
    pub sdp: String,
}

/// `stun:host:port` and `turn:host:port` (UDP) of the server's list, as `host:port`: both
/// kinds answer a STUN binding request.
fn stun_hosts(ice_servers: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for server in ice_servers["ice_servers"].as_array().into_iter().flatten() {
        let urls = match &server["urls"] {
            serde_json::Value::String(u) => vec![u.clone()],
            serde_json::Value::Array(a) => a.iter().filter_map(|u| u.as_str().map(String::from)).collect(),
            _ => vec![],
        };
        for u in urls {
            let Some(rest) = u.strip_prefix("stun:").or_else(|| u.strip_prefix("turn:")) else { continue };
            let (host, query) = rest.split_once('?').unwrap_or((rest, ""));
            if query.contains("transport=tcp") || host.is_empty() {
                continue;
            }
            let host = if host.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) { host.to_string() } else { format!("{host}:3478") };
            if !out.contains(&host) {
                out.push(host);
            }
        }
    }
    out
}

/// The address this machine reaches `toward` from (nothing is sent).
fn local_ip(toward: Option<SocketAddr>) -> IpAddr {
    let probe = || -> std::io::Result<IpAddr> {
        let s = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        s.connect(toward.unwrap_or_else(|| SocketAddr::from(([192, 0, 2, 1], 9))))?;
        Ok(s.local_addr()?.ip())
    };
    match probe() {
        Ok(ip) if !ip.is_unspecified() => ip,
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

const STUN_MAGIC: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

fn stun_binding_request(id: &[u8; 12]) -> [u8; 20] {
    let mut m = [0u8; 20];
    m[1] = 0x01; // Binding request, no attributes.
    m[4..8].copy_from_slice(&STUN_MAGIC);
    m[8..].copy_from_slice(id);
    m
}

/// The XOR-MAPPED-ADDRESS (IPv4) of a binding success response to the request `id`.
fn stun_mapped_address(msg: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    if msg.len() < 20 || msg[..2] != [0x01, 0x01] || msg[4..8] != STUN_MAGIC || msg[8..20] != id[..] {
        return None;
    }
    let len = u16::from_be_bytes([msg[2], msg[3]]) as usize;
    let mut attrs = msg.get(20..20 + len)?;
    while attrs.len() >= 4 {
        let kind = u16::from_be_bytes([attrs[0], attrs[1]]);
        let n = u16::from_be_bytes([attrs[2], attrs[3]]) as usize;
        let value = attrs.get(4..4 + n)?;
        if kind == 0x0020 && n == 8 && value[1] == 0x01 {
            let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
            let ip = Ipv4Addr::new(value[4] ^ STUN_MAGIC[0], value[5] ^ STUN_MAGIC[1], value[6] ^ STUN_MAGIC[2], value[7] ^ STUN_MAGIC[3]);
            return Some(SocketAddr::from((ip, port)));
        }
        attrs = attrs.get(4 + n.div_ceil(4) * 4..)?;
    }
    None
}

/// Our address as a STUN server sees it, asked from the call's own socket.
async fn reflexive(socket: &UdpSocket, server: SocketAddr) -> Option<SocketAddr> {
    let id: [u8; 12] = rand::random();
    socket.send_to(&stun_binding_request(&id), server).await.ok()?;
    let mut buf = [0u8; 512];
    tokio::time::timeout(STUN_TIMEOUT, async {
        loop {
            // On Windows a receive fails with "connection reset" when an earlier send got an
            // ICMP "port unreachable" back; that says nothing of this answer: keep waiting.
            let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
            if from == server {
                if let Some(a) = stun_mapped_address(&buf[..n], &id) {
                    return Some(a);
                }
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// The next packet a peer sent to our relayed address; never resolves without a relay. None:
/// the TURN client stopped.
async fn relayed(relay: &mut Option<turn::Relay>) -> Option<(SocketAddr, Vec<u8>)> {
    match relay {
        Some(r) => r.rx.recv().await,
        None => std::future::pending().await,
    }
}

fn opus_error(e: opus::Error) -> String {
    format!("opus: {e}")
}

/// Starts a connection. With `offer` it answers that offer; without, it makes one (answered
/// later with [`Cmd::Answer`]). `ice_servers` is the reply of `GET /v1/calls/ice`.
pub async fn start(offer: Option<&str>, rate: u32, ice_servers: &serde_json::Value) -> Result<Media, String> {
    start_at(offer, rate, ice_servers, None).await
}

/// [`start`], offering `host` as our address instead of the machine's own (the test mode of
/// [`crate::testing`] keeps its sound on the loopback: no network, no firewall prompt).
pub async fn start_at(offer: Option<&str>, rate: u32, ice_servers: &serde_json::Value, host: Option<IpAddr>) -> Result<Media, String> {
    start_with(offer, rate, ice_servers, &MediaOptions { host, relay_only: false }).await
}

/// How a connection gathers its addresses.
#[derive(Debug, Clone, Default)]
pub struct MediaOptions {
    /// Offered as our address instead of the machine's own (see [`start_at`]).
    pub host: Option<IpAddr>,
    /// Offer only the relayed address of a TURN server of the list; without one the connection
    /// is not started (an error), rather than revealing our address.
    pub relay_only: bool,
}

/// [`start`] with [`MediaOptions`].
pub async fn start_with(offer: Option<&str>, rate: u32, ice_servers: &serde_json::Value, options: &MediaOptions) -> Result<Media, String> {
    if !valid_rate(rate) {
        return Err("the sample rate is one of 8000, 12000, 16000, 24000, 48000".into());
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.map_err(|e| format!("no UDP socket: {e}"))?;
    let port = socket.local_addr().map_err(|e| e.to_string())?.port();
    let relay_only = options.relay_only;
    // The relayed address and our own ones at the same time: the slowest bounds the wait.
    let relayed = turn::gather(turn::turn_servers(ice_servers), RELAY_TIMEOUT, turn::default_roots());
    let direct = async {
        if relay_only {
            return (None, None);
        }
        let mut stun = Vec::new();
        for host in stun_hosts(ice_servers).into_iter().take(MAX_STUN_SERVERS) {
            if let Ok(Ok(mut found)) = tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host(host)).await {
                if let Some(a) = found.find(SocketAddr::is_ipv4) {
                    stun.push(a);
                }
            }
        }
        let local = SocketAddr::new(options.host.unwrap_or_else(|| local_ip(stun.first().copied())), port);
        let mut seen = None;
        for server in stun {
            if let Some(a) = reflexive(&socket, server).await {
                seen = Some(a).filter(|a| *a != local);
                break;
            }
        }
        (Some(local), seen)
    };
    let (relay, (host_addr, reflexive_addr)) = tokio::join!(relayed, direct);
    let mut rtc = Rtc::builder().clear_codecs().enable_opus(true, false).build(Instant::now());
    if let Some(local) = host_addr {
        rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|e| e.to_string())?);
        if let Some(c) = reflexive_addr.and_then(|seen| Candidate::server_reflexive(seen, local, "udp").ok()) {
            rtc.add_local_candidate(c);
        }
    }
    // What str0m knows the socket as: our host address, or (relay only) one nothing comes to.
    let local = host_addr.unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let relay = match relay {
        Some(r) => match Candidate::relayed(r.addr, r.local, "udp") {
            Ok(c) => {
                rtc.add_local_candidate(c);
                Some(r)
            }
            Err(e) => {
                log::debug!("call: the relayed address is not usable: {e}");
                None
            }
        },
        None => None,
    };
    if relay_only && relay.is_none() {
        return Err("relay only: no TURN server of the list gave a relayed address".into());
    }
    // The audio section: of our offer here; of the other side's offer when the connection
    // reports it (`MediaAdded`).
    let (sdp, pending, mid) = match offer {
        Some(offer) => {
            let offer = SdpOffer::from_sdp_string(offer).map_err(|e| format!("the offer cannot be read: {e}"))?;
            let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| format!("the offer was refused: {e}"))?;
            (answer.to_sdp_string(), None, None)
        }
        None => {
            let mut api = rtc.sdp_api();
            let mid = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
            let (offer, pending) = api.apply().ok_or("no offer")?;
            (offer.to_sdp_string(), Some(pending), Some(mid))
        }
    };
    let encoder = opus::Encoder::new(rate, opus::Channels::Mono, opus::Application::Voip).map_err(opus_error)?;
    let decoder = opus::Decoder::new(rate, opus::Channels::Mono).map_err(opus_error)?;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::channel(MAX_UNREAD_FRAMES);
    let out = Arc::new(Outgoing::default());
    let relayed_addr = relay.as_ref().map(|r| r.addr);
    let session = Session { rtc, socket, local, relay, relayed_addr, rate, encoder, decoder, out: out.clone(), events: event_tx, pending, mid, connected: false, sent_frames: 0, rechunk: Rechunk::new(rate) };
    tokio::spawn(session.run(cmd_rx));
    Ok(Media { cmd: cmd_tx, out, events: event_rx, sdp })
}

struct Session {
    rtc: Rtc,
    socket: UdpSocket,
    /// The address of our host candidate: what `str0m` knows the socket as.
    local: SocketAddr,
    /// The relayed address, while the TURN client runs; dropping it releases the allocation.
    relay: Option<turn::Relay>,
    /// The relayed address offered, which stays a candidate after the client stopped.
    relayed_addr: Option<SocketAddr>,
    rate: u32,
    encoder: opus::Encoder,
    decoder: opus::Decoder,
    out: Arc<Outgoing>,
    events: mpsc::Sender<Out>,
    /// Our offer, until it is answered.
    pending: Option<SdpPendingOffer>,
    /// The audio section.
    mid: Option<Mid>,
    connected: bool,
    sent_frames: u64,
    rechunk: Rechunk,
}

impl Session {
    async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
        let frame = Duration::from_millis(FRAME_MS as u64);
        let started = Instant::now();
        let mut next_frame = started + frame;
        let mut down_since: Option<Instant> = None;
        let mut buf = vec![0u8; 2000];
        let reason = loop {
            // Everything the connection wants sent or told, until it asks to wait.
            let wake = loop {
                match self.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => break t,
                    Ok(Output::Transmit(t)) => {
                        if Some(t.source) == self.relayed_addr {
                            // From the relayed address: through the TURN server, never from our
                            // own socket (relay only must not reveal our address), also once the
                            // TURN client stopped. A full queue drops the packet, as a full
                            // network would.
                            if let Some(r) = &self.relay {
                                let _ = r.tx.try_send((t.destination, t.contents.into()));
                            }
                        } else {
                            let _ = self.socket.send_to(&t.contents, t.destination).await;
                        }
                    }
                    Ok(Output::Event(e)) => self.on_event(e, &mut down_since),
                    Err(e) => {
                        log::warn!("call: connection error: {e}");
                        self.rtc.disconnect();
                    }
                }
                if !self.rtc.is_alive() {
                    break Instant::now();
                }
            };
            if !self.rtc.is_alive() {
                break "failed";
            }
            let now = Instant::now();
            if !self.connected && now.duration_since(started) > CONNECT_TIMEOUT {
                break "failed";
            }
            if down_since.is_some_and(|t| now.duration_since(t) > DOWN_TIMEOUT) {
                break "failed";
            }
            let until = wake.min(next_frame).max(now);
            tokio::select! {
                _ = tokio::time::sleep_until(until.into()) => {}
                got = self.socket.recv_from(&mut buf) => {
                    if let Ok((n, source)) = got {
                        if let Ok(contents) = buf[..n].try_into() {
                            let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: self.local, contents });
                            if self.rtc.accepts(&input) {
                                if let Err(e) = self.rtc.handle_input(input) {
                                    log::debug!("call: packet refused: {e}");
                                }
                            }
                        }
                    }
                }
                got = relayed(&mut self.relay) => match got {
                    Some((source, data)) => {
                        if let (Ok(contents), Some(r)) = (data.as_slice().try_into(), &self.relay) {
                            let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: r.addr, contents });
                            if self.rtc.accepts(&input) {
                                if let Err(e) = self.rtc.handle_input(input) {
                                    log::debug!("call: packet refused: {e}");
                                }
                            }
                        }
                    }
                    // The TURN client stopped (connection lost, allocation expired): the
                    // other addresses may still carry the call.
                    None => self.relay = None,
                },
                cmd = cmds.recv() => match cmd {
                    None | Some(Cmd::Close) => break "closed",
                    Some(Cmd::Ice(candidates)) => {
                        for c in candidates {
                            // Candidates we cannot use (TCP, names instead of addresses) are skipped.
                            if let Ok(c) = Candidate::from_sdp_string(&c) {
                                self.rtc.add_remote_candidate(c);
                            }
                        }
                    }
                    Some(Cmd::Offer(sdp, reply)) => {
                        let answer = SdpOffer::from_sdp_string(&sdp)
                            .map_err(|e| e.to_string())
                            .and_then(|o| self.rtc.sdp_api().accept_offer(o).map_err(|e| e.to_string()))
                            .map(|a| a.to_sdp_string());
                        let _ = reply.send(answer);
                    }
                    Some(Cmd::Answer(sdp)) => {
                        if let Some(pending) = self.pending.take() {
                            let done = SdpAnswer::from_sdp_string(&sdp).map_err(|e| e.to_string()).and_then(|a| self.rtc.sdp_api().accept_answer(pending, a).map_err(|e| e.to_string()));
                            if let Err(e) = done {
                                log::warn!("call: the answer was refused: {e}");
                                break "failed";
                            }
                        }
                    }
                },
            }
            let now = Instant::now();
            while now >= next_frame {
                self.send_frame(now);
                next_frame += frame;
                // After a long stall (the machine slept) do not send a burst.
                if now.duration_since(next_frame) > Duration::from_millis(200) {
                    next_frame = now + frame;
                }
            }
            if let Err(e) = self.rtc.handle_input(Input::Timeout(now)) {
                log::warn!("call: timer: {e}");
                break "failed";
            }
        };
        self.rtc.disconnect();
        self.out.close();
        let _ = self.events.send(Out::Ended(reason)).await;
    }

    fn on_event(&mut self, e: Event, down_since: &mut Option<Instant>) {
        match e {
            Event::IceConnectionStateChange(state) => match state {
                IceConnectionState::Connected | IceConnectionState::Completed => {
                    *down_since = None;
                    if !self.connected {
                        self.connected = true;
                        let _ = self.events.try_send(Out::Connected);
                    }
                }
                IceConnectionState::Disconnected => {
                    down_since.get_or_insert_with(Instant::now);
                }
                _ => {}
            },
            Event::MediaAdded(m) if m.kind == MediaKind::Audio && self.mid.is_none() => self.mid = Some(m.mid),
            Event::MediaData(d) if Some(d.mid) == self.mid => {
                // At most 120 ms in one packet.
                let mut pcm = vec![0i16; frame_samples(self.rate) * 6];
                match self.decoder.decode(&d.data, &mut pcm, false) {
                    Ok(n) => {
                        // A program that does not read loses the newest sound, not the call.
                        for frame in self.rechunk.push(&pcm[..n]) {
                            let _ = self.events.try_send(Out::Audio(frame));
                        }
                    }
                    Err(e) => log::debug!("call: a packet could not be decoded: {e}"),
                }
            }
            _ => {}
        }
    }

    /// Sends the next 20 ms: what the program queued, or silence, so that the other side's
    /// player has a steady stream. Before the connection is up everything waits.
    fn send_frame(&mut self, now: Instant) {
        // What the program sent on the channel joins the queue even before the connection
        // is up, so that its sends do not wait on a full channel.
        self.out.q.lock().unwrap().absorb();
        if !self.connected || self.mid.is_none() {
            return;
        }
        let n = frame_samples(self.rate);
        let (pcm, queued) = match self.out.take(n) {
            Some(pcm) => (pcm, true),
            None => (vec![0i16; n], false),
        };
        self.write_frame(now, &pcm);
        // Handed to the connection (or dropped): `drained` may now return.
        if queued {
            self.out.sent();
        }
    }

    /// Encodes one frame and hands it to the connection.
    fn write_frame(&mut self, now: Instant, pcm: &[i16]) {
        let Some(mid) = self.mid else { return };
        let mut packet = [0u8; 1500];
        let len = match self.encoder.encode(pcm, &mut packet) {
            Ok(len) => len,
            Err(e) => {
                log::debug!("call: a frame could not be encoded: {e}");
                return;
            }
        };
        let Some(writer) = self.rtc.writer(mid) else { return };
        let Some(pt) = writer.payload_params().find(|p| p.spec().codec == str0m::format::Codec::Opus).map(|p| p.pt()) else { return };
        // The RTP clock of Opus is 48 kHz whatever the rate we code at.
        let time = MediaTime::new(self.sent_frames * 960, Frequency::FORTY_EIGHT_KHZ);
        self.sent_frames += 1;
        if let Err(e) = writer.write(pt, now, time, packet[..len].to_vec()) {
            log::debug!("call: a frame could not be sent: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stun_servers_of_the_list() {
        let list = json!({"ice_servers": [
            {"urls": ["stun:stun.example.org:3478", "stun:stun.example.org"]},
            {"urls": ["turn:turn.example.org:3478", "turn:turn.example.org:3478?transport=tcp", "turns:turn.example.org:443?transport=tcp"], "username": "u", "credential": "c"}]});
        assert_eq!(stun_hosts(&list), vec!["stun.example.org:3478", "turn.example.org:3478"]);
        assert!(stun_hosts(&json!({})).is_empty());
    }

    #[test]
    fn stun_binding() {
        let id = [7u8; 12];
        let req = stun_binding_request(&id);
        assert_eq!((req[0], req[1], req[2], req[3]), (0, 1, 0, 0));
        // 203.0.113.9:40000, after a SOFTWARE attribute of 5 bytes (padded to 8).
        let mut resp = vec![0x01, 0x01, 0, 24];
        resp.extend(STUN_MAGIC);
        resp.extend(id);
        resp.extend([0x80, 0x22, 0, 5, b'c', b'o', b't', b'u', b'r', 0, 0, 0]);
        let port = 40000u16 ^ 0x2112;
        resp.extend([0x00, 0x20, 0, 8, 0, 1, (port >> 8) as u8, port as u8, 203 ^ 0x21, 0x12, 113 ^ 0xA4, 9 ^ 0x42]);
        assert_eq!(stun_mapped_address(&resp, &id), Some("203.0.113.9:40000".parse().unwrap()));
        assert_eq!(stun_mapped_address(&resp, &[8u8; 12]), None, "another request");
        assert_eq!(stun_mapped_address(&resp[..30], &id), None, "cut short");
    }

    /// The `candidate` strings the apps send in their "ice" signals (WebRTC's own format).
    #[test]
    fn candidates_of_the_apps() {
        let host = Candidate::from_sdp_string("candidate:3098175849 1 udp 2122260223 192.168.8.20 61234 typ host generation 0 ufrag EsAw network-id 1 network-cost 10").unwrap();
        assert_eq!(host.addr(), "192.168.8.20:61234".parse().unwrap());
        let srflx = Candidate::from_sdp_string("candidate:842163049 1 udp 1677729535 203.0.113.5 46154 typ srflx raddr 192.168.8.20 rport 61234 generation 0 ufrag EsAw network-cost 999").unwrap();
        assert_eq!(srflx.addr(), "203.0.113.5:46154".parse().unwrap());
        let relay = Candidate::from_sdp_string("candidate:1 1 udp 41885695 198.51.100.7 50123 typ relay raddr 203.0.113.5 rport 46154 generation 0 ufrag EsAw").unwrap();
        assert_eq!(relay.addr(), "198.51.100.7:50123".parse().unwrap());
        // Names instead of addresses (a browser hiding the local address) are skipped.
        assert!(Candidate::from_sdp_string("candidate:1 1 udp 2113937151 6f8a3c1e-1c0b-4c5a-9f0e-2a1b3c4d5e6f.local 54321 typ host generation 0 ufrag EsAw").is_err());
        assert!(Candidate::from_sdp_string("nonsense").is_err());
    }

    #[test]
    fn queued_sound_comes_out_in_frames() {
        let out = Outgoing::default();
        assert!(out.take(160).is_none());
        out.push(&[5i16; 200], 8000);
        assert_eq!(out.take(160).unwrap(), vec![5i16; 160]);
        let last = out.take(160).unwrap();
        assert_eq!((last[39], last[40], last.len()), (5, 0, 160), "the rest is padded with silence");
        assert!(out.take(160).is_none());
        out.push(&[1i16; 100], 8000);
        out.clear();
        assert_eq!(out.queued(), 0);
    }

    /// Packets of 10, 20, 40 and 60 ms come out as frames of exactly 20 ms, in order.
    #[test]
    fn received_sound_in_frames_of_20_ms() {
        let mut r = Rechunk::new(16000);
        let mut counter = 0i16;
        let mut packet = |ms: usize| -> Vec<i16> {
            (0..ms * 16)
                .map(|_| {
                    counter = counter.wrapping_add(1);
                    counter
                })
                .collect()
        };
        let mut frames = Vec::new();
        frames.extend(r.push(&packet(10)));
        assert!(frames.is_empty(), "half a frame waits");
        frames.extend(r.push(&packet(20)));
        frames.extend(r.push(&packet(40)));
        frames.extend(r.push(&packet(60)));
        frames.extend(r.push(&packet(10)));
        frames.extend(r.push(&[]));
        assert_eq!(frames.len(), 7, "140 ms");
        assert!(frames.iter().all(|f| f.len() == 320));
        let flat: Vec<i16> = frames.concat();
        assert!(flat.windows(2).all(|w| w[1] == w[0].wrapping_add(1)), "nothing lost or reordered");
        let mut r = Rechunk::new(8000);
        assert_eq!(r.push(&[1i16; 50]).len(), 0);
        let out = r.push(&[2i16; 300]);
        assert_eq!((out.len(), out[0][49], out[0][50], out[1].len()), (2, 1, 2, 160));
    }

    /// `drained` waits for the queue to empty and the last frame to be sent; a clear or the
    /// end of the connection releases it too; sound sent on the channel counts as queued.
    #[tokio::test]
    async fn drained_after_the_last_frame() {
        let out = Arc::new(Outgoing::default());
        tokio::time::timeout(Duration::from_millis(100), out.drained()).await.expect("nothing queued: at once");
        out.push(&[3i16; 200], 8000);
        let waiting = tokio::spawn({
            let out = out.clone();
            async move { out.drained().await }
        });
        tokio::task::yield_now().await;
        let _first = out.take(160).unwrap();
        out.sent();
        let _last = out.take(160).unwrap();
        assert!(!waiting.is_finished(), "the last frame is taken but not sent yet");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        out.sent();
        tokio::time::timeout(Duration::from_secs(1), waiting).await.expect("drained once sent").unwrap();

        // A clear.
        out.push(&[3i16; 1000], 8000);
        let waiting = tokio::spawn({
            let out = out.clone();
            async move { out.drained().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        out.clear();
        tokio::time::timeout(Duration::from_secs(1), waiting).await.expect("drained after a clear").unwrap();

        // The channel: what was sent is queued, counted, cleared and drained like the rest.
        let tx = out.sender(8000);
        tx.send(vec![4i16; 400]).await.unwrap();
        out.sender(8000).send(vec![5i16; 400]).await.unwrap();
        assert_eq!(out.queued(), 800);
        assert!(tokio::time::timeout(Duration::from_millis(50), out.drained()).await.is_err(), "not drained while it waits");
        assert_eq!(out.take(160).unwrap(), vec![4i16; 160]);
        out.sent();
        tx.send(vec![6i16; 10]).await.unwrap();
        out.clear();
        assert_eq!(out.queued(), 0);
        tokio::time::timeout(Duration::from_millis(100), out.drained()).await.expect("cleared");

        // The end of the connection.
        tx.send(vec![7i16; 1000]).await.unwrap();
        let waiting = tokio::spawn({
            let out = out.clone();
            async move { out.drained().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        out.close();
        tokio::time::timeout(Duration::from_secs(1), waiting).await.expect("drained at the end").unwrap();
        assert!(tx.send(vec![1]).await.is_err(), "nothing is taken after the end");
        out.push(&[1i16; 10], 8000);
        assert_eq!(out.queued(), 0);
    }

    /// A tone of `hz` at `rate`, `ms` long.
    fn tone(hz: f32, rate: u32, ms: u32) -> Vec<i16> {
        (0..rate * ms / 1000).map(|i| ((i as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * 12000.0) as i16).collect()
    }

    /// How much of `pcm` is at `hz` (Goertzel), against its whole energy: near 1 for that tone.
    fn share_at(pcm: &[i16], hz: f32, rate: u32) -> f32 {
        let w = std::f32::consts::TAU * hz / rate as f32;
        let (mut s1, mut s2, mut total) = (0f32, 0f32, 0f32);
        for &x in pcm {
            let x = x as f32;
            let s0 = x + 2.0 * w.cos() * s1 - s2;
            s2 = s1;
            s1 = s0;
            total += x * x;
        }
        let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
        if total == 0.0 {
            0.0
        } else {
            power / (total * pcm.len() as f32 / 2.0)
        }
    }

    async fn sound(m: &mut Media, ms: u32, rate: u32) -> Vec<i16> {
        let mut pcm = Vec::new();
        let want = (rate * ms / 1000) as usize;
        while pcm.len() < want {
            match tokio::time::timeout(Duration::from_secs(10), m.events.recv()).await.expect("sound in time") {
                Some(Out::Audio(a)) => pcm.extend(a),
                Some(Out::Connected) => {}
                other => panic!("the call ended: {other:?}"),
            }
        }
        pcm
    }

    /// Two connections on this machine: one offers, one answers; each hears the other's tone,
    /// at its own sample rate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_ends_hear_each_other() {
        let none = json!({});
        let mut caller = start(None, 16000, &none).await.unwrap();
        let mut callee = start(Some(&caller.sdp), 8000, &none).await.unwrap();
        caller.cmd.send(Cmd::Answer(callee.sdp.clone())).ok().unwrap();
        // Queued before the connection is up: it waits, nothing is lost.
        caller.out.push(&tone(440.0, 16000, 3000), 16000);
        callee.out.push(&tone(1000.0, 8000, 3000), 8000);
        let at_callee = sound(&mut callee, 1500, 8000).await;
        let at_caller = sound(&mut caller, 1500, 16000).await;
        let (a, b) = (share_at(&at_callee[4000..], 440.0, 8000), share_at(&at_caller[8000..], 1000.0, 16000));
        assert!(a > 0.5, "the callee hears 440 Hz: {a}");
        assert!(b > 0.5, "the caller hears 1000 Hz: {b}");
        assert!(share_at(&at_callee[4000..], 1000.0, 8000) < 0.05, "and not its own tone");
        // One side closes: the other notices the silence only through its own timeout, so the
        // owner ends it (the hangup signal); here we just close both.
        caller.cmd.send(Cmd::Close).ok().unwrap();
        callee.cmd.send(Cmd::Close).ok().unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), caller.events.recv()).await.unwrap() {
                Some(Out::Ended(r)) => break assert_eq!(r, "closed"),
                Some(_) => {}
                None => panic!("no end"),
            }
        }
    }

    async fn ended(m: &mut Media) {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), m.events.recv()).await.unwrap() {
                Some(Out::Ended(_)) | None => return,
                Some(_) => {}
            }
        }
    }

    const LOOPBACK: Option<IpAddr> = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

    /// Our candidates in a description, by type.
    fn candidate_types(sdp: &str) -> Vec<&str> {
        sdp.lines().filter(|l| l.starts_with("a=candidate:")).filter_map(|l| l.split(" typ ").nth(1)?.split(' ').next()).collect()
    }

    /// One end offers only a relayed address on a TURN server (UDP to it, or TCP only); the
    /// other end, with no TURN server, only its own: all sound goes through the relay.
    async fn through_the_relay(tcp_only: bool) {
        let turn = crate::test_relay::TestRelay::start("agent", "secret").await;
        let list = if tcp_only { turn.ice_servers_tcp("secret") } else { turn.ice_servers("secret") };
        let relayed = MediaOptions { host: LOOPBACK, relay_only: true };
        let started = Instant::now();
        let mut caller = start_with(None, 16000, &list, &relayed).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(1000), "a reachable relay is quick: {:?}", started.elapsed());
        assert_eq!(candidate_types(&caller.sdp), vec!["relay"], "nothing but the relay is offered:\n{}", caller.sdp);
        let own = local_ip(None);
        assert!(own.is_loopback() || !caller.sdp.contains(&format!(" {own} ")), "our address is not in another attribute either");
        let mut callee = start_with(Some(&caller.sdp), 8000, &json!({}), &MediaOptions { host: LOOPBACK, relay_only: false }).await.unwrap();
        caller.cmd.send(Cmd::Answer(callee.sdp.clone())).ok().unwrap();
        caller.out.push(&tone(440.0, 16000, 3000), 16000);
        callee.out.push(&tone(1000.0, 8000, 3000), 8000);
        let at_callee = sound(&mut callee, 1500, 8000).await;
        let at_caller = sound(&mut caller, 1500, 16000).await;
        assert!(share_at(&at_callee[4000..], 440.0, 8000) > 0.5, "the callee hears 440 Hz");
        assert!(share_at(&at_caller[8000..], 1000.0, 16000) > 0.5, "the caller hears 1000 Hz");
        assert!(turn.relayed_packets() > 100, "through the relay: {}", turn.relayed_packets());
        assert_eq!(turn.active(), 1);
        caller.cmd.send(Cmd::Close).ok().unwrap();
        callee.cmd.send(Cmd::Close).ok().unwrap();
        ended(&mut caller).await;
        // The end of the call releases the relayed address.
        for _ in 0..50 {
            if turn.active() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(turn.active(), 0, "released");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_only_over_udp_to_the_turn_server() {
        through_the_relay(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_only_over_tcp_to_the_turn_server() {
        through_the_relay(true).await;
    }

    /// A TURN server that refuses the credential: a call that may connect directly does so,
    /// without waiting for the relay; a relay-only call does not start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refused_credential_falls_back_to_direct() {
        let turn = crate::test_relay::TestRelay::start("agent", "secret").await;
        let wrong = turn.ice_servers("not-the-secret");
        let err = start_with(None, 16000, &wrong, &MediaOptions { host: LOOPBACK, relay_only: true }).await.err().unwrap();
        assert!(err.contains("relay"), "{err}");
        let started = Instant::now();
        let caller = start_with(None, 16000, &wrong, &MediaOptions { host: LOOPBACK, relay_only: false }).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(1000), "{:?}", started.elapsed());
        assert!(!candidate_types(&caller.sdp).contains(&"relay"));
        let mut callee = start_with(Some(&caller.sdp), 16000, &wrong, &MediaOptions { host: LOOPBACK, relay_only: false }).await.unwrap();
        caller.cmd.send(Cmd::Answer(callee.sdp.clone())).ok().unwrap();
        caller.out.push(&tone(440.0, 16000, 2000), 16000);
        let heard = sound(&mut callee, 1000, 16000).await;
        assert!(share_at(&heard[8000..], 440.0, 16000) > 0.5);
        assert_eq!((turn.active(), turn.relayed_packets()), (0, 0), "nothing relayed");
        caller.cmd.send(Cmd::Close).ok().unwrap();
        callee.cmd.send(Cmd::Close).ok().unwrap();
        ended(&mut callee).await;
    }

    /// No TURN server in the list: relay only cannot start, the rest is as before.
    #[tokio::test]
    async fn relay_only_without_a_turn_server() {
        let stun_only = json!({"ice_servers": [{"urls": ["stun:127.0.0.1:9"]}]});
        assert!(start_with(None, 16000, &stun_only, &MediaOptions { host: LOOPBACK, relay_only: true }).await.is_err());
        let m = start_with(None, 16000, &json!({}), &MediaOptions { host: LOOPBACK, relay_only: false }).await.unwrap();
        assert_eq!(candidate_types(&m.sdp), vec!["host"]);
    }
}
