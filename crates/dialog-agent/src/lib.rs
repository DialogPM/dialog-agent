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
//! **Sessions.** A person may keep separate sessions (threads) in their conversation with the
//! agent. Each [`Incoming`] then names its session (`session_id`, `session_title`) and says
//! whether it is the first message of that session the agent sees (`session_new`: start from
//! scratch). Replies go to the session of the person's latest message by themselves; name
//! another one with [`Agent::send_in`] or [`Request::in_session`]. The agent may propose a
//! title with [`Agent::set_session_title`]; a title the person typed is never replaced.
//!
//! **Calls** (the `calls` feature, on by default): the agent answers voice calls and places
//! them, see [`call`]. Anyone can call it, any number of times, without the agent accepting
//! their conversation first ([`Options::open_line`]).
//!
//! **Profile**: the agent's name, status and photo, as people see them, with
//! [`Agent::profile`], [`Agent::set_name`], [`Agent::set_status`], [`Agent::set_photo`],
//! [`Agent::remove_photo`] or several at once with [`Agent::update_profile`]; see [`profile`]
//! for who sees them and when.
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

#[cfg(feature = "calls")]
pub mod call;
/// The connection under a call; public for `examples/call_probe.rs` only.
#[cfg(feature = "calls")]
#[doc(hidden)]
pub mod media;
pub mod profile;
pub mod stdio;
/// A TURN server for tests only (the TURN client's tests and the test mode's relay).
#[cfg(all(feature = "calls", any(test, feature = "testing")))]
pub(crate) mod test_relay;
#[cfg(feature = "testing")]
pub mod testing;
/// The TURN client of calls.
#[cfg(feature = "calls")]
mod turn;

#[cfg(feature = "calls")]
pub use call::{Call, CallOptions, EndReason, IncomingCall};
pub use profile::{Profile, ProfileUpdate, MAX_NAME_CHARS, MAX_PHOTO_BYTES, MAX_STATUS_CHARS};

/// Why a call failed: `code` is stable ("invalid_password", "not_found", "invalid_input",
/// "network"...), `message` is for people. [`Error::kind`] gives the code as an enum.
#[derive(Debug, Clone, Serialize)]
pub struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Error { code: code.into(), message: message.into() }
    }

    /// The code as an enum, for a program that matches on it; a code this version does not
    /// know is [`ErrorKind::Other`] (the string is still in `code`).
    pub fn kind(&self) -> ErrorKind {
        ErrorKind::from_code(&self.code)
    }
}

