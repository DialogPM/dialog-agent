#!/usr/bin/env python3
"""A stand-in for `dialog-agent run`, for the tests of the libraries: it speaks the protocol
and answers every request the way its question says ("approve", "deny", "expire", "slow")."""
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


out({"event": "ready", "account": {"account_id": "a1", "number": os.environ.get("DIALOG_AGENT_NUMBER", ""), "username": None, "name": "Fake"}})
out({"event": "message", "message_id": "m0", "conversation_id": "c1", "from": "u1", "from_name": "Ana", "text": "hello", "kind": "text", "sent_at": 1})


def outcome(rid):
    r = requests[rid]
    return {"request_id": rid, "conversation_id": "c1", "state": r["state"], "options": r["options"], "text": r.get("text"), "answered_at": 5 if r["state"] == "answered" else None}


def handle(req):
    m, p, rid = req.get("method"), req.get("params") or {}, req.get("id")
    if m == "me":
        return out({"id": rid, "result": {"number": os.environ.get("DIALOG_AGENT_NUMBER", "")}})
    if m == "send":
        return out({"id": rid, "result": {"message_id": "m" + str(len(p["text"]))}})
    if m == "ask":
        if not p.get("text", "").strip():
            return out({"id": rid, "error": {"code": "invalid_input", "message": "no question"}})
        new = "r%d" % (len(requests) + 1)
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
                r["options"] = ["deny"] if "deny" in q else [first.get("id", "1")]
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
