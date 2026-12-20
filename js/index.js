// Dialog for AI agents: an account of the program's own, structured questions to people.
// The encryption runs in the `dialog-agent` program, which this module starts and talks to
// over its standard input and output (one JSON object per line).

import { spawn } from "node:child_process";
import { EventEmitter } from "node:events";
import { resolve as resolvePath } from "node:path";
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
    approved: answered && (options.includes("approve") || options.includes("always")),
    always: answered && options.includes("always"),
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
  if (r.sessionId) params.session_id = r.sessionId;
  if (r.always) params.always = true;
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
  /** The account ids that may command the agent (empty: anyone). */
  allowed = [];
  /** Anyone may call the agent, any number of times (the `openLine` option). */
  openLine = false;

  /** Starts `dialog-agent run` and resolves once it is signed in. */
  static start(options = {}) {
    const agent = new Agent();
    return agent.#start(options).then(() => agent);
  }

  #start({ server, number, password, dataDir, binary, allowed, openLine } = {}) {
    const env = { ...process.env };
    const set = (name, value) => {
      if (value !== undefined) env[`DIALOG_AGENT_${name}`] = value;
    };
    set("SERVER", server);
    set("NUMBER", number);
    set("PASSWORD", password);
    set("DATA", dataDir);
    if (allowed !== undefined) set("ALLOWED", allowed.map((a) => String(a).trim()).join(","));
    if (openLine !== undefined) set("OPEN_LINE", openLine ? "1" : "0");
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
          this.allowed = v.allowed ?? [];
          this.openLine = v.open_line === true;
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

  /** One call of the protocol (the README). */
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

  /** The agent's profile as people see it: `{ name, status, photo }` (`photo`: whether a
   * photo is set). */
  profile() {
    return this.call("profile");
  }

  /** Changes what is named, all at once; resolves to the profile. `name`: 1 to 64
   * characters. `status`: the line under the name, at most 140 characters; "" removes it.
   * `photo`: the path of an image file or its bytes (a Buffer or Uint8Array; JPEG, PNG, WebP,
   * GIF or BMP, at most 20 MiB, cropped to a square of at most 512 x 512). `removePhoto:
   * true` removes the photo. Nothing changes when a check fails. */
  async setProfile({ name, status, photo, removePhoto = false } = {}) {
    const params = {};
    if (name !== undefined && name !== null) params.name = name;
    if (status !== undefined && status !== null) params.status = status;
    if (photo !== undefined && photo !== null && removePhoto) throw new AgentError("invalid_input", "either photo or removePhoto");
    if (photo instanceof Uint8Array) params.photo_base64 = Buffer.from(photo.buffer, photo.byteOffset, photo.byteLength).toString("base64");
    else if (photo !== undefined && photo !== null) params.photo = resolvePath(photo);
    if (removePhoto) params.remove_photo = true;
    return this.call("set_profile", params);
  }

  /** Changes the name people see (1 to 64 characters). */
  setName(name) {
    return this.setProfile({ name });
  }

  /** Sets the status, the line under the name (at most 140 characters; "" removes it). */
  setStatus(status) {
    return this.setProfile({ status });
  }

  clearStatus() {
    return this.setProfile({ status: "" });
  }

  /** Sets the profile photo from an image file's path or bytes. */
  setPhoto(photo) {
    return this.setProfile({ photo });
  }

  removePhoto() {
    return this.setProfile({ removePhoto: true });
  }

  /** Sends a text message; resolves to its id. When the person uses sessions it goes to the
   * session of their latest message; `sessionId` (from a message event) names another one. */
  async send(to, text, sessionId) {
    const params = { to, text };
    if (sessionId) params.session_id = sessionId;
    return (await this.call("send", params)).message_id;
  }

  /** Shows the person what the agent is doing ("Running npm test", at most 120 characters).
   * Their app shows it for about 8 seconds: call it again about every 5 seconds while the work
   * goes on, then `idle`. */
  async working(to, status) {
    await this.call("working", { to, status });
  }

  /** The work is done: the status goes away. */
  async idle(to) {
    await this.call("idle", { to });
  }

  /** Sends a file (pictures and videos show as such); resolves to the message id. */
  async sendFile(to, path, caption, sessionId) {
    const params = { to, path: resolvePath(path) };
    if (caption) params.caption = caption;
    if (sessionId) params.session_id = sessionId;
    return (await this.call("send_file", params)).message_id;
  }

  /** Downloads an attachment of a message (`message.attachments`) into the agent's data
   * directory; resolves to the path of the file. */
  async download(messageId, attachmentId) {
    return (await this.call("download", { message_id: messageId, attachment_id: attachmentId })).path;
  }

  /** The "/" commands the person sees in the conversation; an empty list removes them. */
  async setCommands(to, commands) {
    await this.call("set_commands", { to, commands: commands.map((c) => (Array.isArray(c) ? { command: c[0], description: c[1] ?? "" } : c)) });
  }

  /** Proposes a title (1 to 80 characters) for a session of the person's. Their app shows it
   * unless they typed a title themselves. */
  async setSessionTitle(to, sessionId, title) {
    await this.call("set_session_title", { to, session_id: sessionId, title });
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
