# Dialog for agents

For programs (AI agents, internal platforms) that talk to people on Dialog **as an account
of their own**, end-to-end encrypted, and ask them **structured questions**: approve / deny,
one of a list, several of a list, free text. The person gets a notification, sees the
question as a card with buttons in the chat, taps an answer, and the program receives which
request was answered, with which options and text, or that it expired or was cancelled.

This is not the Bot API (github.com/DialogPM/dialog-python, dialog-js...): a bot hands the server plain text. An
agent is an ordinary account; the server sees only ciphertext.

| Folder | What |
|---|---|
| `crates/dialog-agent` | the Rust library and the `dialog-agent` program |
| `python/` | `dialog_agent` for Python (standard library only) |
| `js/` | `dialog-agent` for Node.js (JavaScript and TypeScript, no dependencies) |

The Python and Node.js libraries start the `dialog-agent` program and talk to it over its
standard input and output; the encryption runs in that program. Build it with
`cargo build --release -p dialog-agent` and put it on `PATH`, or point `DIALOG_AGENT_BIN`
at it.

## An account for the agent

Every agent has its own account: a 16-digit number and a password.

```bash
export DIALOG_AGENT_SERVER=https://chat.dialog.pm
export DIALOG_AGENT_DATA=./agent-data        # keys and messages, locked with the password
export DIALOG_AGENT_PASSWORD='…'             # never on the command line
dialog-agent register --name "Deploy agent"
```

It prints the account number and the 24-word recovery phrase (once: keep it). An account
created in the app works too: set `DIALOG_AGENT_NUMBER` to its number and the first run
signs in to it as a new device. People reach the agent like any contact: by its number or
by the @username it sets.

## Asking

```python
from dialog_agent import Agent

with Agent() as agent:                     # settings from DIALOG_AGENT_*
    for event in agent.events():
        if event["event"] == "message" and event["text"] == "deploy":
            outcome = agent.ask_and_wait(event["conversation_id"], "Deploy to production?", expires_in=600)
            agent.send(event["conversation_id"], "Deploying." if outcome.approved else "Not deploying.")
```

```js
import { Agent } from "dialog-agent";

const agent = await Agent.start();
const outcome = await agent.askAndWait("@ana", {
  text: "Which servers?", kind: "multi", allowText: true,
  options: [{ id: "eu", label: "Europe" }, { id: "us", label: "America" }],
});
console.log(outcome.state, outcome.options, outcome.text);
await agent.close();
```

| Kind | The person sees | The outcome's `options` |
|---|---|---|
| `confirm` (default) | Approve / Deny (or your two labels, ids `approve` and `deny`) | `["approve"]` or `["deny"]` |
| `single` | a list, one choice | one id |
| `multi` | a list with checkboxes | any number of ids |
| `text` | a text field | none; the answer is in `text` |

`allow_text` adds a text field next to the options. `expires_in` (seconds, at most 30 days)
closes the request by itself. An answer is final. `state` is `open`, `answered`,
`cancelled` or `expired`.

Limits: 10 options, 64 characters per label, 2000 for the question, 1000 for a text answer,
20 open requests per conversation. Requests go to direct conversations only. A first message
to someone who never wrote to the agent arrives as a message request, like from any stranger.

An app older than this feature shows the request as a text message (the question and the
numbered options) and cannot press anything; what its user types arrives as an ordinary
`message` event.

## Controlling the agent from the chat

**Who may command it.** `DIALOG_AGENT_ALLOWED` (comma separated account numbers, @usernames
or account ids; Python `Agent(allowed=[...])`, Node `{ allowed: [...] }`, Rust
`Options.allowed`). Resolved to account ids when the agent signs in (it refuses to start if
one cannot be found); the `ready` line lists them. Messages and stops from anyone else never
reach the program and are not marked read. Empty: anyone.

**What it is doing.** `working(to, status)` shows a status ("Running npm test", at most 120
characters) above the person's composer, with a Stop button; `idle(to)` removes it. The app
lets it lapse after about 8 seconds, so send it again about every 5 seconds while working.
Older apps show ordinary "typing…".

