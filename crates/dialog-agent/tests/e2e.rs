//! An agent against a real server: it gets its own account, a person writes to it, the agent
//! asks structured questions and receives the answers; requests expire and are cancelled;
//! the agent signs in again with its password; the same over the stdin/stdout protocol.
//!
//! `scripts/test-e2e.sh --agent`

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chat_core::rpc::dispatch;
use chat_core::{Core, CoreConfig, EventSink};
use dialog_agent::{stdio, Agent, Event, Options, Request};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct NoEvents;

impl EventSink for NoEvents {
    fn emit(&self, _event: &str, _payload: Value) {}
}

fn server() -> String {
    std::env::var("CHATAPP_E2E_SERVER").unwrap_or_default()
}

const USER_PASSWORD: &str = "Agent-test-user-password-1";
const AGENT_PASSWORD: &str = "Agent-test-agent-password-1";

/// A person's app.
async fn person(dir: &Path) -> Core {
    std::fs::create_dir_all(dir).unwrap();
    let core = Core::start(CoreConfig { data_dir: dir.to_path_buf(), db_key: [7u8; 32], default_server_url: server(), platform: "cli".into(), events: Arc::new(NoEvents) }).unwrap();
    dispatch(&core, "register", json!({"server_url": server(), "password": USER_PASSWORD, "device_name": "Phone"})).await.unwrap();
    dispatch(&core, "confirm_mnemonic_saved", Value::Null).await.unwrap();
    dispatch(&core, "set_profile", json!({"name": "Ana"})).await.unwrap();
    core
}

async fn messages(core: &Core, conv: &str) -> Vec<Value> {
    dispatch(core, "get_messages", json!({"conversation_id": conv, "limit": 200})).await.unwrap().as_array().cloned().unwrap()
}

