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

async fn next_event(agent: &Agent) -> Event {
    tokio::time::timeout(Duration::from_secs(20), agent.next_event()).await.expect("an event in time").expect("the agent is open")
}

fn options(dir: &Path, number: &str, password: &str) -> Options {
    Options { server_url: server(), number: number.into(), password: password.into(), data_dir: dir.to_path_buf(), device_name: "Agent".into(), auto_read: true }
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
