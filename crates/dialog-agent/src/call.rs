//! Voice calls: an agent answers the calls people place to it from the apps, hears them and
//! speaks, and can place calls itself.
//!
//! A call is one-to-one and voice only. Its signaling travels end-to-end encrypted like the
//! messages (the engine, `engine/calls.rs`); its sound goes over a WebRTC connection this
//! library runs itself (`media.rs`), encrypted between the two devices. It offers this
//! machine's address, the one a STUN server sees and a relayed address on a TURN server
//! (`turn.rs`, over UDP, TCP or TLS), all from the server's list of STUN/TURN servers;
//! [`CallOptions::relay_only`] offers only the relayed one.
//!
//! What the program sees is plain sound: 16-bit mono samples at the rate it chose
//! ([`CallOptions::sample_rate`]), read with [`Call::recv`] in frames of exactly 20 ms and
//! written with [`Call::send`] in pieces of any length, which are played in real time one
//! after another ([`Call::clear`] drops what was not played yet, when the person interrupts;
//! [`Call::drained`] waits until all of it was sent). [`Call::audio_channels`] gives the same
//! two directions as tokio channels, for a program that hears and speaks in separate tasks.
//! Samples are `i16` in the machine's own order; [`crate::pcm_to_le_bytes`] and
//! [`crate::pcm_from_le_bytes`] convert where bytes are needed.
//!
//! ```no_run
//! # async fn demo(agent: dialog_agent::Agent) -> Result<(), dialog_agent::Error> {
//! use dialog_agent::{CallOptions, Event};
//! while let Some(event) = agent.next_event().await {
//!     if let Event::Call(incoming) = event {
//!         let call = agent.answer(&incoming.call_id, CallOptions::default()).await?;
//!         tokio::spawn(async move {
//!             while let Some(frame) = call.recv().await {
//!                 call.send(&frame); // an echo
//!             }
//!         });
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! Several calls can go on at once, each with its own [`Call`].
//!
//! **Who can call.** Anyone, any number of times: [`crate::Options::open_line`] (on by
//! default) tells the engine of this sign-in to let every caller ring, also people whose
//! conversation the agent never accepted. Without it such a caller rings only three times
//! ever, unless the agent answers one of those calls (answering accepts the conversation) or
//! writes to them. Blocked accounts, calls turned off and "calls from: accepted chats" set in
//! an app on the same account still apply, and so does a limit of three new calls a minute
//! from one caller whose conversation is not accepted.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chat_core::rpc::dispatch;
use chat_core::Core;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::media::{self, Cmd, Out, Outgoing};
use crate::{Error, Event, Result, Shared};

/// An incoming call rings this long; an outgoing one waits this long for an answer.
const RING_TIMEOUT: Duration = Duration::from_secs(60);
/// Candidates kept per call before its connection exists.
const MAX_EARLY_ICE: usize = 50;
/// Calls ringing or in progress at once; more incoming ones are told "busy".
const MAX_CALLS: usize = 64;

/// A call that is ringing: answer it with [`crate::Agent::answer`] or refuse it with
/// [`crate::Agent::decline`]. Left alone it rings for a minute and becomes a missed call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IncomingCall {
    pub call_id: String,
    pub conversation_id: String,
    /// Account id of the caller: stable, what `Options.allowed` and the other events use.
    pub from: String,
    /// The caller's 16-digit account number, as the engine knows it (None when it does not,
    /// e.g. a bot).
    #[serde(default)]
    pub from_number: Option<String>,
    /// The caller's profile name; empty while the agent does not know it (a profile comes
    /// with the caller's first message, not with a call).
    #[serde(default)]
    pub from_name: String,
    /// The caller asked for a video call. The agent answers with voice only.
    pub video: bool,
}

/// Why a call ended ([`crate::Event::CallEnded`], [`Call::ended`]). Serialized as the same
/// snake_case words the protocol of `dialog-agent run` carries ("hangup", "remote_hangup"...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EndReason {
    /// The agent ended it ([`Call::hang_up`], or [`crate::Agent::close`]).
    Hangup,
    /// The other side ended it.
    RemoteHangup,
    /// No connection, or it was lost.
    Failed,
    /// Rang here for a minute and was not answered.
    Missed,
    /// The caller gave up while it rang here.
    Cancelled,
    /// Refused: by the agent ([`crate::Agent::decline`]) or, of a call the agent placed, by
    /// the person.
    Declined,
    /// Answered or refused on another device of the agent's account.
    AnsweredElsewhere,
    /// A call the agent placed rang for a minute without an answer.
    NoAnswer,
    /// The person is in another call.
    Busy,
    /// The person has calls turned off.
    Unavailable,
    /// The person has not accepted the agent's conversation.
    NeedPermission,
}

