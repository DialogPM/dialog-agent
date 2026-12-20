//! The agent as a child process: one JSON object per line on stdin (calls) and stdout
//! (answers and events). This is what the libraries in `sdk/agent/` for other languages
//! talk to; see `the README` for the protocol.
//!
//! Call:    `{"id": 1, "method": "ask", "params": {"to": "@ana", "text": "Deploy?"}}`
//! Answer:  `{"id": 1, "result": {"request_id": "…"}}` or `{"id": 1, "error": {"code": "…", "message": "…"}}`
//! Event:   `{"event": "message", …}` (with `session_id`, `session_title`, `session_new`,
//!          `attachments`), `{"event": "stop", …}`, `{"event": "answer", …}`,
//!          `{"event": "signed_out"}`; with calls: `{"event": "call", …}`,
//!          `{"event": "call_connected", "call_id"}`, `{"event": "call_audio", "call_id",
//!          "pcm"}`, `{"event": "call_ended", "call_id", "reason"}`. The library's
//!          `Event::Connection` is not sent: the protocol keeps its set of events.
//!
//! Calls (voice): `call_answer` `{call_id, sample_rate, relay_only?}`, `call_decline` `{call_id}`, `call`
//! `{to, sample_rate, relay_only?}`, `call_audio` `{call_id, pcm}`, `call_clear`, `call_queued`,
//! `call_hang_up`. Sound is 16-bit little-endian mono samples at the call's sample rate, in
//! base64: every `call_audio` event carries 20 ms of the other side's voice, and a
//! `call_audio` call queues sound of any length to be played to them. A call exists for the
//! other methods once `call_answer` (or `call`) has returned.
//!
//! Profile: `profile` returns `{name, status, photo}` (photo: whether one is set);
//! `set_profile` `{name?, status?, photo?, photo_base64?, remove_photo?}` changes what it names
//! (an empty `status` removes it; `photo` is the path of an image file, `photo_base64` its
//! bytes) and returns the profile.
//!
//! Calls run concurrently (a `wait` does not hold up the calls after it); answers carry the
//! id of their call.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::{Agent, Error, Request, Result};

#[cfg(feature = "calls")]
use base64::Engine as _;
#[cfg(feature = "calls")]
const BASE64: base64::engine::general_purpose::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn text_param(p: &Value, name: &str) -> Result<String> {
    p[name].as_str().map(String::from).ok_or_else(|| Error::new("invalid_input", format!("`{name}` is required")))
}

/// One call. `close` is handled by the loop.
pub async fn call(agent: &Agent, method: &str, p: &Value) -> Result<Value> {
    call_with(agent, method, p, None).await
}

/// [`call`], with where the sound of an answered voice call goes (`call_audio` events).
async fn call_with(agent: &Agent, method: &str, p: &Value, events: Option<&mpsc::UnboundedSender<Value>>) -> Result<Value> {
    #[cfg(not(feature = "calls"))]
    let _ = events;
    let done = |v: Result<crate::Outcome>| v.map(|o| serde_json::to_value(o).unwrap_or(Value::Null));
    match method {
        "me" => Ok(serde_json::to_value(agent.me().await?).unwrap_or(Value::Null)),
        "profile" => Ok(serde_json::to_value(agent.profile().await?).unwrap_or(Value::Null)),
        "set_profile" => {
            let mut update = crate::ProfileUpdate::new();
            let text = |name: &str| -> Result<Option<String>> {
                match &p[name] {
                    Value::Null => Ok(None),
                    Value::String(s) => Ok(Some(s.clone())),
                    _ => Err(Error::new("invalid_input", format!("`{name}` is a string"))),
                }
            };
            if let Some(name) = text("name")? {
                update = update.name(name);
            }
            if let Some(status) = text("status")? {
                update = update.status(status);
            }
            let photo = text("photo")?;
            let photo_base64 = text("photo_base64")?;
            let remove = p["remove_photo"].as_bool().unwrap_or(false);
            if usize::from(photo.is_some()) + usize::from(photo_base64.is_some()) + usize::from(remove) > 1 {
                return Err(Error::new("invalid_input", "one of `photo`, `photo_base64` and `remove_photo`"));
            }
            if let Some(path) = photo {
                update = update.photo(path);
            } else if let Some(data) = photo_base64 {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim()).map_err(|_| Error::new("invalid_input", "`photo_base64` is base64"))?;
                update = update.photo_bytes(bytes);
            } else if remove {
                update = update.remove_photo();
            }
            Ok(serde_json::to_value(agent.update_profile(update).await?).unwrap_or(Value::Null))
        }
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
        #[cfg(feature = "calls")]
        "call_answer" | "call" => {
            let options: crate::CallOptions = serde_json::from_value(json!({ "sample_rate": p.get("sample_rate").filter(|r| !r.is_null()).cloned().unwrap_or(json!(16000)) }))
                .map_err(|e| Error::new("invalid_input", format!("`sample_rate`: {e}")))?;
            // Optional; programs that do not send it connect as before.
            let options = crate::CallOptions { relay_only: p["relay_only"].as_bool().unwrap_or(false), ..options };
            let started = if method == "call" { agent.call(&text_param(p, "to")?, options).await? } else { agent.answer(&text_param(p, "call_id")?, options).await? };
            let reply = json!({ "call_id": started.call_id(), "sample_rate": started.sample_rate() });
            if let Some(out) = events {
                let out = out.clone();
                tokio::spawn(async move {
                    while let Some(frame) = started.recv().await {
                        if out.send(json!({ "event": "call_audio", "call_id": started.call_id(), "pcm": BASE64.encode(crate::pcm_to_le_bytes(&frame)) })).is_err() {
                            break;
                        }
                    }
                });
            }
            Ok(reply)
        }
        #[cfg(feature = "calls")]
        "call_decline" => {
            agent.decline(&text_param(p, "call_id")?).await?;
            Ok(Value::Null)
        }
        #[cfg(feature = "calls")]
        "call_audio" | "call_clear" | "call_queued" | "call_hang_up" => {
            let active = agent.active_call(&text_param(p, "call_id")?).ok_or_else(|| Error::new("not_found", "no such call in progress"))?;
            match method {
                "call_audio" => {
                    let raw = BASE64.decode(text_param(p, "pcm")?).map_err(|_| Error::new("invalid_input", "`pcm` is base64"))?;
                    if raw.len() % 2 != 0 {
                        return Err(Error::new("invalid_input", "`pcm` is 16-bit samples: an even number of bytes"));
                    }
                    active.send(&crate::pcm_from_le_bytes(&raw));
                }
                "call_clear" => active.clear(),
                "call_hang_up" => active.hang_up().await,
                _ => {}
            }
            Ok(json!({ "queued_ms": active.queued_ms() }))
        }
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
            let _ = out_tx.send(json!({ "event": "ready", "account": account, "allowed": agent.allowed(), "open_line": agent.open_line().await.unwrap_or(false) }));
        }
        Err(e) => {
            let _ = out_tx.send(json!({ "event": "error", "error": e }));
        }
    }
    let events = {
        let (agent, out) = (agent.clone(), out_tx.clone());
        tokio::spawn(async move {
            while let Some(e) = agent.next_event().await {
                // The protocol's set of events stays as it was: the connection's state is
                // for programs that link the library.
                if matches!(e, crate::Event::Connection { .. }) {
                    continue;
                }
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
            let answer = match call_with(&agent, &method, &req["params"], Some(&out)).await {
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
