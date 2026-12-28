# dialog-claude-code

Control Claude Code from a Dialog chat. The bridge is an ordinary Dialog account (an agent,
see `the README of the repository`) that runs Claude Code on your machine, in one directory you choose. You
write to it from the Dialog app on your phone or computer: your message is the task, you see
what Claude is doing above the composer, you approve or deny each action it asks permission
for, you stop it, you send it files. Everything between the app and the bridge is end-to-end
encrypted; Claude Code itself talks to Anthropic as it always does.

It uses the Node.js agent client (`../js`, `dialogpm-agent`) and the Claude Agent SDK
(`@anthropic-ai/claude-agent-sdk`). Claude Code must be signed in on the machine (or
`ANTHROPIC_API_KEY` set for it, as for `claude` itself); the bridge never asks for or handles
keys.

## Setup in 5 steps

1. **Build `dialog-agent`** (repository root): `cargo build --release -p dialog-agent`, then put
   `target/release/dialog-agent` on `PATH` or set `DIALOG_AGENT_BIN` to it. Install the bridge:
   `cd claude-code && npm install`.
2. **Create the agent's account**:
   ```bash
   export DIALOG_AGENT_SERVER=https://chat.dialog.pm
   export DIALOG_AGENT_DATA=~/.dialog-claude        # keys and messages, locked with the password
   export DIALOG_AGENT_PASSWORD='…'                 # never on the command line
   dialog-agent register --name "Claude Code"
   ```
   It prints the account number and the recovery phrase (once: keep it).
3. **Set the variables** (same `DIALOG_AGENT_*` as above, plus):
   ```bash
   export DIALOG_AGENT_ALLOWED='@your_username'     # who may command it; required, comma separated
   export DIALOG_CLAUDE_WORKDIR=~/code/my-project    # the directory Claude works in; required
   ```
4. **Run**: `npx dialog-claude-code` (or `node bin/dialog-claude-code.js`).
5. **Write to the agent** from the app: start a conversation with its number (or @username, if
   you gave it one) and send a task, e.g. "Run the tests and fix what fails".

| Variable | |
|---|---|
| `DIALOG_AGENT_*` | the agent client's settings: `SERVER`, `DATA`, `PASSWORD`, `NUMBER`, `BIN` |
| `DIALOG_AGENT_ALLOWED` | **required**, not empty: account numbers, @usernames or account ids |
| `DIALOG_CLAUDE_WORKDIR` | **required**: the directory Claude works in |
| `DIALOG_CLAUDE_MODEL` | a model for Claude Code (default: Claude Code's own) |
| `DIALOG_CLAUDE_PERMISSION_MODE` | `default` (ask for everything Claude Code would ask), `acceptEdits`, `plan`, `dontAsk`, `auto`; `bypassPermissions` is refused |
| `DIALOG_CLAUDE_REQUEST_TIMEOUT` | seconds a permission question stays open (default 900) |
| `DIALOG_CLAUDE_STATE` | where the session mapping is kept (default `$DIALOG_AGENT_DATA/claude-code`) |
| `DIALOG_CLAUDE_LANG` | `ro` for Romanian replies from the bridge (default English) |
| `DIALOG_CLAUDE_LOG` | `info` (default), `debug`, `quiet`; logs go to standard error |
| `DIALOG_CLAUDE_EXECUTABLE` | a Claude Code executable to use instead of the SDK's own |

## In the chat

| You do | The bridge does |
|---|---|
| send a message | it becomes Claude's prompt; Claude's text comes back as messages (long ones split at 60 000 characters), errors as a short message |
| send files | they are saved in `<workdir>/.dialog-inbox/` under safe names and their paths are added to the prompt |
| send while Claude works | the message waits and runs after the current task ("Queued") |
| watch | the bar above the composer shows what Claude is doing: "Thinking", "Bash: npm test", "Edit: src/auth.ts" |
| a question card arrives | Claude wants to use a tool. **Approve**: once. **Always approve**: this tool, without asking again, in this session (or this conversation, without sessions). **Deny**, or no answer in time: Claude is told no and goes on without it |
| press **Stop** or send `/stop` | stops the running task of that session, withdraws its open questions and drops what was queued; "Stopped." |
| `/new` | with sessions: start a new session in the app (each session is its own Claude conversation, with no memory of the others). Without sessions: Claude forgets this conversation and starts clean |
| `/status` | working directory, model, permission mode, Claude session, whether a task is running |
| `/cwd` | shows the working directory (it cannot change it) |

Sessions: each Dialog session is one Claude conversation, resumed across restarts of the
bridge (the mapping is a JSON file in the state directory). Sessions run independently; within
one session one task runs at a time.

## Safety

- It never starts open to everyone: `DIALOG_AGENT_ALLOWED` must name who may command it, and
  `dialog-agent` drops messages and stops from anyone else.
- By default every action Claude Code would ask permission for is a question in the chat.
  "Always approve" applies to one tool (all its uses, e.g. every `Bash` command) in one session,
  and is forgotten with that session (`/new`, a new session).
- A question shows everything it approves: the whole input of the tool, for edits the new text
  before the old one, with invisible and direction-changing characters written out
  (`\u{202e}`). An input that does not fit in the question (2,000 characters) comes first, whole,
  in messages right above it (long lines are broken and marked with `↩`), and can only be
  approved once: "Always approve" is not offered. Above 30,000 characters the action is refused
  without asking; Claude is told to split it, and you get a note.
- The only place the bridge itself writes inside your files is `<workdir>/.dialog-inbox/`. A
  sender's file name is never used as a path: it is reduced to `[A-Za-z0-9._-]`, without
  directories or leading dots, and an existing file is never overwritten. (Claude, of course,
  writes wherever you approve.) Its own state lives in the state directory, readable by you only.
- Claude Code runs without the `DIALOG_AGENT_*` and `DIALOG_CLAUDE_*` variables (the agent's
  password above all); nothing about the environment is sent to the chat by the bridge.
- At the default log level, message contents, prompts and Claude's output are never logged.
- `/cwd` only shows the directory; nothing in the chat changes it.

Keep in mind that whoever is allowed can make Claude do, with your approval, anything your user
account can do in that directory and beyond (a shell command is not confined to it). Choose the
directory, the allow list and "Always approve" accordingly; consider adding `.dialog-inbox/`
to the project's `.gitignore`.

## Limits

- Direct conversations only; one machine and one working directory per bridge.
- Files go to Claude, not back: Claude's files are not sent to the chat (ask it to paste the
  content).
- If a Claude session cannot be resumed (its transcript was deleted), the turn ends with an
  error; `/new` or a new session starts clean.
- Claude's own questions to you (plan approval, multiple choice) arrive as permission questions
  for that tool, not as choices.
- The working status shows the latest tool call of the conversation, even when two sessions
  work at the same time.

## Development

`npm test` runs the bridge against fakes of the chat and of Claude (no network, no Dialog, no
Claude). `node scripts/smoke-runner.mjs` runs one real Claude turn through the runner in a
temporary directory (it needs Claude Code to be signed in).

License: AGPL-3.0-only.