impl EndReason {
    /// The word the protocol uses ("hangup", "remote_hangup"...).
    pub fn as_str(&self) -> &'static str {
        match self {
            EndReason::Hangup => "hangup",
            EndReason::RemoteHangup => "remote_hangup",
            EndReason::Failed => "failed",
            EndReason::Missed => "missed",
            EndReason::Cancelled => "cancelled",
            EndReason::Declined => "declined",
            EndReason::AnsweredElsewhere => "answered_elsewhere",
            EndReason::NoAnswer => "no_answer",
            EndReason::Busy => "busy",
            EndReason::Unavailable => "unavailable",
            EndReason::NeedPermission => "need_permission",
        }
    }
}

impl std::fmt::Display for EndReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the program wants the sound of a call.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CallOptions {
    /// Samples per second of what [`Call::recv`] returns and [`Call::send`] takes: 8000,
    /// 12000, 16000 (the default), 24000 or 48000.
    #[serde(default = "default_rate")]
    pub sample_rate: u32,
    /// Connect only through a relay (a TURN server of the server's list), so that the other
    /// side never learns this machine's addresses; false by default. Without a TURN server, or
    /// when it cannot be reached or refuses the credential, the call fails (`call_failed`)
    /// rather than connecting directly, as the apps do with their "relay calls" setting.
    #[serde(default)]
    pub relay_only: bool,
}

fn default_rate() -> u32 {
    16000
}

impl Default for CallOptions {
    fn default() -> Self {
        CallOptions { sample_rate: default_rate(), relay_only: false }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    Connecting,
    Connected,
    Ended(EndReason),
}

struct CallInner {
    call_id: String,
    rate: u32,
    out: Arc<Outgoing>,
    audio: tokio::sync::Mutex<mpsc::Receiver<Vec<i16>>>,
    state: watch::Receiver<State>,
    calls: Arc<Calls>,
}

/// A call in progress. Cheap to clone; every method takes `&self`.
#[derive(Clone)]
pub struct Call(Arc<CallInner>);

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call").field("call_id", &self.0.call_id).field("sample_rate", &self.0.rate).finish()
    }
}

impl Call {
    pub fn call_id(&self) -> &str {
        &self.0.call_id
    }

    pub fn sample_rate(&self) -> u32 {
        self.0.rate
    }

    /// Waits until the two devices are connected (sound flows): true. False: the call ended
    /// before that (see [`Call::ended`]). An outgoing call connects after the person answers.
    pub async fn connected(&self) -> bool {
        let mut state = self.0.state.clone();
        let reached = state.wait_for(|s| *s != State::Connecting).await.map(|s| s.clone());
        matches!(reached, Ok(State::Connected))
    }

    /// Why the call ended; None while it goes on.
    pub fn ended(&self) -> Option<EndReason> {
        match &*self.0.state.borrow() {
            State::Ended(reason) => Some(*reason),
            _ => None,
        }
    }

    /// The next 20 ms of the other side's voice: exactly [`Call::sample_rate`] / 50 samples,
    /// 16-bit mono. None: the call is over. Sound that is not read is dropped after ten
    /// seconds' worth.
    pub async fn recv(&self) -> Option<Vec<i16>> {
        self.0.audio.lock().await.recv().await
    }

    /// Queues sound to be played to the other side, after what is already queued. Any length;
    /// it is sent in real time, so a whole sentence can be written at once. Sound queued
    /// before the call connects waits for the connection.
    pub fn send(&self, pcm: &[i16]) {
        if self.ended().is_none() {
            self.0.out.push(pcm, self.0.rate);
        }
    }

