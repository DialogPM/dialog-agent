//! A test mode for calls, without a Dialog server: endpoints that call each other in memory,
//! for the automated tests of a program that links this library (cargo feature `testing`).
//!
//! A [`Hub`] hands out [`Endpoint`]s; each has an identity (an account id, a 16-digit number
//! and a profile name) and the call methods of [`crate::Agent`], with the same names and the
//! same types: [`Endpoint::call`], [`Endpoint::answer`], [`Endpoint::decline`],
//! [`Endpoint::active_call`], [`Endpoint::next_event`], [`Endpoint::close`]. What they return
//! is the production [`Call`], [`Event`], [`EndReason`] and [`IncomingCall`]: the code under
//! test cannot tell the difference.
//!
//! Only the signalling is in memory: what the engine would carry end-to-end encrypted through
//! the server (offer, answer, hangup...) goes straight from one endpoint to the other. The
//! calls themselves run the same code as in production: ringing, answering, the reasons a call
//! ends, and the sound, which goes through a real WebRTC connection and the Opus codec over
//! this machine's loopback (127.0.0.1, UDP). So frames are exactly 20 ms, sound is played in
//! real time, and [`Call::queued_ms`], [`Call::clear`] and [`Call::drained`] behave as they do
//! in a real call. Opus is lossy: check what was heard by its frequency or loudness, not
//! sample by sample.
//!
//! A hub made with [`Hub::with_relay`] has a small TURN server of its own on the loopback, so
//! that calls with [`CallOptions::relay_only`] connect through a relay as they would through
//! the Dialog server's TURN server ([`Hub::relayed_packets`] shows it was used).
//!
//! Not covered: signing in, the server and its delivery of signals, other devices of the same
//! account (answered elsewhere), the conversation's permission and calls turned off, NAT, a
//! real STUN or TURN server (TLS to it included), losing the connection and reconnecting
//! ([`Event::Connection`] never comes here), and the call history.
//!
//! ```
//! # tokio::runtime::Runtime::new().unwrap().block_on(async {
//! use dialog_agent::testing;
//! use dialog_agent::{CallOptions, Event};
//! let (person, agent) = testing::pair();
//! let outgoing = person.call(agent.number(), CallOptions::default()).await.unwrap();
//! let Some(Event::Call(incoming)) = agent.next_event().await else { panic!() };
//! assert_eq!(incoming.from_name, "Person");
//! let call = agent.answer(&incoming.call_id, CallOptions::default()).await.unwrap();
//! assert!(call.connected().await && outgoing.connected().await);
//! outgoing.send(&vec![1000i16; 16000]); // one second, heard in 20 ms frames
//! assert_eq!(call.recv().await.unwrap().len(), 320);
//! outgoing.hang_up().await;
//! person.close().await;
//! agent.close().await;
//! # });
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::call::{Calls, Link};
use crate::{Call, CallOptions, ConnectionState, Error, Event, Result, Shared};

/// Each endpoint is one device of its account.
const DEVICE: u32 = 1;

struct Member {
    number: String,
    name: String,
    /// Where signals for this endpoint go; None once it closed.
    signals: Option<mpsc::UnboundedSender<Value>>,
}

/// The place endpoints call each other through. Cheap to clone; every endpoint of one hub can
/// call every other one. Several hubs know nothing of each other.
#[derive(Clone, Default)]
pub struct Hub {
    members: Arc<Mutex<HashMap<String, Member>>>,
    /// The hub's TURN server ([`Hub::with_relay`]).
    relay: Option<Arc<crate::test_relay::TestRelay>>,
}

impl Hub {
    pub fn new() -> Hub {
        Hub::default()
    }

    /// A hub with a TURN server of its own on 127.0.0.1 (a small one, for tests only), in the
    /// list every endpoint's calls get, as a Dialog server's list would name a real one. Calls
    /// with [`CallOptions::relay_only`] then connect through it, and the others may use it
    /// too. Call it inside a tokio runtime; the relay stops with the last clone of the hub.
    pub async fn with_relay() -> Hub {
        Hub { members: Default::default(), relay: Some(Arc::new(crate::test_relay::TestRelay::start("test-agent", "test-relay").await)) }
    }

    /// Packets the hub's TURN server relayed so far, both ways (0 without one): a test sees
    /// that a call went through the relay.
    pub fn relayed_packets(&self) -> u64 {
        self.relay.as_ref().map_or(0, |r| r.relayed_packets())
    }

