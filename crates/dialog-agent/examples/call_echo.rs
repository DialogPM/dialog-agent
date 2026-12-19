//! An agent that answers every call and plays the caller's own voice back, one second late:
//! for trying calls from the apps.
//!
//!   cargo run -p dialog-agent --example call_echo -- register "Echo"   # once: a new account
//!   cargo run -p dialog-agent --example call_echo                      # answers calls
//!
//! Settings in the DIALOG_AGENT_* environment variables, as for the `dialog-agent` program.
//! What happens is logged on stderr: who is ringing, when sound flows, how much was heard.

use std::sync::Arc;

use dialog_agent::{Agent, Call, CallOptions, Event, Options};

const RATE: u32 = 16000;

fn tone(hz: f32, ms: u32) -> Vec<i16> {
    (0..RATE * ms / 1000).map(|i| ((i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin() * 8000.0) as i16).collect()
}

async fn echo(call: Call) {
    // Two short beeps, then a second of silence: what the caller says comes back after it.
    call.send(&tone(880.0, 150));
    call.send(&vec![0; RATE as usize / 10]);
    call.send(&tone(880.0, 150));
    call.send(&vec![0; RATE as usize]);
    eprintln!("call {}: connected = {}", call.call_id(), call.connected().await);
    let (mut frames, mut energy, mut samples) = (0u64, 0f64, 0u64);
    while let Some(frame) = call.recv().await {
        frames += 1;
        samples += frame.len() as u64;
        energy += frame.iter().map(|&x| (x as f64).powi(2)).sum::<f64>();
        if frames % 250 == 0 {
            eprintln!("call {}: {} s heard, loudness {:.0}", call.call_id(), samples / RATE as u64, (energy / samples.max(1) as f64).sqrt());
        }
        call.send(&frame);
    }
    eprintln!("call {}: over ({}), {} frames heard, loudness {:.0}", call.call_id(), call.ended().map(|r| r.to_string()).unwrap_or_default(), frames, (energy / samples.max(1) as f64).sqrt());
}

#[tokio::main]
async fn main() -> Result<(), dialog_agent::Error> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = Options::from_env()?;
    let agent = if args.first().map(String::as_str) == Some("register") {
        let (agent, made) = Agent::register(&options.server_url, &options.password, &options.data_dir, args.get(1).map(String::as_str).unwrap_or("Echo")).await?;
        println!("{}", made.account.number);
        agent
    } else {
        Agent::connect(options).await?
    };
    let agent = Arc::new(agent);
    eprintln!("ready: {}", agent.me().await?.number);
    while let Some(event) = agent.next_event().await {
        match event {
            Event::Call(incoming) => {
                eprintln!("call {}: ringing, video = {}", incoming.call_id, incoming.video);
                match agent.answer(&incoming.call_id, CallOptions { sample_rate: RATE, ..Default::default() }).await {
                    Ok(call) => {
                        tokio::spawn(echo(call));
                    }
                    Err(e) => eprintln!("call {}: not answered: {}", incoming.call_id, e.message),
                }
            }
            Event::CallEnded { call_id, reason } => eprintln!("call {call_id}: ended: {reason}"),
            Event::SignedOut => break,
            _ => {}
        }
    }
    agent.close().await;
    Ok(())
}
