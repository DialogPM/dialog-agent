//! Answers a WebRTC offer the way an agent answers a call, without a server: for checking
//! the sound against a real browser.
//!
//!   cargo run -p dialog-agent --example call_probe -- offer.sdp 8
//!
//! Prints the answer as one JSON line (`{"sdp": "…"}`), plays a 1000 Hz tone to the other
//! side for the given number of seconds and then prints what it heard as a second line:
//! `{"connected", "frames", "samples", "rms", "share_440"}` (`share_440`: how much of the
//! sound is a 440 Hz tone, the one Chrome's fake microphone plays).

use std::time::Duration;

use dialog_agent::media::{self, Cmd, Out};
use serde_json::json;

const RATE: u32 = 16000;

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let offer = std::fs::read_to_string(args.first().expect("the offer's file")).expect("a readable offer");
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(8);
    let mut m = media::start(Some(&offer), RATE, &json!({})).await.expect("the offer is accepted");
    println!("{}", json!({ "sdp": m.sdp }));
    let tone: Vec<i16> = (0..RATE as u64 * seconds).map(|i| ((i as f32 * 1000.0 * std::f32::consts::TAU / RATE as f32).sin() * 12000.0) as i16).collect();
    m.out.push(&tone, RATE);
    let (mut connected, mut frames, mut pcm) = (false, 0u32, Vec::<i16>::new());
    let end = tokio::time::Instant::now() + Duration::from_secs(seconds);
    while let Ok(Some(e)) = tokio::time::timeout_at(end, m.events.recv()).await {
        match e {
            Out::Connected => connected = true,
            Out::Audio(a) => {
                frames += 1;
                pcm.extend(a);
            }
            Out::Ended(_) => break,
        }
    }
    let _ = m.cmd.send(Cmd::Close);
    // The second half: the first is the fake microphone starting up.
    let half = &pcm[pcm.len() / 2..];
    let rms = (half.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / half.len().max(1) as f64).sqrt();
    // In windows of 50 ms, averaged: the two clocks differ a little, and over seconds that
    // would blur one long measurement.
    let w = std::f32::consts::TAU * 440.0 / RATE as f32;
    let shares: Vec<f32> = half
        .chunks_exact(RATE as usize / 20)
        .map(|win| {
            let (mut s1, mut s2, mut total) = (0f32, 0f32, 0f32);
            for &x in win {
                let s0 = x as f32 + 2.0 * w.cos() * s1 - s2;
                s2 = s1;
                s1 = s0;
                total += (x as f32).powi(2);
            }
            if total == 0.0 {
                0.0
            } else {
                (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2) / (total * win.len() as f32 / 2.0)
            }
        })
        .collect();
    let share = shares.iter().sum::<f32>() / shares.len().max(1) as f32;
    println!("{}", json!({ "connected": connected, "frames": frames, "samples": pcm.len(), "rms": rms, "share_440": share }));
}