/// Waits until a message of `conv` satisfies `check`; returns it.
async fn wait_message(core: &Core, conv: &str, what: &str, check: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..150 {
        if let Some(m) = messages(core, conv).await.into_iter().find(|m| check(m)) {
            return m;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn answer(core: &Core, id: &str, options: &[&str], text: Option<&str>) -> Result<Value, chat_core::CoreError> {
    dispatch(core, "prompt_answer", json!({"message_id": id, "options": options, "text": text})).await
}

/// The next event, the connection's changes left out (they come whenever the connection
/// changes; `agents_call_each_other` looks at them).
async fn next_event(agent: &Agent) -> Event {
    loop {
        match next_any_event(agent).await {
            Event::Connection { .. } => {}
            e => return e,
        }
    }
}

async fn next_any_event(agent: &Agent) -> Event {
    tokio::time::timeout(Duration::from_secs(20), agent.next_event()).await.expect("an event in time").expect("the agent is open")
}

fn options(dir: &Path, number: &str, password: &str) -> Options {
    Options { server_url: server(), number: number.into(), password: password.into(), data_dir: dir.to_path_buf(), ..Default::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_asks_and_a_person_answers() {
    if server().is_empty() {
        eprintln!("CHATAPP_E2E_SERVER not set, skipping");
        return;
    }
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let agent_dir = base.path().join("agent");

    // --- the agent's own account ---------------------------------------------------------
    let (agent, registered) = Agent::register(&server(), AGENT_PASSWORD, &agent_dir, "Deploy agent").await.unwrap();
    assert_eq!(registered.recovery_phrase.len(), 24);
    assert_eq!(registered.account.name, "Deploy agent");
    let number = registered.account.number.clone();
    assert!(Agent::register(&server(), AGENT_PASSWORD, &agent_dir, "Again").await.is_err(), "one account per data directory");

    // --- a person finds the agent by its number and writes to it -----------------------------
    let ana = person(&base.path().join("ana")).await;
    let found = dispatch(&ana, "find_account", json!({"query": number})).await.unwrap();
    assert_eq!(found["is_me"], false);
    let ana_conv = dispatch(&ana, "open_direct_conversation", json!({"account_id": found["account_id"]})).await.unwrap()["id"].as_str().unwrap().to_string();
    dispatch(&ana, "send_message", json!({"conversation_id": ana_conv, "text": "deploy the site"})).await.unwrap();
    let Event::Message(incoming) = next_event(&agent).await else { panic!("expected a message") };
    assert_eq!(incoming.text.as_deref(), Some("deploy the site"));
    // The name on the first message is the sender's number: their profile is fetched after it.
    assert!(!incoming.from_name.is_empty() && !incoming.from.is_empty());
    let conv = incoming.conversation_id.clone();

    // --- approve / deny --------------------------------------------------------------------
    let id = agent.ask(&conv, Request::confirm("Deploy to production?").expires_in(600)).await.unwrap();
    assert_eq!(agent.outcome(&id).await.unwrap().state, "open");
    // A stranger's first message is a message request: nothing is acknowledged until the
    // agent writes back. From then on the person sees that the agent read their messages.
    wait_message(&ana, &ana_conv, "the read receipt", |m| m["text"] == "deploy the site" && m["status"] == "read").await;
    let card = wait_message(&ana, &ana_conv, "the request", |m| m["id"] == json!(id)).await;
    assert_eq!(card["prompt"]["kind"], "confirm");
    assert_eq!(card["prompt"]["text"], "Deploy to production?");
    assert_eq!(card["prompt"]["state"], "open");
    assert_eq!(card["prompt"]["options"], json!([{"id": "approve", "label": ""}, {"id": "deny", "label": ""}]));
    assert!(card["prompt"]["expires_at"].as_i64().unwrap() > card["sent_at"].as_i64().unwrap());
    // What an app that does not know requests shows.
    assert_eq!(card["text"], "Deploy to production?\n\n[Approve / Deny]");
    // The chat list shows the question and that it waits for an answer.
    let listed = dispatch(&ana, "get_conversation", json!({"conversation_id": ana_conv})).await.unwrap();
    assert_eq!(listed["last_message"]["text"], "Deploy to production?");
    assert_eq!(listed["last_message"]["prompt"], "open");
    assert_eq!(listed["unread_count"], 1);

    assert!(answer(&ana, &id, &["maybe"], None).await.is_err(), "not an option");
    assert!(answer(&ana, &id, &["approve", "deny"], None).await.is_err(), "one answer");
    assert!(answer(&ana, &id, &["approve"], Some("go")).await.is_err(), "text was not asked for");
    assert!(agent.rpc("prompt_answer", json!({"message_id": id, "options": ["approve"]})).await.is_err(), "the sender does not answer");
    let answered = answer(&ana, &id, &["approve"], None).await.unwrap();
    assert_eq!(answered["prompt"]["state"], "answered");
    assert_eq!(answered["prompt"]["answer"]["options"], json!(["approve"]));
    let outcome = agent.wait(&id, Some(Duration::from_secs(20))).await.unwrap();
    assert!(outcome.approved(), "{outcome:?}");
    assert_eq!(outcome.request_id, id);
    assert_eq!(next_event(&agent).await, Event::Answer(outcome.clone()));
    // Final: no second answer, by either side's rules.
    assert!(answer(&ana, &id, &["deny"], None).await.is_err());
    assert!(agent.cancel(&id).await.is_err(), "an answered request is not cancelled");
    // The answer is not a message of its own.
    assert!(messages(&ana, &ana_conv).await.iter().all(|m| m["text"] != "Approve"));
    let agent_side = agent.rpc("get_messages", json!({"conversation_id": conv, "limit": 200})).await.unwrap();
    assert!(agent_side.as_array().unwrap().iter().all(|m| m["text"] != "Approve"));

    // --- a list with a free-text answer ------------------------------------------------------
    let id = agent.ask(&conv, Request::choose_many("Which servers?", &[("eu", "Europe"), ("us", "America"), ("as", "Asia")]).allow_text()).await.unwrap();
    let card = wait_message(&ana, &ana_conv, "the list", |m| m["id"] == json!(id)).await;
    assert_eq!(card["text"], "Which servers?\n\n1. Europe\n2. America\n3. Asia");
    assert_eq!(card["prompt"]["expires_at"], Value::Null);
    answer(&ana, &id, &["as", "eu"], Some("  not America today ")).await.unwrap();
    let outcome = agent.wait(&id, Some(Duration::from_secs(20))).await.unwrap();
    assert_eq!(outcome.options, vec!["eu", "as"], "in the order of the request");
    assert_eq!(outcome.text.as_deref(), Some("not America today"));
    assert_eq!(next_event(&agent).await, Event::Answer(outcome));

    // One choice; free text only.
    let id = agent.ask(&conv, Request::choose("Which plan?", &[("s", "Small"), ("l", "Large")])).await.unwrap();
    wait_message(&ana, &ana_conv, "the choice", |m| m["id"] == json!(id)).await;
    assert!(answer(&ana, &id, &["s", "l"], None).await.is_err());
    answer(&ana, &id, &["l"], None).await.unwrap();
    assert_eq!(agent.wait(&id, Some(Duration::from_secs(20))).await.unwrap().choice(), Some("l"));
    assert!(matches!(next_event(&agent).await, Event::Answer(_)));
    let id = agent.ask(&conv, Request::text("What should the release be called?")).await.unwrap();
    wait_message(&ana, &ana_conv, "the question", |m| m["id"] == json!(id)).await;
    assert!(answer(&ana, &id, &[], None).await.is_err(), "an empty answer");
    answer(&ana, &id, &[], Some("Aurora")).await.unwrap();
    let outcome = agent.wait(&id, Some(Duration::from_secs(20))).await.unwrap();
    assert_eq!((outcome.state.as_str(), outcome.text.as_deref()), ("answered", Some("Aurora")));
    assert!(matches!(next_event(&agent).await, Event::Answer(_)));

    // --- what is refused -------------------------------------------------------------------
    assert_eq!(agent.ask(&conv, Request::choose("Nothing to choose", &[])).await.unwrap_err().code, "invalid_input");
    assert_eq!(agent.ask(&conv, Request::confirm("  ")).await.unwrap_err().code, "invalid_input");
    assert_eq!(agent.ask("@nobody_at_all_here", Request::confirm("?")).await.unwrap_err().code, "not_found");
    let edit = agent.rpc("edit_message", json!({"message_id": id, "text": "other"})).await;
    assert!(edit.is_err(), "a request is not edited");

    // --- cancelled ---------------------------------------------------------------------------
    let id = agent.ask(&conv, Request::confirm_with("Pay invoice 1042 (200 lei)?", "Pay", "Do not pay")).await.unwrap();
    let card = wait_message(&ana, &ana_conv, "the payment request", |m| m["id"] == json!(id)).await;
    assert_eq!(card["prompt"]["options"], json!([{"id": "approve", "label": "Pay"}, {"id": "deny", "label": "Do not pay"}]));
    assert!(dispatch(&ana, "prompt_cancel", json!({"message_id": id})).await.is_err(), "only the sender cancels");
    assert_eq!(agent.cancel(&id).await.unwrap().state, "cancelled");
    assert!(matches!(next_event(&agent).await, Event::Answer(o) if o.state == "cancelled"));
    wait_message(&ana, &ana_conv, "the cancellation", |m| m["id"] == json!(id) && m["prompt"]["state"] == "cancelled").await;
    assert!(answer(&ana, &id, &["approve"], None).await.is_err(), "a cancelled request takes no answer");
    assert_eq!(agent.wait(&id, None).await.unwrap().state, "cancelled");

    // --- expired -----------------------------------------------------------------------------
    let id = agent.ask(&conv, Request::confirm("Quick, restart?").expires_in(2)).await.unwrap();
    wait_message(&ana, &ana_conv, "the short request", |m| m["id"] == json!(id)).await;
    let still_open = agent.wait(&id, Some(Duration::from_millis(300))).await.unwrap();
    assert_eq!(still_open.state, "open", "a wait that times out leaves the request open");
    let outcome = agent.wait(&id, Some(Duration::from_secs(20))).await.unwrap();
    assert_eq!(outcome.state, "expired");
    assert!(outcome.options.is_empty());
    let card = wait_message(&ana, &ana_conv, "the expiry", |m| m["id"] == json!(id) && m["prompt"]["state"] == "expired").await;
    assert_eq!(card["prompt"]["answer"], Value::Null);
    assert!(answer(&ana, &id, &["approve"], None).await.is_err(), "an expired request takes no answer");
    assert!(agent.cancel(&id).await.is_err());

    // --- an ordinary reply still works, and so does an ordinary message from the agent -----------
    agent.send(&conv, "Done.").await.unwrap();
    wait_message(&ana, &ana_conv, "the agent's message", |m| m["text"] == "Done." && m.get("prompt").is_none()).await;

    // --- the agent stops and signs in again with its password ---------------------------------
    let open = agent.ask(&conv, Request::confirm("Still there?")).await.unwrap();
    wait_message(&ana, &ana_conv, "the last request", |m| m["id"] == json!(open)).await;
    agent.close().await;
    // Answered while the agent is away.
    answer(&ana, &open, &["deny"], Some("x")).await.unwrap_err();
    answer(&ana, &open, &["deny"], None).await.unwrap();
    let wrong = Agent::connect(options(&agent_dir, &number, "not the password")).await;
    assert_eq!(wrong.err().map(|e| e.code), Some("invalid_password".into()));
    let other = Agent::connect(options(&agent_dir, "1111 2222 3333 4444", AGENT_PASSWORD)).await;
    assert_eq!(other.err().map(|e| e.code), Some("invalid_input".into()), "another account's data directory");
    let agent = Arc::new(Agent::connect(options(&agent_dir, &number, AGENT_PASSWORD)).await.unwrap());
    assert_eq!(agent.me().await.unwrap().number, number);
    let outcome = agent.wait(&open, Some(Duration::from_secs(20))).await.unwrap();
    assert_eq!((outcome.state.as_str(), outcome.options.clone()), ("answered", vec!["deny".to_string()]));
    assert_eq!(agent.outcome(&id).await.unwrap().state, "expired", "earlier requests are still known");

    // --- the same over the stdin/stdout protocol ------------------------------------------------
    let (mut to_agent, agent_in) = tokio::io::duplex(1 << 16);
    let (agent_out, from_agent) = tokio::io::duplex(1 << 16);
    let served = tokio::spawn(stdio::serve(agent.clone(), agent_in, agent_out));
    let mut lines = BufReader::new(from_agent).lines();
    // The next line that is the answer to call `id` (events are skipped).
    async fn reply(lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>, id: i64) -> Value {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line()).await.expect("a line in time").unwrap().expect("the agent is serving");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(id) {
                return v;
            }
        }
    }
    let ready: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ready["event"], "ready");
    assert_eq!(ready["account"]["number"], json!(number));
    let call = |id: i64, method: &str, params: Value| format!("{}\n", json!({"id": id, "method": method, "params": params}));
    to_agent.write_all(call(1, "ask", json!({"to": conv, "text": "Ship it?", "kind": "single", "options": [{"id": "now", "label": "Now"}, {"label": "Later"}]})).as_bytes()).await.unwrap();
    let asked = reply(&mut lines, 1).await;
    let rid = asked["result"]["request_id"].as_str().expect("a request id").to_string();
    // A wait is in flight while other calls are answered.
    to_agent.write_all(call(2, "wait", json!({"request_id": rid, "timeout": 20})).as_bytes()).await.unwrap();
    to_agent.write_all(call(3, "me", Value::Null).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 3).await["result"]["number"], json!(number));
    let card = wait_message(&ana, &ana_conv, "the request over stdio", |m| m["id"] == json!(rid)).await;
    assert_eq!(card["prompt"]["options"], json!([{"id": "now", "label": "Now"}, {"id": "2", "label": "Later"}]));
    answer(&ana, &rid, &["2"], None).await.unwrap();
    let waited = reply(&mut lines, 2).await;
    assert_eq!(waited["result"]["state"], "answered");
    assert_eq!(waited["result"]["options"], json!(["2"]));
    to_agent.write_all(call(4, "ask", json!({"to": conv, "text": "x", "kind": "poll"})).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 4).await["error"]["code"], "invalid_input");
    to_agent.write_all(b"not json\n").await.unwrap();
    to_agent.write_all(call(5, "nothing", Value::Null).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 5).await["error"]["code"], "invalid_input");
    to_agent.write_all(call(6, "close", Value::Null).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 6).await["result"], Value::Null);
    tokio::time::timeout(Duration::from_secs(20), served).await.expect("serve ends after close").unwrap();
    ana.shutdown().await;
}

/// The next message event (answers are skipped).
async fn next_message(agent: &Agent) -> dialog_agent::Incoming {
    loop {
        if let Event::Message(m) = next_event(agent).await {
            return m;
        }
    }
}

