//! The agent as a child process: one JSON object per line on stdin (calls) and stdout
//! (answers and events). This is what the libraries in `sdk/agent/` for other languages
//! talk to; see `the README` for the protocol.
//!
//! Call:    `{"id": 1, "method": "ask", "params": {"to": "@ana", "text": "Deploy?"}}`
//! Answer:  `{"id": 1, "result": {"request_id": "…"}}` or `{"id": 1, "error": {"code": "…", "message": "…"}}`
//! Event:   `{"event": "message", …}` (with `session_id`, `session_title`, `session_new`,
//!          `attachments`), `{"event": "stop", …}`, `{"event": "answer", …}`,
//!          `{"event": "signed_out"}`
//!
//! Calls run concurrently (a `wait` does not hold up the calls after it); answers carry the
//! id of their call.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::{Agent, Error, Request, Result};

fn text_param(p: &Value, name: &str) -> Result<String> {
    p[name].as_str().map(String::from).ok_or_else(|| Error::new("invalid_input", format!("`{name}` is required")))
}

/// One call. `close` is handled by the loop.
pub async fn call(agent: &Agent, method: &str, p: &Value) -> Result<Value> {
    let done = |v: Result<crate::Outcome>| v.map(|o| serde_json::to_value(o).unwrap_or(Value::Null));
    match method {
        "me" => Ok(serde_json::to_value(agent.me().await?).unwrap_or(Value::Null)),
        "send" => {
            let id = agent.send_in(&text_param(p, "to")?, &text_param(p, "text")?, p["session_id"].as_str()).await?;
            Ok(json!({ "message_id": id }))
        }
        "working" => {
            agent.working(&text_param(p, "to")?, p["status"].as_str().unwrap_or_default()).await?;
            Ok(Value::Null)
        }
        "idle" => {
            agent.idle(&text_param(p, "to")?).await?;
            Ok(Value::Null)
        }
        "send_file" => {
            let id = agent.send_file(&text_param(p, "to")?, text_param(p, "path")?, p["caption"].as_str(), p["session_id"].as_str()).await?;
            Ok(json!({ "message_id": id }))
        }
        "download" => {
            let path = agent.download(&text_param(p, "message_id")?, &text_param(p, "attachment_id")?).await?;
            Ok(json!({ "path": path.to_string_lossy() }))
        }
        "set_commands" => {
            let commands: Vec<crate::Command> = serde_json::from_value(p["commands"].clone()).map_err(|e| Error::new("invalid_input", format!("`commands`: {e}")))?;
            agent.set_commands(&text_param(p, "to")?, &commands).await?;
            Ok(Value::Null)
        }
        "set_session_title" => {
            agent.set_session_title(&text_param(p, "to")?, &text_param(p, "session_id")?, &text_param(p, "title")?).await?;
            Ok(Value::Null)
        }
        "ask" => {
            let to = text_param(p, "to")?;
            let request: Request = serde_json::from_value(p.clone()).map_err(|e| Error::new("invalid_input", e.to_string()))?;
            let id = agent.ask(&to, request).await?;
            Ok(json!({ "request_id": id }))
        }
        "wait" => {
            let timeout = p["timeout"].as_f64().filter(|t| *t >= 0.0).map(Duration::from_secs_f64);
            done(agent.wait(&text_param(p, "request_id")?, timeout).await)
        }
        "outcome" => done(agent.outcome(&text_param(p, "request_id")?).await),
        "cancel" => done(agent.cancel(&text_param(p, "request_id")?).await),
        "rpc" => agent.rpc(&text_param(p, "command")?, p["params"].clone()).await,
        _ => Err(Error::new("invalid_input", format!("unknown method {method}"))),
    }
}

/// Serves `agent` on the given streams until `close` is called or the input ends.
pub async fn serve<R, W>(agent: Arc<Agent>, input: R, mut output: W)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        while let Some(v) = out_rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    // "ready" is always the first line; what happened while the agent was away follows.
    match agent.me().await {
        Ok(account) => {
            let _ = out_tx.send(json!({ "event": "ready", "account": account, "allowed": agent.allowed() }));
        }
        Err(e) => {
            let _ = out_tx.send(json!({ "event": "error", "error": e }));
        }
    }
    let events = {
        let (agent, out) = (agent.clone(), out_tx.clone());
        tokio::spawn(async move {
            while let Some(e) = agent.next_event().await {
                if out.send(serde_json::to_value(&e).unwrap_or(Value::Null)).is_err() {
                    break;
                }
            }
        })
    };
    let mut lines = BufReader::new(input).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            let _ = out_tx.send(json!({ "id": null, "error": Error::new("invalid_input", "a call is one JSON object on one line") }));
            continue;
        };
        let id = req["id"].clone();
        let method = req["method"].as_str().unwrap_or_default().to_string();
        if method == "close" {
            let _ = out_tx.send(json!({ "id": id, "result": null }));
            break;
        }
        let (agent, out) = (agent.clone(), out_tx.clone());
        tokio::spawn(async move {
            let answer = match call(&agent, &method, &req["params"]).await {
                Ok(result) => json!({ "id": id, "result": result }),
                Err(error) => json!({ "id": id, "error": error }),
            };
            let _ = out.send(answer);
        });
    }
    events.abort();
    agent.close().await;
    drop(out_tx);
    let _ = writer.await;
}
