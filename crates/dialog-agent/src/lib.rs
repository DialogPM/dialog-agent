//! Dialog for AI agents.
//!
//! An agent is a program with its own Dialog account (an account number and a password, like
//! any account). It signs in with [`Agent::connect`], and from then on it is a contact of the
//! people who write to it: messages are end-to-end encrypted both ways, nothing goes through
//! the Bot API.
//!
//! What an agent does that a person's app does not: it **asks structured questions**. A
//! [`Request`] is a question with options ("Deploy to production?" Approve / Deny, a list to
//! choose from, a free-text answer). The person sees it as a card with buttons, gets a
//! notification, taps an answer, and the agent receives an [`Outcome`]: which request, which
//! options, any text, or that it expired or was cancelled.
//!
//! ```no_run
//! # async fn demo() -> Result<(), dialog_agent::Error> {
//! use dialog_agent::{Agent, Options, Request};
//! let agent = Agent::connect(Options::from_env()?).await?;
//! let outcome = agent
//!     .ask_and_wait("@ana", Request::confirm("Pay invoice 1042 (200 lei)?").expires_in(600))
//!     .await?;
//! if outcome.approved() { /* pay */ }
//! # Ok(()) }
//! ```
//!
//! The local data of the agent (keys, messages) is in `data_dir`, locked with the account
//! password: nothing is kept in an operating system keystore, and the password is never
//! written to disk.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat_core::rpc::dispatch;
use chat_core::{Core, CoreConfig, EventSink};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

pub mod stdio;

/// Why a call failed: `code` is stable ("invalid_password", "not_found", "invalid_input",
/// "network"...), `message` is for people.
#[derive(Debug, Clone, Serialize)]
pub struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Error { code: code.into(), message: message.into() }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

impl From<chat_core::CoreError> for Error {
    fn from(e: chat_core::CoreError) -> Self {
        // "InvalidPassword" -> "invalid_password"
        let mut code = String::new();
        for (i, c) in format!("{:?}", e.code).chars().enumerate() {
            if c.is_ascii_uppercase() && i > 0 {
                code.push('_');
            }
            code.push(c.to_ascii_lowercase());
        }
        Error { code, message: e.message }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// How to sign in.
#[derive(Clone)]
pub struct Options {
    /// The Dialog server, e.g. `https://chat.dialog.pm`.
    pub server_url: String,
    /// The agent's 16-digit account number.
    pub number: String,
    pub password: String,
    /// Where the agent keeps its keys and messages (one directory per account).
    pub data_dir: PathBuf,
    /// The name of this sign-in in the account's device list.
    pub device_name: String,
    /// Mark conversations as read when a message arrives (the person sees "read").
    pub auto_read: bool,
}

impl Options {
    /// From the environment: `DIALOG_AGENT_SERVER` (default https://chat.dialog.pm),
    /// `DIALOG_AGENT_NUMBER`, `DIALOG_AGENT_PASSWORD`, `DIALOG_AGENT_DATA` (default
    /// `./dialog-agent-data`), `DIALOG_AGENT_DEVICE` (default "Agent").
    pub fn from_env() -> Result<Self> {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        Ok(Options {
            server_url: var("DIALOG_AGENT_SERVER").unwrap_or_else(|| DEFAULT_SERVER.into()),
            number: var("DIALOG_AGENT_NUMBER").unwrap_or_default(),
            password: var("DIALOG_AGENT_PASSWORD").ok_or_else(|| Error::new("invalid_input", "DIALOG_AGENT_PASSWORD is not set"))?,
            data_dir: var("DIALOG_AGENT_DATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("dialog-agent-data")),
            device_name: var("DIALOG_AGENT_DEVICE").unwrap_or_else(|| "Agent".into()),
            auto_read: true,
        })
    }
}

pub const DEFAULT_SERVER: &str = "https://chat.dialog.pm";

/// The agent's own account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub account_id: String,
    /// The 16-digit number people use to find the agent.
    pub number: String,
    pub username: Option<String>,
    pub name: String,
}

/// A newly created account: `recovery_phrase` is shown once and is the only way to recover
/// the account if the password is lost.
#[derive(Debug, Clone, Serialize)]
pub struct Registered {
    pub account: Account,
    pub recovery_phrase: Vec<String>,
}

/// A structured question.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Request {
    /// The question.
    pub text: String,
    /// "confirm" | "single" | "multi" | "text"
    #[serde(default = "confirm_kind")]
    pub kind: String,
    #[serde(default)]
    pub options: Vec<Choice>,
    /// The person may add (or answer only with) free text.
    #[serde(default)]
    pub allow_text: bool,
    /// Seconds until the request expires (at most 30 days); None: it stays open.
    #[serde(default)]
    pub expires_in: Option<i64>,
}

fn confirm_kind() -> String {
    "confirm".into()
}

/// One option of a [`Request`]. `id` is what comes back in the [`Outcome`]; left out, the
/// options are numbered "1", "2"...
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Choice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
}