macro_rules! error_kinds {
    ($($(#[$doc:meta])* $kind:ident => $code:literal,)*) => {
        /// The codes of [`Error`]: those of the engine and those of this library. New ones may
        /// come in later versions, so a `match` needs a `_` arm.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum ErrorKind {
            $($(#[$doc])* $kind,)*
            /// A code this version does not know.
            Other,
        }

        impl ErrorKind {
            pub fn from_code(code: &str) -> ErrorKind {
                match code {
                    $($code => ErrorKind::$kind,)*
                    _ => ErrorKind::Other,
                }
            }

            /// The code as it is in [`Error::code`]; "other" for [`ErrorKind::Other`].
            pub fn as_str(&self) -> &'static str {
                match self {
                    $(ErrorKind::$kind => $code,)*
                    ErrorKind::Other => "other",
                }
            }
        }
    };
}

error_kinds! {
    /// The server cannot be reached, or the connection broke.
    Network => "network",
    Unauthorized => "unauthorized",
    InvalidPassword => "invalid_password",
    InvalidMnemonic => "invalid_mnemonic",
    NotFound => "not_found",
    TooManyDevices => "too_many_devices",
    RegistrationDisabled => "registration_disabled",
    RateLimited => "rate_limited",
    Forbidden => "forbidden",
    InvalidInput => "invalid_input",
    DifferentServer => "different_server",
    Conflict => "conflict",
    Gone => "gone",
    PayloadTooLarge => "payload_too_large",
    /// The details hidden in a photo or video could not be removed: it was not sent.
    MediaMetadata => "media_metadata",
    /// The proxy set for the connection cannot be reached.
    ProxyUnreachable => "proxy_unreachable",
    /// The proxy refused the name or the password.
    ProxyAuthFailed => "proxy_auth_failed",
    /// The proxy answers, but cannot reach the server through it.
    ProxyServerUnreachable => "proxy_server_unreachable",
    NotLoggedIn => "not_logged_in",
    UntrustedIdentity => "untrusted_identity",
    TotpRequired => "totp_required",
    InvalidTotp => "invalid_totp",
    ProfileNameRequired => "profile_name_required",
    WeakPassword => "weak_password",
    ApprovalRequired => "approval_required",
    LoginDenied => "login_denied",
    Banned => "banned",
    NoDevices => "no_devices",
    AccountGone => "account_gone",
    ConferenceFull => "conference_full",
    ConferenceEnded => "conference_ended",
    ConferenceCancelled => "conference_cancelled",
    ConferenceNotOpen => "conference_not_open",
    RecordingNotAllowed => "recording_not_allowed",
    CallLinkEnded => "call_link_ended",
    AliasLimit => "alias_limit",
    AssistantKeyRejected => "assistant_key_rejected",
    AssistantUnreachable => "assistant_unreachable",
    AssistantBadUrl => "assistant_bad_url",
    KeystoreUnavailable => "keystore_unavailable",
    KeyMismatch => "key_mismatch",
    NotSupported => "not_supported",
    Internal => "internal",
    /// Too many calls at once (this library).
    Busy => "busy",
    /// A call could not be set up (this library).
    CallFailed => "call_failed",
}

impl std::fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The connection to the server, as [`Event::Connection`] reports it. The engine reconnects
/// by itself after `Offline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ConnectionState {
    Connecting,
    Online,
    Offline,
}

impl ConnectionState {
    /// The engine's word for it ("connecting", "online", "offline").
    fn parse(s: &str) -> Option<ConnectionState> {
        match s {
            "connecting" => Some(ConnectionState::Connecting),
            "online" => Some(ConnectionState::Online),
            "offline" => Some(ConnectionState::Offline),
            _ => None,
        }
    }
}

/// 16-bit samples as little-endian bytes (what a WAV file or most speech services take).
pub fn pcm_to_le_bytes(pcm: &[i16]) -> Vec<u8> {
    pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// Little-endian bytes as 16-bit samples; an odd last byte is left out.
pub fn pcm_from_le_bytes(bytes: &[u8]) -> Vec<i16> {
    bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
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
    /// Who may command the agent: account numbers, @usernames or account ids. Empty: anyone.
    /// Messages and stops from anyone else never reach the program and are not marked read.
    pub allowed: Vec<String>,
    /// Anyone may call the agent, any number of times (default true; only with the `calls`
    /// feature, without it this device never takes strangers' calls). Without it, someone
    /// whose conversation the agent has not accepted rings only their first three calls ever
    /// (answering one accepts the conversation); after that their app says the agent has to
    /// accept the conversation first, and an agent has nobody to tap "Accept". Nothing is
    /// accepted by this: a caller the agent never answered or wrote to still gets no
    /// receipts, no profile, and cannot add the agent to groups. It belongs to this sign-in
    /// alone (not to the account's other devices) and is applied on every
    /// [`Agent::connect`]. What still applies: blocked accounts, calls turned off, "calls from:
    /// accepted chats" set in an app on the same account (it wins), and at most three new
    /// calls a minute from one such caller.
    pub open_line: bool,
}

impl Default for Options {
    /// [`DEFAULT_SERVER`], no number or password, `./dialog-agent-data`, device "Agent",
    /// `auto_read`, anyone allowed, `open_line`.
    fn default() -> Self {
        Options {
            server_url: DEFAULT_SERVER.into(),
            number: String::new(),
            password: String::new(),
            data_dir: PathBuf::from("dialog-agent-data"),
            device_name: "Agent".into(),
            auto_read: true,
            allowed: Vec::new(),
            open_line: true,
        }
    }
}

impl Options {
    /// From the environment: `DIALOG_AGENT_SERVER` (default https://chat.dialog.pm),
    /// `DIALOG_AGENT_NUMBER`, `DIALOG_AGENT_PASSWORD`, `DIALOG_AGENT_DATA` (default
    /// `./dialog-agent-data`), `DIALOG_AGENT_DEVICE` (default "Agent"), `DIALOG_AGENT_ALLOWED`
    /// (comma separated; default: anyone), `DIALOG_AGENT_OPEN_LINE` (default on; `0`, `false`,
    /// `off` or `no` turn it off).
    pub fn from_env() -> Result<Self> {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        Ok(Options {
            server_url: var("DIALOG_AGENT_SERVER").unwrap_or_else(|| DEFAULT_SERVER.into()),
            number: var("DIALOG_AGENT_NUMBER").unwrap_or_default(),
            password: var("DIALOG_AGENT_PASSWORD").ok_or_else(|| Error::new("invalid_input", "DIALOG_AGENT_PASSWORD is not set"))?,
            data_dir: var("DIALOG_AGENT_DATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("dialog-agent-data")),
            device_name: var("DIALOG_AGENT_DEVICE").unwrap_or_else(|| "Agent".into()),
            auto_read: true,
            allowed: parse_allowed(&var("DIALOG_AGENT_ALLOWED").unwrap_or_default()),
            open_line: parse_switch(var("DIALOG_AGENT_OPEN_LINE").as_deref(), true),
        })
    }
}

/// A yes/no environment variable; unset or not understood: `default`.
fn parse_switch(v: Option<&str>, default: bool) -> bool {
    match v.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "false" | "off" | "no") => false,
        Some("1" | "true" | "on" | "yes") => true,
        _ => default,
    }
}

/// Makes this device's open line (`Options::open_line`) what the program asked for; the
/// engine asks for the password only when it changes. Without the `calls` feature it is
/// always off: nothing here could answer.
async fn apply_open_line(core: &Core, password: &str, wanted: bool) -> chat_core::Result<()> {
    let wanted = wanted && cfg!(feature = "calls");
    if dispatch(core, "get_open_line", Value::Null).await?["enabled"].as_bool() != Some(wanted) {
        dispatch(core, "set_open_line", json!({ "password": password, "enabled": wanted })).await?;
    }
    if wanted && dispatch(core, "get_call_settings", Value::Null).await?["calls_from"] == json!("accepted") {
        log::warn!("this account takes calls only from accepted chats (set in an app on it): strangers' calls will not ring here despite the open line");
    }
    Ok(())
}

pub const DEFAULT_SERVER: &str = "https://chat.dialog.pm";

/// `DIALOG_AGENT_ALLOWED`: comma separated (spaces inside an account number are kept).
pub fn parse_allowed(v: &str) -> Vec<String> {
    v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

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
    /// The person's session to ask in; None: the session of their latest message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// A "confirm" request offers a third answer, "Always approve" (option id `always`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always: bool,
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

    /// Adds "Always approve" to a "confirm" request: the outcome's option is then `approve`,
    /// `always` or `deny` ([`Outcome::approved`] is true for both of the first two).
    pub fn with_always(mut self) -> Self {
        self.always = true;
        self
    }

    /// The parameters of `prompt_send`.
    fn params(&self) -> Value {
        let mut options = self.options.clone();
        if self.always && self.kind == "confirm" && !options.iter().any(|o| o.id.as_deref() == Some("always")) {
            options.push(Choice { id: Some("always".into()), label: String::new() });
        }
        let mut v = json!({ "text": self.text, "kind": self.kind, "options": options, "allow_text": self.allow_text });
        if let Some(e) = self.expires_in {
            v["expires_in"] = json!(e);
        }
        if let Some(s) = &self.session_id {
            v["session_id"] = json!(s);
        }
        v
    }

    /// Asks in this session of the person's (an [`Incoming::session_id`]).
    pub fn in_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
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

    /// The person pressed Approve (or Always approve) on a "confirm" request.
    pub fn approved(&self) -> bool {
        self.answered() && self.options.iter().any(|o| o == "approve" || o == "always")
    }

    /// The person pressed Always approve (a request made [`Request::with_always`]).
    pub fn always(&self) -> bool {
        self.answered() && self.options.iter().any(|o| o == "always")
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
    /// The person's session this message belongs to, when they use sessions; None otherwise.
    #[serde(default)]
    pub session_id: Option<String>,
    /// That session's title (None while it has none).
    #[serde(default)]
    pub session_title: Option<String>,
    /// The first message the agent sees in that session: start from scratch.
    #[serde(default)]
    pub session_new: bool,
    /// Files, pictures, videos, voice messages: fetch one with [`Agent::download`].
    #[serde(default)]
    pub attachments: Vec<IncomingAttachment>,
}

/// An attachment of an [`Incoming`] message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IncomingAttachment {
    pub id: String,
    pub file_name: String,
    pub mime: String,
    pub size: i64,
    /// "image" | "video" | "voice" | "file"
    pub kind: String,
}

/// A "/" command the agent offers the people it talks to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Command {
    /// Without the "/": 1-32 characters a-z, 0-9 and _, starting with a letter.
    pub command: String,
    #[serde(default)]
    pub description: String,
}