    /// The two directions of sound as channels, for a program that hears in one task and
    /// speaks from another: frames of the other side's voice come out of the receiver (as
    /// from [`Call::recv`]: 20 ms each, 16-bit mono at the call's rate), and what is sent on
    /// the sender is queued as by [`Call::send`] (pieces of any length).
    ///
    /// Take them once per call, and do not use [`Call::recv`] afterwards: the receiver is fed
    /// from it, and two readers would split the frames between them. The sender may be cloned
    /// and taken again. Both end with the call: the receiver yields None, a send fails.
    /// [`Call::clear`], [`Call::queued_ms`] and [`Call::drained`] count what was sent on the
    /// channel too.
    pub fn audio_channels(&self) -> (mpsc::Receiver<Vec<i16>>, mpsc::Sender<Vec<i16>>) {
        let (tx, rx) = mpsc::channel(media::MAX_UNREAD_FRAMES);
        let call = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    frame = call.recv() => {
                        let Some(f) = frame else { break };
                        if tx.send(f).await.is_err() {
                            break;
                        }
                    }
                    // The program dropped the receiver: stop taking frames from `recv`.
                    _ = tx.closed() => break,
                }
            }
        });
        (rx, self.0.out.sender(self.0.rate))
    }

    /// Drops the queued sound that was not sent yet (the person started to speak).
    pub fn clear(&self) {
        self.0.out.clear();
    }

    /// How much queued sound is still to be sent, in milliseconds.
    pub fn queued_ms(&self) -> u64 {
        self.0.out.queued() as u64 * 1000 / self.0.rate as u64
    }

    /// Waits until everything queued so far (by [`Call::send`] or on the channel of
    /// [`Call::audio_channels`]) was handed to the network, or the call ended: wait on it
    /// before [`Call::hang_up`] so that the last words are heard. Returns at once when nothing
    /// is queued. Sound queued before the call connects is sent only once it connects.
    pub async fn drained(&self) {
        let mut state = self.0.state.clone();
        tokio::select! {
            _ = self.0.out.drained() => {}
            _ = state.wait_for(|s| matches!(s, State::Ended(_))) => {}
        }
    }

    /// Ends the call.
    pub async fn hang_up(&self) {
        self.0.calls.finish(&self.0.call_id, EndReason::Hangup, true).await;
    }
}

struct Ringing {
    from: String,
    device: u32,
    conversation_id: String,
    offer: String,
    ice: Vec<String>,
}

struct Active {
    from: String,
    /// The device we talk to; None while our own call waits for an answer.
    device: Option<u32>,
    conversation_id: String,
    outgoing: bool,
    cmd: mpsc::UnboundedSender<Cmd>,
    state: watch::Sender<State>,
    started_ms: i64,
    connected_at: Option<Instant>,
    /// Candidates that came before the answer, by device (our own call).
    early_ice: Vec<(u32, String)>,
    call: Call,
}

enum Entry {
    Ringing(Ringing),
    /// Being answered: the connection is being set up.
    Answering,
    Active(Box<Active>),
}

/// What the calls of an agent are carried by: the engine (signals end-to-end encrypted through
/// the server, the call history, the conversation list), or, in the test mode, the in-memory
/// hub of [`crate::testing`]. Everything above it (ringing, answering, the reasons, the sound)
/// is the same code for both, so a program's tests exercise what runs in production.
pub(crate) enum Link {
    Core(Core),
    #[cfg(feature = "testing")]
    Memory(crate::testing::Wire),
}

impl Link {
    async fn signal(&self, account_id: &str, call_id: &str, kind: &str, data: Value, device: Option<u32>, own: bool) -> Result<()> {
        match self {
            Link::Core(core) => dispatch(core, "call_signal", json!({ "account_id": account_id, "call_id": call_id, "kind": kind, "data": data, "target_device": device, "to_own_devices": own }))
                .await
                .map(|_| ())
                .map_err(Error::from),
            #[cfg(feature = "testing")]
            Link::Memory(wire) => wire.signal(account_id, call_id, kind, data, own),
        }
    }

    async fn record(&self, conversation_id: &str, call_id: &str, caller: &str, status: &str, duration_ms: i64, started_ms: i64) {
        let Link::Core(core) = self else { return };
        let r = dispatch(
            core,
            "record_call",
            json!({ "conversation_id": conversation_id, "call_id": call_id, "caller_account_id": caller, "status": status, "duration_ms": duration_ms, "started_at": started_ms, "video": false }),
        )
        .await;
        if let Err(e) = r {
            log::debug!("call: not recorded: {e}");
        }
    }

    /// The agent's own account id.
    async fn me(&self) -> String {
        match self {
            Link::Core(core) => dispatch(core, "get_state", Value::Null).await.ok().and_then(|s| s["account"]["id"].as_str().map(String::from)).unwrap_or_default(),
            #[cfg(feature = "testing")]
            Link::Memory(wire) => wire.account_id().to_string(),
        }
    }

    /// The caller's 16-digit number and profile name, as the agent's conversation list shows
    /// them: a program that answers for a person wants a number and a name, not only an id.
    async fn caller(&self, conversation_id: &str, from: &str) -> (Option<String>, String) {
        match self {
            Link::Core(core) => {
                let _ = from;
                let conv = dispatch(core, "get_conversation", json!({ "conversation_id": conversation_id })).await.unwrap_or(Value::Null);
                let from_number = conv["peer_number"].as_str().filter(|n| !n.is_empty()).map(String::from);
                // Without the caller's profile the title is their number: no name, then.
                let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
                let from_name = conv["title"].as_str().filter(|t| from_number.as_deref().is_none_or(|n| digits(t) != digits(n))).unwrap_or_default().to_string();
                (from_number, from_name)
            }
            #[cfg(feature = "testing")]
            Link::Memory(wire) => wire.identity_of(from),
        }
    }