/// A person with sessions on in their conversation with the agent: the agent sees each
/// message's session (id, title, the first message of a session), its replies land in the
/// session they answer or the one it names, and it proposes titles that never replace a
/// title the person typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_in_sessions() {
    if server().is_empty() {
        eprintln!("CHATAPP_E2E_SERVER not set, skipping");
        return;
    }
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let (agent, registered) = Agent::register(&server(), AGENT_PASSWORD, base.path().join("agent"), "Coding agent").await.unwrap();
    let ana = person(&base.path().join("ana")).await;
    let ana_conv = dispatch(&ana, "open_direct_conversation", json!({"account_id": registered.account.account_id})).await.unwrap()["id"].as_str().unwrap().to_string();
    let send = |text: &'static str| {
        let (ana, conv) = (&ana, ana_conv.clone());
        async move { dispatch(ana, "send_message", json!({"conversation_id": conv, "text": text})).await.unwrap() }
    };
    let in_session = |sid: String| move |m: &Value| m["session_id"] == json!(sid);

    // Before sessions: nothing about them.
    send("hello").await;
    let first = next_message(&agent).await;
    assert_eq!((first.session_id.clone(), first.session_title.clone(), first.session_new), (None, None, false));
    let conv = first.conversation_id.clone();
    agent.send(&conv, "Hi Ana").await.unwrap();
    wait_message(&ana, &ana_conv, "the agent's hello", |m| m["text"] == "Hi Ana" && m["session_id"].is_null()).await;

    // Ana turns sessions on and starts one: the agent starts from scratch.
    let on = dispatch(&ana, "sessions_set_enabled", json!({"conversation_id": ana_conv, "enabled": true})).await.unwrap();
    assert_eq!(on["session"]["legacy"], true);
    let s1 = dispatch(&ana, "session_new", json!({"conversation_id": ana_conv})).await.unwrap()["session"]["id"].as_str().unwrap().to_string();
    send("Fix the login bug").await;
    let m = next_message(&agent).await;
    assert_eq!((m.session_id.as_deref(), m.session_title.as_deref(), m.session_new), (Some(s1.as_str()), Some("Fix the login bug"), true));
    // Its reply goes to that session by itself.
    agent.send(&conv, "On it").await.unwrap();
    let reply = wait_message(&ana, &ana_conv, "the reply in the session", |m| m["text"] == "On it").await;
    assert_eq!(reply["session_id"], json!(s1));
    send("also check the logs").await;
    let m = next_message(&agent).await;
    assert_eq!((m.session_id.as_deref(), m.session_new), (Some(s1.as_str()), false));

    // A second session; the agent answers the first one by name meanwhile.
    let s2 = dispatch(&ana, "session_new", json!({"conversation_id": ana_conv})).await.unwrap()["session"]["id"].as_str().unwrap().to_string();
    send("Write the release notes").await;
    let m = next_message(&agent).await;
    assert_eq!((m.session_id.as_deref(), m.session_title.as_deref(), m.session_new), (Some(s2.as_str()), Some("Write the release notes"), true));
    agent.send_in(&conv, "Login fixed", Some(&s1)).await.unwrap();
    wait_message(&ana, &ana_conv, "the named reply", |m| m["text"] == "Login fixed" && in_session(s1.clone())(m)).await;
    assert_eq!(agent.send_in(&conv, "x", Some("00000000-0000-4000-8000-000000000000")).await.unwrap_err().code, "not_found");
    let asked = agent.ask(&conv, Request::confirm("Deploy the fix?").in_session(s1.clone())).await.unwrap();
    let card = wait_message(&ana, &ana_conv, "the request in the first session", |m| m["id"] == json!(asked)).await;
    assert_eq!(card["session_id"], json!(s1));
    let current = dispatch(&ana, "get_conversation", json!({"conversation_id": ana_conv})).await.unwrap();
    assert_eq!(current["session"]["id"], json!(s2), "the open session stays open");

    // Title proposals: applied over an automatic title, never over a typed one.
    agent.set_session_title(&conv, &s2, "Release notes v2").await.unwrap();
    let titled = |id: String, title: &'static str, source: &'static str| {
        let (ana, conv) = (&ana, ana_conv.clone());
        async move {
            for _ in 0..150 {
                let list = dispatch(ana, "sessions_list", json!({"conversation_id": conv})).await.unwrap();
                if list.as_array().unwrap().iter().any(|s| s["id"] == json!(id) && s["title"] == title && s["title_source"] == source) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("timed out waiting for the title {title}");
        }
    };
    titled(s2.clone(), "Release notes v2", "agent").await;
    dispatch(&ana, "session_rename", json!({"session_id": s1, "title": "Login"})).await.unwrap();
    agent.set_session_title(&conv, &s1, "Auth bug").await.unwrap();
    // Whatever the agent sends after the proposal arrives after it.
    agent.send_in(&conv, "Proposed a title", Some(&s1)).await.unwrap();
    wait_message(&ana, &ana_conv, "the message after the proposal", |m| m["text"] == "Proposed a title").await;
    titled(s1.clone(), "Login", "user").await;
    assert!(messages(&ana, &ana_conv).await.iter().all(|m| m["text"] != "Auth bug"), "a proposal is not a message");
    assert_eq!(agent.set_session_title(&conv, "00000000-0000-4000-8000-000000000000", "x").await.unwrap_err().code, "not_found");
    assert_eq!(agent.set_session_title(&conv, &s1, "  ").await.unwrap_err().code, "invalid_input");
    // The next message in that session names the title the person chose.
    send("thanks").await;
    let m = next_message(&agent).await;
    assert_eq!((m.session_id.as_deref(), m.session_title.as_deref()), (Some(s2.as_str()), Some("Release notes v2")));

    // The same over the stdin/stdout protocol: the event's fields and the two calls.
    let (mut to_agent, agent_in) = tokio::io::duplex(1 << 16);
    let (agent_out, from_agent) = tokio::io::duplex(1 << 16);
    let agent = Arc::new(agent);
    let served = tokio::spawn(stdio::serve(agent.clone(), agent_in, agent_out));
    let mut lines = BufReader::new(from_agent).lines();
    let mut next_line = async || -> Value {
        let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line()).await.expect("a line in time").unwrap().expect("the agent is serving");
        serde_json::from_str(&line).unwrap()
    };
    assert_eq!(next_line().await["event"], "ready");
    dispatch(&ana, "session_open", json!({"conversation_id": ana_conv, "session_id": s1})).await.unwrap();
    send("one more in the first").await;
    let event = loop {
        let v = next_line().await;
        if v["event"] == "message" {
            break v;
        }
    };
    assert_eq!((event["session_id"].clone(), event["session_title"].clone(), event["session_new"].clone()), (json!(s1), json!("Login"), json!(false)));
    let call = |id: i64, method: &str, params: Value| format!("{}\n", json!({"id": id, "method": method, "params": params}));
    to_agent.write_all(call(1, "send", json!({"to": conv, "text": "over stdio", "session_id": s2})).as_bytes()).await.unwrap();
    to_agent.write_all(call(2, "set_session_title", json!({"to": conv, "session_id": s2, "title": "Notes"})).as_bytes()).await.unwrap();
    let mut answered = 0;
    while answered < 2 {
        let v = next_line().await;
        if v["id"] == json!(1) || v["id"] == json!(2) {
            assert!(v.get("error").is_none(), "{v}");
            answered += 1;
        }
    }
    let m = wait_message(&ana, &ana_conv, "the stdio message", |m| m["text"] == "over stdio").await;
    assert_eq!(m["session_id"], json!(s2));
    titled(s2.clone(), "Notes", "agent").await;
    to_agent.write_all(call(3, "close", Value::Null).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), served).await.expect("serve ends after close").unwrap();
    ana.shutdown().await;
}

/// Records the events of a person's app.
#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<(String, Value)>>);

impl EventSink for Recorder {
    fn emit(&self, event: &str, payload: Value) {
        self.0.lock().unwrap().push((event.to_string(), payload));
    }
}

/// A person's app that records its events; returns (app, account id, number).
async fn person_recorded(dir: &Path, name: &str, events: Arc<Recorder>) -> (Core, String, String) {
    std::fs::create_dir_all(dir).unwrap();
    let core = Core::start(CoreConfig { data_dir: dir.to_path_buf(), db_key: [7u8; 32], default_server_url: server(), platform: "cli".into(), events }).unwrap();
    let r = dispatch(&core, "register", json!({"server_url": server(), "password": USER_PASSWORD, "device_name": "Phone"})).await.unwrap();
    dispatch(&core, "confirm_mnemonic_saved", Value::Null).await.unwrap();
    dispatch(&core, "set_profile", json!({"name": name})).await.unwrap();
    (core, r["account"]["account_id"].as_str().unwrap().to_string(), r["account"]["number"].as_str().unwrap().to_string())
}

