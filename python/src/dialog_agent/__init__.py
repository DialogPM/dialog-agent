"""Dialog for AI agents: an account of the program's own, structured questions to people.

The encryption runs in the ``dialog-agent`` program, which this module starts and talks to
over its standard input and output (one JSON object per line).
"""

from __future__ import annotations

import base64
import json
import os
import queue
import subprocess
import threading
import time
from dataclasses import dataclass, field
from typing import Any, Iterator, Optional, Sequence, Union

__all__ = ["Agent", "AgentError", "Call", "Outcome"]
__version__ = "0.6.0"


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
        """The person pressed Approve (or Always approve) on a confirm request."""
        return self.answered and ("approve" in self.options or "always" in self.options)

    @property
    def always(self) -> bool:
        """The person pressed Always approve (a request asked with ``always=True``)."""
        return self.answered and "always" in self.options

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


class Call:
    """A voice call in progress: from ``Agent.answer_call`` or ``Agent.place_call``.

    Sound is raw 16-bit little-endian mono samples at ``sample_rate``, as ``bytes``:
    ``read`` gives about 20 ms of the other side's voice at a time, ``write`` queues sound of
    any length, which is played to them in real time."""

    def __init__(self, agent: "Agent", call_id: str):
        self._agent = agent
        self.call_id = call_id
        #: Set by ``answer_call`` / ``place_call``.
        self.sample_rate = 16000
        self._audio: "queue.Queue[Optional[bytes]]" = queue.Queue()
        self._connected = threading.Event()
        self._over = threading.Event()
        #: Why the call ended (``call_ended`` has the reasons); None while it goes on.
        self.ended: Optional[str] = None

    @property
    def connected(self) -> bool:
        """The two devices are connected: sound flows."""
        return self._connected.is_set() and not self._over.is_set()

    def wait_connected(self, timeout: Optional[float] = None) -> bool:
        """Waits until sound flows: True. False: the call ended before that (see ``ended``),
        or ``timeout`` seconds passed. A placed call connects after the person answers."""
        end = None if timeout is None else time.monotonic() + timeout
        while not self._connected.is_set() and not self._over.is_set():
            left = None if end is None else end - time.monotonic()
            if left is not None and left <= 0:
                return False
            self._over.wait(0.05 if left is None else min(0.05, left))
        return self.connected

    def read(self, timeout: Optional[float] = None) -> Optional[bytes]:
        """The next piece of the other side's voice. None: the call is over, or nothing came
        for ``timeout`` seconds (tell the two apart with ``ended``)."""
        try:
            frame = self._audio.get(timeout=timeout)
        except queue.Empty:
            return None
        if frame is None:
            self._audio.put(None)
        return frame

    def write(self, pcm: bytes) -> int:
        """Queues sound to be played to the other side after what is already queued; returns
        how many milliseconds are queued now. Sound written before the call connects waits
        for the connection."""
        return self._do("call_audio", {"pcm": base64.b64encode(pcm).decode("ascii")})

    def clear(self) -> None:
        """Drops the queued sound that was not played yet (the person started to speak)."""
        self._do("call_clear")

    def queued_ms(self) -> int:
        """How much queued sound is still to be played, in milliseconds."""
        return self._do("call_queued")

    def hang_up(self) -> None:
        """Ends the call. Nothing happens if it is over already."""
        try:
            self._do("call_hang_up")
        except AgentError as e:
            if e.code != "not_found":
                raise

    def _do(self, method: str, params: Optional[dict[str, Any]] = None) -> int:
        result = self._agent.call(method, {"call_id": self.call_id, **(params or {})})
        return int((result or {}).get("queued_ms", 0))

    def _end(self, reason: str) -> None:
        if self.ended is None:
            self.ended = reason
        self._over.set()
        self._audio.put(None)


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
        allowed: Optional[Sequence[str]] = None,
        open_line: Optional[bool] = None,
        ready_timeout: float = 120.0,
    ):
        """``allowed``: who may command the agent (account numbers, @usernames or account
        ids); messages and stops from anyone else never arrive. Default: ``DIALOG_AGENT_ALLOWED``
        (comma separated), else anyone.

        ``open_line``: anyone may call the agent, any number of times, without the agent
        accepting their conversation first. Default: ``DIALOG_AGENT_OPEN_LINE``, else on."""
        env = dict(os.environ)
        allowed_env = ",".join(a.strip() for a in allowed) if allowed is not None else None
        open_line_env = None if open_line is None else ("1" if open_line else "0")
        for name, value in (("SERVER", server), ("NUMBER", number), ("PASSWORD", password), ("DATA", data_dir), ("ALLOWED", allowed_env), ("OPEN_LINE", open_line_env)):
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
        self._calls: dict[str, Call] = {}
        self.account: dict[str, Any] = {}
        #: The account ids that may command the agent (empty: anyone).
        self.allowed: list[str] = []
        #: Anyone may call the agent, any number of times (see ``open_line`` above).
        self.open_line: bool = False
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
        self.allowed = list(first.get("allowed") or [])
        self.open_line = bool(first.get("open_line"))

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
                kind = v["event"]
                # The sound of a call goes to its Call, not to the events: fifty a second.
                if kind == "call_audio":
                    self._call_for(v["call_id"])._audio.put(base64.b64decode(v.get("pcm", "")))
                    continue
                if kind == "call_connected":
                    self._call_for(v["call_id"])._connected.set()
                elif kind == "call_ended":
                    with self._lock:
                        over = self._calls.pop(v["call_id"], None)
                    if over is not None:
                        over._end(v.get("reason", ""))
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
            calls, self._calls = self._calls, {}
        for waiter in waiting.values():
            waiter.put({"error": {"code": "network", "message": "dialog-agent stopped"}})
        for over in calls.values():
            over._end("failed")
        self._events.put(None)

    def call(self, method: str, params: Optional[dict[str, Any]] = None) -> Any:
        """One call of the protocol (``the README``)."""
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

    def profile(self) -> dict[str, Any]:
        """The agent's profile as people see it: ``{"name", "status", "photo"}`` (``photo``:
        whether a photo is set)."""
        return self.call("profile")

    def set_profile(
        self,
        *,
        name: Optional[str] = None,
        status: Optional[str] = None,
        photo: Union[str, "os.PathLike[str]", bytes, None] = None,
        remove_photo: bool = False,
    ) -> dict[str, Any]:
        """Changes what is named, all at once, and returns the profile.

        ``name``: 1 to 64 characters. ``status``: the line under the name, at most 140
        characters; ``""`` removes it. ``photo``: the path of an image file or its bytes
        (JPEG, PNG, WebP, GIF or BMP, at most 20 MiB; it is cropped to a square of at most
        512 x 512). ``remove_photo=True`` removes the photo. Nothing changes when a check fails.
        """
        params: dict[str, Any] = {}
        if name is not None:
            params["name"] = name
        if status is not None:
            params["status"] = status
        if photo is not None and remove_photo:
            raise AgentError("invalid_input", "either photo or remove_photo")
        if isinstance(photo, (bytes, bytearray, memoryview)):
            params["photo_base64"] = base64.b64encode(bytes(photo)).decode("ascii")
        elif photo is not None:
            params["photo"] = os.path.abspath(os.fspath(photo))
        if remove_photo:
            params["remove_photo"] = True
        return self.call("set_profile", params)

    def set_name(self, name: str) -> dict[str, Any]:
        """Changes the name people see (1 to 64 characters)."""
        return self.set_profile(name=name)

    def set_status(self, status: str) -> dict[str, Any]:
        """Sets the status, the line under the name (at most 140 characters; ``""`` removes it)."""
        return self.set_profile(status=status)

    def clear_status(self) -> dict[str, Any]:
        """Removes the status."""
        return self.set_profile(status="")

    def set_photo(self, photo: Union[str, "os.PathLike[str]", bytes]) -> dict[str, Any]:
        """Sets the profile photo from an image file's path or bytes."""
        return self.set_profile(photo=photo)

    def remove_photo(self) -> dict[str, Any]:
        """Removes the profile photo."""
        return self.set_profile(remove_photo=True)

    def send(self, to: str, text: str, *, session_id: Optional[str] = None) -> str:
        """Sends a text message; returns its id.

        When the person uses sessions, the message goes to the session of their latest
        message; ``session_id`` (from a message event) names another one.
        """
        params: dict[str, Any] = {"to": to, "text": text}
        if session_id:
            params["session_id"] = session_id
        return self.call("send", params)["message_id"]

    def working(self, to: str, status: str) -> None:
        """Shows the person what the agent is doing ("Running npm test", at most 120
        characters). Their app shows it for about 8 seconds: call it again about every 5
        seconds while the work goes on, then ``idle``."""
        self.call("working", {"to": to, "status": status})

    def idle(self, to: str) -> None:
        """The work is done: the status goes away."""
        self.call("idle", {"to": to})

    def send_file(self, to: str, path: str, caption: Optional[str] = None, *, session_id: Optional[str] = None) -> str:
        """Sends a file (pictures and videos show as such); returns the message id."""
        params: dict[str, Any] = {"to": to, "path": os.path.abspath(path)}
        if caption:
            params["caption"] = caption
        if session_id:
            params["session_id"] = session_id
        return self.call("send_file", params)["message_id"]

    def download(self, message_id: str, attachment_id: str) -> str:
        """Downloads an attachment of a message (``event["attachments"]``) into the agent's
        data directory; returns the path of the file."""
        return self.call("download", {"message_id": message_id, "attachment_id": attachment_id})["path"]

    def set_commands(self, to: str, commands: Sequence[Union[tuple[str, str], dict[str, str]]]) -> None:
        """The "/" commands the person sees in the conversation (pairs of command and
        description, or dicts); an empty list removes them."""
        cmds = [dict(c) if isinstance(c, dict) else {"command": c[0], "description": c[1]} for c in commands]
        self.call("set_commands", {"to": to, "commands": cmds})

    def set_session_title(self, to: str, session_id: str, title: str) -> None:
        """Proposes a title (1 to 80 characters) for a session of the person's. Their app
        shows it unless they typed a title themselves."""
        self.call("set_session_title", {"to": to, "session_id": session_id, "title": title})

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
        session_id: Optional[str] = None,
        always: bool = False,
    ) -> str:
        """Sends a structured question; returns the request id.

        Without ``options`` it is Approve / Deny (``approve`` and ``deny`` replace the two
        labels). With ``options`` it is one choice, or several with ``kind="multi"``.
        ``kind="text"`` asks for free text. ``to`` is a conversation id, an account id, an
        account number or an @username. ``session_id`` asks in that session of the person's
        (default: the session of their latest message). ``always=True`` adds "Always
        approve" to an Approve / Deny request (``Outcome.always`` tells it apart).
        """
        opts = _options(options)
        if kind is None:
            kind = "single" if opts else "confirm"
        if kind == "confirm" and (approve or deny):
            opts = [{"id": "approve", "label": approve or ""}, {"id": "deny", "label": deny or ""}]
        params: dict[str, Any] = {"to": to, "text": text, "kind": kind, "options": opts, "allow_text": allow_text}
        if expires_in:
            params["expires_in"] = int(expires_in)
        if session_id:
            params["session_id"] = session_id
        if always:
            params["always"] = True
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

    def _call_for(self, call_id: str) -> Call:
        with self._lock:
            return self._calls.setdefault(call_id, Call(self, call_id))

    def _started(self, method: str, params: dict[str, Any], known: Optional[str]) -> Call:
        try:
            result = self.call(method, params)
        except AgentError:
            if known is not None:
                with self._lock:
                    self._calls.pop(known, None)
            raise
        call = self._call_for(result["call_id"])
        call.sample_rate = result["sample_rate"]
        return call

    def answer_call(self, call_id: str, sample_rate: int = 16000) -> Call:
        """Answers a ringing call (a ``{"event": "call"}`` of ``events``) with voice.
        ``sample_rate``: 8000, 12000, 16000, 24000 or 48000 samples per second, for what the
        ``Call`` reads and writes. The call connects a moment later (``Call.wait_connected``)."""
        self._call_for(call_id)
        return self._started("call_answer", {"call_id": call_id, "sample_rate": sample_rate}, call_id)

    def decline_call(self, call_id: str) -> None:
        """Refuses a ringing call."""
        self.call("call_decline", {"call_id": call_id})

    def place_call(self, to: str, sample_rate: int = 16000) -> Call:
        """Calls ``to`` (as in ``send``) with voice. It rings there for up to a minute:
        ``Call.wait_connected`` says whether the person answered, ``Call.ended`` why not."""
        return self._started("call", {"to": to, "sample_rate": sample_rate}, None)

    def events(self, timeout: Optional[float] = None) -> Iterator[dict[str, Any]]:
        """Messages people write and answers to requests, as they come. Ends when the agent
        is closed, or when nothing came for ``timeout`` seconds.

        A message of a person who uses sessions names its session: ``session_id``,
        ``session_title`` (None while untitled) and ``session_new`` (the first message of that
        session the agent sees: start from scratch) and ``attachments`` (``download`` them).
        ``{"event": "stop", "conversation_id", "from", "session_id"}``: the person pressed
        Stop.

        Voice calls: ``{"event": "call", "call_id", "conversation_id", "from", "video"}``
        rings (``answer_call`` or ``decline_call``; left alone it becomes a missed call after
        a minute), ``{"event": "call_connected", "call_id"}``, and ``{"event": "call_ended",
        "call_id", "reason"}`` with ``reason`` one of "hangup" (the agent ended it),
        "remote_hangup", "failed", "missed", "cancelled", "declined", "answered_elsewhere",
        "no_answer", "busy", "unavailable", "need_permission"."""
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