    /// The server's list of STUN/TURN servers for calls, as `GET /v1/calls/ice` gives it.
    pub(crate) fn ice_servers(&self) -> Value {
        self.relay.as_ref().map_or_else(|| json!({}), |r| r.ice_servers("test-relay"))
    }

    /// A new endpoint, with a new account id, the 16-digit account `number` and the profile
    /// `name` the endpoints it calls see in [`crate::IncomingCall`] (an empty number: `from_number` is
    /// None there, as for a caller the agent does not know). Call it inside a tokio runtime.
    pub fn endpoint(&self, number: &str, name: &str) -> Endpoint {
        let account_id = new_account_id();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (signals_tx, signals_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            events: events_tx,
            changed: Notify::new(),
            closed: Mutex::default(),
            // Nothing is marked read here.
            to_read: mpsc::unbounded_channel().0,
            allowed: Default::default(),
            // Anyone may call: settled from the start.
            gate: tokio::sync::watch::channel(true).0,
            shut: tokio::sync::watch::channel(false).0,
            connection: Mutex::new(ConnectionState::Online),
            call_signals: signals_tx.clone(),
        });
        self.members.lock().unwrap().insert(account_id.clone(), Member { number: number.trim().into(), name: name.into(), signals: Some(signals_tx) });
        let wire = Wire { hub: self.clone(), account_id: account_id.clone() };
        let (calls, call_task) = Calls::start(Link::Memory(wire), shared.clone(), signals_rx);
        Endpoint { hub: self.clone(), account_id, number: number.trim().into(), name: name.into(), shared, events: tokio::sync::Mutex::new(events_rx), calls, call_task }
    }

    /// The account id of the member `to` names: its account id or its number.
    fn find(&self, to: &str) -> Option<String> {
        let to = to.trim();
        let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
        let members = self.members.lock().unwrap();
        if members.contains_key(to) {
            return Some(to.to_string());
        }
        let wanted = digits(to);
        members.iter().find(|(_, m)| !wanted.is_empty() && digits(&m.number) == wanted).map(|(id, _)| id.clone())
    }
}

/// Two endpoints of a new hub: "Person" (number 1000000000000001) and "Agent"
/// (1000000000000002). Call it inside a tokio runtime.
pub fn pair() -> (Endpoint, Endpoint) {
    let hub = Hub::new();
    (hub.endpoint("1000000000000001", "Person"), hub.endpoint("1000000000000002", "Agent"))
}

/// An account id in the form the server gives them.
fn new_account_id() -> String {
    let b: [u8; 16] = rand::random();
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// The conversation of two accounts: the same id seen from both ends.
fn conversation_of(a: &str, b: &str) -> String {
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    format!("test-{x}-{y}")
}

/// What the engine is to the calls of an agent, for one endpoint of a hub.
pub(crate) struct Wire {
    hub: Hub,
    account_id: String,
}

impl Wire {
    pub(crate) fn account_id(&self) -> &str {
        &self.account_id
    }

    /// The STUN/TURN list of the hub.
    pub(crate) fn ice_servers(&self) -> Value {
        self.hub.ice_servers()
    }

    /// Hands a signal to the endpoint `to`, as the engine of that endpoint would report it.
    pub(crate) fn signal(&self, to: &str, call_id: &str, kind: &str, data: Value, own: bool) -> Result<()> {
        if own {
            // The account has no other devices here.
            return Ok(());
        }
        let members = self.hub.members.lock().unwrap();
        let Some(tx) = members.get(to).and_then(|m| m.signals.as_ref()) else {
            return Err(Error::new("not_found", "no such endpoint, or it was closed"));
        };
        let ev = json!({ "call_id": call_id, "kind": kind, "account_id": self.account_id, "device_id": DEVICE, "data": data, "conversation_id": conversation_of(&self.account_id, to), "from_me": false });
        tx.send(ev).map_err(|_| Error::new("not_found", "the endpoint was closed"))
    }

    /// The number and name of `account_id`, as an [`crate::IncomingCall`] carries them.
    pub(crate) fn identity_of(&self, account_id: &str) -> (Option<String>, String) {
        match self.hub.members.lock().unwrap().get(account_id) {
            Some(m) => (Some(m.number.clone()).filter(|n| !n.is_empty()), m.name.clone()),
            None => (None, String::new()),
        }
    }
}

/// One party of the test mode: the call methods of [`crate::Agent`], with the same names, and
/// its identity. Every method takes `&self`; share it behind an `Arc` like an `Agent`.
pub struct Endpoint {
    hub: Hub,
    account_id: String,
    number: String,
    name: String,
    shared: Arc<Shared>,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Event>>,
    calls: Arc<Calls>,
    call_task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint").field("account_id", &self.account_id).field("number", &self.number).field("name", &self.name).finish()
    }
}

