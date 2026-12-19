//! The media of a call: one WebRTC connection (ICE, DTLS-SRTP) that carries Opus audio.
//!
//! The apps leave this to the WebRTC of the browser or of the phone; an agent has neither, so
//! it runs the connection itself with `str0m` (the library of server-sfu) over one UDP socket
//! and codes the sound with libopus. What goes in and out of here is plain sound: 16-bit mono
//! samples at the rate the program asked for, in frames of 20 ms.
//!
//! Addresses: the machine's own address, and the one a STUN server sees (the server's list,
//! `GET /v1/calls/ice`). There is no TURN client here: the call still connects through the
//! relay of the other side when that side has one, which is what the apps do on networks that
//! allow nothing else.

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

/// Sound travels in frames this long.
pub const FRAME_MS: u32 = 20;
/// Sound waiting to be sent: more than this and the oldest is dropped (a program that writes
/// faster than real time for a very long time).
const MAX_QUEUED_MS: u32 = 10 * 60 * 1000;
/// Received frames the program has not read yet: more than this and new ones are dropped.
const MAX_UNREAD_FRAMES: usize = 500;
/// A call that never connects ends after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that stays down this long is over.
const DOWN_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the STUN server gets to say what our address is.
const STUN_TIMEOUT: Duration = Duration::from_millis(700);
/// STUN servers asked at most.
const MAX_STUN_SERVERS: usize = 2;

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
    samples: Mutex<VecDeque<i16>>,
}

impl Outgoing {
    pub fn push(&self, pcm: &[i16], rate: u32) {
        let mut q = self.samples.lock().unwrap();
        q.extend(pcm.iter().copied());
        let max = (rate as usize / 1000) * MAX_QUEUED_MS as usize;
        if q.len() > max {
            let over = q.len() - max;
            q.drain(..over);
        }
    }

    pub fn clear(&self) {
        self.samples.lock().unwrap().clear();
    }

    /// Samples waiting.
    pub fn queued(&self) -> usize {
        self.samples.lock().unwrap().len()
    }

    /// One whole frame, or the rest padded with silence; None when nothing waits.
    fn take(&self, n: usize) -> Option<Vec<i16>> {
        let mut q = self.samples.lock().unwrap();
        if q.is_empty() {
            return None;
        }
        let have = q.len().min(n);
        let mut frame: Vec<i16> = q.drain(..have).collect();
        frame.resize(n, 0);
        Some(frame)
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
            let (n, from) = socket.recv_from(&mut buf).await.ok()?;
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

fn opus_error(e: opus::Error) -> String {
    format!("opus: {e}")
}

/// Starts a connection. With `offer` it answers that offer; without, it makes one (answered
/// later with [`Cmd::Answer`]). `ice_servers` is the reply of `GET /v1/calls/ice`.
pub async fn start(offer: Option<&str>, rate: u32, ice_servers: &serde_json::Value) -> Result<Media, String> {
    if !valid_rate(rate) {
        return Err("the sample rate is one of 8000, 12000, 16000, 24000, 48000".into());
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.map_err(|e| format!("no UDP socket: {e}"))?;
    let port = socket.local_addr().map_err(|e| e.to_string())?.port();
    let mut stun = Vec::new();
    for host in stun_hosts(ice_servers).into_iter().take(MAX_STUN_SERVERS) {
        if let Ok(Ok(mut found)) = tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host(host)).await {
            if let Some(a) = found.find(SocketAddr::is_ipv4) {
                stun.push(a);
            }
        }
    }
    let local = SocketAddr::new(local_ip(stun.first().copied()), port);
    let mut rtc = Rtc::builder().clear_codecs().enable_opus(true, false).build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|e| e.to_string())?);
    for server in stun {
        if let Some(seen) = reflexive(&socket, server).await {
            if seen != local {
                if let Ok(c) = Candidate::server_reflexive(seen, local, "udp") {
                    rtc.add_local_candidate(c);
                }
            }
            break;
        }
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
    let session = Session { rtc, socket, local, rate, encoder, decoder, out: out.clone(), events: event_tx, pending, mid, connected: false, sent_frames: 0 };
    tokio::spawn(session.run(cmd_rx));
    Ok(Media { cmd: cmd_tx, out, events: event_rx, sdp })
}

struct Session {
    rtc: Rtc,
    socket: UdpSocket,
    /// The address of our host candidate: what `str0m` knows the socket as.
    local: SocketAddr,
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
                        let _ = self.socket.send_to(&t.contents, t.destination).await;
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
                        pcm.truncate(n);
                        // A program that does not read loses the newest sound, not the call.
                        let _ = self.events.try_send(Out::Audio(pcm));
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
        if !self.connected {
            return;
        }
        let Some(mid) = self.mid else { return };
        let n = frame_samples(self.rate);
        let pcm = self.out.take(n).unwrap_or_else(|| vec![0i16; n]);
        let mut packet = [0u8; 1500];
        let len = match self.encoder.encode(&pcm, &mut packet) {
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
}