impl Command {
    pub fn new(command: &str, description: &str) -> Self {
        Command { command: command.into(), description: description.into() }
    }
}

fn attachment_kind(mime: &str, message_kind: &str, first: bool) -> String {
    if first && matches!(message_kind, "image" | "video" | "voice") {
        return message_kind.to_string();
    }
    match mime.split('/').next().unwrap_or_default() {
        "image" => "image",
        "video" => "video",
        _ => "file",
    }
    .to_string()
}

fn incoming_attachments(m: &Value) -> Vec<IncomingAttachment> {
    let kind = m["kind"].as_str().unwrap_or_default();
    m["attachments"]
        .as_array()
        .map(|list| {
            list.iter()
                .enumerate()
                .map(|(i, a)| {
                    let mime = a["mime"].as_str().unwrap_or_default().to_string();
                    IncomingAttachment {
                        id: a["id"].as_str().unwrap_or_default().to_string(),
                        file_name: a["file_name"].as_str().unwrap_or_default().to_string(),
                        size: a["size"].as_i64().unwrap_or_default(),
                        kind: attachment_kind(&mime, kind, i == 0),
                        mime,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a file is sent as, from its name.
fn file_kind(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "heif" => "image",
        "mp4" | "mov" | "m4v" | "webm" => "video",
        _ => "file",
    }
}

/// What [`Agent::next_event`] returns. New kinds of events may come in later versions, so a
/// `match` needs a `_` arm.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Event {
    /// Someone wrote to the agent.
    Message(Incoming),
    /// A request of the agent was answered or cancelled. (Expiry has no event: see
    /// [`Agent::wait`].)
    Answer(Outcome),
    /// The person pressed Stop: end what you are doing for them (in that session, if any).
    Stop { conversation_id: String, from: String, session_id: Option<String> },
    /// Someone is calling the agent: [`Agent::answer`] or [`Agent::decline`] (see [`call`]).
    #[cfg(feature = "calls")]
    Call(IncomingCall),
    /// The two devices of a call are connected: sound flows.
    #[cfg(feature = "calls")]
    CallConnected { call_id: String },
    /// A call is over; [`EndReason`] says why.
    #[cfg(feature = "calls")]
    CallEnded { call_id: String, reason: EndReason },
    /// The server no longer accepts this sign-in (removed from the account's devices, account
    /// deleted, signed out elsewhere).
    SignedOut,
    /// The connection to the server changed. Only for programs that link this library: the
    /// protocol of `dialog-agent run` does not carry it (see [`stdio`]).
    Connection { state: ConnectionState },
}

struct Shared {
    events: mpsc::UnboundedSender<Event>,
    /// Wakes `wait`.
    changed: Notify,
    /// Requests whose closing was already reported.
    closed: Mutex<HashSet<String>>,
    /// Incoming messages to mark as read: (conversation, sender).
    to_read: mpsc::UnboundedSender<(String, String)>,
    /// Who may command the agent (account ids); None: anyone. Settled before any event is
    /// handed out or anything is marked read (`gate`).
    allowed: std::sync::RwLock<Option<HashSet<String>>>,
    gate: tokio::sync::watch::Sender<bool>,
    /// True once the agent is closed: ends `next_event` and the timers of ringing calls,
    /// which hold `Shared` (and with it the event sender) and so would never see a closed
    /// channel.
    shut: tokio::sync::watch::Sender<bool>,
    /// The connection to the server, as the engine last reported it.
    connection: Mutex<ConnectionState>,
    /// Call signals of the engine, for `call::Calls`.
    #[cfg(feature = "calls")]
    call_signals: mpsc::UnboundedSender<Value>,
}

impl Shared {
    fn allows(&self, account_id: &str) -> bool {
        self.allowed.read().unwrap().as_ref().is_none_or(|a| a.contains(&account_id.to_ascii_lowercase()))
    }

    fn open(&self, allowed: Option<HashSet<String>>) {
        *self.allowed.write().unwrap() = allowed;
        let _ = self.gate.send(true);
    }

    /// Records the connection's state; an event only when it changed.
    fn set_connection(&self, state: ConnectionState) {
        let changed = {
            let mut c = self.connection.lock().unwrap();
            std::mem::replace(&mut *c, state) != state
        };
        if changed {
            let _ = self.events.send(Event::Connection { state });
        }
    }

    /// Resolves once the agent is closed.
    pub(crate) async fn until_closed(&self) {
        let mut rx = self.shut.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }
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
                    let from = m["sender_account_id"].as_str().unwrap_or_default().to_string();
                    let _ = self.0.to_read.send((conversation_id.clone(), from.clone()));
                    let _ = self.0.events.send(Event::Message(Incoming {
                        message_id: m["id"].as_str().unwrap_or_default().to_string(),
                        conversation_id,
                        from,
                        from_name: m["sender_name"].as_str().unwrap_or_default().to_string(),
                        text: m["text"].as_str().map(String::from),
                        kind: m["kind"].as_str().unwrap_or("text").to_string(),
                        sent_at: m["sent_at"].as_i64().unwrap_or_default(),
                        session_id: m["session_id"].as_str().map(String::from),
                        session_title: payload["session_title"].as_str().map(String::from),
                        session_new: payload["session_new"] == json!(true),
                        attachments: incoming_attachments(m),
                    }));
                }
            }
            "stop_requested" => {
                let _ = self.0.events.send(Event::Stop {
                    conversation_id: payload["conversation_id"].as_str().unwrap_or_default().to_string(),
                    from: payload["account_id"].as_str().unwrap_or_default().to_string(),
                    session_id: payload["session_id"].as_str().map(String::from),
                });
            }
            #[cfg(feature = "calls")]
            "call_signal" => {
                let _ = self.0.call_signals.send(payload);
            }
            "logged_out" => {
                let _ = self.0.events.send(Event::SignedOut);
            }
            "connection" => {
                if let Some(state) = payload.as_str().and_then(ConnectionState::parse) {
                    self.0.set_connection(state);
                }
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
    data_dir: PathBuf,
    #[cfg(feature = "calls")]
    calls: Arc<call::Calls>,
    #[cfg(feature = "calls")]
    call_task: tokio::task::JoinHandle<()>,
}

struct Started {
    core: Core,
    shared: Arc<Shared>,
    events: mpsc::UnboundedReceiver<Event>,
    reader: tokio::task::JoinHandle<()>,
    #[cfg(feature = "calls")]
    call_signals: mpsc::UnboundedReceiver<Value>,
}

impl Started {
    fn agent(self, data_dir: PathBuf) -> Agent {
        #[cfg(feature = "calls")]
        let (calls, call_task) = call::Calls::start(call::Link::Core(self.core.clone()), self.shared.clone(), self.call_signals);
        Agent {
            core: self.core,
            shared: self.shared,
            events: tokio::sync::Mutex::new(self.events),
            reader: self.reader,
            data_dir,
            #[cfg(feature = "calls")]
            calls,
            #[cfg(feature = "calls")]
            call_task,
        }
    }
}

fn start(data_dir: &std::path::Path, server_url: &str, auto_read: bool) -> Result<Started> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (read_tx, mut read_rx) = mpsc::unbounded_channel::<(String, String)>();
    let (gate, mut gate_rx) = tokio::sync::watch::channel(false);
    #[cfg(feature = "calls")]
    let (call_tx, call_signals) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        events: tx,
        changed: Notify::new(),
        closed: Mutex::default(),
        to_read: read_tx,
        allowed: Default::default(),
        gate,
        shut: tokio::sync::watch::channel(false).0,
        // What the engine starts with; it reports every change after.
        connection: Mutex::new(ConnectionState::Offline),
        #[cfg(feature = "calls")]
        call_signals: call_tx,
    });
    let core = Core::start(CoreConfig {
        data_dir: data_dir.to_path_buf(),
        // Only for data that is not locked yet; signing in locks it with the password.
        db_key: [0u8; 32],
        default_server_url: server_url.to_string(),
        platform: "cli".into(),
        events: Arc::new(Sink(shared.clone())),
    })?;
    let reader_core = core.clone();
    let reader_shared = shared.clone();
    let reader = tokio::spawn(async move {
        // Nothing is marked read before it is settled who may command the agent.
        if gate_rx.wait_for(|open| *open).await.is_err() {
            return;
        }
        while let Some((conversation_id, from)) = read_rx.recv().await {
            if auto_read && reader_shared.allows(&from) {
                let _ = dispatch(&reader_core, "mark_read", json!({ "conversation_id": conversation_id })).await;
            }
        }
    });
    Ok(Started {
        core,
        shared,
        events: rx,
        reader,
        #[cfg(feature = "calls")]
        call_signals,
    })
}