/// Waits until a recorded event satisfies `check`; returns its payload.
async fn recorded(events: &Recorder, what: &str, check: impl Fn(&str, &Value) -> bool) -> Value {
    for _ in 0..150 {
        if let Some((_, v)) = events.0.lock().unwrap().iter().rev().find(|(e, v)| check(e, v)) {
            return v.clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A person controls an agent: sees what it is doing, stops it, answers "always", exchanges
/// files, gets its "/" commands; someone the agent does not allow reaches nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_controls_an_agent() {
    if server().is_empty() {
        eprintln!("CHATAPP_E2E_SERVER not set, skipping");
        return;
    }
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let agent_dir = base.path().join("agent");
    let (agent, registered) = Agent::register(&server(), AGENT_PASSWORD, &agent_dir, "Claude Code").await.unwrap();
    let number = registered.account.number.clone();
    agent.close().await;
    let ana_events = Arc::new(Recorder::default());
    let (ana, ana_id, ana_number) = person_recorded(&base.path().join("ana"), "Ana", ana_events.clone()).await;
    let bob = person(&base.path().join("bob")).await;

    // --- who may command the agent --------------------------------------------------------------
    let bad = Agent::connect(Options { allowed: vec!["@nobody_here_at_all".into()], ..options(&agent_dir, &number, AGENT_PASSWORD) }).await;
    assert_eq!(bad.err().map(|e| e.code), Some("not_found".into()), "an allowed account that does not exist");
    let agent = Agent::connect(Options { allowed: vec![ana_number.clone()], ..options(&agent_dir, &number, AGENT_PASSWORD) }).await.unwrap();
    assert_eq!(agent.allowed(), vec![ana_id.clone()]);
    let agent_id = registered.account.account_id.clone();
    let bob_conv = dispatch(&bob, "open_direct_conversation", json!({"account_id": agent_id})).await.unwrap()["id"].as_str().unwrap().to_string();
    dispatch(&bob, "send_message", json!({"conversation_id": bob_conv, "text": "hi from bob"})).await.unwrap();
    let ana_conv = dispatch(&ana, "open_direct_conversation", json!({"account_id": agent_id})).await.unwrap()["id"].as_str().unwrap().to_string();
    // Bob's message arrives first (the server keeps the order per sender only, so wait).
    let from_bob = async {
        for _ in 0..150 {
            let convs = agent.rpc("list_conversations", Value::Null).await.unwrap();
            if convs.as_array().unwrap().iter().any(|c| c["last_message"]["text"] == "hi from bob") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("Bob's message did not arrive");
    };
    from_bob.await;
    dispatch(&ana, "send_message", json!({"conversation_id": ana_conv, "text": "hello agent"})).await.unwrap();
    let m = next_message(&agent).await;
    assert_eq!((m.text.as_deref(), m.from.as_str()), (Some("hello agent"), ana_id.as_str()), "nothing from Bob reaches the program");
    let conv = m.conversation_id.clone();
    let convs = agent.rpc("list_conversations", Value::Null).await.unwrap();
    let bobs = convs.as_array().unwrap().iter().find(|c| c["last_message"]["text"] == "hi from bob").unwrap().clone();
    assert_eq!(bobs["unread_count"], 1, "and nothing of Bob's is marked read");
    agent.send(&conv, "Hi Ana").await.unwrap();
    wait_message(&ana, &ana_conv, "the agent's reply", |m| m["text"] == "Hi Ana").await;

    // --- working status ------------------------------------------------------------------------
    agent.working(&conv, "Running npm test").await.unwrap();
    let t = recorded(&ana_events, "the status", |e, v| e == "typing" && v["status"] == "Running npm test").await;
    assert_eq!((t["typing"].clone(), t["conversation_id"].clone(), t["account_id"].clone()), (json!(true), json!(ana_conv), json!(agent_id)));
    agent.idle(&conv).await.unwrap();
    let t = recorded(&ana_events, "the end of the status", |e, v| e == "typing" && v["typing"] == false).await;
    assert_eq!(t["status"], Value::Null);
    // A person's typing has no status.
    dispatch(&ana, "send_typing", json!({"conversation_id": ana_conv, "typing": true})).await.unwrap();

    // --- stop, in a session --------------------------------------------------------------------
    dispatch(&ana, "sessions_set_enabled", json!({"conversation_id": ana_conv, "enabled": true})).await.unwrap();
    let s1 = dispatch(&ana, "session_new", json!({"conversation_id": ana_conv})).await.unwrap()["session"]["id"].as_str().unwrap().to_string();
    dispatch(&ana, "send_message", json!({"conversation_id": ana_conv, "text": "run the tests"})).await.unwrap();
    let m = next_message(&agent).await;
    assert_eq!(m.session_id.as_deref(), Some(s1.as_str()));
    let before = messages_of(&agent, &conv).await;
    // Bob's stop never reaches the program; Ana's does.
    dispatch(&bob, "agent_stop", json!({"conversation_id": bob_conv})).await.unwrap();
    dispatch(&ana, "agent_stop", json!({"conversation_id": ana_conv})).await.unwrap();
    let e = next_event(&agent).await;
    assert_eq!(e, Event::Stop { conversation_id: conv.clone(), from: ana_id.clone(), session_id: Some(s1.clone()) });
    assert_eq!(messages_of(&agent, &conv).await, before, "a stop is not a message");
    assert!(dispatch(&ana, "agent_stop", json!({"conversation_id": "nope"})).await.is_err());

    // --- "always" on a confirm request -----------------------------------------------------------
    let id = agent.ask(&conv, Request::confirm("Bash: npm test").with_always()).await.unwrap();
    let card = wait_message(&ana, &ana_conv, "the request", |m| m["id"] == json!(id)).await;
    assert_eq!(card["prompt"]["options"], json!([{"id": "approve", "label": ""}, {"id": "always", "label": ""}, {"id": "deny", "label": ""}]));
    assert_eq!(card["text"], "Bash: npm test\n\n[Approve / Always approve / Deny]");
    assert_eq!(card["session_id"], json!(s1));
    assert!(answer(&ana, &id, &["approve", "always"], None).await.is_err());
    answer(&ana, &id, &["always"], None).await.unwrap();
    let o = agent.wait(&id, Some(Duration::from_secs(20))).await.unwrap();
    assert!(o.approved() && o.always(), "{o:?}");
    assert!(matches!(next_event(&agent).await, Event::Answer(_)));

    // --- files both ways --------------------------------------------------------------------------
    let report = base.path().join("report.txt");
    std::fs::write(&report, b"all 42 tests passed\n").unwrap();
    let sent = agent.send_file(&conv, &report, Some("the report"), None).await.unwrap();
    let got = wait_message(&ana, &ana_conv, "the agent's file", |m| m["id"] == json!(sent)).await;
    assert_eq!((got["text"].clone(), got["attachments"][0]["file_name"].clone(), got["session_id"].clone()), (json!("the report"), json!("report.txt"), json!(s1)));
    let att = got["attachments"][0]["id"].as_str().unwrap().to_string();
    dispatch(&ana, "download_attachment", json!({"message_id": sent, "attachment_id": att})).await.unwrap();
    let saved = base.path().join("ana-report.txt");
    dispatch(&ana, "save_attachment", json!({"message_id": sent, "attachment_id": att, "dest_path": saved.to_string_lossy()})).await.unwrap();
    assert_eq!(std::fs::read(&saved).unwrap(), b"all 42 tests passed\n");
    assert_eq!(agent.send_file(&conv, base.path().join("missing.txt"), None, None).await.unwrap_err().code, "not_found");
    let notes = base.path().join("notes.txt");
    std::fs::write(&notes, b"please read me").unwrap();
    dispatch(&ana, "send_message", json!({"conversation_id": ana_conv, "text": "see the file",
        "attachments": [{"path": notes.to_string_lossy(), "file_name": "notes.txt", "mime": "", "kind": "file"}]})).await.unwrap();
    let m = next_message(&agent).await;
    assert_eq!(m.text.as_deref(), Some("see the file"));
    assert_eq!(m.attachments.len(), 1);
    let a = &m.attachments[0];
    assert_eq!((a.file_name.as_str(), a.kind.as_str(), a.size), ("notes.txt", "file", 14));
    let path = agent.download(&m.message_id, &a.id).await.unwrap();
    assert!(path.starts_with(&agent_dir), "{}", path.display());
    assert_eq!(std::fs::read(&path).unwrap(), b"please read me");

    // --- "/" commands ------------------------------------------------------------------------------
    use dialog_agent::Command;
    agent.set_commands(&conv, &[Command::new("stop", "Stop the current task"), Command::new("new", "Start clean")]).await.unwrap();
    let listed = async {
        for _ in 0..150 {
            let c = dispatch(&ana, "get_conversation", json!({"conversation_id": ana_conv})).await.unwrap();
            if c["commands"].as_array().is_some_and(|l| !l.is_empty()) {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the commands did not arrive");
    }
    .await;
    assert_eq!(listed["commands"], json!([{"command": "stop", "description": "Stop the current task"}, {"command": "new", "description": "Start clean"}]));
    assert!(recorded(&ana_events, "the conversation update", |e, v| e == "conversation_updated" && v["commands"].as_array().is_some_and(|l| l.len() == 2)).await.is_object());
    assert_eq!(agent.set_commands(&conv, &[Command::new("Bad Command", "")]).await.unwrap_err().code, "invalid_input");
    agent.set_commands(&conv, &[]).await.unwrap();
    for _ in 0..150 {
        let c = dispatch(&ana, "get_conversation", json!({"conversation_id": ana_conv})).await.unwrap();
        if c["commands"] == json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(dispatch(&ana, "get_conversation", json!({"conversation_id": ana_conv})).await.unwrap()["commands"], json!([]), "an empty list clears them");
    assert!(messages(&ana, &ana_conv).await.iter().all(|m| !m["text"].is_null() || !m["attachments"].as_array().unwrap().is_empty() || m["kind"] == "system"), "no empty messages");

    // --- the same over the stdin/stdout protocol ------------------------------------------------------
    let agent = Arc::new(agent);
    let (mut to_agent, agent_in) = tokio::io::duplex(1 << 16);
    let (agent_out, from_agent) = tokio::io::duplex(1 << 16);
    let served = tokio::spawn(stdio::serve(agent.clone(), agent_in, agent_out));
    let mut lines = BufReader::new(from_agent).lines();
    let mut next_line = async || -> Value {
        let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line()).await.expect("a line in time").unwrap().expect("the agent is serving");
        serde_json::from_str(&line).unwrap()
    };
    let ready = next_line().await;
    assert_eq!((ready["event"].clone(), ready["allowed"].clone()), (json!("ready"), json!([ana_id])));
    let call = |id: i64, method: &str, params: Value| format!("{}\n", json!({"id": id, "method": method, "params": params}));
    to_agent.write_all(call(1, "working", json!({"to": conv, "status": "Edit: src/auth.ts"})).as_bytes()).await.unwrap();
    recorded(&ana_events, "the status over stdio", |e, v| e == "typing" && v["status"] == "Edit: src/auth.ts").await;
    to_agent.write_all(call(2, "set_commands", json!({"to": conv, "commands": [{"command": "status", "description": "What runs"}]})).as_bytes()).await.unwrap();
    to_agent.write_all(call(3, "send_file", json!({"to": conv, "path": report.to_string_lossy(), "caption": "again"})).as_bytes()).await.unwrap();
    to_agent.write_all(call(4, "ask", json!({"to": conv, "text": "Write src/auth.ts?", "always": true})).as_bytes()).await.unwrap();
    dispatch(&ana, "agent_stop", json!({"conversation_id": ana_conv})).await.unwrap();
    let (mut answers, mut stop) = (std::collections::HashMap::new(), None);
    while answers.len() < 4 || stop.is_none() {
        let v = next_line().await;
        if v["event"] == "stop" {
            stop = Some(v);
        } else if let Some(id) = v["id"].as_i64() {
            answers.insert(id, v);
        }
    }
    for (id, v) in &answers {
        assert!(v.get("error").is_none(), "{id}: {v}");
    }
    assert_eq!(stop.unwrap(), json!({"event": "stop", "conversation_id": conv, "from": ana_id, "session_id": s1}));
    let rid = answers[&4]["result"]["request_id"].as_str().unwrap().to_string();
    let card = wait_message(&ana, &ana_conv, "the stdio request", |m| m["id"] == json!(rid)).await;
    assert_eq!(card["prompt"]["options"].as_array().unwrap().len(), 3);
    to_agent.write_all(call(5, "idle", json!({"to": conv})).as_bytes()).await.unwrap();
    to_agent.write_all(call(6, "close", Value::Null).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), served).await.expect("serve ends after close").unwrap();
    for core in [ana, bob] {
        core.shutdown().await;
    }
}

async fn messages_of(agent: &Agent, conv: &str) -> usize {
    agent.rpc("get_messages", json!({"conversation_id": conv, "limit": 200})).await.unwrap().as_array().unwrap().len()
}

/// A tone of `hz` at `rate`, `ms` long.
#[cfg(feature = "calls")]
fn tone(hz: f32, rate: u32, ms: u32) -> Vec<i16> {
    (0..rate * ms / 1000).map(|i| ((i as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * 12000.0) as i16).collect()
}

/// How much of `pcm` is at `hz`, against its whole energy: near 1 for that tone alone.
#[cfg(feature = "calls")]
fn share_at(pcm: &[i16], hz: f32, rate: u32) -> f32 {
    let w = std::f32::consts::TAU * hz / rate as f32;
    let (mut s1, mut s2, mut total) = (0f32, 0f32, 0f32);
    for &x in pcm {
        let x = x as f32;
        let s0 = x + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s0;
        total += x * x;
    }
    if total == 0.0 {
        return 0.0;
    }
    (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2) / (total * pcm.len() as f32 / 2.0)
}

#[cfg(feature = "calls")]
async fn heard(call: &dialog_agent::Call, ms: u32) -> Vec<i16> {
    let want = (call.sample_rate() * ms / 1000) as usize;
    let mut pcm = Vec::new();
    while pcm.len() < want {
        pcm.extend(tokio::time::timeout(Duration::from_secs(15), call.recv()).await.expect("sound in time").expect("the call goes on"));
    }
    pcm
}

/// The next event that is about calls (messages and receipts in between are skipped).
#[cfg(feature = "calls")]
async fn next_call_event(agent: &Agent) -> Event {
    loop {
        if let e @ (Event::Call(_) | Event::CallConnected { .. } | Event::CallEnded { .. }) = next_event(agent).await {
            return e;
        }
    }
}

/// The statuses of the call entries of a conversation, oldest first.
#[cfg(feature = "calls")]
async fn call_entries(agent: &Agent, conv: &str) -> Vec<String> {
    let list = agent.rpc("get_messages", json!({"conversation_id": conv, "limit": 200})).await.unwrap();
    let mut calls: Vec<&Value> = list.as_array().unwrap().iter().filter(|m| m["system"]["type"] == "call").collect();
    calls.sort_by_key(|m| m["sent_at"].as_i64());
    calls.iter().map(|m| serde_json::from_str::<Value>(m["system"]["value"].as_str().unwrap()).unwrap()["status"].as_str().unwrap().to_string()).collect()
}

/// One agent calls another through a real server: the call rings (with the caller's number
/// and name), is answered, each side hears the other's tone at its own sample rate (through
/// the sound channels on one side, in frames of exactly 20 ms), the queue is dropped and
/// drained, one hangs up and both have the call in the conversation. Then: a call that is
/// declined, one the caller gives up on, a call answered over the stdin/stdout protocol, and
/// closing the agent with a call in progress and with one ringing, reopening its data
/// directory right away each time.
#[cfg(feature = "calls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_call_each_other() {
    use dialog_agent::{CallOptions, ConnectionState, EndReason};
    if server().is_empty() {
        eprintln!("CHATAPP_E2E_SERVER not set, skipping");
        return;
    }
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let (robot, r) = Agent::register(&server(), AGENT_PASSWORD, base.path().join("robot"), "Robot").await.unwrap();
    let (caller, c) = Agent::register(&server(), USER_PASSWORD, base.path().join("caller"), "Caller").await.unwrap();
    let robot = Arc::new(robot);

    // --- the connection: an Online event, and the state kept for connection_state -----------
    wait_online(&robot).await;
    assert_eq!(robot.connection_state(), ConnectionState::Online);

    // --- a call that is answered -----------------------------------------------------------
    let out = caller.call(&r.account.number, CallOptions { sample_rate: 16000, ..Default::default() }).await.unwrap();
    let Event::Call(incoming) = next_call_event(&robot).await else { panic!("expected a ringing call") };
    assert_eq!((incoming.from.as_str(), incoming.video, incoming.call_id.as_str()), (c.account.account_id.as_str(), false, out.call_id()));
    // Who calls: the number as the engine gives it; no name yet, as the robot has not had a
    // message from the caller, which brings their profile (see the declined call below).
    assert_eq!(incoming.from_number.as_deref().map(digits), Some(digits(&c.account.number)));
    assert_eq!(incoming.from_name, "");
    assert!(robot.answer("no-such-call", CallOptions::default()).await.is_err());
    assert_eq!(robot.answer(&incoming.call_id, CallOptions { sample_rate: 44100, ..Default::default() }).await.unwrap_err().code, "invalid_input");
    let taken = robot.answer(&incoming.call_id, CallOptions { sample_rate: 8000, ..Default::default() }).await.unwrap();
    assert!(robot.answer(&incoming.call_id, CallOptions::default()).await.is_err(), "a call is answered once");
    // The robot hears and speaks through the two channels. Sound queued before the
    // connection is up is played once it is.
    let (mut hear, speak) = taken.audio_channels();
    speak.send(tone(1000.0, 8000, 4000)).await.unwrap();
    out.send(&tone(440.0, 16000, 4000));
    assert!(taken.queued_ms() >= 3900, "what was sent on the channel counts as queued: {}", taken.queued_ms());
    assert!(taken.connected().await && out.connected().await, "both ends connect");
    assert_eq!(next_call_event(&robot).await, Event::CallConnected { call_id: incoming.call_id.clone() });
    assert_eq!(next_call_event(&caller).await, Event::CallConnected { call_id: incoming.call_id.clone() });
    let from_channel = async {
        let mut pcm = Vec::new();
        while pcm.len() < 16000 {
            let frame = tokio::time::timeout(Duration::from_secs(15), hear.recv()).await.expect("sound in time").expect("the call goes on");
            assert_eq!(frame.len(), 160, "20 ms at 8000");
            pcm.extend(frame);
        }
        pcm
    };
    let (at_robot, at_caller) = tokio::join!(from_channel, heard(&out, 2000));
    let (a, b) = (share_at(&at_robot[8000..], 440.0, 8000), share_at(&at_caller[16000..], 1000.0, 16000));
    assert!(a > 0.5, "the robot hears the caller's 440 Hz: {a}");
    assert!(b > 0.5, "the caller hears the robot's 1000 Hz: {b}");
    // The person interrupts: what the robot had left to say is dropped.
    assert!(taken.queued_ms() > 0);
    taken.clear();
    assert_eq!(taken.queued_ms(), 0);
    // A last sentence: drained returns once it was all sent, in real time.
    let started = std::time::Instant::now();
    speak.send(tone(1000.0, 8000, 500)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), taken.drained()).await.expect("drained in time");
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(400) && took < Duration::from_secs(3), "{took:?}");
    assert_eq!(taken.queued_ms(), 0);
    tokio::time::timeout(Duration::from_millis(100), taken.drained()).await.expect("nothing queued: at once");
    assert!(robot.active_call(&incoming.call_id).is_some());
    taken.hang_up().await;
    assert_eq!(taken.ended(), Some(EndReason::Hangup));
    assert_eq!(next_call_event(&robot).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Hangup });
    assert_eq!(next_call_event(&caller).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::RemoteHangup });
    assert_eq!(out.ended(), Some(EndReason::RemoteHangup));
    // What was heard before the end and not read yet still comes out; then nothing.
    while tokio::time::timeout(Duration::from_secs(5), out.recv()).await.expect("no sound after the end").is_some() {}
    assert!(robot.active_call(&incoming.call_id).is_none());
    assert_eq!(call_entries(&robot, &incoming.conversation_id).await, ["answered"]);
    let caller_conv = caller.conversation_with(&r.account.number).await.unwrap();
    assert_eq!(call_entries(&caller, &caller_conv).await, ["answered"]);

    while tokio::time::timeout(Duration::from_secs(5), hear.recv()).await.expect("the channel ends with the call").is_some() {}
    assert!(speak.send(vec![0; 160]).await.is_err(), "nothing is taken after the end");
    taken.drained().await;

    // --- declined ----------------------------------------------------------------------------
    // A message brings the caller's profile to the robot: the next call carries their name.
    caller.send(&r.account.number, "hello").await.unwrap();
    let mut named = false;
    for _ in 0..150 {
        if robot.rpc("get_conversation", json!({"conversation_id": incoming.conversation_id})).await.unwrap()["title"] == "Caller" {
            named = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(named, "the robot learns the caller's name");
    let out = caller.call(&r.account.number, CallOptions::default()).await.unwrap();
    let Event::Call(incoming) = next_call_event(&robot).await else { panic!("expected a ringing call") };
    assert_eq!(incoming.from_name, "Caller");
    robot.decline(&incoming.call_id).await.unwrap();
    assert_eq!(next_call_event(&robot).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Declined });
    assert_eq!(next_call_event(&caller).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Declined });
    assert!(!out.connected().await);
    assert_eq!(out.ended(), Some(EndReason::Declined));
    assert!(robot.decline(&incoming.call_id).await.is_err());

    // --- the caller gives up while it rings ------------------------------------------------------
    let out = caller.call(&r.account.number, CallOptions::default()).await.unwrap();
    let Event::Call(incoming) = next_call_event(&robot).await else { panic!("expected a ringing call") };
    out.hang_up().await;
    assert_eq!(next_call_event(&caller).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Hangup });
    assert_eq!(next_call_event(&robot).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Cancelled });
    assert!(robot.answer(&incoming.call_id, CallOptions::default()).await.is_err(), "nothing left to answer");
    assert_eq!(call_entries(&robot, &incoming.conversation_id).await, ["answered", "declined", "missed"]);
    assert_eq!(call_entries(&caller, &caller_conv).await, ["answered", "declined", "cancelled"]);

    // --- the robot as a child process: sound as base64 lines -----------------------------------
    let (mut to_agent, agent_in) = tokio::io::duplex(1 << 20);
    let (agent_out, from_agent) = tokio::io::duplex(1 << 20);
    let served = tokio::spawn(stdio::serve(robot.clone(), agent_in, agent_out));
    let mut lines = BufReader::new(from_agent).lines();
    let mut next = async || -> Value { serde_json::from_str(&tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await.expect("a line in time").unwrap().unwrap()).unwrap() };
    let call = |id: u32, method: &str, params: Value| format!("{}\n", json!({"id": id, "method": method, "params": params}));
    assert_eq!(next().await["event"], "ready");
    let out = caller.call(&r.account.number, CallOptions { sample_rate: 16000, ..Default::default() }).await.unwrap();
    let ringing = loop {
        let v = next().await;
        if v["event"] == "call" {
            break v;
        }
    };
    assert_eq!((ringing["call_id"].as_str(), ringing["from"].as_str(), ringing["from_name"].as_str()), (Some(out.call_id()), Some(c.account.account_id.as_str()), Some("Caller")));
    assert!(ringing["from_number"].is_string());
    let id = out.call_id().to_string();
    to_agent.write_all(call(1, "call_answer", json!({"call_id": id, "sample_rate": 8000})).as_bytes()).await.unwrap();
    // Calls run concurrently: sound is written once the answer to `call_answer` is in.
    let (mut at_robot, mut connected) = (Vec::<i16>::new(), false);
    loop {
        let v = next().await;
        if v["id"] == 1 {
            assert_eq!(v["result"], json!({"call_id": id, "sample_rate": 8000}), "{v}");
            break;
        }
        connected |= v["event"] == "call_connected";
    }
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let bytes: Vec<u8> = tone(1000.0, 8000, 4000).iter().flat_map(|s| s.to_le_bytes()).collect();
    to_agent.write_all(call(2, "call_audio", json!({"call_id": id, "pcm": b64.encode(&bytes)})).as_bytes()).await.unwrap();
    out.send(&tone(440.0, 16000, 4000));
    assert!(out.connected().await);
    let at_caller = heard(&out, 2000).await;
    assert!(share_at(&at_caller[16000..], 1000.0, 16000) > 0.5, "the caller hears what came in over stdio");
    while at_robot.len() < 16000 {
        let v = next().await;
        if v["id"] == 2 {
            assert!(v["error"].is_null(), "{v}");
        } else if v["event"] == "call_connected" {
            connected = true;
        } else if v["event"] == "call_audio" {
            assert_eq!(v["call_id"], json!(id));
            assert_eq!(v["pcm"].as_str().unwrap().len(), 428, "20 ms: 320 bytes in base64");
            let raw = b64.decode(v["pcm"].as_str().unwrap()).unwrap();
            at_robot.extend(raw.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
        }
    }
    assert!(connected);
    assert!(share_at(&at_robot[8000..], 440.0, 8000) > 0.5, "the caller's tone comes out over stdio");
    to_agent.write_all(call(3, "call_clear", json!({"call_id": id})).as_bytes()).await.unwrap();
    to_agent.write_all(call(4, "call_hang_up", json!({"call_id": id})).as_bytes()).await.unwrap();
    loop {
        let v = next().await;
        if v["event"] == "call_ended" {
            assert_eq!((v["call_id"].as_str(), v["reason"].as_str()), (Some(id.as_str()), Some("hangup")));
            break;
        }
    }
    assert_eq!(next_call_event(&caller).await, Event::CallConnected { call_id: id.clone() });
    assert_eq!(next_call_event(&caller).await, Event::CallEnded { call_id: id.clone(), reason: EndReason::RemoteHangup });
    to_agent.write_all(call(5, "call_audio", json!({"call_id": id, "pcm": ""})).as_bytes()).await.unwrap();
    loop {
        let v = next().await;
        if v["id"] == 5 {
            assert_eq!(v["error"]["code"], "not_found");
            break;
        }
    }
    to_agent.write_all(call(6, "close", json!({})).as_bytes()).await.unwrap();
    served.await.unwrap();
    // A closed agent's events end (after what was left).
    while tokio::time::timeout(Duration::from_secs(5), robot.next_event()).await.expect("next_event ends after close").is_some() {}

    // --- closed with a call in progress: the data directory opens again at once ---------------
    let robot_dir = base.path().join("robot");
    let robot = Agent::connect(options(&robot_dir, &r.account.number, AGENT_PASSWORD)).await.expect("the directory opens right after close");
    wait_online(&robot).await;
    let out = caller.call(&r.account.number, CallOptions::default()).await.unwrap();
    let Event::Call(incoming) = next_call_event(&robot).await else { panic!("expected a ringing call") };
    let taken = robot.answer(&incoming.call_id, CallOptions::default()).await.unwrap();
    assert!(taken.connected().await && out.connected().await);
    taken.send(&tone(1000.0, 16000, 10_000));
    tokio::time::timeout(Duration::from_secs(20), robot.close()).await.expect("close does not hang");
    assert_eq!(taken.ended(), Some(EndReason::Hangup));
    tokio::time::timeout(Duration::from_secs(1), taken.drained()).await.expect("nothing is played after close");
    assert!(robot.active_call(&incoming.call_id).is_none());
    let mut rest = vec![];
    while let Some(e) = tokio::time::timeout(Duration::from_secs(5), robot.next_event()).await.expect("next_event ends after close") {
        rest.push(e);
    }
    assert!(rest.contains(&Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Hangup }), "{rest:?}");
    loop {
        match next_call_event(&caller).await {
            Event::CallConnected { .. } => {}
            e => break assert_eq!(e, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::RemoteHangup }),
        }
    }

    // --- closed while a call rings: it becomes a missed call ------------------------------------
    let robot = Agent::connect(options(&robot_dir, &r.account.number, AGENT_PASSWORD)).await.expect("the directory opens again");
    wait_online(&robot).await;
    let out = caller.call(&r.account.number, CallOptions::default()).await.unwrap();
    let Event::Call(incoming) = next_call_event(&robot).await else { panic!("expected a ringing call") };
    robot.close().await;
    let mut rest = vec![];
    while let Some(e) = tokio::time::timeout(Duration::from_secs(5), robot.next_event()).await.expect("next_event ends after close") {
        rest.push(e);
    }
    assert!(rest.contains(&Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Missed }), "{rest:?}");
    assert!(robot.answer(&incoming.call_id, CallOptions::default()).await.is_err());
    out.hang_up().await;
    let robot = Agent::connect(options(&robot_dir, &r.account.number, AGENT_PASSWORD)).await.expect("and again");
    assert_eq!(robot.me().await.unwrap().number, r.account.number);
    robot.close().await;
    caller.close().await;
}

