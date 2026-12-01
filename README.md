# Dialog for agents

For programs (AI agents, internal platforms) that talk to people on Dialog **as an account
of their own**, end-to-end encrypted, and ask them **structured questions**: approve / deny,
one of a list, several of a list, free text. The person gets a notification, sees the
question as a card with buttons in the chat, taps an answer, and the program receives which
request was answered, with which options and text, or that it expired or was cancelled.

This is not the Bot API (github.com/DialogPM/dialog-python, dialog-js...): a bot hands the
server plain text. An agent is an ordinary account; the server sees only ciphertext.

| Folder | What |
|---|---|
| `crates/dialog-agent` | the Rust library and the `dialog-agent` program |
| `crates/chat-core` | Dialog's client engine (the same one the apps use: Signal Protocol, local storage), from github.com/DialogPM/desktop |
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

## The protocol of `dialog-agent run`

One JSON object per line.

    → {"id": 1, "method": "ask", "params": {"to": "@ana", "text": "Deploy?", "expires_in": 600}}
    ← {"id": 1, "result": {"request_id": "…"}}
    → {"id": 2, "method": "wait", "params": {"request_id": "…", "timeout": 30}}
    ← {"id": 2, "result": {"request_id": "…", "conversation_id": "…", "state": "answered", "options": ["approve"], "text": null, "answered_at": 1764590000000}}
    ← {"event": "message", "message_id": "…", "conversation_id": "…", "from": "…", "from_name": "…", "text": "hi", "kind": "text", "sent_at": 1764590000000}
    ← {"event": "answer", "request_id": "…", "state": "answered", …}
    ← {"id": 3, "error": {"code": "invalid_input", "message": "…"}}

Methods: `me`, `send {to, text}`, `ask {to, text, kind?, options?, allow_text?, expires_in?}`,
`wait {request_id, timeout?}`, `outcome {request_id}`, `cancel {request_id}`,
`rpc {command, params}` (any engine command), `close`. The first line is always
`{"event": "ready", "account": {…}}`. `to` is a conversation id, an account id, an account
number or an @username.

## Tests

    cargo test -p dialog-agent --lib
    (cd python && python3 -m unittest discover -s tests)
    (cd js && npm test)

The Python and Node.js tests run against a stand-in for the program (`testing/fake_agent.py`).
The end-to-end test (`crates/dialog-agent/tests/e2e.rs`) needs a Dialog server and runs from
the main repository (`scripts/test-e2e.sh --agent`).

## License

AGPL-3.0-only (see `LICENSE`), like the Dialog apps whose engine this includes.