**Stop.** The person's Stop button arrives as `{"event": "stop", "conversation_id": "…",
"from": "…", "session_id": "…" | null}` (Node: `agent.on("stop", …)`): end what you are doing
for them, in that session.

**Always approve.** `ask(..., always=True)` (Node `{ always: true }`, Rust
`Request::confirm(..).with_always()`) adds a third button to an Approve / Deny request. The
outcome's option is `approve`, `always` or `deny`; `approved` is true for both of the first
two, `always` tells them apart. Older apps see `[Approve / Always approve / Deny]` as text.

**Files.** `send_file(to, path, caption?, session_id?)` (Node `sendFile`) sends any file;
pictures and videos show as such. A `message` event lists `attachments` (`id`, `file_name`,
`mime`, `size`, `kind`); `download(message_id, attachment_id)` saves a decrypted copy under
the agent's data directory (`downloads/`) and returns its path.

**"/" commands.** `set_commands(to, [{command, description}])` (Node `setCommands`) fills the
command menu of the person's composer (at most 50; 1-32 characters `a-z`, `0-9`, `_`; an
empty list removes them). Choosing one sends it as text, e.g. `/stop`.

## Voice calls

An agent answers the voice calls people place to it from the apps, hears the caller and
speaks. A call is one-to-one and voice only; it is encrypted between the two devices like
any call. Several calls can go on at once.

```python
from dialog_agent import Agent

with Agent() as agent:
    for event in agent.events():
        if event["event"] == "call":
            call = agent.answer_call(event["call_id"], sample_rate=16000)
            call.write(greeting_pcm)                 # queued; played once the call connects
            while (frame := call.read()) is not None:    # about 20 ms of the caller's voice
                reply = robot.hear(frame)            # your speech recognition and synthesis
                if reply.caller_started_speaking:
                    call.clear()                     # stop saying what was queued
                if reply.pcm:
                    call.write(reply.pcm)
