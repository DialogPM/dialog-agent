// Fakes for the two interfaces of the bridge: the Dialog "chat" and the Claude "runner".
import { EventEmitter } from "node:events";

export class FakeChat extends EventEmitter {
  calls = [];
  requests = new Map();
  #next = 0;
  /** What the person answers, in order: "approve" | "always" | "deny" | "expire" | "hold". */
  answers = [];
  allowedIds = null;
  downloads = new Map();

  #record(name, ...args) {
    this.calls.push([name, ...args]);
  }
  sent(to) {
    return this.calls.filter((c) => c[0] === "send" && (!to || c[1] === to)).map((c) => c[2]);
  }
  of(name) {
    return this.calls.filter((c) => c[0] === name);
  }
  async send(to, text, sessionId) {
    this.#record("send", to, text, sessionId);
    return `m${this.calls.length}`;
  }
  async ask(to, request) {
    const id = `r${++this.#next}`;
    this.#record("ask", to, request);
    let resolve;
    const outcome = new Promise((r) => (resolve = r));
    this.requests.set(id, { request, resolve, outcome, answer: this.answers.shift() ?? "hold" });
    const r = this.requests.get(id);
    const done = (state, options = []) =>
      resolve({ requestId: id, state, options, approved: state === "answered" && (options.includes("approve") || options.includes("always")), always: options.includes("always") });
    r.done = done;
    if (r.answer === "approve" || r.answer === "deny" || r.answer === "always") queueMicrotask(() => done("answered", [r.answer]));
    else if (r.answer === "expire") queueMicrotask(() => done("expired"));
    return id;
  }
  async wait(id) {
    this.#record("wait", id);
    return this.requests.get(id).outcome;
  }
  async cancel(id) {
    this.#record("cancel", id);
    this.requests.get(id)?.done("cancelled");
    return {};
  }
  async working(to, status) {
    this.#record("working", to, status);
  }
  async idle(to) {
    this.#record("idle", to);
  }
  async setCommands(to, commands) {
    this.#record("setCommands", to, commands);
  }
  async download(messageId, attachmentId) {
    this.#record("download", messageId, attachmentId);
    const p = this.downloads.get(attachmentId);
    if (!p) throw Object.assign(new Error("not found"), { code: "not_found" });
    return p;
  }
}

/** A runner whose turns the test drives: `await runner.next()` gives the next turn. */
export class FakeRunner {
  runs = [];
  #waiters = [];
  run(params) {
    let resolve;
    const done = new Promise((r) => (resolve = r));
    const turn = {
      params,
      interrupted: false,
      emit: (ev) => params.onEvent(ev),
      finish: (r) => resolve({ ok: true, text: "", error: "", sessionId: null, ...r }),
      ask: (tool, input = {}) => params.canUseTool(tool, input, {}),
    };
    this.runs.push(turn);
    const w = this.#waiters.shift();
    if (w) w(turn);
    return {
      done,
      interrupt: async () => {
        turn.interrupted = true;
        resolve({ ok: false, text: "", error: "interrupted", sessionId: null });
      },
    };
  }
  next() {
    const ready = this.runs[this.#taken ?? 0];
    if (ready) {
      this.#taken = (this.#taken ?? 0) + 1;
      return Promise.resolve(ready);
    }
    return new Promise((r) =>
      this.#waiters.push((t) => {
        this.#taken = (this.#taken ?? 0) + 1;
        r(t);
      }),
    );
  }
  #taken = 0;
}

export const tick = (ms = 0) => new Promise((r) => setTimeout(r, ms));

export function message(text, extra = {}) {
  return { message_id: `msg${Math.random()}`, conversation_id: "c1", from: "u1", from_name: "Ana", text, kind: "text", sent_at: 1, session_id: null, session_title: null, session_new: false, ...extra };
}