impl Agent {
    /// Creates a new account for an agent on `server_url` and signs in to it. `name` is the
    /// profile name people see. Keep the returned recovery phrase.
    pub async fn register(server_url: &str, password: &str, data_dir: impl Into<PathBuf>, name: &str) -> Result<(Agent, Registered)> {
        let data_dir = data_dir.into();
        let started = start(&data_dir, server_url, true)?;
        let core = started.core.clone();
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
            apply_open_line(&core, password, Options::default().open_line).await?;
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
        started.shared.open(None);
        let agent = started.agent(data_dir);
        let account = agent.me().await?;
        let recovery_phrase = registered["mnemonic"].as_array().map(|w| w.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        Ok((agent, Registered { account, recovery_phrase }))
    }

    /// Signs in: the first time with the account number and password (this adds a device to
    /// the account), afterwards by opening the local data with the password.
    pub async fn connect(o: Options) -> Result<Agent> {
        let started = start(&o.data_dir, &o.server_url, o.auto_read)?;
        let core = started.core.clone();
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
            apply_open_line(&core, &o.password, o.open_line).await
        }
        .await;
        if let Err(e) = opened {
            core.shutdown().await;
            return Err(e.into());
        }
        let agent = started.agent(o.data_dir.clone());
        // Messages that waited on the server arrive right after the connection opens.
        // (The engine reports every change of its connection to the Sink from its start, so
        // the state kept there is current.)
        for _ in 0..50 {
            if agent.connection_state() == ConnectionState::Online {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        match agent.resolve_allowed(&o.allowed).await {
            Ok(allowed) => agent.shared.open(allowed),
            Err(e) => {
                agent.close().await;
                return Err(e);
            }
        }
        Ok(agent)
    }

    /// `Options.allowed` as account ids (None: anyone).
    async fn resolve_allowed(&self, allowed: &[String]) -> Result<Option<HashSet<String>>> {
        if allowed.is_empty() {
            return Ok(None);
        }
        let mut ids = HashSet::new();
        for a in allowed.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
            if looks_like_id(a) {
                ids.insert(a.to_ascii_lowercase());
                continue;
            }
            let found = self
                .rpc("find_account", json!({ "query": a }))
                .await
                .map_err(|e| Error::new(&e.code, format!("the allowed account \"{a}\" cannot be resolved: {}", e.message)))?;
            match found["account_id"].as_str() {
                Some(id) => {
                    ids.insert(id.to_ascii_lowercase());
                }
                None => return Err(Error::new("not_found", format!("the allowed account \"{a}\" was not found"))),
            }
        }
        Ok(Some(ids))
    }

    /// The account ids that may command the agent (`Options.allowed`, resolved); empty:
    /// anyone.
    pub fn allowed(&self) -> Vec<String> {
        let mut v: Vec<String> = self.shared.allowed.read().unwrap().iter().flatten().cloned().collect();
        v.sort();
        v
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

    /// Sends a text message; returns its id. With sessions at the other end, it goes to the
    /// session of the person's latest message.
    pub async fn send(&self, to: &str, text: &str) -> Result<String> {
        self.send_in(to, text, None).await
    }

    /// [`Agent::send`] into a session of the person's (an [`Incoming::session_id`]); None:
    /// as [`Agent::send`].
    pub async fn send_in(&self, to: &str, text: &str, session_id: Option<&str>) -> Result<String> {
        let conversation_id = self.conversation_with(to).await?;
        let m = self.rpc("send_message", json!({ "conversation_id": conversation_id, "text": text, "session_id": session_id })).await?;
        Ok(m["id"].as_str().unwrap_or_default().to_string())
    }

    /// Shows the person what the agent is doing (its typing indicator with a status, e.g.
    /// "Running npm test"; at most 120 characters). Their app shows it for about 8 seconds:
    /// call it again about every 5 seconds while the work goes on, then [`Agent::idle`].
    pub async fn working(&self, to: &str, status: &str) -> Result<()> {
        let conversation_id = self.conversation_with(to).await?;
        self.rpc("send_typing", json!({ "conversation_id": conversation_id, "typing": true, "status": status })).await?;
        Ok(())
    }

    /// The work is done: the status goes away.
    pub async fn idle(&self, to: &str) -> Result<()> {
        let conversation_id = self.conversation_with(to).await?;
        self.rpc("send_typing", json!({ "conversation_id": conversation_id, "typing": false })).await?;
        Ok(())
    }

    /// Sends a file (pictures and videos show as such); returns the message id.
    pub async fn send_file(&self, to: &str, path: impl AsRef<std::path::Path>, caption: Option<&str>, session_id: Option<&str>) -> Result<String> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(Error::new("not_found", format!("no file at {}", path.display())));
        }
        let file_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let conversation_id = self.conversation_with(to).await?;
        let attachment = json!({ "path": path.to_string_lossy(), "file_name": file_name, "mime": "", "kind": file_kind(&file_name) });
        let m = self
            .rpc("send_message", json!({ "conversation_id": conversation_id, "text": caption, "attachments": [attachment], "session_id": session_id }))
            .await?;
        Ok(m["id"].as_str().unwrap_or_default().to_string())
    }

