//! The Bot API libraries in `sdk/` (Python, Go, Rust, Java, JavaScript, Dart) against a real server: each
//! one's example bot is started as a separate program and talked to through the app's core,
//! like a person would.
//!
//! Needs python3, go, cargo, gradle, npm and dart, so it is not part of the default run:
//!
//!     E2E_IGNORED=1 scripts/test-e2e.sh --test e2e_sdk

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use chat_core::model::{Message, SendMessageRequest};
use chat_core::{Core, CoreConfig, EventSink};
use serde_json::{json, Value};

struct NoEvents;

impl EventSink for NoEvents {
    fn emit(&self, _event: &str, _payload: Value) {}
}

fn server() -> String {
    std::env::var("CHATAPP_E2E_SERVER").unwrap_or_default()
}

fn device(dir: &Path) -> Core {
    std::fs::create_dir_all(dir).unwrap();
    Core::start(CoreConfig {
        data_dir: dir.to_path_buf(),
        db_key: [7u8; 32],
        default_server_url: server(),
        platform: "cli".into(),
        events: Arc::new(NoEvents),
    })
    .unwrap()
}

fn sdk() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk").canonicalize().unwrap()
}

/// A running example bot; its whole process group ends with it (`go run`, `cargo run` and
/// gradle start the bot as a child of their own).
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["-TERM", &format!("-{}", self.0.id())]).status();
        let _ = self.0.wait();
    }
}

fn start(lang: &str, token: &str) -> Running {
    let dir = sdk().join(lang);
    let mut cmd = match lang {
        "python" => {
            let mut c = Command::new("python3");
            c.arg("examples/echo.py").env("PYTHONPATH", dir.join("src"));
            c
        }
        "go" => {
            let mut c = Command::new("go");
            c.args(["run", "./examples/echo"]);
            c
        }
        "rust" => {
            let mut c = Command::new("cargo");
            c.args(["run", "-q", "--example", "echo"]);
            c
        }
        "java" => {
            let mut c = Command::new("gradle");
            c.args(["--no-daemon", "-q", "echo"]);
            c
        }
        "js" => {
            // The example runs the built library: install the compiler and build it first.
            let mut c = Command::new("sh");
            c.args(["-c", "npm install --silent --no-audit --no-fund && npm run -s build && exec node examples/echo.mjs"]);
            c
        }
        "dart" => {
            let mut c = Command::new("sh");
            c.args(["-c", "dart pub get >/dev/null && exec dart run example/echo.dart"]);
            c
        }
        other => panic!("no example for {other}"),
    };
    let child = cmd
        .current_dir(&dir)
        .env("DIALOG_BOT_TOKEN", token)
        .env("DIALOG_BASE_URL", server())
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap_or_else(|e| panic!("starting the {lang} example: {e}"));
    Running(child)
}

const PASSWORD: &str = "Sdk-test-password-1";

async fn messages(core: &Core, conv: &str) -> Vec<Message> {
    let id = conv.to_string();
    core.run(move |i| async move { i.get_messages(&id, None, Some(200)) }).await.unwrap()
}

/// Waits (the examples compile first: generously) for a message from the bot that passes `check`.
async fn wait_for(core: &Core, conv: &str, what: &str, check: impl Fn(&Message) -> bool) -> Message {
    for _ in 0..1200 {
        if let Some(m) = messages(core, conv).await.into_iter().find(|m| !m.outgoing && check(m)) {
            return m;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn say(core: &Core, conv: &str, text: &str) {
    let req: SendMessageRequest = serde_json::from_value(json!({"conversation_id": conv, "text": text})).unwrap();
    core.run(move |i| async move { i.send_message(req).await }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs python3, go, cargo, gradle, npm and dart: E2E_IGNORED=1 scripts/test-e2e.sh --test e2e_sdk"]
async fn every_library_runs_a_bot() {
    assert!(!server().is_empty(), "CHATAPP_E2E_SERVER is not set: run through scripts/test-e2e.sh");
    let _ = env_logger::builder().try_init();
    let base = tempfile::tempdir().unwrap();
    let url = server();
    let owner = device(&base.path().join("owner"));
    let u = url.clone();
    let owner_acc = owner.run(move |i| async move { i.register(&u, PASSWORD, "owner").await }).await.unwrap().account;
    let user = device(&base.path().join("user"));
    let u = url.clone();
    user.run(move |i| async move { i.register(&u, PASSWORD, "user").await }).await.unwrap();

    let only = std::env::var("DIALOG_SDK_ONLY").unwrap_or_default();
    for (lang, greeting) in [("python", "Hello from Python"), ("go", "Hello from Go"), ("rust", "Hello from Rust"), ("java", "Hello from Java"), ("js", "Hello from JavaScript"), ("dart", "Hello from Dart")] {
        if !only.is_empty() && only != lang {
            continue;
        }
        eprintln!("--- {lang}");
        let name = format!("{lang}{}_bot", &owner_acc.account_id[..8]);
        let created = owner.run(move |i| async move { i.bot_create(&name, lang, "").await }).await.unwrap();
        let bot_id = created.bot.id.clone();
        let _bot = start(lang, &created.token);

        // Start: the bot greets (it got "/start" through getUpdates and answered with sendMessage).
        let id = bot_id.clone();
        let conv = user.run(move |i| async move { i.bot_start(&id).await }).await.unwrap();
        wait_for(&user, &conv.id, &format!("the {lang} greeting"), |m| m.text.as_deref() == Some(greeting)).await;
        // setMyCommands reached the server.
        let id = bot_id.clone();
        let opened = user.run(move |i| async move { i.bot_open(&id).await }).await.unwrap();
        let commands: Vec<String> = opened.bot.unwrap().commands.into_iter().map(|c| c.command).collect();
        assert_eq!(commands, ["start", "buttons", "photo"], "{lang}");

        // Plain text comes back.
        say(&user, &conv.id, "ping ăîș \"quoted\"").await;
        wait_for(&user, &conv.id, &format!("the {lang} echo"), |m| m.text.as_deref() == Some("You said: ping ăîș \"quoted\"")).await;

        // Buttons, and pressing one.
        say(&user, &conv.id, "/buttons").await;
        let pick = wait_for(&user, &conv.id, &format!("the {lang} buttons"), |m| m.text.as_deref() == Some("Pick one")).await;
        let texts: Vec<&str> = pick.buttons.iter().flatten().map(|b| b.text.as_str()).collect();
        assert_eq!((pick.buttons.len(), texts), (1, vec!["Yes", "No"]), "{lang}");
        let mid = pick.id.clone();
        user.run(move |i| async move { i.bot_press(&mid, "yes").await }).await.unwrap();
        wait_for(&user, &conv.id, &format!("the {lang} answer to a press"), |m| m.text.as_deref() == Some("You pressed yes")).await;

        // A picture, downloaded and recognized as one.
        say(&user, &conv.id, "/photo").await;
        let pic = wait_for(&user, &conv.id, &format!("the {lang} picture"), |m| {
            m.text.as_deref() == Some("A picture") && m.attachments.first().is_some_and(|a| a.download_state == "done")
        })
        .await;
        assert_eq!((pic.attachments[0].mime.as_str(), pic.attachments[0].width, pic.attachments[0].height), ("image/png", Some(1), Some(1)), "{lang}");
        eprintln!("--- {lang}: ok");
    }
    owner.shutdown().await;
    user.shutdown().await;
}
