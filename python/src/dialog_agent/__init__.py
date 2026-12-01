"""Dialog for AI agents: an account of the program's own, structured questions to people.

The encryption runs in the ``dialog-agent`` program, which this module starts and talks to
over its standard input and output (one JSON object per line).
"""

from __future__ import annotations

import json
import os
import queue
import subprocess
import threading
from dataclasses import dataclass, field
from typing import Any, Iterator, Optional, Sequence, Union

__all__ = ["Agent", "AgentError", "Outcome"]
__version__ = "0.1.0"


class AgentError(Exception):
    """A call failed. ``code`` is stable: invalid_input, not_found, invalid_password, network..."""

    def __init__(self, code: str, message: str):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


@dataclass
class Outcome:
    """Where a request stands."""

    request_id: str
    conversation_id: str
    #: "open" | "answered" | "cancelled" | "expired"
    state: str
    #: Ids of the chosen options.
    options: list[str] = field(default_factory=list)
    text: Optional[str] = None
    answered_at: Optional[int] = None

    @property
    def answered(self) -> bool:
        return self.state == "answered"

    @property
    def approved(self) -> bool:
        """The person pressed Approve on a confirm request."""
        return self.answered and "approve" in self.options

    @property
    def choice(self) -> Optional[str]:
        """The single chosen option, if exactly one was chosen."""
        return self.options[0] if self.answered and len(self.options) == 1 else None

    @staticmethod
    def _of(v: dict[str, Any]) -> "Outcome":
        return Outcome(
            request_id=v.get("request_id", ""),
            conversation_id=v.get("conversation_id", ""),
            state=v.get("state", "open"),
            options=list(v.get("options") or []),
            text=v.get("text"),
            answered_at=v.get("answered_at"),
        )


Option = Union[str, tuple[str, str], dict[str, str]]


def _options(options: Optional[Sequence[Option]]) -> list[dict[str, str]]:
    out: list[dict[str, str]] = []
    for o in options or []:
        if isinstance(o, str):
            out.append({"label": o})
        elif isinstance(o, dict):
            out.append(dict(o))
        else:
            out.append({"id": o[0], "label": o[1]})
    return out


