// Dialog for AI agents: an account of the program's own, structured questions to people.
// The encryption runs in the `dialog-agent` program, which this module starts and talks to
// over its standard input and output (one JSON object per line).

import { spawn } from "node:child_process";
import { EventEmitter } from "node:events";
import { createInterface } from "node:readline";

/** A call failed. `code` is stable: invalid_input, not_found, invalid_password, network... */
export class AgentError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.name = "AgentError";
    this.code = code;
  }
}

function outcomeOf(v) {
  const answered = v.state === "answered";
  const options = v.options ?? [];
  return {
    requestId: v.request_id,
    conversationId: v.conversation_id,
    state: v.state,
    options,
    text: v.text ?? null,
    answeredAt: v.answered_at ?? null,
    answered,
    approved: answered && options.includes("approve"),
    choice: answered && options.length === 1 ? options[0] : null,
  };
}

function requestParams(to, request) {
  const r = typeof request === "string" ? { text: request } : request;
  let options = (r.options ?? []).map((o) => (typeof o === "string" ? { label: o } : o));
  const kind = r.kind ?? (options.length ? "single" : "confirm");
  if (kind === "confirm" && (r.approve || r.deny)) {
    options = [
      { id: "approve", label: r.approve ?? "" },
      { id: "deny", label: r.deny ?? "" },
    ];
  }
  const params = { to, text: r.text, kind, options, allow_text: Boolean(r.allowText) };
  if (r.expiresIn) params.expires_in = Math.floor(r.expiresIn);
  return params;
}

export class Agent extends EventEmitter {
  #proc;
  #nextId = 0;
  #waiting = new Map();
  #closed = false;
  #done;
  #backlog = [];

  constructor() {
    super();
    this.on("newListener", (name) => {
      if (!this.#backlog.some(([e]) => e === name)) return;
      queueMicrotask(() => {
        const mine = this.#backlog.filter(([e]) => e === name);
        this.#backlog = this.#backlog.filter(([e]) => e !== name);
        for (const [e, payload] of mine) this.emit(e, payload);
      });
    });
  }
  /** The agent's own account: { account_id, number, username, name }. */
  account = {};

  /** Starts `dialog-agent run` and resolves once it is signed in. */
  static start(options = {}) {
    const agent = new Agent();
    return agent.#start(options).then(() => agent);
  }

  #start({ server, number, password, dataDir, binary } = {}) {
    const env = { ...process.env };
    const set = (name, value) => {
      if (value !== undefined) env[`DIALOG_AGENT_${name}`] = value;
    };
    set("SERVER", server);
    set("NUMBER", number);
    set("PASSWORD", password);
    set("DATA", dataDir);
    const command = binary ?? env.DIALOG_AGENT_BIN ?? "dialog-agent";
    const [program, ...args] = Array.isArray(command) ? command : [command];
    // The password travels in the environment of the child only, never as an argument.
    this.#proc = spawn(program, [...args, "run"], { env, stdio: ["pipe", "pipe", "inherit"] });
    this.#proc.stdin.on("error", () => {});
    return new Promise((resolve, reject) => {
      let started = false;
      const lines = createInterface({ input: this.#proc.stdout });
      lines.on("line", (line) => {
        let v;
        try {
          v = JSON.parse(line);
        } catch {
          return;
        }
        if (!started) {
          started = true;
          if (v.event === "error") {
            reject(new AgentError(v.error?.code ?? "internal", v.error?.message ?? ""));
            return;
          }
          this.account = v.account ?? {};
          resolve();
          return;
        }
        if (v.event) {
          const { event, ...rest } = v;
          this.#deliver(event, event === "answer" ? outcomeOf(rest) : rest);
          return;
        }
        const waiter = this.#waiting.get(v.id);
        if (!waiter) return;
        this.#waiting.delete(v.id);
        if (v.error) waiter.reject(new AgentError(v.error.code ?? "internal", v.error.message ?? ""));
        else waiter.resolve(v.result);
      });
      this.#proc.on("error", (e) => reject(new AgentError("network", `cannot start dialog-agent: ${e.message}`)));
      this.#done = new Promise((done) => {
        this.#proc.on("close", () => {
          this.#closed = true;
          if (!started) reject(new AgentError("not_logged_in", "dialog-agent stopped before it was ready"));
          for (const w of this.#waiting.values()) w.reject(new AgentError("network", "dialog-agent stopped"));
          this.#waiting.clear();
          this.emit("close");
          done();
        });
      });
    });
  }

  // What arrives before anyone listens (messages that waited on the server come right after
  // sign-in) is kept and handed to the first listener of that event.
  #deliver(event, payload) {
    if (this.listenerCount(event) > 0) this.emit(event, payload);
    else if (this.#backlog.length < 1000) this.#backlog.push([event, payload]);
  }

  /** One call of the protocol (the README of the repository). */
  call(method, params = {}) {
    if (this.#closed) return Promise.reject(new AgentError("network", "the agent is closed"));
    const id = ++this.#nextId;
    return new Promise((resolve, reject) => {
      this.#waiting.set(id, { resolve, reject });
      this.#proc.stdin.write(`${JSON.stringify({ id, method, params })}\n`);
    });
  }

  me() {
    return this.call("me");
  }

  /** Sends a text message; resolves to its id. */
  async send(to, text) {
    return (await this.call("send", { to, text })).message_id;
  }

  /** Sends a structured question; resolves to the request id. */
  async ask(to, request) {
    return (await this.call("ask", requestParams(to, request))).request_id;
  }

  /** Resolves when the request is answered, cancelled or expired; with a timeout (seconds)
   * it may resolve still "open". */
  async wait(requestId, timeoutSeconds) {
    const params = { request_id: requestId };
    if (timeoutSeconds !== undefined) params.timeout = timeoutSeconds;
    return outcomeOf(await this.call("wait", params));
  }

  async askAndWait(to, request) {
    return this.wait(await this.ask(to, request));
  }

  async outcome(requestId) {
    return outcomeOf(await this.call("outcome", { request_id: requestId }));
  }

  /** Withdraws a request that is still open. */
  async cancel(requestId) {
    return outcomeOf(await this.call("cancel", { request_id: requestId }));
  }

  async close() {
    if (!this.#closed) {
      this.#closed = true;
      this.#proc.stdin.end(`${JSON.stringify({ id: 0, method: "close" })}\n`);
    }
    await this.#done;
  }
}
