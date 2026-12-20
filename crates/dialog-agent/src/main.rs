//! `dialog-agent`: an agent's Dialog account as a child process (see `dialog_agent::stdio`).
//!
//!   dialog-agent register --name "Deploy agent"    creates the account, prints its number
//!   dialog-agent run                               signs in and serves calls on stdin/stdout
//!
//! Settings come from the environment, never from arguments (arguments are visible to every
//! process of the machine): DIALOG_AGENT_SERVER, DIALOG_AGENT_NUMBER, DIALOG_AGENT_PASSWORD,
//! DIALOG_AGENT_DATA, DIALOG_AGENT_DEVICE, DIALOG_AGENT_ALLOWED, DIALOG_AGENT_OPEN_LINE.

use std::sync::Arc;

use dialog_agent::{stdio, Agent, Options};
use serde_json::json;

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("dialog-agent: {e}");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    // Logs go to stderr: stdout carries the protocol.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = Options::from_env().unwrap_or_else(|e| fail(e));
    match args.first().map(String::as_str) {
        Some("register") => {
            let name = match args.get(1).map(String::as_str) {
                Some("--name") => args.get(2).cloned().unwrap_or_default(),
                _ => String::new(),
            };
            let (agent, registered) = Agent::register(&options.server_url, &options.password, &options.data_dir, &name).await.unwrap_or_else(|e| fail(e));
            println!("{}", json!({ "account": registered.account, "recovery_phrase": registered.recovery_phrase }));
            agent.close().await;
        }
        Some("run") => {
            let agent = Arc::new(Agent::connect(options).await.unwrap_or_else(|e| fail(e)));
            stdio::serve(agent, tokio::io::stdin(), tokio::io::stdout()).await;
        }
        _ => fail("usage: dialog-agent register [--name NAME] | dialog-agent run   (settings in DIALOG_AGENT_* environment variables)"),
    }
}