impl Endpoint {
    /// What the endpoints it calls see as `IncomingCall::from`.
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// What they see as `IncomingCall::from_number`.
    pub fn number(&self) -> &str {
        &self.number
    }

    /// What they see as `IncomingCall::from_name`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// As [`crate::Agent::call`]: calls another endpoint of the hub, named by its account id
    /// or its number. It rings there ([`Event::Call`]) for up to a minute.
    pub async fn call(&self, to: &str, options: CallOptions) -> Result<Call> {
        let Some(account_id) = self.hub.find(to) else {
            return Err(Error::new("not_found", format!("no endpoint matches \"{to}\"")));
        };
        if account_id == self.account_id {
            return Err(Error::new("invalid_input", "that is the endpoint's own account"));
        }
        self.calls.place(&account_id, &conversation_of(&self.account_id, &account_id), options).await
    }

    /// As [`crate::Agent::answer`].
    pub async fn answer(&self, call_id: &str, options: CallOptions) -> Result<Call> {
        self.calls.answer(call_id, options).await
    }

    /// As [`crate::Agent::decline`].
    pub async fn decline(&self, call_id: &str) -> Result<()> {
        self.calls.decline(call_id).await
    }

    /// As [`crate::Agent::active_call`].
    pub fn active_call(&self, call_id: &str) -> Option<Call> {
        self.calls.get(call_id)
    }

    /// Always online: there is no server.
    pub fn connection_state(&self) -> ConnectionState {
        ConnectionState::Online
    }

    /// As [`crate::Agent::next_event`]: here only the events of calls ([`Event::Call`],
    /// [`Event::CallConnected`], [`Event::CallEnded`]). None once the endpoint was closed.
    pub async fn next_event(&self) -> Option<Event> {
        let mut events = self.events.lock().await;
        tokio::select! {
            biased;
            e = events.recv() => e,
            _ = self.shared.until_closed() => events.try_recv().ok(),
        }
    }