    /// Downloads an attachment of a message ([`Incoming::attachments`]) and returns the path of
    /// a decrypted copy in the agent's data directory (`downloads/`).
    pub async fn download(&self, message_id: &str, attachment_id: &str) -> Result<PathBuf> {
        let state = |m: &Value| -> Option<(String, String)> {
            let a = m["attachments"].as_array()?.iter().find(|a| a["id"] == json!(attachment_id))?;
            Some((a["file_name"].as_str().unwrap_or_default().to_string(), a["download_state"].as_str().unwrap_or_default().to_string()))
        };
        let m = self.message_json(message_id).await?;
        let (file_name, _) = state(&m).ok_or_else(|| Error::new("not_found", "attachment not found"))?;
        self.rpc("download_attachment", json!({ "message_id": message_id, "attachment_id": attachment_id })).await?;
        // An automatic download may still be running: wait for it (up to two minutes).
        let mut tries = 0;
        loop {
            let m = self.message_json(message_id).await?;
            match state(&m).map(|(_, s)| s).as_deref() {
                Some("done") => break,
                Some("downloading") if tries < 1200 => tokio::time::sleep(Duration::from_millis(100)).await,
                Some("pending") if tries < 1200 => {
                    self.rpc("download_attachment", json!({ "message_id": message_id, "attachment_id": attachment_id })).await?;
                }
                other => return Err(Error::new("network", format!("the download did not finish ({})", other.unwrap_or("unknown")))),
            }
            tries += 1;
        }
        let dir = self.data_dir.join("downloads").join(safe_name(message_id));
        std::fs::create_dir_all(&dir).map_err(|e| Error::new("internal", e.to_string()))?;
        let dest = dir.join(format!("{}-{}", safe_name(attachment_id), safe_name(&file_name)));
        self.rpc("save_attachment", json!({ "message_id": message_id, "attachment_id": attachment_id, "dest_path": dest.to_string_lossy() })).await?;
        Ok(dest)
    }