impl Request {
    /// Approve / Deny. The outcome's option is "approve" or "deny".
    pub fn confirm(text: impl Into<String>) -> Self {
        Request { text: text.into(), kind: "confirm".into(), ..Default::default() }
    }

    /// Approve / Deny with the agent's own words on the two buttons.
    pub fn confirm_with(text: impl Into<String>, approve: &str, deny: &str) -> Self {
        let options = vec![Choice { id: Some("approve".into()), label: approve.into() }, Choice { id: Some("deny".into()), label: deny.into() }];
        Request { text: text.into(), kind: "confirm".into(), options, ..Default::default() }
    }

    /// One of `options` (pairs of id and label).
    pub fn choose(text: impl Into<String>, options: &[(&str, &str)]) -> Self {
        Request { text: text.into(), kind: "single".into(), options: choices(options), ..Default::default() }
    }

    /// Any number of `options`.
    pub fn choose_many(text: impl Into<String>, options: &[(&str, &str)]) -> Self {
        Request { text: text.into(), kind: "multi".into(), options: choices(options), ..Default::default() }
    }

    /// A free-text answer.
    pub fn text(text: impl Into<String>) -> Self {
        Request { text: text.into(), kind: "text".into(), ..Default::default() }
    }

    pub fn allow_text(mut self) -> Self {
        self.allow_text = true;
        self
    }

    pub fn expires_in(mut self, seconds: i64) -> Self {
        self.expires_in = Some(seconds);
        self
    }
}

fn choices(options: &[(&str, &str)]) -> Vec<Choice> {
    options.iter().map(|(id, label)| Choice { id: Some(id.to_string()), label: label.to_string() }).collect()
}

/// Where a request stands.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Outcome {
    /// The id [`Agent::ask`] returned.
    pub request_id: String,
    pub conversation_id: String,
    /// "open" | "answered" | "cancelled" | "expired"
    pub state: String,
    /// Ids of the chosen options (empty unless answered).
    pub options: Vec<String>,
    /// The free text of the answer.
    pub text: Option<String>,
    /// When the answer was given (ms since the epoch).
    pub answered_at: Option<i64>,
}

impl Outcome {
    pub fn answered(&self) -> bool {
        self.state == "answered"
    }

    /// The person pressed Approve on a "confirm" request.
    pub fn approved(&self) -> bool {
        self.answered() && self.options.iter().any(|o| o == "approve")
    }

    /// The single chosen option, if exactly one was chosen.
    pub fn choice(&self) -> Option<&str> {
        match self.options.as_slice() {
            [one] if self.answered() => Some(one),
            _ => None,
        }
    }

    fn from_message(m: &Value) -> Option<Outcome> {
        let p = m.get("prompt").filter(|p| p.is_object())?;
        let answer = p.get("answer").filter(|a| a.is_object());
        Some(Outcome {
            request_id: m["id"].as_str()?.to_string(),
            conversation_id: m["conversation_id"].as_str().unwrap_or_default().to_string(),
            state: p["state"].as_str().unwrap_or("open").to_string(),
            options: answer
                .and_then(|a| a["options"].as_array())
                .map(|o| o.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            text: answer.and_then(|a| a["text"].as_str()).map(String::from),
            answered_at: answer.and_then(|a| a["at"].as_i64()),
        })
    }
}

/// A message a person wrote to the agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Incoming {
    pub message_id: String,
    /// Pass it as `to` to answer in the same conversation.
    pub conversation_id: String,
    /// Account id of the sender.
    pub from: String,
    pub from_name: String,
    pub text: Option<String>,
    /// "text" | "image" | "file" | "voice" | "video" | "location" | "contact"
    pub kind: String,
    pub sent_at: i64,
}