    /// As [`crate::Agent::close`]: the calls in progress end (the other side gets
    /// [`crate::EndReason::RemoteHangup`]), a call ringing here becomes missed, nothing can call
    /// this endpoint any more, and [`Endpoint::next_event`] returns None once the events that
    /// came before were handed out.
    pub async fn close(&self) {
        self.call_task.abort();
        if let Some(m) = self.hub.members.lock().unwrap().get_mut(&self.account_id) {
            m.signals = None;
        }
        self.calls.close_all().await;
        self.shared.shut.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EndReason;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(10);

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

    fn rms(pcm: &[i16]) -> f64 {
        (pcm.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / pcm.len().max(1) as f64).sqrt()
    }

    async fn event(e: &Endpoint) -> Event {
        tokio::time::timeout(WAIT, e.next_event()).await.expect("an event in time").expect("not closed")
    }

    async fn ended(e: &Endpoint, call_id: &str) -> EndReason {
        loop {
            if let Event::CallEnded { call_id: id, reason } = event(e).await {
                if id == call_id {
                    return reason;
                }
            }
        }
    }

    /// `from` calls `to`, which answers: the two calls, connected.
    async fn connect(from: &Endpoint, to: &Endpoint, from_rate: u32, to_rate: u32) -> (Call, Call) {
        let outgoing = from.call(to.account_id(), CallOptions { sample_rate: from_rate, ..Default::default() }).await.unwrap();
        let Event::Call(incoming) = event(to).await else { panic!("a call rings") };
        assert_eq!(incoming.call_id, outgoing.call_id());
        let answered = to.answer(&incoming.call_id, CallOptions { sample_rate: to_rate, ..Default::default() }).await.unwrap();
        assert!(tokio::time::timeout(WAIT, answered.connected()).await.unwrap());
        assert!(tokio::time::timeout(WAIT, outgoing.connected()).await.unwrap());
        (outgoing, answered)
    }

    /// At least `ms` of what the other side says, as it came: frames of exactly 20 ms.
    async fn hear(call: &Call, ms: u32) -> Vec<i16> {
        let n = call.sample_rate() as usize / 50;
        let mut pcm = Vec::new();
        while pcm.len() < n * (ms / 20) as usize {
            let frame = tokio::time::timeout(WAIT, call.recv()).await.expect("sound in time").expect("the call goes on");
            assert_eq!(frame.len(), n, "a frame is 20 ms");
            pcm.extend(frame);
        }
        pcm
    }

    /// The caller is known by its identity; both ends get the events of a connected call; each
    /// hears the other's tone in frames of 20 ms, at its own rate; one side reads through
    /// `audio_channels`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sound_both_ways() {
        let hub = Hub::new();
        let person = hub.endpoint("1234 5678 1234 5678", "Ana");
        let agent = hub.endpoint("1000000000000002", "Agent");
        let outgoing = person.call("1000-0000-0000-0002", CallOptions { sample_rate: 16000, ..Default::default() }).await.unwrap();
        let Event::Call(incoming) = event(&agent).await else { panic!("a call rings") };
        assert_eq!(incoming.call_id, outgoing.call_id());
        assert_eq!((incoming.from.as_str(), incoming.from_number.as_deref(), incoming.from_name.as_str(), incoming.video), (person.account_id(), Some("1234 5678 1234 5678"), "Ana", false));
        assert_eq!(incoming.conversation_id, conversation_of(person.account_id(), agent.account_id()));
        assert!(agent.active_call(&incoming.call_id).is_none(), "ringing, not active");
        let answered = agent.answer(&incoming.call_id, CallOptions { sample_rate: 8000, ..Default::default() }).await.unwrap();
        assert_eq!((answered.call_id(), answered.sample_rate()), (outgoing.call_id(), 8000));
        assert!(matches!(event(&agent).await, Event::CallConnected { call_id } if call_id == incoming.call_id));
        assert!(matches!(event(&person).await, Event::CallConnected { call_id } if call_id == incoming.call_id));
        assert!(outgoing.connected().await && answered.connected().await);
        assert_eq!(agent.active_call(&incoming.call_id).unwrap().call_id(), incoming.call_id);

        let (mut heard, speak) = answered.audio_channels();
        speak.send(tone(1000.0, 8000, 2000)).await.unwrap();
        outgoing.send(&tone(440.0, 16000, 2000));
        let at_person = hear(&outgoing, 1500).await;
        let mut at_agent = Vec::new();
        while at_agent.len() < 8000 * 3 / 2 {
            let frame = tokio::time::timeout(WAIT, heard.recv()).await.unwrap().unwrap();
            assert_eq!(frame.len(), 160);
            at_agent.extend(frame);
        }
        let (a, b) = (share_at(&at_agent[4000..], 440.0, 8000), share_at(&at_person[8000..], 1000.0, 16000));
        assert!(a > 0.5, "the agent hears 440 Hz: {a}");
        assert!(b > 0.5, "the person hears 1000 Hz: {b}");
        assert!(share_at(&at_agent[4000..], 1000.0, 8000) < 0.05, "and not its own tone");
        person.close().await;
        agent.close().await;
    }