```

(One call at a time in this sketch; run each call's loop in its own thread to take several.)

**Sound** is raw: 16-bit little-endian mono samples at the `sample_rate` you choose (8000,
12000, 16000, 24000 or 48000; 16000 by default), with no header. What you read comes in
pieces of exactly 20 ms. What you write can have any length: it is queued and played to the
other side in real time, so a whole sentence can be written at once; `queued_ms` says how
much is still to be played and `clear` drops it. While nothing is queued the other side hears
silence. Sound that is not read is dropped after ten seconds' worth.

| Event | |
|---|---|
| `{"event": "call", "call_id", "conversation_id", "from", "from_number", "from_name", "video"}` | a call rings. Answer or decline it; left alone it becomes a missed call after a minute. `from` is the caller's account id; `from_number` their 16-digit number (`null` when unknown), `from_name` their profile name (empty while the agent does not know it: a profile comes with the caller's first message, not with a call). `video`: the caller asked for video (the agent answers with voice only) |
| `{"event": "call_connected", "call_id"}` | the two devices are connected: sound flows |
| `{"event": "call_ended", "call_id", "reason"}` | over: `hangup` (the agent ended it), `remote_hangup`, `failed` (no connection, or it was lost); of a call that was not answered: `missed`, `cancelled` (the caller gave up), `declined`, `answered_elsewhere`; of a call the agent placed: `no_answer`, `declined`, `busy`, `unavailable`, `need_permission` |

| | Python | Rust | Protocol |
|---|---|---|---|
| answer | `agent.answer_call(call_id, sample_rate=)` | `agent.answer(call_id, CallOptions)` | `call_answer` `{call_id, sample_rate, relay_only?}` |
| refuse | `agent.decline_call(call_id)` | `agent.decline(call_id)` | `call_decline` `{call_id}` |
| call someone | `agent.place_call(to, sample_rate=)` | `agent.call(to, CallOptions)` | `call` `{to, sample_rate, relay_only?}` |
| hear | `call.read(timeout=)` | `call.recv().await` | `call_audio` events `{call_id, pcm}` (base64) |
| speak | `call.write(pcm)` | `call.send(&pcm)` | `call_audio` `{call_id, pcm}` (base64) |
| stop speaking | `call.clear()` | `call.clear()` | `call_clear` `{call_id}` |
| end | `call.hang_up()` | `call.hang_up().await` | `call_hang_up` `{call_id}` |

Calls from accounts outside `DIALOG_AGENT_ALLOWED` do not ring. The call shows in the
conversation on both sides ("Voice call, 2 min", "Missed call").

**Anyone can call the agent, any number of times** (the "open line", on by default). In the
apps, someone whose conversation was never accepted rings only their first three calls; after
that their app says "… has to accept your conversation first" and the call does not ring. An
agent has nobody to tap "Accept", so a caller whose first calls it did not answer (it was not
running, it declined them, the connection failed) could never reach it again. With the open
line every call rings. It accepts nothing: a caller the agent never answered or wrote to gets
no read receipts and no profile, and cannot add the agent to a group (answering a call or
writing to someone accepts their conversation, as in the apps). Still in force: blocked
accounts, calls turned off, "calls from: accepted chats" set in an app on the same account
(the account owner's choice wins; the agent logs a warning), and at most three new calls a
minute from one caller whose conversation is not accepted (a fourth within the minute does not
ring). The setting belongs to the agent's own sign-in, never to the account's other devices,
and is applied each time the agent starts. Turn it off with `DIALOG_AGENT_OPEN_LINE=0`
(Python `Agent(open_line=False)`, Node `{ openLine: false }`, Rust `Options.open_line`); the
`ready` line says which it is (`open_line`). Without the `calls` feature it is always off.

A call the agent places rings for a minute; `wait_connected` (Rust `Call::connected`) says
whether the person answered. A person who has not accepted the agent's conversation hears
only its first few calls ring.

**Network.** The agent offers its own address, the one the server's STUN service sees, and
a relayed address on the server's TURN service, like the apps. Which STUN and TURN servers
exist, and the short-lived credential for TURN, come from the server's list (`GET
/v1/calls/ice`); the agent has no servers of its own. It reaches the TURN server over UDP,
TCP or TLS (`turns:`, port 443 where the server offers it), whichever answers first, so a
call also connects on a network that lets no UDP out, and with a caller whose calls go
through the relay only (their "relay calls" setting, or the server's setting for calls with
strangers). Finding the addresses takes at most about 1.5 seconds before the call is
answered or placed; without a TURN server, or when it cannot be reached or refuses the
credential, the call goes on with the other addresses. The relayed address is released when
the call ends.

`relay_only` (Rust `CallOptions::relay_only`, protocol `relay_only: true` in `call_answer`
and `call`; false by default) offers only the relayed address, so the other side never
learns the agent's address, as the apps' "relay calls" setting does. Without a TURN server
that gives an address such a call is not answered (`call_failed`, the caller hears it end)
rather than connected directly. The Python and Node.js libraries do not pass it yet; it can
be sent through the protocol.

**Building.** Calls are the `calls` feature of the `dialog-agent` crate, on by default. It
brings in the Opus codec (libopus, built from source: a C compiler and `cmake` are needed)
and a WebRTC library. `--no-default-features` builds the program without calls.

The Node.js library has no helpers for calls yet; the protocol methods above work through
`agent.call(method, params)`.

## Rust library

A Rust program can link the `dialog-agent` crate (`crates/dialog-agent`) instead of running
the `dialog-agent` program: everything runs on the program's own tokio runtime, with no child
process, no JSON and no base64. Several agents (accounts, each with its own data directory)
can run in one process. The library's own code reads no environment variables except in
`Options::from_env` (the engine's HTTP client still follows the usual proxy variables,
such as `HTTPS_PROXY`).

```toml
[dependencies]
dialog-agent = { path = "…/crates/dialog-agent" }                  # with calls
# dialog-agent = { path = "…", default-features = false }         # without calls (no libopus)
```

**Building.** Rust 1.94.1 (what the library is built and tested with) and these tools, all
for code that is built from source during the build:

| | needed for |
|---|---|
| a C compiler | everything below |
| `protoc` (Protocol Buffers compiler) | the end-to-end encryption library generates code from `.proto` files |
| `perl` and `make` (`nmake` on Windows) | the engine's encrypted SQLite, built with its own OpenSSL |
| `cmake` 3.16 or newer | calls: libopus (always built from its own source) |
| `nasm` (Windows only, optional) | calls: aws-lc, the cryptography of the WebRTC connection; without it set `AWS_LC_SYS_PREBUILT_NASM=1` |

Per system:

- **macOS, arm64 and x86_64**: the Xcode Command Line Tools (`xcode-select --install`: clang,
  make, perl) and `brew install cmake protobuf`. A Mac of either kind builds the other with
  `rustup target add x86_64-apple-darwin` (or `aarch64-apple-darwin`) and `--target`.
- **Linux x86_64**: Debian / Ubuntu `apt install build-essential cmake perl protobuf-compiler`;
  Fedora / RHEL `dnf install gcc make cmake perl-core protobuf-compiler` (OpenSSL's build
  needs Perl modules that the minimal `perl` package leaves out). glibc; nothing else is
  linked from the system.
- **Windows x86_64 (MSVC)**: Visual Studio 2022 or its Build Tools with the "Desktop
  development with C++" workload (cl, nmake, the Windows SDK), `cmake` on `PATH` (the one
  Visual Studio installs is on `PATH` only in its developer prompt; or install CMake itself),
  [Strawberry Perl](https://strawberryperl.com) (OpenSSL's build does not work with the perl
  of Git for Windows: build from PowerShell or cmd, where Git's perl is not first on `PATH`),
  `protoc` (`protoc-…-win64.zip` of the Protocol Buffers releases, on `PATH` or named by the
  `PROTOC` variable), and either NASM on `PATH` or `AWS_LC_SYS_PREBUILT_NASM=1` in the
  environment.

`--no-default-features` leaves out calls, and with them libopus, aws-lc and the WebRTC
library (no `cmake`, no NASM); the C compiler, `protoc` and `perl` stay. The library uses no
system keystore, no signals and no paths of its own outside `data_dir`, so it behaves the same
on the three systems. `.github/workflows/build.yml` builds and tests it on all four targets.

What a program that answers calls with a voice uses (all in the crate root):

```rust
// Accounts
Agent::register(server_url: &str, password: &str, data_dir: impl Into<PathBuf>, name: &str) -> Result<(Agent, Registered)>
Agent::connect(o: Options) -> Result<Agent>           // first time: number + password; later: password only
Agent::close(&self)                                   // async; ends calls, stops the engine, closes the data
Agent::me(&self) -> Result<Account>                   // async
Agent::connection_state(&self) -> ConnectionState
Agent::open_line(&self) -> Result<bool>               // async; anyone may call (Options.open_line)
Agent::next_event(&self) -> Option<Event>             // async; None once the agent is closed