/// What [`Agent::next_event`] returns.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Someone wrote to the agent.
    Message(Incoming),
    /// A request of the agent was answered or cancelled. (Expiry has no event: see
    /// [`Agent::wait`].)
    Answer(Outcome),
    /// The server no longer accepts this sign-in (removed from the account's devices, account
    /// deleted, signed out elsewhere).
    SignedOut,
}

struct Shared {
    events: mpsc::UnboundedSender<Event>,
    /// Wakes `wait`.
    changed: Notify,
    /// Requests whose closing was already reported.
    closed: Mutex<HashSet<String>>,
    /// Incoming messages to mark as read.
    to_read: mpsc::UnboundedSender<String>,
}

struct Sink(Arc<Shared>);

impl EventSink for Sink {
    fn emit(&self, event: &str, payload: Value) {
        match event {
            "message" => {
                let m = &payload["message"];
                if m["outgoing"] == json!(true) {
                    if let Some(o) = Outcome::from_message(m) {
                        self.0.changed.notify_waiters();
                        if (o.state == "answered" || o.state == "cancelled") && self.0.closed.lock().unwrap().insert(o.request_id.clone()) {
                            let _ = self.0.events.send(Event::Answer(o));
                        }
                    }
                } else if payload["is_new_incoming"] == json!(true) && m["kind"] != json!("system") {
                    let conversation_id = m["conversation_id"].as_str().unwrap_or_default().to_string();
                    let _ = self.0.to_read.send(conversation_id.clone());
                    let _ = self.0.events.send(Event::Message(Incoming {
                        message_id: m["id"].as_str().unwrap_or_default().to_string(),
                        conversation_id,
                        from: m["sender_account_id"].as_str().unwrap_or_default().to_string(),
                        from_name: m["sender_name"].as_str().unwrap_or_default().to_string(),
                        text: m["text"].as_str().map(String::from),
                        kind: m["kind"].as_str().unwrap_or("text").to_string(),
                        sent_at: m["sent_at"].as_i64().unwrap_or_default(),
                    }));
                }
            }
            "logged_out" => {
                let _ = self.0.events.send(Event::SignedOut);
            }
            _ => {}
        }
    }
}

/// A signed-in agent. Cheap to share behind an `Arc`; every method takes `&self`.
pub struct Agent {
    core: Core,
    shared: Arc<Shared>,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Event>>,
    reader: tokio::task::JoinHandle<()>,
}

fn start(data_dir: &std::path::Path, server_url: &str, auto_read: bool) -> Result<(Core, Arc<Shared>, mpsc::UnboundedReceiver<Event>, tokio::task::JoinHandle<()>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (read_tx, mut read_rx) = mpsc::unbounded_channel::<String>();
    let shared = Arc::new(Shared { events: tx, changed: Notify::new(), closed: Mutex::default(), to_read: read_tx });
    let core = Core::start(CoreConfig {
        data_dir: data_dir.to_path_buf(),
        // Only for data that is not locked yet; signing in locks it with the password.
        db_key: [0u8; 32],
        default_server_url: server_url.to_string(),
        platform: "cli".into(),
        events: Arc::new(Sink(shared.clone())),
    })?;
    let reader_core = core.clone();
    let reader = tokio::spawn(async move {
        while let Some(conversation_id) = read_rx.recv().await {
            if auto_read {
                let _ = dispatch(&reader_core, "mark_read", json!({ "conversation_id": conversation_id })).await;
            }
        }
    });
    Ok((core, shared, rx, reader))
}