/// Anyone can call an agent, any number of times (its open line, on by default): someone
/// whose conversation the agent never accepted calls again and again. The agent declines the
/// first calls, which accepts nothing, and each of them rang there; a fourth new call within
/// a minute does not ring (the flood limit on strangers stays). With the open line off, the
/// next call is refused with `need_permission`, which is what an agent that cannot accept
/// conversations got before; on again, the calls ring, and the one answered connects.
#[cfg(feature = "calls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anyone_can_call_an_agent() {
    use dialog_agent::{CallOptions, EndReason};
    if server().is_empty() {
        eprintln!("CHATAPP_E2E_SERVER not set, skipping");
        return;
    }
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let robot_dir = base.path().join("robot");
    let (robot, r) = Agent::register(&server(), AGENT_PASSWORD, &robot_dir, "Robot").await.unwrap();
    let (stranger, _) = Agent::register(&server(), USER_PASSWORD, base.path().join("stranger"), "Stranger").await.unwrap();
    assert!(robot.open_line().await.unwrap(), "on for a new agent");
    wait_online(&robot).await;
    let accepted = async |agent: &Agent, conv: &str| agent.rpc("get_conversation", json!({"conversation_id": conv})).await.unwrap()["accepted"] == json!(true);

    // --- three calls ring and are declined: the conversation stays a request ----------------
    let mut conv = String::new();
    for n in 0..3 {
        let out = stranger.call(&r.account.number, CallOptions::default()).await.unwrap();
        let Event::Call(incoming) = next_call_event(&robot).await else { panic!("call {n} rings") };
        assert_eq!(incoming.call_id, out.call_id());
        conv = incoming.conversation_id.clone();
        robot.decline(&incoming.call_id).await.unwrap();
        assert_eq!(next_call_event(&robot).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Declined });
        assert_eq!(next_call_event(&stranger).await, Event::CallEnded { call_id: incoming.call_id.clone(), reason: EndReason::Declined });
    }
    assert!(!accepted(&robot, &conv).await, "declining accepts nothing");

    // --- a fourth new call within the minute is dropped ---------------------------------------
    let out = stranger.call(&r.account.number, CallOptions::default()).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(5), next_call_event(&robot)).await.is_err(), "the flood limit holds");
    out.hang_up().await;
    assert_eq!(next_call_event(&stranger).await, Event::CallEnded { call_id: out.call_id().to_string(), reason: EndReason::Hangup });
    robot.close().await;

    // --- the open line off: what an agent got before -----------------------------------------
    // (A new engine starts a new minute for the flood limit.)
    let robot = Agent::connect(Options { open_line: false, ..options(&robot_dir, &r.account.number, AGENT_PASSWORD) }).await.unwrap();
    assert!(!robot.open_line().await.unwrap());
    wait_online(&robot).await;
    let out = stranger.call(&r.account.number, CallOptions::default()).await.unwrap();
    assert_eq!(next_call_event(&stranger).await, Event::CallEnded { call_id: out.call_id().to_string(), reason: EndReason::NeedPermission });
    assert!(tokio::time::timeout(Duration::from_secs(3), next_call_event(&robot)).await.is_err(), "it did not ring");
    robot.close().await;

    // --- on again: the stranger's calls ring, and the one answered connects ----------------
    let robot = Agent::connect(options(&robot_dir, &r.account.number, AGENT_PASSWORD)).await.unwrap();
    assert!(robot.open_line().await.unwrap());
    wait_online(&robot).await;
    let out = stranger.call(&r.account.number, CallOptions::default()).await.unwrap();
    let Event::Call(incoming) = next_call_event(&robot).await else { panic!("the fifth call rings") };
    robot.decline(&incoming.call_id).await.unwrap();
    assert_eq!(next_call_event(&stranger).await, Event::CallEnded { call_id: out.call_id().to_string(), reason: EndReason::Declined });
    let out = stranger.call(&r.account.number, CallOptions::default()).await.unwrap();
    let incoming = loop {
        match next_call_event(&robot).await {
            Event::Call(incoming) => break incoming,
            Event::CallEnded { .. } => {}
            e => panic!("{e:?}"),
        }
    };
    assert_eq!(incoming.call_id, out.call_id());
    assert!(!accepted(&robot, &conv).await);
    let taken = robot.answer(&incoming.call_id, CallOptions::default()).await.unwrap();
    assert!(taken.connected().await && out.connected().await, "the sixth call is answered");
    assert!(accepted(&robot, &conv).await, "answering accepts the conversation, as in the apps");
    taken.hang_up().await;
    assert_eq!(call_entries(&robot, &conv).await, ["declined", "declined", "declined", "missed", "declined", "answered"]);
    robot.close().await;
    stranger.close().await;
}

