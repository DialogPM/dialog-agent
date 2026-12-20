#!/usr/bin/env python3
"""A stand-in for `dialog-agent run`, for the tests of the libraries: it speaks the protocol
and answers every request the way its question says ("approve", "deny", "always", "expire",
"slow")."""
import base64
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
# The open line is on unless DIALOG_AGENT_OPEN_LINE turns it off (as `Options::from_env`).
open_line = os.environ.get("DIALOG_AGENT_OPEN_LINE", "").strip().lower() not in ("0", "false", "off", "no")
out({"event": "ready", "account": {"account_id": "a1", "number": os.environ.get("DIALOG_AGENT_NUMBER", ""), "username": None, "name": "Fake"}, "allowed": allowed_ids,
     "open_line": open_line})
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
# With FAKE_AGENT_CALL set, a call rings: answered, it plays back whatever is written to it.
if os.environ.get("FAKE_AGENT_CALL"):
    out({"event": "call", "call_id": "k1", "conversation_id": "c1", "from": "u1", "from_number": "1234567812345678", "from_name": "Ana", "video": False})
status = {}
calls = {}
# The profile as `profile` / `set_profile` keep it: a photo is any file or bytes that start
# like a PNG or a JPEG.
profile = {"name": "Fake", "status": "", "photo": False}


def set_profile(p):
    if sum(1 for k in ("photo", "photo_base64") if p.get(k) is not None) + (1 if p.get("remove_photo") else 0) > 1:
        return {"code": "invalid_input", "message": "one of `photo`, `photo_base64` and `remove_photo`"}
    name = p.get("name")
    if name is not None and not (0 < len(name.strip()) <= 64):
        return {"code": "invalid_input", "message": "the name has 1 to 64 characters"}
    st = p.get("status")
    if st is not None and len(st.strip()) > 140:
        return {"code": "invalid_input", "message": "the status is longer than 140 characters"}
    head = None
    if p.get("photo") is not None:
        if not os.path.isabs(p["photo"]) or not os.path.isfile(p["photo"]):
            return {"code": "not_found", "message": "no file at " + p["photo"]}
        with open(p["photo"], "rb") as f:
            head = f.read(8)
    elif p.get("photo_base64") is not None:
        head = base64.b64decode(p["photo_base64"])[:8]
    if head is not None and not (head.startswith(b"\x89PNG") or head.startswith(b"\xff\xd8")):
        return {"code": "invalid_input", "message": "not an image"}
    if name is not None:
        profile["name"] = name.strip()
    if st is not None:
        profile["status"] = st.strip()
    if head is not None:
        profile["photo"] = True
    if p.get("remove_photo"):
        profile["photo"] = False
    return None


def outcome(rid):
    r = requests[rid]
    return {"request_id": rid, "conversation_id": "c1", "state": r["state"], "options": r["options"], "text": r.get("text"), "answered_at": 5 if r["state"] == "answered" else None}


def handle(req):
    m, p, rid = req.get("method"), req.get("params") or {}, req.get("id")
    if m == "me":
        return out({"id": rid, "result": {"number": os.environ.get("DIALOG_AGENT_NUMBER", "")}})
    if m == "profile":
        return out({"id": rid, "result": dict(profile)})
    if m == "set_profile":
        err = set_profile(p)
        return out({"id": rid, "error": err} if err else {"id": rid, "result": dict(profile)})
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
    if m in ("call_answer", "call"):
        cid = p.get("call_id") if m == "call_answer" else "k2"
        if cid not in ("k1", "k2") or cid in calls:
            return out({"id": rid, "error": {"code": "not_found", "message": "no such ringing call"}})
        if p.get("sample_rate") not in (8000, 12000, 16000, 24000, 48000):
            return out({"id": rid, "error": {"code": "invalid_input", "message": "the sample rate is one of 8000, 12000, 16000, 24000, 48000"}})
        calls[cid] = 0
        # The sound may come before the answer to the call that started it.
        if cid == "k2":
            out({"event": "call_audio", "call_id": cid, "pcm": "AQACAA=="})
        out({"id": rid, "result": {"call_id": cid, "sample_rate": p["sample_rate"]}})
        return out({"event": "call_connected", "call_id": cid})
    if m == "call_decline":
        if p.get("call_id") != "k1" or "k1" in calls:
            return out({"id": rid, "error": {"code": "not_found", "message": "no such ringing call"}})
        calls["k1"] = None
        out({"id": rid, "result": None})
        return out({"event": "call_ended", "call_id": "k1", "reason": "declined"})
    if m in ("call_audio", "call_clear", "call_queued", "call_hang_up"):
        cid = p.get("call_id")
        if calls.get(cid) is None:
            return out({"id": rid, "error": {"code": "not_found", "message": "no such call in progress"}})
        if m == "call_audio":
            calls[cid] += 20
            out({"event": "call_audio", "call_id": cid, "pcm": p["pcm"]})
        elif m == "call_clear":
            calls[cid] = 0
        queued = calls[cid]
        if m == "call_hang_up":
            calls[cid] = None
            out({"id": rid, "result": {"queued_ms": 0}})
            return out({"event": "call_ended", "call_id": cid, "reason": "hangup"})
        return out({"id": rid, "result": {"queued_ms": queued}})
    out({"id": rid, "error": {"code": "invalid_input", "message": "unknown method " + str(m)}})


for line in sys.stdin:
    req = json.loads(line)
    if req.get("method") == "close":
        out({"id": req.get("id"), "result": None})
        break
    threading.Thread(target=handle, args=(req,), daemon=True).start()
