//! What a desktop program that links this library does with a call, start to end: it opens
//! the account, follows the connection, answers one call, plays the caller's voice back
//! through the two sound channels, drops what is queued when the caller pauses, and after a
//! while says goodbye (a short tone), waits until it was played, hangs up and closes.
//!
//!   cargo run -p dialog-agent --example aloboss_echo -- SERVER DATA_DIR PASSWORD NUMBER [SECONDS]
//!
//! NUMBER is needed only the first time on DATA_DIR (it signs in and adds a device); later
//! the local data is opened with the password alone. A real program takes these from its own
//! settings: arguments are visible to the other processes of the machine.

use std::sync::Arc;
use std::time::Duration;

use dialog_agent::{Agent, CallOptions, EndReason, Event, Options};

const RATE: u32 = 16000;
/// Below this loudness (RMS) a frame counts as quiet.
const QUIET: f64 = 300.0;
/// This many quiet frames in a row after speech are a pause (400 ms).
const PAUSE_FRAMES: u32 = 20;

fn rms(frame: &[i16]) -> f64 {
    (frame.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / frame.len().max(1) as f64).sqrt()
}

fn tone(hz: f32, ms: u32) -> Vec<i16> {
    (0..RATE * ms / 1000).map(|i| ((i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin() * 8000.0) as i16).collect()
}

#[tokio::main]
async fn main() -> Result<(), dialog_agent::Error> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: aloboss_echo SERVER DATA_DIR PASSWORD [NUMBER] [SECONDS]");
        std::process::exit(2);
    }
    let seconds: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(30);
    let options = Options {
        server_url: args[0].clone(),
        data_dir: args[1].clone().into(),
        password: args[2].clone(),
        number: args.get(3).cloned().unwrap_or_default(),
        device_name: "AloBoss".into(),
        auto_read: true,
        allowed: vec![],
    };
    let agent = Arc::new(Agent::connect(options).await?);
    eprintln!("signed in as {}, connection {:?}", agent.me().await?.number, agent.connection_state());

    // Wait for a call; print the connection as it changes meanwhile.
    let incoming = loop {
        match agent.next_event().await {
            Some(Event::Connection { state }) => eprintln!("connection: {state:?}"),
            Some(Event::Call(c)) => break c,
            Some(Event::SignedOut) | None => {
                agent.close().await;
                return Err(dialog_agent::Error::new("not_logged_in", "signed out before a call came"));
            }
            Some(_) => {}
        }
    };
    let who = if incoming.from_name.is_empty() { incoming.from_number.clone().unwrap_or_default() } else { incoming.from_name.clone() };
    eprintln!("call {} from {who} ({:?})", incoming.call_id, incoming.from_number);
    let call = agent.answer(&incoming.call_id, CallOptions { sample_rate: RATE, ..Default::default() }).await?;
    let (mut heard, speak) = call.audio_channels();

    // Events keep coming while the call goes on; this task prints them until the agent closes.
    let printer = {
        let agent = agent.clone();
        tokio::spawn(async move {
            while let Some(event) = agent.next_event().await {
                match event {
                    Event::Connection { state } => eprintln!("connection: {state:?}"),
                    Event::Call(other) => {
                        // One call at a time here: others are refused.
                        let _ = agent.decline(&other.call_id).await;
                    }
                    Event::CallEnded { call_id, reason } => eprintln!("call {call_id}: ended: {reason}"),
                    _ => {}
                }
            }
        })
    };

    if !call.connected().await {
        eprintln!("call {}: never connected ({})", call.call_id(), call.ended().map(|r| r.to_string()).unwrap_or_default());
        agent.close().await;
        let _ = printer.await;
        return Ok(());
    }
    eprintln!("call {}: connected", call.call_id());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let (mut quiet, mut spoke) = (0u32, false);
    loop {
        match tokio::time::timeout_at(deadline, heard.recv()).await {
            // The caller hung up (or the connection was lost).
            Ok(None) => break,
            // Time is up: say goodbye.
            Err(_) => {
                call.clear();
                let _ = speak.send(tone(660.0, 300)).await;
                call.drained().await;
                call.hang_up().await;
                break;
            }
            Ok(Some(frame)) => {
                if rms(&frame) < QUIET {
                    quiet += 1;
                    if spoke && quiet == PAUSE_FRAMES {
                        // The caller paused: drop what was still queued, as a voice agent
                        // stops talking when interrupted.
                        call.clear();
                        spoke = false;
                    }
                } else {
                    quiet = 0;
                    spoke = true;
                }
                if speak.send(frame).await.is_err() {
                    break;
                }
            }
        }
    }
    let reason = call.ended().unwrap_or(EndReason::Hangup);
    eprintln!("call {}: over ({reason})", call.call_id());
    // Ends any call still on, stops the engine and closes the local data; the printer then
    // sees the end of the events.
    agent.close().await;
    let _ = printer.await;
    Ok(())
}