    /// `queued_ms` counts down in real time, `clear` drops what waits, `drained` returns once
    /// the last frame was sent, and the other side hears silence after a clear.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn queue_clear_and_drained() {
        let (person, agent) = pair();
        let (outgoing, answered) = connect(&person, &agent, 16000, 16000).await;
        tokio::time::timeout(Duration::from_millis(100), answered.drained()).await.expect("nothing queued: at once");
        answered.send(&tone(500.0, 16000, 3000));
        let q = answered.queued_ms();
        assert!((2900..=3000).contains(&q), "three seconds queued: {q}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let q = answered.queued_ms();
        assert!((2300..=2700).contains(&q), "half a second played: {q}");
        // The person hears the tone, then the clear: silence.
        let before = hear(&outgoing, 400).await;
        assert!(rms(&before[before.len() - 3200..]) > 2000.0, "the tone is heard");
        answered.clear();
        assert_eq!(answered.queued_ms(), 0);
        tokio::time::timeout(Duration::from_millis(100), answered.drained()).await.expect("drained after a clear");
        // What was in flight and on the way still arrives; then silence.
        tokio::time::sleep(Duration::from_millis(300)).await;
        while tokio::time::timeout(Duration::from_millis(1), outgoing.recv()).await.is_ok() {}
        let after = hear(&outgoing, 400).await;
        assert!(rms(&after) < 300.0, "silence after the clear: {}", rms(&after));

        // `drained` waits for the last frame: about the length of what was queued.
        answered.send(&tone(500.0, 16000, 300));
        let t = Instant::now();
        tokio::time::timeout(WAIT, answered.drained()).await.unwrap();
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(240) && took < Duration::from_millis(1000), "drained after about 300 ms: {took:?}");
        assert_eq!(answered.queued_ms(), 0);
        // The channel's sound is counted the same way.
        let (_heard, speak) = outgoing.audio_channels();
        speak.send(tone(500.0, 16000, 1000)).await.unwrap();
        assert!(outgoing.queued_ms() >= 900);
        outgoing.clear();
        assert_eq!(outgoing.queued_ms(), 0);
        person.close().await;
        agent.close().await;
    }

    /// Each way a call ends, with the reason each side gets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_ending() {
        let (person, agent) = pair();

        // The caller hangs up.
        let (outgoing, answered) = connect(&person, &agent, 16000, 16000).await;
        let id = outgoing.call_id().to_string();
        outgoing.hang_up().await;
        assert_eq!(ended(&person, &id).await, EndReason::Hangup);
        assert_eq!(ended(&agent, &id).await, EndReason::RemoteHangup);
        assert_eq!((outgoing.ended(), answered.ended()), (Some(EndReason::Hangup), Some(EndReason::RemoteHangup)));
        assert!(tokio::time::timeout(WAIT, answered.recv()).await.unwrap().is_none(), "no more sound");
        assert!(agent.active_call(&id).is_none() && person.active_call(&id).is_none());

        // The one who answered hangs up.
        let (outgoing, answered) = connect(&person, &agent, 16000, 16000).await;
        let id = outgoing.call_id().to_string();
        answered.hang_up().await;
        assert_eq!(ended(&agent, &id).await, EndReason::Hangup);
        assert_eq!(ended(&person, &id).await, EndReason::RemoteHangup);
        assert_eq!(outgoing.ended(), Some(EndReason::RemoteHangup));

        // Declined.
        let outgoing = person.call(agent.number(), CallOptions::default()).await.unwrap();
        let Event::Call(incoming) = event(&agent).await else { panic!("a call rings") };
        agent.decline(&incoming.call_id).await.unwrap();
        assert_eq!(ended(&agent, &incoming.call_id).await, EndReason::Declined);
        assert_eq!(ended(&person, &incoming.call_id).await, EndReason::Declined);
        assert_eq!(outgoing.ended(), Some(EndReason::Declined));
        assert!(!outgoing.connected().await);
        assert_eq!(agent.decline(&incoming.call_id).await.unwrap_err().kind(), crate::ErrorKind::NotFound);
        assert!(agent.answer(&incoming.call_id, CallOptions::default()).await.is_err());

        // The caller gives up while it rings.
        let outgoing = person.call(agent.number(), CallOptions::default()).await.unwrap();
        let Event::Call(incoming) = event(&agent).await else { panic!("a call rings") };
        outgoing.hang_up().await;
        assert_eq!(ended(&person, &incoming.call_id).await, EndReason::Hangup);
        assert_eq!(ended(&agent, &incoming.call_id).await, EndReason::Cancelled);
        assert!(agent.answer(&incoming.call_id, CallOptions::default()).await.is_err(), "nothing to answer any more");

        // Closing ends the call in progress; the other side hears it end.
        let (outgoing, answered) = connect(&person, &agent, 16000, 16000).await;
        let id = outgoing.call_id().to_string();
        agent.close().await;
        assert_eq!(answered.ended(), Some(EndReason::Hangup));
        assert_eq!(ended(&person, &id).await, EndReason::RemoteHangup);
        assert_eq!(outgoing.ended(), Some(EndReason::RemoteHangup));
        // The closed endpoint hands out what came before, then None; nothing reaches it.
        let mut rest = Vec::new();
        while let Some(e) = tokio::time::timeout(WAIT, agent.next_event()).await.unwrap() {
            rest.push(e);
        }
        assert!(rest.contains(&Event::CallEnded { call_id: id, reason: EndReason::Hangup }), "{rest:?}");
        assert_eq!(person.call(agent.number(), CallOptions::default()).await.unwrap_err().kind(), crate::ErrorKind::NotFound);
        assert!(agent.call(person.number(), CallOptions::default()).await.is_err(), "a closed endpoint places no call");
        person.close().await;
        while tokio::time::timeout(WAIT, person.next_event()).await.unwrap().is_some() {}
    }

    /// Closing while a call rings here: it becomes missed. Invalid input is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_while_ringing_and_bad_input() {
        let (person, agent) = pair();
        assert_eq!(person.call(person.number(), CallOptions::default()).await.unwrap_err().kind(), crate::ErrorKind::InvalidInput);
        assert_eq!(person.call("nobody", CallOptions::default()).await.unwrap_err().kind(), crate::ErrorKind::NotFound);
        assert_eq!(person.call(agent.number(), CallOptions { sample_rate: 44100, ..Default::default() }).await.unwrap_err().kind(), crate::ErrorKind::InvalidInput);
        let _outgoing = person.call(agent.account_id(), CallOptions::default()).await.unwrap();
        let Event::Call(incoming) = event(&agent).await else { panic!("a call rings") };
        assert_eq!(agent.answer(&incoming.call_id, CallOptions { sample_rate: 11025, ..Default::default() }).await.unwrap_err().kind(), crate::ErrorKind::InvalidInput);
        agent.close().await;
        assert_eq!(ended(&agent, &incoming.call_id).await, EndReason::Missed);
        assert!(agent.next_event().await.is_none());
        person.close().await;
    }

    /// Two calls at once to the same endpoint, each with its own id and its own sound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_calls_at_once() {
        let hub = Hub::new();
        let (ana, ion, agent) = (hub.endpoint("1000000000000001", "Ana"), hub.endpoint("1000000000000003", "Ion"), hub.endpoint("1000000000000002", "Agent"));
        let from_ana = ana.call(agent.number(), CallOptions::default()).await.unwrap();
        let from_ion = ion.call(agent.number(), CallOptions::default()).await.unwrap();
        assert_ne!(from_ana.call_id(), from_ion.call_id());
        let mut ringing = HashMap::new();
        while ringing.len() < 2 {
            if let Event::Call(c) = event(&agent).await {
                ringing.insert(c.from_name.clone(), c);
            }
        }
        assert_eq!((ringing["Ana"].call_id.as_str(), ringing["Ion"].call_id.as_str()), (from_ana.call_id(), from_ion.call_id()));
        let to_ana = agent.answer(from_ana.call_id(), CallOptions::default()).await.unwrap();
        let to_ion = agent.answer(from_ion.call_id(), CallOptions::default()).await.unwrap();
        for c in [&to_ana, &to_ion, &from_ana, &from_ion] {
            assert!(tokio::time::timeout(WAIT, c.connected()).await.unwrap());
        }
        assert!(agent.active_call(from_ana.call_id()).is_some() && agent.active_call(from_ion.call_id()).is_some());
        from_ana.send(&tone(440.0, 16000, 2000));
        from_ion.send(&tone(1000.0, 16000, 2000));
        to_ana.send(&tone(700.0, 16000, 2000));
        let (a, i, back) = (hear(&to_ana, 1500).await, hear(&to_ion, 1500).await, hear(&from_ana, 1500).await);
        assert!(share_at(&a[8000..], 440.0, 16000) > 0.5 && share_at(&a[8000..], 1000.0, 16000) < 0.05, "Ana's call carries Ana's voice");
        assert!(share_at(&i[8000..], 1000.0, 16000) > 0.5 && share_at(&i[8000..], 440.0, 16000) < 0.05, "Ion's call carries Ion's voice");
        assert!(share_at(&back[8000..], 700.0, 16000) > 0.5, "Ana hears the agent");
        // One ends; the other goes on.
        from_ion.hang_up().await;
        assert_eq!(ended(&agent, from_ion.call_id()).await, EndReason::RemoteHangup);
        assert!(to_ana.ended().is_none() && agent.active_call(from_ana.call_id()).is_some());
        agent.close().await;
        assert_eq!(ended(&ana, from_ana.call_id()).await, EndReason::RemoteHangup);
        ana.close().await;
        ion.close().await;
    }
}