// Calls
Agent::answer(&self, call_id: &str, options: CallOptions) -> Result<Call>   // async
Agent::decline(&self, call_id: &str) -> Result<()>                         // async
Agent::call(&self, to: &str, options: CallOptions) -> Result<Call>         // async
Agent::active_call(&self, call_id: &str) -> Option<Call>
Call::call_id(&self) -> &str
Call::sample_rate(&self) -> u32
Call::connected(&self) -> bool                        // async; waits; false: it ended first
Call::ended(&self) -> Option<EndReason>
Call::recv(&self) -> Option<Vec<i16>>                 // async; 20 ms of the other side
Call::send(&self, pcm: &[i16])                        // queued, played in real time
Call::audio_channels(&self) -> (mpsc::Receiver<Vec<i16>>, mpsc::Sender<Vec<i16>>)
Call::clear(&self)
Call::queued_ms(&self) -> u64
Call::drained(&self)                                  // async; all queued sound was sent
Call::hang_up(&self)                                  // async
pcm_to_le_bytes(pcm: &[i16]) -> Vec<u8>
pcm_from_le_bytes(bytes: &[u8]) -> Vec<i16>

// Types
Options { server_url, number, password, data_dir, device_name, auto_read, allowed, open_line }
                                                      // Options::default(): open_line true; Options::from_env()
CallOptions { sample_rate, relay_only }               // 8000, 12000, 16000 (default), 24000, 48000; relay_only false
                                                      // build it as CallOptions { sample_rate: 8000, ..Default::default() }
IncomingCall { call_id, conversation_id, from, from_number: Option<String>, from_name: String, video }
Event::Call(IncomingCall) | Event::CallConnected { call_id } | Event::CallEnded { call_id, reason: EndReason }
    | Event::Connection { state: ConnectionState } | Event::Message(Incoming) | Event::Stop { .. }
    | Event::Answer(Outcome) | Event::SignedOut
ConnectionState::{Connecting, Online, Offline}
EndReason::{Hangup, RemoteHangup, Failed, Missed, Cancelled, Declined, AnsweredElsewhere, NoAnswer, Busy, Unavailable, NeedPermission}
Error { code: String, message: String }, Error::kind(&self) -> ErrorKind
ErrorKind::{InvalidPassword, NotFound, InvalidInput, Network, NotLoggedIn, Busy, CallFailed, …, Other}
```

`Event`, `EndReason`, `ConnectionState` and `ErrorKind` are `#[non_exhaustive]`: a `match`
needs a `_` arm, and new cases may come in later versions.