impl Agent {
    /// Creates a new account for an agent on `server_url` and signs in to it. `name` is the
    /// profile name people see. Keep the returned recovery phrase.
    pub async fn register(server_url: &str, password: &str, data_dir: impl Into<PathBuf>, name: &str) -> Result<(Agent, Registered)> {
        let data_dir = data_dir.into();
        let (core, shared, rx, reader) = start(&data_dir, server_url, true)?;
        let made = async {
            let state = dispatch(&core, "get_state", Value::Null).await?;
            if state["account"].is_object() || state["status"] == json!("locked") {
                return Err(chat_core::CoreError::invalid("this data directory already holds an account"));
            }
            let r = dispatch(&core, "register", json!({ "server_url": server_url, "password": password, "device_name": "Agent" })).await?;
            dispatch(&core, "confirm_mnemonic_saved", Value::Null).await?;
            if !name.trim().is_empty() {
                dispatch(&core, "set_profile", json!({ "name": name.trim() })).await?;
            }
            Ok(r)
        }
        .await;
        let registered = match made {
            Ok(r) => r,
            Err(e) => {
                core.shutdown().await;
                return Err(e.into());
            }
        };
        let agent = Agent { core, shared, events: tokio::sync::Mutex::new(rx), reader };
        let account = agent.me().await?;
        let recovery_phrase = registered["mnemonic"].as_array().map(|w| w.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        Ok((agent, Registered { account, recovery_phrase }))
    }

    /// Signs in: the first time with the account number and password (this adds a device to
    /// the account), afterwards by opening the local data with the password.
    pub async fn connect(o: Options) -> Result<Agent> {
        let (core, shared, rx, reader) = start(&o.data_dir, &o.server_url, o.auto_read)?;
        let opened = async {
            let state = dispatch(&core, "get_state", Value::Null).await?;
            if state["status"] == json!("locked") {
                dispatch(&core, "unlock", json!({ "password": o.password })).await?;
            } else if !state["account"].is_object() {
                if o.number.trim().is_empty() {
                    return Err(chat_core::CoreError::invalid("the account number is required for the first sign-in"));
                }
                dispatch(&core, "login", json!({ "server_url": o.server_url, "number": o.number, "password": o.password, "device_name": o.device_name })).await?;
            }
            let state = dispatch(&core, "get_state", Value::Null).await?;
            let number = state["account"]["number"].as_str().unwrap_or_default().to_string();
            let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
            if !o.number.trim().is_empty() && digits(&number) != digits(&o.number) {
                return Err(chat_core::CoreError::invalid("this data directory belongs to another account"));
            }
            Ok(())
        }
        .await;
        if let Err(e) = opened {
            core.shutdown().await;
            return Err(e.into());
        }
        let agent = Agent { core, shared, events: tokio::sync::Mutex::new(rx), reader };
        // Messages that waited on the server arrive right after the connection opens.
        for _ in 0..50 {
            if dispatch(&agent.core, "get_connection_state", Value::Null).await.ok() == Some(json!("online")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(agent)
    }

    /// Any command of the engine (crates/chat-core/src/rpc.rs), for what this API leaves out.
    pub async fn rpc(&self, command: &str, params: Value) -> Result<Value> {
        Ok(dispatch(&self.core, command, params).await?)
    }

    pub async fn me(&self) -> Result<Account> {
        let state = self.rpc("get_state", Value::Null).await?;
        let a = &state["account"];
        if !a.is_object() {
            return Err(Error::new("not_logged_in", "not signed in"));
        }
        let profile = self.rpc("get_profile", Value::Null).await.unwrap_or(Value::Null);
        let details = self.rpc("get_account_details", Value::Null).await.unwrap_or(Value::Null);
        Ok(Account {
            account_id: a["account_id"].as_str().unwrap_or_default().to_string(),
            number: a["number"].as_str().unwrap_or_default().to_string(),
            username: details["username"].as_str().map(String::from),
            name: profile["name"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// The conversation with `to`: a conversation id (from an [`Incoming`]), an account id,
    /// a 16-digit account number or an @username.
    pub async fn conversation_with(&self, to: &str) -> Result<String> {
        let to = to.trim();
        if to.is_empty() {
            return Err(Error::new("invalid_input", "`to` is empty"));
        }
        if let Ok(c) = self.rpc("get_conversation", json!({ "conversation_id": to })).await {
            if let Some(id) = c["id"].as_str() {
                return Ok(id.to_string());
            }
        }
        let account_id = if looks_like_id(to) {
            to.to_string()
        } else {
            let found = self.rpc("find_account", json!({ "query": to })).await?;
            match found["account_id"].as_str() {
                Some(_) if found["is_me"] == json!(true) => return Err(Error::new("invalid_input", "that is the agent's own account")),
                Some(id) => id.to_string(),
                None => return Err(Error::new("not_found", format!("no account matches \"{to}\""))),
            }
        };
        let conv = self.rpc("open_direct_conversation", json!({ "account_id": account_id })).await?;
        conv["id"].as_str().map(String::from).ok_or_else(|| Error::new("internal", "no conversation"))
    }

    /// Sends a text message; returns its id.
    pub async fn send(&self, to: &str, text: &str) -> Result<String> {
        let conversation_id = self.conversation_with(to).await?;
        let m = self.rpc("send_message", json!({ "conversation_id": conversation_id, "text": text })).await?;
        Ok(m["id"].as_str().unwrap_or_default().to_string())
    }

    /// Sends a structured question; returns the request id for [`Agent::wait`].
    pub async fn ask(&self, to: &str, request: Request) -> Result<String> {
        let conversation_id = self.conversation_with(to).await?;
        let mut req = serde_json::to_value(&request).map_err(|e| Error::new("invalid_input", e.to_string()))?;
        req["conversation_id"] = json!(conversation_id);
        let m = self.rpc("prompt_send", req).await?;
        Ok(m["id"].as_str().unwrap_or_default().to_string())
    }

    /// Where a request stands now.
    pub async fn outcome(&self, request_id: &str) -> Result<Outcome> {
        let id = request_id.to_string();
        let m = self.core.run(move |i| async move { i.get_message(&id) }).await?;
        let m = serde_json::to_value(m).map_err(|e| Error::new("internal", e.to_string()))?;
        Outcome::from_message(&m).ok_or_else(|| Error::new("invalid_input", "this message is not a request"))
    }

    /// Waits until the request is answered, cancelled or expired, or until `timeout` passes
    /// (then the outcome is still "open"; the request itself stays open).
    pub async fn wait(&self, request_id: &str, timeout: Option<Duration>) -> Result<Outcome> {
        let deadline = timeout.map(|t| tokio::time::Instant::now() + t);
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let o = self.outcome(request_id).await?;
            if o.state != "open" {
                self.shared.closed.lock().unwrap().insert(o.request_id.clone());
                return Ok(o);
            }
            // Expiry is by the clock, not by an event: look again every second.
            let tick = tokio::time::Instant::now() + Duration::from_secs(1);
            let until = deadline.map_or(tick, |d| d.min(tick));
            let _ = tokio::time::timeout_at(until, changed).await;
            if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                return self.outcome(request_id).await;
            }
        }
    }

    /// [`Agent::ask`] and then [`Agent::wait`] without a timeout: give the request an
    /// `expires_in`, or this waits for as long as the person takes.
    pub async fn ask_and_wait(&self, to: &str, request: Request) -> Result<Outcome> {
        let id = self.ask(to, request).await?;
        self.wait(&id, None).await
    }

    /// Withdraws a request that is still open.
    pub async fn cancel(&self, request_id: &str) -> Result<Outcome> {
        let m = self.rpc("prompt_cancel", json!({ "message_id": request_id })).await?;
        Outcome::from_message(&m).ok_or_else(|| Error::new("internal", "not a request"))
    }

    /// The next message or answer. None: the agent was closed.
    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }

    /// Stops the engine and closes the local data. The account stays signed in on this
    /// directory: the next [`Agent::connect`] opens it with the password.
    pub async fn close(&self) {
        self.reader.abort();
        self.core.shutdown().await;
    }
}

fn looks_like_id(s: &str) -> bool {
    s.len() == 36 && s.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_of_a_message() {
        let m = json!({"id": "r1", "conversation_id": "c1", "outgoing": true, "prompt": {
            "kind": "confirm", "text": "Pay?", "options": [], "allow_text": false, "expires_at": null,
            "state": "answered", "answer": {"options": ["approve"], "text": "ok", "at": 5}}});
        let o = Outcome::from_message(&m).unwrap();
        assert!(o.approved());
        assert_eq!(o.choice(), Some("approve"));
        assert_eq!((o.text.as_deref(), o.answered_at), (Some("ok"), Some(5)));
        assert!(Outcome::from_message(&json!({"id": "m", "text": "hi"})).is_none());
        let open = json!({"id": "r2", "conversation_id": "c1", "prompt": {"state": "expired", "answer": null}});
        let o = Outcome::from_message(&open).unwrap();
        assert!(!o.answered() && !o.approved() && o.choice().is_none());
    }

    #[test]
    fn error_codes_are_snake_case() {
        let e: Error = chat_core::CoreError::new(chat_core::ErrorCode::InvalidPassword, "x").into();
        assert_eq!(e.code, "invalid_password");
    }

    #[test]
    fn requests_as_json() {
        let r = Request::choose("Which?", &[("a", "A"), ("b", "B")]).allow_text().expires_in(60);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["kind"], "single");
        assert_eq!(v["options"][1], json!({"id": "b", "label": "B"}));
        let parsed: Request = serde_json::from_value(json!({"text": "Ok?"})).unwrap();
        assert_eq!(parsed.kind, "confirm");
    }
}