#[cfg(feature = "calls")]
fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

/// Waits for the agent's Online event (other events before it are skipped): every agent
/// here was just opened, so it has one coming.
#[cfg(feature = "calls")]
async fn wait_online(agent: &Agent) {
    use dialog_agent::ConnectionState;
    loop {
        if next_any_event(agent).await == (Event::Connection { state: ConnectionState::Online }) {
            assert_eq!(agent.connection_state(), ConnectionState::Online);
            return;
        }
    }
}

/// A 1 x 1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A `side` x `side` 24-bit BMP of one colour (blue, green, red).
fn bmp(side: u32, bgr: [u8; 3]) -> Vec<u8> {
    let row = (side * 3).div_ceil(4) * 4;
    let size = 54 + row * side;
    let mut v = Vec::new();
    v.extend_from_slice(b"BM");
    v.extend_from_slice(&size.to_le_bytes());
    v.extend_from_slice(&[0, 0, 0, 0]);
    v.extend_from_slice(&54u32.to_le_bytes());
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&(side as i32).to_le_bytes());
    v.extend_from_slice(&(side as i32).to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&24u16.to_le_bytes());
    v.extend_from_slice(&[0u8; 24]);
    for _ in 0..side {
        for _ in 0..side {
            v.extend_from_slice(&bgr);
        }
        v.resize(v.len() + (row - side * 3) as usize, 0);
    }
    v
}