**Sound.** Samples are `i16`, mono, at the call's sample rate. Incoming frames are exactly
20 ms (320 samples at 16000). Byte order matters only where the program turns samples into
bytes (a file, a speech service): `pcm_to_le_bytes` and `pcm_from_le_bytes` do it as
little-endian. `Call::audio_channels` gives the two directions as tokio channels, for a
program that reads in one task and speaks from another; take them once per call and do not
use `recv` after. What is sent on the channel is queued like `send`; `clear` drops both.
`drained` returns when everything queued (also through the channel) was handed to the
network, or the call ended: wait on it before `hang_up` so the last words are heard.

**Connection.** `Event::Connection` comes when the connection to the server changes
(`Connecting`, `Online`, `Offline`); the engine reconnects by itself. This event is not sent
over the protocol of `dialog-agent run`.

**Errors.** `Error::kind()` gives the code as an enum; `code` stays the string the protocol
carries.

**Stopping.** `Agent::close` ends the calls in progress (the other side hears the call end),
stops the agent's tasks and closes the local data: the same data directory can be opened
again right away in the same process. A call ringing at that moment becomes a missed call.

`cargo run -p dialog-agent --example aloboss_echo -- SERVER DATA_DIR PASSWORD NUMBER` shows
all of it with one call: it answers, plays the caller's voice back, drops what is queued when
the caller pauses, says goodbye with a tone after 30 seconds and hangs up.

### Testing without a server

The cargo feature `testing` (off by default) adds `dialog_agent::testing`: endpoints that call
each other in memory, for a program's own automated tests. No server, no account, no files,
no network: only this machine's loopback.

```toml
[dev-dependencies]
dialog-agent = { path = "…/crates/dialog-agent", features = ["testing"] }
```

```rust
testing::Hub::new() -> Hub                            // Clone; endpoints of one hub call each other
testing::Hub::with_relay() -> Hub                     // async; with a TURN server of its own on 127.0.0.1
Hub::relayed_packets(&self) -> u64                    // packets that relay carried (0 without one)
Hub::endpoint(&self, number: &str, name: &str) -> Endpoint   // inside a tokio runtime
testing::pair() -> (Endpoint, Endpoint)               // "Person" 1000000000000001, "Agent" 1000000000000002
Endpoint::account_id(&self) -> &str                   // what the other side sees as IncomingCall.from
Endpoint::number(&self) -> &str                       // ... as from_number ("" gives None)
Endpoint::name(&self) -> &str                         // ... as from_name
Endpoint::call(&self, to: &str, options: CallOptions) -> Result<Call>        // async; to: account id or number
Endpoint::answer(&self, call_id: &str, options: CallOptions) -> Result<Call> // async
Endpoint::decline(&self, call_id: &str) -> Result<()>                       // async
Endpoint::active_call(&self, call_id: &str) -> Option<Call>
Endpoint::next_event(&self) -> Option<Event>          // async; Call, CallConnected, CallEnded
Endpoint::connection_state(&self) -> ConnectionState  // always Online
Endpoint::close(&self)                                // async; as Agent::close
```

The methods are those of `Agent`, with the same names, and they give the production `Call`,
`Event`, `IncomingCall` and `EndReason`. Only what the server would carry (offer, answer,
hangup) goes from one endpoint to the other in memory; the rest is the code that runs in
production, sound included: a real WebRTC connection with the Opus codec over 127.0.0.1. So
frames are exactly 20 ms, sound plays in real time, and `queued_ms`, `clear`, `drained` and
`audio_channels` behave as in a real call; the endings are the real ones (`Hangup` /
`RemoteHangup`, `Declined` on both sides, `Cancelled` when the caller gives up while it rings,
`Missed` for a call ringing at an endpoint that closes, `NoAnswer` after a minute). Opus is
lossy: check what was heard by its frequency or loudness, not sample by sample. Several calls
can go on at once, each with its own id.