    async fn message_json(&self, message_id: &str) -> Result<Value> {
        let id = message_id.to_string();
        let m = self.core.run(move |i| async move { i.get_message(&id) }).await?;
        serde_json::to_value(m).map_err(|e| Error::new("internal", e.to_string()))
    }

    /// The "/" commands the person sees in the conversation's command menu; an empty list
    /// removes them. At most 50.
    pub async fn set_commands(&self, to: &str, commands: &[Command]) -> Result<()> {
        let conversation_id = self.conversation_with(to).await?;
        self.rpc("agent_set_commands", json!({ "conversation_id": conversation_id, "commands": commands })).await?;
        Ok(())
    }

    /// Proposes a title for a session of the person's (1 to 80 characters). Their app shows
    /// it unless they typed a title themself.
    pub async fn set_session_title(&self, to: &str, session_id: &str, title: &str) -> Result<()> {
        let conversation_id = self.conversation_with(to).await?;
        self.rpc("session_propose_title", json!({ "conversation_id": conversation_id, "session_id": session_id, "title": title })).await?;
        Ok(())
    }

    /// Sends a structured question; returns the request id for [`Agent::wait`].
    pub async fn ask(&self, to: &str, request: Request) -> Result<String> {
        let conversation_id = self.conversation_with(to).await?;
        let mut req = request.params();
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

    /// Answers a ringing call ([`Event::Call`]) with voice. The returned [`Call`] carries the
    /// sound; it connects a moment later ([`Call::connected`], [`Event::CallConnected`]).
    #[cfg(feature = "calls")]
    pub async fn answer(&self, call_id: &str, options: CallOptions) -> Result<Call> {
        self.calls.answer(call_id, options).await
    }

    /// Refuses a ringing call.
    #[cfg(feature = "calls")]
    pub async fn decline(&self, call_id: &str) -> Result<()> {
        self.calls.decline(call_id).await
    }

    /// Calls `to` (as in [`Agent::conversation_with`]) with voice. The call rings there for up
    /// to a minute; [`Call::connected`] says whether the person answered, [`Call::ended`] why
    /// not. A person who has not accepted the agent's conversation hears only the first few
    /// calls ring (whatever their app's open line: it is the callee's setting).
    #[cfg(feature = "calls")]
    pub async fn call(&self, to: &str, options: CallOptions) -> Result<Call> {
        let conversation_id = self.conversation_with(to).await?;
        let conv = self.rpc("get_conversation", json!({ "conversation_id": conversation_id })).await?;
        let account_id = conv["peer_account_id"].as_str().ok_or_else(|| Error::new("invalid_input", "calls are with one person, not with a group"))?;
        self.calls.place(account_id, &conversation_id, options).await
    }

    /// The call in progress with this id, if any.
    #[cfg(feature = "calls")]
    pub fn active_call(&self, call_id: &str) -> Option<Call> {
        self.calls.get(call_id)
    }

    /// Whether anyone may call this agent any number of times ([`Options::open_line`]).
    pub async fn open_line(&self) -> Result<bool> {
        Ok(self.rpc("get_open_line", Value::Null).await?["enabled"].as_bool().unwrap_or(false))
    }

    /// The connection to the server now ([`Event::Connection`] reports each change).
    pub fn connection_state(&self) -> ConnectionState {
        *self.shared.connection.lock().unwrap()
    }

    /// The next message, stop, answer, call or connection event. None: the agent was closed
    /// (events that came before are handed out first). Messages, stops and calls from
    /// accounts outside `Options.allowed` are left out.
    pub async fn next_event(&self) -> Option<Event> {
        let mut events = self.events.lock().await;
        loop {
            let e = tokio::select! {
                biased;
                e = events.recv() => e?,
                _ = self.shared.until_closed() => events.try_recv().ok()?,
            };
            let from = match &e {
                Event::Message(m) => Some(m.from.as_str()),
                Event::Stop { from, .. } => Some(from.as_str()),
                #[cfg(feature = "calls")]
                Event::Call(c) => Some(c.from.as_str()),
                _ => None,
            };
            if from.is_none_or(|f| self.shared.allows(f)) {
                return Some(e);
            }
        }
    }

    /// Ends the calls in progress (the other side hears the call end; a call ringing here
    /// becomes a missed call), stops the agent's tasks and the engine, and closes the local
    /// data: the same directory can be opened again right away, in this process or another.
    /// The account stays signed in on this directory: the next [`Agent::connect`] opens it
    /// with the password. [`Agent::next_event`] returns None from then on. Closing twice does
    /// nothing more.
    pub async fn close(&self) {
        #[cfg(feature = "calls")]
        {
            // No new call starts ringing; then the ones there are end (their CallEnded
            // events come before next_event's None).
            self.call_task.abort();
            self.calls.close_all().await;
        }
        self.shared.shut.send_replace(true);
        self.reader.abort();
        self.core.shutdown().await;
    }
}

/// A file name part made of safe characters only.
fn safe_name(s: &str) -> String {
    let n: String = s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).take(120).collect();
    let n = n.trim_start_matches('.').to_string();
    if n.is_empty() {
        "file".into()
    } else {
        n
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
        assert!(!o.always());
        let always = json!({"id": "r3", "prompt": {"state": "answered", "answer": {"options": ["always"], "at": 6}}});
        let o = Outcome::from_message(&always).unwrap();
        assert!(o.approved() && o.always());
        let open = json!({"id": "r2", "conversation_id": "c1", "prompt": {"state": "expired", "answer": null}});
        let o = Outcome::from_message(&open).unwrap();
        assert!(!o.answered() && !o.approved() && o.choice().is_none());
    }

