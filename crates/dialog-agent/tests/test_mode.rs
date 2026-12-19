//! How a program that links this library tests its handling of calls without a Dialog server,
//! with the test mode (feature `testing`):
//!
//!   cargo test -p dialog-agent --features testing --test test_mode
//!
//! The program writes its call handling against a small enum of its own, `Phone`, that holds
//! the real [`Agent`] in production and a [`testing::Endpoint`] in its tests; both have the
//! same call methods and give the same `Call`, `Event` and `EndReason`, so the code under test
//! is the code that runs.

use std::time::Duration;

use dialog_agent::{testing, Agent, Call, CallOptions, EndReason, Event, Result};

/// What the program's code talks to.
#[allow(dead_code)]
enum Phone {
    Real(Agent),
    Test(testing::Endpoint),
}

impl Phone {
    async fn next_event(&self) -> Option<Event> {
        match self {
            Phone::Real(a) => a.next_event().await,
            Phone::Test(e) => e.next_event().await,
        }
    }

    async fn answer(&self, call_id: &str, options: CallOptions) -> Result<Call> {
        match self {
            Phone::Real(a) => a.answer(call_id, options).await,
            Phone::Test(e) => e.answer(call_id, options).await,
        }
    }

    async fn decline(&self, call_id: &str) -> Result<()> {
        match self {
            Phone::Real(a) => a.decline(call_id).await,
            Phone::Test(e) => e.decline(call_id).await,
        }
    }
}

const RATE: u32 = 16000;

fn tone(hz: f32, ms: u32) -> Vec<i16> {
    (0..RATE * ms / 1000).map(|i| ((i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin() * 10000.0) as i16).collect()
}

/// How much of `pcm` is at `hz`, against its whole energy (Goertzel): near 1 for that tone.
fn share_at(pcm: &[i16], hz: f32) -> f32 {
    let w = std::f32::consts::TAU * hz / RATE as f32;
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

/// The program's own code, the part under test: refuses callers without a number, answers
/// the first other call, greets (a 600 Hz tone stands for speech), waits until the greeting
/// was played, then repeats what it hears until the call ends. Returns why it ended.
async fn handle_one_call(phone: &Phone) -> Option<EndReason> {
    let call = loop {
        match phone.next_event().await? {
            Event::Call(c) if c.from_number.is_none() => {
                let _ = phone.decline(&c.call_id).await;
            }
            Event::Call(c) => break phone.answer(&c.call_id, CallOptions { sample_rate: RATE, ..Default::default() }).await.ok()?,
            _ => {}
        }
    };
    if !call.connected().await {
        return call.ended();
    }
    call.send(&tone(600.0, 400));
    call.drained().await;
    let (mut heard, speak) = call.audio_channels();
    while let Some(frame) = heard.recv().await {
        if speak.send(frame).await.is_err() {
            break;
        }
    }
    // The call ended (the receiver yields None then).
    call.ended()
}

async fn hear(call: &Call, ms: u32) -> Vec<i16> {
    let mut pcm = Vec::new();
    while pcm.len() < (RATE * ms / 1000) as usize {
        let frame = tokio::time::timeout(Duration::from_secs(10), call.recv()).await.expect("sound in time").expect("the call goes on");
        assert_eq!(frame.len(), (RATE / 50) as usize, "frames of 20 ms");
        pcm.extend(frame);
    }
    pcm
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn greets_then_repeats_what_it_hears() {
    let hub = testing::Hub::new();
    let stranger = hub.endpoint("", "Unknown");
    let person = hub.endpoint("1234567812345678", "Ana");
    let agent = Phone::Test(hub.endpoint("1000000000000002", "Agent"));
    let Phone::Test(endpoint) = &agent else { unreachable!() };
    let agent_number = endpoint.number().to_string();
    let program = tokio::spawn(async move { handle_one_call(&agent).await });

    // A caller without a number is refused.
    let refused = stranger.call(&agent_number, CallOptions::default()).await.unwrap();
    assert!(!refused.connected().await);
    assert_eq!(refused.ended(), Some(EndReason::Declined));

    let call = person.call(&agent_number, CallOptions { sample_rate: RATE, ..Default::default() }).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(10), call.connected()).await.unwrap(), "answered");
    // The greeting: find where the tone starts, then check the 200 ms after.
    let mut greeting = hear(&call, 300).await;
    while share_at(&greeting[greeting.len() - 3200..], 600.0) < 0.5 {
        greeting.extend(hear(&call, 20).await);
        assert!(greeting.len() < RATE as usize * 3, "a greeting within three seconds");
    }
    // Speak; what comes back is the same tone.
    call.send(&tone(440.0, 1500));
    let mut back = Vec::new();
    while back.len() < RATE as usize * 3 && (back.len() < 3200 || share_at(&back[back.len() - 3200..], 440.0) < 0.5) {
        back.extend(hear(&call, 20).await);
    }
    assert!(share_at(&back[back.len() - 3200..], 440.0) > 0.5, "the echo of 440 Hz");
    call.hang_up().await;
    let why = tokio::time::timeout(Duration::from_secs(10), program).await.unwrap().unwrap();
    assert_eq!(why, Some(EndReason::RemoteHangup));
    person.close().await;
    stranger.close().await;
}

/// A program that answers through a relay only (`CallOptions::relay_only`), tested with a hub
/// that has a TURN server of its own on the loopback: the call connects, sound flows both ways,
/// and it went through the relay. On a hub without one, such a call cannot be answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_only_through_the_hubs_relay() {
    let hub = testing::Hub::with_relay().await;
    let person = hub.endpoint("1234567812345678", "Ana");
    let agent = hub.endpoint("1000000000000002", "Agent");
    let call = person.call(agent.number(), CallOptions { sample_rate: RATE, ..Default::default() }).await.unwrap();
    let Some(Event::Call(incoming)) = agent.next_event().await else { panic!("no call") };
    let answered = agent.answer(&incoming.call_id, CallOptions { sample_rate: RATE, relay_only: true }).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(10), answered.connected()).await.unwrap(), "connected through the relay");
    call.send(&tone(440.0, 1500));
    answered.send(&tone(1000.0, 1500));
    let heard = hear(&answered, 1000).await;
    let back = hear(&call, 1000).await;
    assert!(share_at(&heard[RATE as usize / 2..], 440.0) > 0.5, "the agent hears the person");
    assert!(share_at(&back[RATE as usize / 2..], 1000.0) > 0.5, "the person hears the agent");
    assert!(hub.relayed_packets() > 50, "through the hub's relay: {}", hub.relayed_packets());
    call.hang_up().await;
    person.close().await;
    agent.close().await;

    let hub = testing::Hub::new();
    let (person, agent) = (hub.endpoint("1234567812345678", "Ana"), hub.endpoint("1000000000000002", "Agent"));
    let _call = person.call(agent.number(), CallOptions::default()).await.unwrap();
    let Some(Event::Call(incoming)) = agent.next_event().await else { panic!("no call") };
    let err = agent.answer(&incoming.call_id, CallOptions { relay_only: true, ..Default::default() }).await.unwrap_err();
    assert_eq!(err.code, "call_failed");
    assert_eq!(hub.relayed_packets(), 0);
    person.close().await;
    agent.close().await;
}