A hub made with `Hub::with_relay()` runs a small TURN server of its own on the loopback (for
tests only) and gives it to its endpoints as the server's list would: calls with
`relay_only: true` connect through it, and `relayed_packets` shows they did. On a hub made
with `Hub::new()` a `relay_only` call cannot be answered (`call_failed`), as with a server
that has no TURN service.

Not covered: signing in, the server and its delivery of signals, the account's other devices
(`AnsweredElsewhere`), a person who has calls turned off or has not accepted the conversation,
NAT, a real STUN or TURN server (TLS to it included), losing the connection and reconnecting
(`Event::Connection` never comes), messages and requests, and the call history.

The program writes its call handling against a small enum (or trait) of its own, so that the
same code runs on an `Agent` in production and on an `Endpoint` in its tests:

```rust
enum Phone { Real(dialog_agent::Agent), Test(dialog_agent::testing::Endpoint) }

impl Phone {
    async fn next_event(&self) -> Option<Event> {
        match self { Phone::Real(a) => a.next_event().await, Phone::Test(e) => e.next_event().await }
    }
    async fn answer(&self, call_id: &str, o: CallOptions) -> dialog_agent::Result<Call> {
        match self { Phone::Real(a) => a.answer(call_id, o).await, Phone::Test(e) => e.answer(call_id, o).await }
    }
    // decline, call, active_call, close: the same
}

// In a test:
let hub = dialog_agent::testing::Hub::new();
let person = hub.endpoint("1234567812345678", "Ana");
let phone = Phone::Test(hub.endpoint("1000000000000002", "Agent"));
tokio::spawn(async move { handle_calls(&phone).await });           // the code under test
let call = person.call("1000000000000002", CallOptions::default()).await?;
assert!(call.connected().await);
call.send(&speech);                                                 // the agent hears it
let reply = call.recv().await;                                      // 20 ms of what it says
call.hang_up().await;                                               // it gets RemoteHangup
```

`crates/dialog-agent/tests/test_mode.rs` is such a test, complete:
`cargo test -p dialog-agent --features testing --test test_mode`.

## Sessions

A person may turn on sessions in their conversation with the agent: one chat in their list,
with separate threads inside it that they start, name and switch between. Each `message`
event then names its session:

| Field | |
|---|---|
| `session_id` | the session the message belongs to; `null` when the person does not use sessions |
| `session_title` | its title, `null` while it has none |
| `session_new` | `true` for the first message of that session the agent sees: start from scratch |

Replies need nothing extra: what the agent sends goes to the session of the person's latest
message. To answer in another one, name it: `send(to, text, session_id=…)` (Python),
`send(to, text, sessionId)` (Node.js), `Agent::send_in` (Rust); questions take the same
(`session_id=` / `sessionId` / `Request::in_session`). Only sessions the person used in that
conversation can be named.

The agent may propose a title, `set_session_title(to, session_id, title)` (1 to 80
characters). The person's app applies it unless they typed a title themselves; they can
rename the session at any time. Only the person starts, ends and names sessions.

```python
for event in agent.events():
    if event["event"] == "message":
        if event["session_new"]:
            history = []                                  # a new session: a fresh context
        reply = think(history, event["text"])
        agent.send(event["conversation_id"], reply)       # into the same session
        if event["session_id"] and not event["session_title"]:
            agent.set_session_title(event["conversation_id"], event["session_id"], summarize(event["text"]))
```

An app without sessions, or with them turned off, shows one ordinary conversation.

## Profile: name, status, photo

The agent has a profile like a person's: a name, a status (the line the apps show under the
name, their "About" text) and a photo. It is set at any time, all parts at once or one by
one; what is not named stays as it is, and nothing changes when a check fails.

| | Python | Node.js | Rust | Protocol |
|---|---|---|---|---|
| read | `agent.profile()` | `agent.profile()` | `agent.profile().await` | `profile` → `{name, status, photo}` |
| several at once | `agent.set_profile(name=, status=, photo=, remove_photo=)` | `agent.setProfile({ name, status, photo, removePhoto })` | `agent.update_profile(ProfileUpdate::new().name(..).status(..).photo(..))` | `set_profile {name?, status?, photo?, photo_base64?, remove_photo?}` |
| name | `set_name(name)` | `setName(name)` | `set_name(&name)` | `set_profile {name}` |
| status | `set_status(text)`, `clear_status()` | `setStatus(text)`, `clearStatus()` | `set_status(&text)`, `clear_status()` | `set_profile {status}` (`""` removes it) |
| photo | `set_photo(path or bytes)`, `remove_photo()` | `setPhoto(path or Uint8Array)`, `removePhoto()` | `set_photo(path)`, `set_photo_bytes(&bytes)`, `remove_photo()` | `set_profile {photo: path}`, `{photo_base64}`, `{remove_photo: true}` |

