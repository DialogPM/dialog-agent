# dialog_agent (Python)

Your program talks to people from its own Dialog account, end-to-end encrypted, and asks
them structured questions. Needs the `dialog-agent` program on `PATH` (or `DIALOG_AGENT_BIN`);
see the README of the repository for the account, the kinds of requests and the limits.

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

Tests: `python -m unittest discover -s tests` (against a stand-in for the program).
