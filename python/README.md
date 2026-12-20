# dialog_agent (Python)

Your program talks to people from its own Dialog account, end-to-end encrypted, and asks
them structured questions. Needs the `dialog-agent` program on `PATH` (or `DIALOG_AGENT_BIN`);
see `the README of the repository` for the account, the kinds of requests and the limits.

```python
from dialog_agent import Agent

with Agent() as agent:
    outcome = agent.ask_and_wait("@ana", "Pay invoice 1042 (200 lei)?",
                                 approve="Pay", deny="Do not pay", expires_in=900)
    if outcome.approved:
        ...
```

`Agent(server=, number=, password=, data_dir=)` overrides the `DIALOG_AGENT_*` environment
variables. `ask` returns a request id at once; `wait(id, timeout=)`, `outcome(id)` and
`cancel(id)` follow it. `events()` yields `{"event": "message", ...}` and
`{"event": "answer", ...}` dictionaries. Errors are `AgentError` with a stable `code`.

Sessions (`the README of the repository`): a message event has `session_id`, `session_title` and
`session_new`; `send(to, text, session_id=)` and `ask(..., session_id=)` name a session,
`set_session_title(to, session_id, title)` proposes a title.

Controlling the agent (`the README of the repository`): `Agent(allowed=[...])`, `working(to, status)` /
`idle(to)`, `{"event": "stop", ...}`, `ask(..., always=True)` with `outcome.always`,
`send_file(to, path, caption)`, `download(message_id, attachment_id)`,
`set_commands(to, [("stop", "Stop the task")])`.

Voice calls (`../README.md`): a `{"event": "call", ...}` rings; `answer_call(call_id,
sample_rate=16000)` returns a `Call` with `read(timeout=)` (about 20 ms of the caller's voice
as `bytes`, 16-bit little-endian mono; `None` when the call is over), `write(pcm)`, `clear()`,
`queued_ms()`, `hang_up()`, `wait_connected(timeout=)` and `ended`; `decline_call(call_id)`
refuses; `place_call(to)` calls someone. Anyone can call the agent, any number of times,
without the agent accepting their conversation first; `Agent(open_line=False)` turns that off
and `agent.open_line` says which it is.

Profile (`../README.md`): `profile()` returns `{"name", "status", "photo"}`;
`set_profile(name=, status=, photo=, remove_photo=)` changes what is named at once,
`set_name(name)`, `set_status(text)` / `clear_status()` and `set_photo(path or bytes)` /
`remove_photo()` one part. A name has 1 to 64 characters, a status at most 140; a photo is
a JPEG, PNG, WebP, GIF or BMP of at most 20 MiB.

```python
agent.set_profile(name="Deploy agent", status="Deploys on request", photo="logo.png")
```

Tests: `python -m unittest discover -s tests` (against a stand-in for the program).