Each call returns the profile as it is afterwards, `{"name", "status", "photo"}` (`photo`:
whether one is set). In Rust, `agent.photo().await` also gives the photo's bytes as people
receive them.

Limits: a name has 1 to 64 characters, a status at most 140 (spaces around them are dropped).
A photo is a JPEG, PNG, WebP, GIF (its first frame) or BMP file of at most 20 MiB; it is
cropped to the middle square, scaled down to at most 512 x 512 pixels and sent as a JPEG, as
in the apps. Errors: `invalid_input` (empty or too long name, too long status, not an image),
`not_found` (no file at the path), `payload_too_large` (over 20 MiB).

Who sees it: the profile is end-to-end encrypted. People with an accepted conversation with
the agent (the agent wrote or answered there, or placed or answered a call) see the name,
status and photo, and are told of every change right away (by short messages the agent
sends in the background: closing the agent right after a change leaves them for its next
start; apps also look again by themselves about once an hour). Someone whose conversation
the agent has not accepted yet, a message request or a caller the agent did not answer, sees
only the agent's number until the agent answers them. On their side, a person who has not
accepted the agent's conversation sees its name and status once the agent wrote to them,
and its photo once they accept.

```python
agent.set_profile(name="Deploy agent", status="Deploys on request, 9 to 18", photo="logo.png")
agent.set_status("Away until Monday")
agent.remove_photo()
```

## The protocol of `dialog-agent run`

One JSON object per line.

    → {"id": 1, "method": "ask", "params": {"to": "@ana", "text": "Deploy?", "expires_in": 600}}
    ← {"id": 1, "result": {"request_id": "…"}}
    → {"id": 2, "method": "wait", "params": {"request_id": "…", "timeout": 30}}
    ← {"id": 2, "result": {"request_id": "…", "conversation_id": "…", "state": "answered", "options": ["approve"], "text": null, "answered_at": 1764590000000}}
    ← {"event": "message", "message_id": "…", "conversation_id": "…", "from": "…", "from_name": "…", "text": "hi", "kind": "text", "sent_at": 1764590000000, "session_id": null, "session_title": null, "session_new": false, "attachments": [{"id": "…", "file_name": "notes.txt", "mime": "text/plain", "size": 14, "kind": "file"}]}
    ← {"event": "stop", "conversation_id": "…", "from": "…", "session_id": null}
    ← {"event": "answer", "request_id": "…", "state": "answered", …}
    ← {"id": 3, "error": {"code": "invalid_input", "message": "…"}}

Methods: `me`, `profile` → `{name, status, photo}`,
`set_profile {name?, status?, photo?, photo_base64?, remove_photo?}` → the profile,
`send {to, text, session_id?}`,
`ask {to, text, kind?, options?, allow_text?, expires_in?, session_id?, always?}`,
`wait {request_id, timeout?}`, `outcome {request_id}`, `cancel {request_id}`,
`working {to, status}`, `idle {to}`, `send_file {to, path, caption?, session_id?}` →
`{message_id}`, `download {message_id, attachment_id}` → `{path}`,
`set_commands {to, commands: [{command, description}]}`,
`set_session_title {to, session_id, title}`, `rpc {command, params}` (any engine command),
`close`. The first line is always
`{"event": "ready", "account": {…}, "allowed": [account ids], "open_line": true}`. `to` is a conversation id, an account id, an account
number or an @username.

## This repository

`crates/chat-core` is Dialog's client engine (the same one the apps use: Signal Protocol, local
storage), from github.com/DialogPM/desktop. Tests: `cargo test -p dialog-agent --lib`,
`(cd python && python3 -m unittest discover -s tests)`, `(cd js && npm test)`,
`(cd claude-code && npm install && npm test)`. The end-to-end tests need a Dialog server and run
from the main repository.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md); a first pull request asks you to sign the [CLA](CLA.md).

## License

AGPL-3.0-only (see `LICENSE`), like the Dialog apps whose engine this includes.