    /// The STUN/TURN list (`GET /v1/calls/ice`) and the address to offer, when it is not the
    /// machine's own (the test mode keeps its sound on this machine's loopback).
    async fn media_setup(&self) -> (Value, Option<std::net::IpAddr>) {
        match self {
            Link::Core(core) => (dispatch(core, "get_ice_servers", Value::Null).await.unwrap_or(Value::Null), None),
            #[cfg(feature = "testing")]
            Link::Memory(wire) => (wire.ice_servers(), Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))),
        }
    }
}

/// The calls of an agent.
pub(crate) struct Calls {
    link: Link,
    shared: Arc<Shared>,
    table: Mutex<HashMap<String, Entry>>,
    /// Set by `close_all`: no call is answered or placed from then on.
    closing: AtomicBool,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or_default()
}

fn new_call_id() -> String {
    let b: [u8; 16] = rand::random();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The `candidate` strings of an "ice" signal.
fn candidates_of(data: &Value) -> Vec<String> {
    data["candidates"].as_array().into_iter().flatten().filter_map(|c| c["candidate"].as_str().filter(|s| !s.is_empty()).map(String::from)).collect()
}

impl Calls {
    pub(crate) fn start(link: Link, shared: Arc<Shared>, mut signals: mpsc::UnboundedReceiver<Value>) -> (Arc<Calls>, tokio::task::JoinHandle<()>) {
        let calls = Arc::new(Calls { link, shared: shared.clone(), table: Mutex::default(), closing: AtomicBool::new(false) });
        let manager = calls.clone();
        let mut gate = shared.gate.subscribe();
        let task = tokio::spawn(async move {
            // Nobody's call rings before it is settled who may command the agent.
            if gate.wait_for(|open| *open).await.is_err() {
                return;
            }
            while let Some(signal) = signals.recv().await {
                manager.on_signal(signal).await;
            }
        });
        (calls, task)
    }

    async fn signal(&self, account_id: &str, call_id: &str, kind: &str, data: Value, device: Option<u32>, own: bool) -> Result<()> {
        self.link.signal(account_id, call_id, kind, data, device, own).await
    }

    async fn record(&self, conversation_id: &str, call_id: &str, caller: &str, status: &str, duration_ms: i64, started_ms: i64) {
        self.link.record(conversation_id, call_id, caller, status, duration_ms, started_ms).await
    }

    fn emit(&self, e: Event) {
        let _ = self.shared.events.send(e);
    }

    async fn me(&self) -> String {
        self.link.me().await
    }

    /// A call signal from the engine (the payload of its `call_signal` event).
    async fn on_signal(self: &Arc<Self>, ev: Value) {
        let (Some(call_id), Some(kind), Some(from)) = (ev["call_id"].as_str(), ev["kind"].as_str(), ev["account_id"].as_str()) else { return };
        let device = ev["device_id"].as_u64().unwrap_or_default() as u32;
        let data = &ev["data"];
        if ev["from_me"] == json!(true) {
            // Answered or refused on another device of the agent's account: stop ringing here.
            if matches!(kind, "hangup" | "answer") {
                let was_ringing = {
                    let mut t = self.table.lock().unwrap();
                    matches!(t.get(call_id), Some(Entry::Ringing(_))) && t.remove(call_id).is_some()
                };
                if was_ringing {
                    self.emit(Event::CallEnded { call_id: call_id.into(), reason: EndReason::AnsweredElsewhere });
                }
            }
            return;
        }
        match kind {
            "offer" => {
                let (Some(sdp), Some(conversation_id)) = (data["sdp"].as_str(), ev["conversation_id"].as_str()) else { return };
                if !self.shared.allows(from) {
                    return;
                }
                let full = {
                    let mut t = self.table.lock().unwrap();
                    if t.contains_key(call_id) {
                        return;
                    }
                    if t.len() >= MAX_CALLS {
                        true
                    } else {
                        t.insert(call_id.into(), Entry::Ringing(Ringing { from: from.into(), device, conversation_id: conversation_id.into(), offer: sdp.into(), ice: vec![] }));
                        false
                    }
                };
                if full {
                    let _ = self.signal(from, call_id, "busy", Value::Null, Some(device), false).await;
                    self.record(conversation_id, call_id, from, "missed", 0, now_ms()).await;
                    return;
                }
                let _ = self.signal(from, call_id, "ringing", Value::Null, Some(device), false).await;
                let (from_number, from_name) = self.link.caller(conversation_id, from).await;
                self.emit(Event::Call(IncomingCall { call_id: call_id.into(), conversation_id: conversation_id.into(), from: from.into(), from_number, from_name, video: data["video"] == json!(true) }));
                let (calls, id) = (self.clone(), call_id.to_string());
                tokio::spawn(async move {
                    // Closing the agent ends the ringing itself (close_all).
                    tokio::select! {
                        _ = tokio::time::sleep(RING_TIMEOUT) => calls.stop_ringing(&id, EndReason::Missed).await,
                        _ = calls.shared.until_closed() => {}
                    }
                });
            }
            "ice" => {
                let found = candidates_of(data);
                let mut t = self.table.lock().unwrap();
                match t.get_mut(call_id) {
                    Some(Entry::Ringing(r)) if r.from == from && r.device == device => {
                        let room = MAX_EARLY_ICE.saturating_sub(r.ice.len());
                        r.ice.extend(found.into_iter().take(room));
                    }
                    Some(Entry::Active(a)) if a.from == from => match a.device {
                        Some(d) if d == device => {
                            let _ = a.cmd.send(Cmd::Ice(found));
                        }
                        None => {
                            let room = MAX_EARLY_ICE.saturating_sub(a.early_ice.len());
                            a.early_ice.extend(found.into_iter().take(room).map(|c| (device, c)));
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            "answer" => {
                let Some(sdp) = data["sdp"].as_str() else { return };
                let mut t = self.table.lock().unwrap();
                if let Some(Entry::Active(a)) = t.get_mut(call_id) {
                    // The first device that answers our call is the one we talk to.
                    if a.from == from && a.outgoing && a.device.is_none() {
                        a.device = Some(device);
                        let _ = a.cmd.send(Cmd::Answer(sdp.into()));
                        let early: Vec<String> = std::mem::take(&mut a.early_ice).into_iter().filter(|(d, _)| *d == device).map(|(_, c)| c).collect();
                        let _ = a.cmd.send(Cmd::Ice(early));
                    }
                }
            }
            "reoffer" | "renegotiate" => {
                let Some(sdp) = data["sdp"].as_str() else { return };
                let (tx, rx) = oneshot::channel();
                {
                    let t = self.table.lock().unwrap();
                    match t.get(call_id) {
                        Some(Entry::Active(a)) if a.from == from && a.device == Some(device) => {
                            let _ = a.cmd.send(Cmd::Offer(sdp.into(), tx));
                        }
                        _ => return,
                    }
                }
                match rx.await {
                    Ok(Ok(answer)) => {
                        let _ = self.signal(from, call_id, "answer", json!({ "sdp": answer }), Some(device), false).await;
                    }
                    Ok(Err(e)) => log::warn!("call: a new offer was refused: {e}"),
                    Err(_) => {}
                }
            }
            "busy" => {
                if self.is_unanswered(call_id, from) {
                    self.finish(call_id, EndReason::Busy, false).await;
                }
            }
            "hangup" => {
                let reason = data["reason"].as_str().unwrap_or_default();
                enum Is {
                    Ringing,
                    Unanswered,
                    Talking,
                    Other,
                }
                let is = match self.table.lock().unwrap().get(call_id) {
                    Some(Entry::Ringing(r)) if r.from == from => Is::Ringing,
                    Some(Entry::Active(a)) if a.from == from && a.outgoing && a.device.is_none() => Is::Unanswered,
                    // Once answered, only the device we talk to ends the call.
                    Some(Entry::Active(a)) if a.from == from && a.device == Some(device) => Is::Talking,
                    _ => Is::Other,
                };
                match is {
                    Is::Ringing => self.stop_ringing(call_id, EndReason::Cancelled).await,
                    Is::Unanswered => {
                        let why = match reason {
                            "declined" => EndReason::Declined,
                            "calls_disabled" => EndReason::Unavailable,
                            "need_permission" => EndReason::NeedPermission,
                            _ => EndReason::NoAnswer,
                        };
                        self.finish(call_id, why, false).await;
                    }
                    Is::Talking => self.finish(call_id, if reason == "failed" { EndReason::Failed } else { EndReason::RemoteHangup }, false).await,
                    Is::Other => {}
                }
            }
            _ => {}
        }
    }

    fn is_unanswered(&self, call_id: &str, from: &str) -> bool {
        matches!(self.table.lock().unwrap().get(call_id), Some(Entry::Active(a)) if a.from == from && a.outgoing && a.device.is_none())
    }

    /// A ringing call that will not be answered here: it becomes a missed call.
    async fn stop_ringing(&self, call_id: &str, reason: EndReason) {
        let ringing = {
            let mut t = self.table.lock().unwrap();
            match t.get(call_id) {
                Some(Entry::Ringing(_)) => match t.remove(call_id) {
                    Some(Entry::Ringing(r)) => Some(r),
                    _ => None,
                },
                _ => None,
            }
        };
        if let Some(r) = ringing {
            self.record(&r.conversation_id, call_id, &r.from, "missed", 0, now_ms()).await;
            self.emit(Event::CallEnded { call_id: call_id.into(), reason });
        }
    }

    pub(crate) async fn decline(&self, call_id: &str) -> Result<()> {
        let ringing = {
            let mut t = self.table.lock().unwrap();
            match t.get(call_id) {
                Some(Entry::Ringing(_)) => match t.remove(call_id) {
                    Some(Entry::Ringing(r)) => r,
                    _ => unreachable!(),
                },
                _ => return Err(Error::new("not_found", "no such ringing call")),
            }
        };
        let _ = self.signal(&ringing.from, call_id, "hangup", json!({ "reason": "declined" }), Some(ringing.device), false).await;
        let _ = self.signal("", call_id, "hangup", json!({ "reason": "declined_elsewhere" }), None, true).await;
        self.record(&ringing.conversation_id, call_id, &ringing.from, "declined", 0, now_ms()).await;
        self.emit(Event::CallEnded { call_id: call_id.into(), reason: EndReason::Declined });
        Ok(())
    }

    /// Puts a connection in the table as the call `call_id` and starts passing its sound on.
    #[allow(clippy::too_many_arguments)]
    fn activate(self: &Arc<Self>, call_id: &str, from: &str, device: Option<u32>, conversation_id: &str, outgoing: bool, rate: u32, m: media::Media) -> Call {
        let (state_tx, state_rx) = watch::channel(State::Connecting);
        // As many frames as the connection itself keeps for a slow reader.
        let (audio_tx, audio_rx) = mpsc::channel(500);
        let call = Call(Arc::new(CallInner { call_id: call_id.into(), rate, out: m.out.clone(), audio: tokio::sync::Mutex::new(audio_rx), state: state_rx, calls: self.clone() }));
        let active = Active {
            from: from.into(),
            device,
            conversation_id: conversation_id.into(),
            outgoing,
            cmd: m.cmd.clone(),
            state: state_tx,
            started_ms: now_ms(),
            connected_at: None,
            early_ice: vec![],
            call: call.clone(),
        };
        self.table.lock().unwrap().insert(call_id.into(), Entry::Active(Box::new(active)));
        let (calls, id, mut events) = (self.clone(), call_id.to_string(), m.events);
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                match e {
                    Out::Connected => {
                        let known = {
                            let mut t = calls.table.lock().unwrap();
                            match t.get_mut(&id) {
                                Some(Entry::Active(a)) => {
                                    a.connected_at = Some(Instant::now());
                                    let _ = a.state.send(State::Connected);
                                    true
                                }
                                _ => false,
                            }
                        };
                        if known {
                            calls.emit(Event::CallConnected { call_id: id.clone() });
                        }
                    }
                    Out::Audio(frame) => {
                        let _ = audio_tx.try_send(frame);
                    }
                    Out::Ended(reason) => {
                        // "closed": whoever closed it has finished the call already.
                        if reason == "failed" {
                            calls.finish(&id, EndReason::Failed, true).await;
                        }
                        break;
                    }
                }
            }
        });
        call
    }

    pub(crate) async fn answer(self: &Arc<Self>, call_id: &str, options: CallOptions) -> Result<Call> {
        if !media::valid_rate(options.sample_rate) {
            return Err(Error::new("invalid_input", "the sample rate is one of 8000, 12000, 16000, 24000, 48000"));
        }
        let ringing = {
            let mut t = self.table.lock().unwrap();
            match t.get(call_id) {
                Some(Entry::Ringing(_)) => match t.insert(call_id.into(), Entry::Answering) {
                    Some(Entry::Ringing(r)) => r,
                    _ => unreachable!(),
                },
                _ => return Err(Error::new("not_found", "no such ringing call")),
            }
        };
        let (servers, host) = self.link.media_setup().await;
        let started = media::start_with(Some(&ringing.offer), options.sample_rate, &servers, &media::MediaOptions { host, relay_only: options.relay_only }).await;
        // The caller may have given up meanwhile, or the agent may be closing.
        let still = matches!(self.table.lock().unwrap().get(call_id), Some(Entry::Answering)) && !self.closing.load(Ordering::SeqCst);
        let m = match started {
            Ok(m) if still => m,
            other => {
                self.table.lock().unwrap().remove(call_id);
                if let Ok(m) = &other {
                    let _ = m.cmd.send(Cmd::Close);
                }
                let _ = self.signal(&ringing.from, call_id, "hangup", json!({ "reason": "failed" }), Some(ringing.device), false).await;
                self.record(&ringing.conversation_id, call_id, &ringing.from, "failed", 0, now_ms()).await;
                self.emit(Event::CallEnded { call_id: call_id.into(), reason: EndReason::Failed });
                return Err(Error::new("call_failed", other.err().unwrap_or_else(|| "the caller hung up".into())));
            }
        };
        let _ = m.cmd.send(Cmd::Ice(ringing.ice.clone()));
        let sdp = m.sdp.clone();
        let call = self.activate(call_id, &ringing.from, Some(ringing.device), &ringing.conversation_id, false, options.sample_rate, m);
        if let Err(e) = self.signal(&ringing.from, call_id, "answer", json!({ "sdp": sdp, "caps": [] }), Some(ringing.device), false).await {
            self.finish(call_id, EndReason::Failed, false).await;
            return Err(e);
        }
        // Other devices of the agent's account stop ringing.
        let _ = self.signal("", call_id, "hangup", json!({ "reason": "answered_elsewhere" }), None, true).await;
        Ok(call)
    }

    pub(crate) async fn place(self: &Arc<Self>, account_id: &str, conversation_id: &str, options: CallOptions) -> Result<Call> {
        if !media::valid_rate(options.sample_rate) {
            return Err(Error::new("invalid_input", "the sample rate is one of 8000, 12000, 16000, 24000, 48000"));
        }
        if self.table.lock().unwrap().len() >= MAX_CALLS {
            return Err(Error::new("busy", "too many calls at once"));
        }
        let (servers, host) = self.link.media_setup().await;
        let m = media::start_with(None, options.sample_rate, &servers, &media::MediaOptions { host, relay_only: options.relay_only }).await.map_err(|e| Error::new("call_failed", e))?;
        if self.closing.load(Ordering::SeqCst) {
            let _ = m.cmd.send(Cmd::Close);
            return Err(Error::new("not_logged_in", "the agent is closing"));
        }
        let call_id = new_call_id();
        let sdp = m.sdp.clone();
        let call = self.activate(&call_id, account_id, None, conversation_id, true, options.sample_rate, m);
        if let Err(e) = self.signal(account_id, &call_id, "offer", json!({ "sdp": sdp, "video": false, "caps": [] }), None, false).await {
            self.remove_quietly(&call_id);
            return Err(e);
        }
        let (calls, id) = (self.clone(), call_id);
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(RING_TIMEOUT) => {}
                _ = calls.shared.until_closed() => return,
            }
            if calls.table.lock().unwrap().get(&id).is_some_and(|e| matches!(e, Entry::Active(a) if a.device.is_none())) {
                calls.finish(&id, EndReason::NoAnswer, true).await;
            }
        });
        Ok(call)
    }

    /// Takes a call that never started out of the table, without signals or history.
    fn remove_quietly(&self, call_id: &str) {
        if let Some(Entry::Active(a)) = self.table.lock().unwrap().remove(call_id) {
            let _ = a.cmd.send(Cmd::Close);
            let _ = a.state.send(State::Ended(EndReason::Failed));
        }
    }

    pub(crate) fn get(&self, call_id: &str) -> Option<Call> {
        match self.table.lock().unwrap().get(call_id) {
            Some(Entry::Active(a)) => Some(a.call.clone()),
            _ => None,
        }
    }

    /// Ends the call `call_id` (once: later calls do nothing). `notify`: tell the other side.
    pub(crate) async fn finish(&self, call_id: &str, reason: EndReason, notify: bool) {
        let a = {
            let mut t = self.table.lock().unwrap();
            match t.get(call_id) {
                Some(Entry::Active(_)) => match t.remove(call_id) {
                    Some(Entry::Active(a)) => a,
                    _ => unreachable!(),
                },
                _ => return,
            }
        };
        let _ = a.cmd.send(Cmd::Close);
        let duration_ms = a.connected_at.map(|t| t.elapsed().as_millis() as i64).unwrap_or_default();
        let talked = a.connected_at.is_some();
        if notify {
            // What the apps send: how the call went for us.
            let told = match (talked, a.outgoing, reason) {
                (_, _, EndReason::Failed) => "failed",
                (true, _, _) => "answered",
                (false, true, _) => "cancelled",
                (false, false, _) => "declined",
            };
            let _ = self.signal(&a.from, call_id, "hangup", json!({ "reason": told }), a.device, false).await;
        }
        let status = match (talked, reason) {
            (true, _) => "answered",
            (false, EndReason::Busy) => "busy",
            (false, EndReason::Declined) => "declined",
            (false, EndReason::Unavailable) => "unavailable",
            (false, EndReason::NoAnswer | EndReason::NeedPermission) => "missed",
            (false, EndReason::Hangup) if a.outgoing => "cancelled",
            _ => "failed",
        };
        let caller = if a.outgoing { self.me().await } else { a.from.clone() };
        self.record(&a.conversation_id, call_id, &caller, status, duration_ms, a.started_ms).await;
        let _ = a.state.send(State::Ended(reason));
        self.emit(Event::CallEnded { call_id: call_id.into(), reason });
    }

    /// Ends every call (the agent closes): those in progress are hung up, those ringing here
    /// become missed calls, and none is answered or placed after this.
    pub(crate) async fn close_all(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let ids: Vec<String> = self.table.lock().unwrap().keys().cloned().collect();
        for id in ids {
            // Each does nothing unless the call is in that state.
            self.stop_ringing(&id, EndReason::Missed).await;
            self.finish(&id, EndReason::Hangup, true).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_of_an_ice_signal() {
        let data = json!({"candidates": [{"candidate": "candidate:1 1 udp 2 192.0.2.7 50000 typ host", "sdpMid": "0"}, {"candidate": ""}, {"sdpMid": "0"}, 7]});
        assert_eq!(candidates_of(&data), vec!["candidate:1 1 udp 2 192.0.2.7 50000 typ host"]);
        assert!(candidates_of(&json!({})).is_empty());
        assert_eq!(new_call_id().len(), 32);
        assert_eq!(CallOptions::default().sample_rate, 16000);
        let parsed: CallOptions = serde_json::from_value(json!({})).unwrap();
        assert_eq!(parsed, CallOptions::default(), "both fields have defaults: older programs' JSON still reads");
        assert!(!parsed.relay_only);
        let relay: CallOptions = serde_json::from_value(json!({"sample_rate": 8000, "relay_only": true})).unwrap();
        assert_eq!((relay.sample_rate, relay.relay_only), (8000, true));
    }

    /// The reasons are the very words the protocol carried as strings before.
    #[test]
    fn end_reasons_as_before() {
        let all = [
            (EndReason::Hangup, "hangup"),
            (EndReason::RemoteHangup, "remote_hangup"),
            (EndReason::Failed, "failed"),
            (EndReason::Missed, "missed"),
            (EndReason::Cancelled, "cancelled"),
            (EndReason::Declined, "declined"),
            (EndReason::AnsweredElsewhere, "answered_elsewhere"),
            (EndReason::NoAnswer, "no_answer"),
            (EndReason::Busy, "busy"),
            (EndReason::Unavailable, "unavailable"),
            (EndReason::NeedPermission, "need_permission"),
        ];
        for (reason, word) in all {
            assert_eq!(serde_json::to_value(reason).unwrap(), json!(word));
            assert_eq!((reason.as_str(), reason.to_string()), (word, word.to_string()));
            assert_eq!(serde_json::from_value::<EndReason>(json!(word)).unwrap(), reason);
            // Byte for byte what stdio wrote when the reason was a String.
            let line = serde_json::to_string(&Event::CallEnded { call_id: "k1".into(), reason }).unwrap();
            assert_eq!(line, format!("{{\"event\":\"call_ended\",\"call_id\":\"k1\",\"reason\":\"{word}\"}}"));
        }
    }

    #[test]
    fn incoming_call_as_json() {
        let c = IncomingCall { call_id: "k".into(), conversation_id: "c".into(), from: "a".into(), from_number: Some("1234567812345678".into()), from_name: "Ana".into(), video: false };
        assert_eq!(
            serde_json::to_value(Event::Call(c)).unwrap(),
            json!({"event": "call", "call_id": "k", "conversation_id": "c", "from": "a", "from_number": "1234567812345678", "from_name": "Ana", "video": false})
        );
        // What an older program wrote still reads.
        let old: IncomingCall = serde_json::from_value(json!({"call_id": "k", "conversation_id": "c", "from": "a", "video": true})).unwrap();
        assert_eq!((old.from_number, old.from_name.as_str()), (None, ""));
    }
}