    #[test]
    fn error_codes_are_snake_case() {
        let e: Error = chat_core::CoreError::new(chat_core::ErrorCode::InvalidPassword, "x").into();
        assert_eq!(e.code, "invalid_password");
        assert_eq!(e.kind(), ErrorKind::InvalidPassword);
    }

    /// Every code of the engine has its own kind, with the same word as `Error::code`.
    #[test]
    fn every_engine_code_has_a_kind() {
        use chat_core::ErrorCode as C;
        // A new code in the engine fails to compile here until it is added below and to
        // `error_kinds!`.
        fn listed(c: C) -> bool {
            match c {
                C::Network | C::Unauthorized | C::InvalidPassword | C::InvalidMnemonic | C::NotFound | C::TooManyDevices | C::RegistrationDisabled | C::RateLimited | C::Forbidden | C::InvalidInput => true,
                C::DifferentServer | C::Conflict | C::Gone | C::PayloadTooLarge | C::NotLoggedIn | C::UntrustedIdentity | C::TotpRequired | C::InvalidTotp | C::ProfileNameRequired | C::WeakPassword => true,
                C::ApprovalRequired | C::LoginDenied | C::Banned | C::NoDevices | C::AccountGone | C::ConferenceFull | C::ConferenceEnded | C::ConferenceCancelled | C::ConferenceNotOpen => true,
                C::RecordingNotAllowed | C::CallLinkEnded | C::AliasLimit | C::AssistantKeyRejected | C::AssistantUnreachable | C::AssistantBadUrl | C::KeystoreUnavailable | C::KeyMismatch => true,
                C::MediaMetadata | C::ProxyUnreachable | C::ProxyAuthFailed | C::ProxyServerUnreachable | C::NotSupported | C::Internal => true,
            }
        }
        let all = [
            C::Network, C::Unauthorized, C::InvalidPassword, C::InvalidMnemonic, C::NotFound, C::TooManyDevices, C::RegistrationDisabled, C::RateLimited, C::Forbidden, C::InvalidInput,
            C::DifferentServer, C::Conflict, C::Gone, C::PayloadTooLarge, C::NotLoggedIn, C::UntrustedIdentity, C::TotpRequired, C::InvalidTotp, C::ProfileNameRequired, C::WeakPassword,
            C::ApprovalRequired, C::LoginDenied, C::Banned, C::NoDevices, C::AccountGone, C::ConferenceFull, C::ConferenceEnded, C::ConferenceCancelled, C::ConferenceNotOpen,
            C::RecordingNotAllowed, C::CallLinkEnded, C::AliasLimit, C::AssistantKeyRejected, C::AssistantUnreachable, C::AssistantBadUrl, C::KeystoreUnavailable, C::KeyMismatch,
            C::MediaMetadata, C::ProxyUnreachable, C::ProxyAuthFailed, C::ProxyServerUnreachable, C::NotSupported, C::Internal,
        ];
        let mut kinds = HashSet::new();
        for c in all {
            assert!(listed(c));
            let e: Error = chat_core::CoreError::new(c, "x").into();
            assert_eq!(e.code, c.as_str(), "the engine's own word");
            let kind = e.kind();
            assert_ne!(kind, ErrorKind::Other, "{}", e.code);
            assert_eq!(kind.as_str(), e.code);
            assert!(kinds.insert(kind), "one kind per code");
        }
        // This library's own codes.
        for (code, kind) in [("busy", ErrorKind::Busy), ("call_failed", ErrorKind::CallFailed), ("not_found", ErrorKind::NotFound), ("not_logged_in", ErrorKind::NotLoggedIn)] {
            assert_eq!(Error::new(code, "x").kind(), kind);
            assert_eq!(kind.to_string(), code);
        }
        assert_eq!(Error::new("something_new", "x").kind(), ErrorKind::Other);
        // What the protocol carries does not change.
        assert_eq!(serde_json::to_value(Error::new("busy", "too many")).unwrap(), json!({"code": "busy", "message": "too many"}));
    }

    #[test]
    fn connection_state_and_samples() {
        assert_eq!(ConnectionState::parse("online"), Some(ConnectionState::Online));
        assert_eq!(ConnectionState::parse("connecting"), Some(ConnectionState::Connecting));
        assert_eq!(ConnectionState::parse("offline"), Some(ConnectionState::Offline));
        assert_eq!(ConnectionState::parse("away"), None);
        assert_eq!(serde_json::to_value(ConnectionState::Online).unwrap(), json!("online"));
        // The engine's own state serializes to the words parsed here.
        for (s, ours) in [(chat_core::ConnState::Connecting, ConnectionState::Connecting), (chat_core::ConnState::Online, ConnectionState::Online), (chat_core::ConnState::Offline, ConnectionState::Offline)] {
            assert_eq!(serde_json::to_value(s).unwrap().as_str().and_then(ConnectionState::parse), Some(ours));
        }
        assert_eq!(serde_json::to_value(Event::Connection { state: ConnectionState::Offline }).unwrap(), json!({"event": "connection", "state": "offline"}));
        let pcm = [0i16, 1, -1, i16::MAX, i16::MIN, 258];
        let bytes = pcm_to_le_bytes(&pcm);
        assert_eq!(&bytes[..6], &[0, 0, 1, 0, 0xff, 0xff]);
        assert_eq!(&bytes[10..], &[2, 1]);
        assert_eq!(pcm_from_le_bytes(&bytes), pcm);
        assert_eq!(pcm_from_le_bytes(&[1, 0, 7]), vec![1], "an odd byte is left out");
    }

