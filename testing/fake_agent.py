#!/usr/bin/env python3
"""A stand-in for `dialog-agent run`, for the tests of the libraries: it speaks the protocol
and answers every request the way its question says ("approve", "deny", "always", "expire",
"slow")."""
import json
import os
import sys
import threading

if sys.argv[1:] != ["run"]:
    sys.exit("usage: fake_agent.py run")
if os.environ.get("DIALOG_AGENT_PASSWORD") != "correct horse":
    print(json.dumps({"event": "error", "error": {"code": "invalid_password", "message": "wrong password"}}), flush=True)
    sys.exit(2)

lock = threading.Lock()
requests = {}


def out(v):
    with lock:
        print(json.dumps(v), flush=True)


allowed = [a.strip() for a in os.environ.get("DIALOG_AGENT_ALLOWED", "").split(",") if a.strip()]
if "@nobody" in allowed:
    print(json.dumps({"event": "error", "error": {"code": "not_found", "message": "the allowed account \"@nobody\" was not found"}}), flush=True)
    sys.exit(2)
# Resolved to account ids: "@ana" is u1 here.
allowed_ids = sorted({"u1" if a == "@ana" else a for a in allowed})
out({"event": "ready", "account": {"account_id": "a1", "number": os.environ.get("DIALOG_AGENT_NUMBER", ""), "username": None, "name": "Fake"}, "allowed": allowed_ids})
out({"event": "message", "message_id": "m0", "conversation_id": "c1", "from": "u1", "from_name": "Ana", "text": "hello", "kind": "text", "sent_at": 1,
     "session_id": "s1", "session_title": "Plan", "session_new": True,
     "attachments": [{"id": "m0-0", "file_name": "notes.txt", "mime": "text/plain", "size": 5, "kind": "file"}]})
# With DIALOG_AGENT_ALLOWED set (even empty), the events of controlling an agent too: Bob's
# message (only when Bob is allowed, as the real program filters) and a stop from Ana.
if "DIALOG_AGENT_ALLOWED" in os.environ:
    if not allowed_ids or "u2" in allowed_ids:
        out({"event": "message", "message_id": "m1", "conversation_id": "c2", "from": "u2", "from_name": "Bob", "text": "hi", "kind": "text", "sent_at": 2,
             "session_id": None, "session_title": None, "session_new": False, "attachments": []})
    out({"event": "stop", "conversation_id": "c1", "from": "u1", "session_id": "s1"})
status = {}


def outcome(rid):
    r = requests[rid]
    return {"request_id": rid, "conversation_id": "c1", "state": r["state"], "options": r["options"], "text": r.get("text"), "answered_at": 5 if r["state"] == "answered" else None}


def handle(req):
    m, p, rid = req.get("method"), req.get("params") or {}, req.get("id")
    if m == "me":
        return out({"id": rid, "result": {"number": os.environ.get("DIALOG_AGENT_NUMBER", "")}})
    # A session named in a call shows in the id it returns ("m3@s1"), for the tests to see.
    at = "@" + p["session_id"] if p.get("session_id") else ""
    if m == "send":
        return out({"id": rid, "result": {"message_id": "m" + str(len(p["text"])) + at}})
    if m == "working":
        status[p["to"]] = p.get("status", "")
        return out({"id": rid, "result": None})
    if m == "idle":
        status.pop(p["to"], None)
        return out({"id": rid, "result": None})
    if m == "send_file":
        if not os.path.isfile(p.get("path", "")):
            return out({"id": rid, "error": {"code": "not_found", "message": "no file at " + p.get("path", "")}})
        return out({"id": rid, "result": {"message_id": "f-" + os.path.basename(p["path"]) + at}})
    if m == "download":
        if p.get("attachment_id") != "m0-0":
            return out({"id": rid, "error": {"code": "not_found", "message": "attachment not found"}})
        path = os.path.join(os.environ.get("DIALOG_AGENT_DATA", "."), "downloads", "m0-0-notes.txt")
        return out({"id": rid, "result": {"path": path}})
    if m == "set_commands":
        if any(not str(c.get("command", "")).isidentifier() or not c["command"].islower() for c in p.get("commands", [])):
            return out({"id": rid, "error": {"code": "invalid_input", "message": "invalid command"}})
        return out({"id": rid, "result": None})
    if m == "set_session_title":
        if p.get("session_id") != "s1":
            return out({"id": rid, "error": {"code": "not_found", "message": "no such session"}})
        if not p.get("title", "").strip():
            return out({"id": rid, "error": {"code": "invalid_input", "message": "a title has 1 to 80 characters"}})
        return out({"id": rid, "result": None})
    if m == "ask":
        if not p.get("text", "").strip():
            return out({"id": rid, "error": {"code": "invalid_input", "message": "no question"}})
        new = "r%d" % (len(requests) + 1) + at + ("+always" if p.get("always") else "")
        requests[new] = {"state": "open", "options": [], "params": p}
        return out({"id": rid, "result": {"request_id": new}})
    if m in ("wait", "outcome", "cancel"):
        r = requests.get(p.get("request_id"))
        if r is None:
            return out({"id": rid, "error": {"code": "not_found", "message": "message not found"}})
        q = r["params"]["text"]
        if m == "cancel":
            r["state"] = "cancelled"
        elif m == "wait" and r["state"] == "open":
            if "slow" in q:
                threading.Event().wait(0.3)
            if "expire" in q:
                r["state"] = "expired"
            elif "open" not in q:
                first = (r["params"].get("options") or [{"id": "approve"}])[0]
                r["state"] = "answered"
                r["options"] = ["deny"] if "deny" in q else ["always"] if "always" in q and r["params"].get("always") else [first.get("id", "1")]
                r["text"] = "because" if r["params"].get("allow_text") else None
                out({"event": "answer", **outcome(p["request_id"])})
        return out({"id": rid, "result": outcome(p["request_id"])})
    out({"id": rid, "error": {"code": "invalid_input", "message": "unknown method " + str(m)}})


for line in sys.stdin:
    req = json.loads(line)
    if req.get("method") == "close":
        out({"id": req.get("id"), "result": None})
        break
    threading.Thread(target=handle, args=(req,), daemon=True).start()