class Agent:
    """A signed-in agent. Thread-safe: calls may come from several threads."""

    def __init__(
        self,
        *,
        server: Optional[str] = None,
        number: Optional[str] = None,
        password: Optional[str] = None,
        data_dir: Optional[str] = None,
        binary: Optional[str] = None,
        ready_timeout: float = 120.0,
    ):
        env = dict(os.environ)
        for name, value in (("SERVER", server), ("NUMBER", number), ("PASSWORD", password), ("DATA", data_dir)):
            if value is not None:
                env[f"DIALOG_AGENT_{name}"] = value
        command = binary or env.get("DIALOG_AGENT_BIN") or "dialog-agent"
        argv = command if isinstance(command, list) else [command]
        # The password travels in the environment of the child only, never as an argument.
        self._proc = subprocess.Popen([*argv, "run"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env, text=True, encoding="utf-8", bufsize=1)
        self._lock = threading.Lock()
        self._next_id = 0
        self._waiting: dict[int, "queue.Queue[dict[str, Any]]"] = {}
        self._events: "queue.Queue[Optional[dict[str, Any]]]" = queue.Queue()
        self._closed = False
        self.account: dict[str, Any] = {}
        ready: "queue.Queue[Optional[dict[str, Any]]]" = queue.Queue()
        self._reader = threading.Thread(target=self._read, args=(ready,), daemon=True)
        self._reader.start()
        try:
            first = ready.get(timeout=ready_timeout)
        except queue.Empty:
            self._proc.kill()
            raise AgentError("network", "dialog-agent did not become ready") from None
        if first is None:
            self.close()
            raise AgentError("not_logged_in", "dialog-agent stopped before it was ready (see its messages above)")
        if first.get("event") == "error":
            self.close()
            raise AgentError(first["error"].get("code", "internal"), first["error"].get("message", ""))
        self.account = first.get("account") or {}

    def _read(self, ready: "queue.Queue[Optional[dict[str, Any]]]") -> None:
        started = False
        assert self._proc.stdout is not None
        for line in self._proc.stdout:
            try:
                v = json.loads(line)
            except ValueError:
                continue
            if not started:
                started = True
                ready.put(v)
                continue
            if "event" in v:
                self._events.put(v)
            else:
                with self._lock:
                    waiter = self._waiting.pop(v.get("id"), None)
                if waiter is not None:
                    waiter.put(v)
        if not started:
            ready.put(None)
        # The program is gone: nobody waits forever.
        with self._lock:
            self._closed = True
            waiting, self._waiting = self._waiting, {}
        for waiter in waiting.values():
            waiter.put({"error": {"code": "network", "message": "dialog-agent stopped"}})
        self._events.put(None)

    def call(self, method: str, params: Optional[dict[str, Any]] = None) -> Any:
        """One call of the protocol (`the README`)."""
        waiter: "queue.Queue[dict[str, Any]]" = queue.Queue()
        with self._lock:
            if self._closed:
                raise AgentError("network", "the agent is closed")
            self._next_id += 1
            call_id = self._next_id
            self._waiting[call_id] = waiter
            assert self._proc.stdin is not None
            try:
                self._proc.stdin.write(json.dumps({"id": call_id, "method": method, "params": params or {}}) + "\n")
                self._proc.stdin.flush()
            except OSError:
                self._waiting.pop(call_id, None)
                raise AgentError("network", "dialog-agent stopped") from None
        answer = waiter.get()
        if "error" in answer:
            raise AgentError(answer["error"].get("code", "internal"), answer["error"].get("message", ""))
        return answer.get("result")

    def me(self) -> dict[str, Any]:
        return self.call("me")

    def send(self, to: str, text: str) -> str:
        """Sends a text message; returns its id."""
        return self.call("send", {"to": to, "text": text})["message_id"]

    def ask(
        self,
        to: str,
        text: str,
        *,
        kind: Optional[str] = None,
        options: Optional[Sequence[Option]] = None,
        approve: Optional[str] = None,
        deny: Optional[str] = None,
        allow_text: bool = False,
        expires_in: Optional[int] = None,
    ) -> str:
        """Sends a structured question; returns the request id.

        Without ``options`` it is Approve / Deny (``approve`` and ``deny`` replace the two
        labels). With ``options`` it is one choice, or several with ``kind="multi"``.
        ``kind="text"`` asks for free text. ``to`` is a conversation id, an account id, an
        account number or an @username.
        """
        opts = _options(options)
        if kind is None:
            kind = "single" if opts else "confirm"
        if kind == "confirm" and (approve or deny):
            opts = [{"id": "approve", "label": approve or ""}, {"id": "deny", "label": deny or ""}]
        params: dict[str, Any] = {"to": to, "text": text, "kind": kind, "options": opts, "allow_text": allow_text}
        if expires_in:
            params["expires_in"] = int(expires_in)
        return self.call("ask", params)["request_id"]

    def wait(self, request_id: str, timeout: Optional[float] = None) -> Outcome:
        """Waits until the request is answered, cancelled or expired; with ``timeout``
        (seconds) it may come back still "open"."""
        params: dict[str, Any] = {"request_id": request_id}
        if timeout is not None:
            params["timeout"] = timeout
        return Outcome._of(self.call("wait", params))

    def ask_and_wait(self, to: str, text: str, **kwargs: Any) -> Outcome:
        return self.wait(self.ask(to, text, **kwargs))

    def outcome(self, request_id: str) -> Outcome:
        return Outcome._of(self.call("outcome", {"request_id": request_id}))

    def cancel(self, request_id: str) -> Outcome:
        """Withdraws a request that is still open."""
        return Outcome._of(self.call("cancel", {"request_id": request_id}))

    def events(self, timeout: Optional[float] = None) -> Iterator[dict[str, Any]]:
        """Messages people write and answers to requests, as they come. Ends when the agent
        is closed, or when nothing came for ``timeout`` seconds."""
        while True:
            try:
                e = self._events.get(timeout=timeout)
            except queue.Empty:
                return
            if e is None:
                self._events.put(None)
                return
            yield e

    def close(self) -> None:
        with self._lock:
            already, self._closed = self._closed, True
            if not already and self._proc.stdin is not None:
                try:
                    self._proc.stdin.write(json.dumps({"id": 0, "method": "close"}) + "\n")
                    self._proc.stdin.flush()
                    self._proc.stdin.close()
                except OSError:
                    pass
        try:
            self._proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self._proc.kill()
        if threading.current_thread() is not self._reader:
            self._reader.join(timeout=5)
        if self._proc.stdout is not None:
            self._proc.stdout.close()

    def __enter__(self) -> "Agent":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()