    /// A Sink that reports the connection: an event per change, the state kept for
    /// `connection_state`.
    #[test]
    fn connection_events_of_the_engine() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (to_read, _r) = mpsc::unbounded_channel();
        #[cfg(feature = "calls")]
        let (call_signals, _c) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            events: tx,
            changed: Notify::new(),
            closed: Mutex::default(),
            to_read,
            allowed: Default::default(),
            gate: tokio::sync::watch::channel(false).0,
            shut: tokio::sync::watch::channel(false).0,
            connection: Mutex::new(ConnectionState::Offline),
            #[cfg(feature = "calls")]
            call_signals,
        });
        let sink = Sink(shared.clone());
        sink.emit("connection", json!("connecting"));
        sink.emit("connection", json!("online"));
        sink.emit("connection", json!("online"));
        sink.emit("connection", json!("nonsense"));
        assert_eq!(rx.try_recv().unwrap(), Event::Connection { state: ConnectionState::Connecting });
        assert_eq!(rx.try_recv().unwrap(), Event::Connection { state: ConnectionState::Online });
        assert!(rx.try_recv().is_err(), "no event without a change");
        assert_eq!(*shared.connection.lock().unwrap(), ConnectionState::Online);
    }

    #[test]
    fn requests_as_json() {
        let r = Request::choose("Which?", &[("a", "A"), ("b", "B")]).allow_text().expires_in(60);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["kind"], "single");
        assert_eq!(v["options"][1], json!({"id": "b", "label": "B"}));
        let parsed: Request = serde_json::from_value(json!({"text": "Ok?"})).unwrap();
        assert_eq!(parsed.kind, "confirm");
        assert!(v.get("session_id").is_none(), "no session unless named");
        assert!(v.get("always").is_none());
        let p = Request::confirm("Run it?").with_always().params();
        assert_eq!(p["options"], json!([{"id": "always", "label": ""}]));
        assert!(p.get("always").is_none(), "not a field of prompt_send");
        let p = Request::confirm_with("Run it?", "Yes", "No").with_always().params();
        assert_eq!(p["options"].as_array().unwrap().len(), 3);
        let parsed: Request = serde_json::from_value(json!({"text": "Ok?", "always": true})).unwrap();
        assert!(parsed.always, "stdio: always=true");
        let v = serde_json::to_value(Request::confirm("Ok?").in_session("s1")).unwrap();
        assert_eq!(v["session_id"], "s1");
    }

    /// The session fields of a `message` event (and of an older event without them).
    #[test]
    fn incoming_sessions() {
        let i = Incoming {
            message_id: "m".into(),
            conversation_id: "c".into(),
            from: "a".into(),
            from_name: "Ana".into(),
            text: Some("hi".into()),
            kind: "text".into(),
            sent_at: 1,
            session_id: Some("s1".into()),
            session_title: Some("Plan".into()),
            session_new: true,
            attachments: vec![],
        };
        let v = serde_json::to_value(Event::Message(i.clone())).unwrap();
        assert_eq!((v["event"].as_str(), v["session_id"].as_str(), v["session_title"].as_str(), v["session_new"].as_bool()), (Some("message"), Some("s1"), Some("Plan"), Some(true)));
        let old: Incoming = serde_json::from_value(json!({"message_id": "m", "conversation_id": "c", "from": "a", "from_name": "Ana", "text": null, "kind": "text", "sent_at": 1})).unwrap();
        assert_eq!((old.session_id, old.session_title, old.session_new), (None, None, false));
        let stop = Event::Stop { conversation_id: "c".into(), from: "a".into(), session_id: Some("s".into()) };
        assert_eq!(serde_json::to_value(stop).unwrap(), json!({"event": "stop", "conversation_id": "c", "from": "a", "session_id": "s"}));
    }

    #[test]
    fn attachments_and_files() {
        let m = json!({"kind": "image", "attachments": [
            {"id": "m-0", "file_name": "a.jpg", "mime": "image/jpeg", "size": 10},
            {"id": "m-1", "file_name": "b.pdf", "mime": "application/pdf", "size": 20}]});
        let a = incoming_attachments(&m);
        assert_eq!((a[0].kind.as_str(), a[1].kind.as_str(), a[1].size), ("image", "file", 20));
        assert_eq!((file_kind("x.PNG"), file_kind("clip.mov"), file_kind("notes.txt"), file_kind("noext")), ("image", "video", "file", "file"));
        assert_eq!(safe_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_name(""), "file");
        assert_eq!(parse_allowed(" 1234 5678 9012 3456, @ana ,,"), vec!["1234 5678 9012 3456", "@ana"]);
        assert!(parse_switch(None, true) && !parse_switch(None, false));
        assert!(!parse_switch(Some(" Off "), true) && !parse_switch(Some("0"), true) && !parse_switch(Some("false"), true));
        assert!(parse_switch(Some("yes"), false) && parse_switch(Some("1"), false));
        assert!(parse_switch(Some("maybe"), true), "not understood: the default");
        assert!(Options::default().open_line && Options::default().auto_read);
    }
}