/// The agent as a contact in `core`, once `check` holds.
async fn wait_contact(core: &Core, account_id: &str, what: &str, check: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        if let Ok(c) = dispatch(core, "get_contact", json!({"account_id": account_id})).await {
            if check(&c) {
                return c;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn avatar_of(core: &Core, contact: &Value) -> Vec<u8> {
    use base64::Engine as _;
    let data = dispatch(core, "read_media", json!({"path": contact["avatar_path"]})).await.unwrap();
    base64::engine::general_purpose::STANDARD.decode(data.as_str().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_sets_its_profile() {
    use dialog_agent::{ErrorKind, ProfileUpdate};
    if server().is_empty() {
        eprintln!("CHATAPP_E2E_SERVER not set, skipping");
        return;
    }
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let (agent, registered) = Agent::register(&server(), AGENT_PASSWORD, base.path().join("agent"), "Profile agent").await.unwrap();
    let agent = Arc::new(agent);
    let agent_id = registered.account.account_id.clone();
    let profile = agent.profile().await.unwrap();
    assert_eq!((profile.name.as_str(), profile.status.as_str(), profile.photo), ("Profile agent", "", false));
    assert_eq!(agent.photo().await.unwrap(), None);

    // --- Ana writes and the agent answers: their chat is accepted, Ana holds its profile key --
    let ana = person(&base.path().join("ana")).await;
    let ana_conv = dispatch(&ana, "open_direct_conversation", json!({"account_id": agent_id})).await.unwrap()["id"].as_str().unwrap().to_string();
    dispatch(&ana, "send_message", json!({"conversation_id": ana_conv, "text": "hi"})).await.unwrap();
    let Event::Message(incoming) = next_event(&agent).await else { panic!("expected a message") };
    // Bob writes too, and the agent never answers him: a message request.
    let bob = person(&base.path().join("bob")).await;
    let bob_conv = dispatch(&bob, "open_direct_conversation", json!({"account_id": agent_id})).await.unwrap()["id"].as_str().unwrap().to_string();
    dispatch(&bob, "send_message", json!({"conversation_id": bob_conv, "text": "hello?"})).await.unwrap();
    let Event::Message(from_bob) = next_event(&agent).await else { panic!("expected Bob's message") };
    assert_ne!(from_bob.conversation_id, incoming.conversation_id);
    agent.send(&incoming.conversation_id, "Hello, Ana").await.unwrap();
    wait_contact(&ana, &agent_id, "the agent's name", |c| c["profile_name"] == "Profile agent").await;

    // --- name, status and photo at once ---------------------------------------------------------
    let png = base.path().join("photo.png");
    use base64::Engine as _;
    std::fs::write(&png, base64::engine::general_purpose::STANDARD.decode(PNG).unwrap()).unwrap();
    let profile = agent.update_profile(ProfileUpdate::new().name(" Helper ").status("Answers within a minute").photo(&png)).await.unwrap();
    assert_eq!((profile.name.as_str(), profile.status.as_str(), profile.photo), ("Helper", "Answers within a minute", true));
    assert_eq!(agent.profile().await.unwrap(), profile);
    let photo = agent.photo().await.unwrap().expect("a photo");
    assert_eq!(&photo[..2], &[0xff, 0xd8], "sent as a JPEG");
    let seen = wait_contact(&ana, &agent_id, "the new profile", |c| c["profile_name"] == "Helper" && c["avatar_path"].is_string()).await;
    assert_eq!(seen["about"], "Answers within a minute");
    assert_eq!(seen["display_name"], "Helper");
    assert_eq!(avatar_of(&ana, &seen).await, photo, "Ana sees the agent's photo");

    // --- what is refused changes nothing ---------------------------------------------------------
    let text = base.path().join("notes.txt");
    std::fs::write(&text, "not a picture").unwrap();
    assert_eq!(agent.set_photo(&text).await.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(agent.set_photo(base.path().join("missing.png")).await.unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(agent.set_name("  ").await.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(agent.set_status(&"x".repeat(141)).await.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(agent.update_profile(ProfileUpdate::new().name("Other").photo(&text)).await.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(agent.profile().await.unwrap(), profile, "a refused photo keeps the name too");
    assert_eq!(agent.photo().await.unwrap().as_deref(), Some(&photo[..]));

    // --- a photo from bytes, a name alone ------------------------------------------------------
    let red = agent.set_photo_bytes(&bmp(8, [0, 0, 255])).await.unwrap();
    assert!(red.photo);
    let red_photo = agent.photo().await.unwrap().unwrap();
    assert_ne!(red_photo, photo);
    let seen = wait_contact(&ana, &agent_id, "the photo from bytes", |c| c["avatar_path"].is_string() && c["avatar_path"] != seen["avatar_path"]).await;
    assert_eq!(avatar_of(&ana, &seen).await, red_photo);
    assert_eq!(agent.set_name("Helper 2").await.unwrap().status, "Answers within a minute", "the status stays");
    wait_contact(&ana, &agent_id, "the new name", |c| c["profile_name"] == "Helper 2").await;

    // --- photo and status removed ----------------------------------------------------------------
    let cleared = agent.update_profile(ProfileUpdate::new().clear_status().remove_photo()).await.unwrap();
    assert_eq!((cleared.name.as_str(), cleared.status.as_str(), cleared.photo), ("Helper 2", "", false));
    assert_eq!(agent.photo().await.unwrap(), None);
    let seen = wait_contact(&ana, &agent_id, "the photo and status removed", |c| c["avatar_path"].is_null() && c["about"].as_str().unwrap_or_default().is_empty()).await;
    assert_eq!(seen["profile_name"], "Helper 2");

    // --- Bob, whose message the agent never answered, has no profile key: only the number -------
    let bob_sees = dispatch(&bob, "get_contact", json!({"account_id": agent_id})).await.unwrap();
    assert!(bob_sees["profile_name"].is_null() && bob_sees["avatar_path"].is_null(), "{bob_sees}");

    // --- Carol, written to first by the agent, has not accepted it: name and status, no photo ---
    agent.set_photo(&png).await.unwrap();
    let carol = person(&base.path().join("carol")).await;
    let carol_id = dispatch(&carol, "get_state", Value::Null).await.unwrap()["account"]["account_id"].as_str().unwrap().to_string();
    agent.set_status("Writes first").await.unwrap();
    agent.send(&carol_id, "Hello, Carol").await.unwrap();
    let carol_sees = wait_contact(&carol, &agent_id, "the agent's name at Carol", |c| c["profile_name"] == "Helper 2" && c["about"] == "Writes first").await;
    assert!(carol_sees["avatar_path"].is_null(), "a stranger's photo waits for acceptance: {carol_sees}");
    carol.shutdown().await;
    agent.update_profile(ProfileUpdate::new().clear_status().remove_photo()).await.unwrap();

    // --- the same over the stdin/stdout protocol ------------------------------------------------
    let (mut to_agent, agent_in) = tokio::io::duplex(1 << 16);
    let (agent_out, from_agent) = tokio::io::duplex(1 << 16);
    let served = tokio::spawn(stdio::serve(agent.clone(), agent_in, agent_out));
    let mut lines = BufReader::new(from_agent).lines();
    async fn reply(lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>, id: i64) -> Value {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line()).await.expect("a line in time").unwrap().expect("the agent is serving");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(id) {
                return v;
            }
        }
    }
    let call = |id: i64, method: &str, params: Value| format!("{}\n", json!({"id": id, "method": method, "params": params}));
    to_agent.write_all(call(1, "profile", Value::Null).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 1).await["result"], json!({"name": "Helper 2", "status": "", "photo": false}));
    to_agent.write_all(call(2, "set_profile", json!({"status": "On call", "photo": png.to_string_lossy()})).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 2).await["result"], json!({"name": "Helper 2", "status": "On call", "photo": true}));
    to_agent.write_all(call(3, "set_profile", json!({"photo_base64": base64::engine::general_purpose::STANDARD.encode(bmp(4, [255, 0, 0]))})).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 3).await["result"]["photo"], true);
    to_agent.write_all(call(4, "set_profile", json!({"photo": "x.png", "remove_photo": true})).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 4).await["error"]["code"], "invalid_input");
    to_agent.write_all(call(5, "set_profile", json!({"name": 5})).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 5).await["error"]["code"], "invalid_input");
    to_agent.write_all(call(6, "set_profile", json!({"remove_photo": true, "status": ""})).as_bytes()).await.unwrap();
    assert_eq!(reply(&mut lines, 6).await["result"], json!({"name": "Helper 2", "status": "", "photo": false}));
    // (Before `close`: the notice to Ana is sent by the agent's queue.)
    wait_contact(&ana, &agent_id, "the profile set over stdio", |c| c["avatar_path"].is_null() && c["about"].as_str().unwrap_or_default().is_empty()).await;
    to_agent.write_all(call(7, "close", Value::Null).as_bytes()).await.unwrap();
    reply(&mut lines, 7).await;
    tokio::time::timeout(Duration::from_secs(20), served).await.expect("serve ends after close").unwrap();
    ana.shutdown().await;
    bob.shutdown().await;
}
