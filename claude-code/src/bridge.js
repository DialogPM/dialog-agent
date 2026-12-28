// The core of the bridge: Dialog messages in, Claude turns out. It knows neither Dialog
// nor Claude directly: it gets a "chat" (the Dialog agent client) and a "runner" (one
// Claude turn at a time), so the whole logic runs in tests against fakes.

import fs from "node:fs/promises";
import { constants as FS } from "node:fs";
import path from "node:path";
import { strings, TO_CLAUDE } from "./strings.js";
import { MAX_QUESTION, MAX_REVIEW, describeInput, oneLine, reviewParts, sanitizeFileName, splitText } from "./util.js";

export const INBOX = ".dialog-inbox";

/**
 * @typedef {object} Outcome
 * @property {string} state      "open" | "answered" | "cancelled" | "expired"
 * @property {string[]} options
 * @property {boolean} [approved]
 * @property {boolean} [always]
 *
 * @typedef {object} Chat  The Dialog agent client (sdk/agent/js), or a fake.
 * @property {(event: string, fn: (payload: any) => void) => any} on
 * @property {(to: string, text: string, sessionId?: string) => Promise<unknown>} send
 * @property {(to: string, request: object) => Promise<string>} ask
 * @property {(requestId: string, timeoutSeconds?: number) => Promise<Outcome>} wait
 * @property {(requestId: string) => Promise<unknown>} cancel
 * @property {(to: string, status: string) => Promise<unknown>} working
 * @property {(to: string) => Promise<unknown>} idle
 * @property {(to: string, commands: {command: string, description: string}[]) => Promise<unknown>} setCommands
 * @property {(messageId: string, attachmentId: string) => Promise<string>} download
 * @property {string[] | null} [allowedIds]  resolved account ids, when the client reports them
 *
 * @typedef {{ allow: true } | { allow: false, message: string, interrupt?: boolean }} Decision
 *
 * @typedef {object} RunEvent
 * @property {"init" | "text" | "tool" | "thinking"} type
 * @property {string} [sessionId]
 * @property {string} [model]
 * @property {string} [text]
 * @property {string} [status]
 *
 * @typedef {object} RunResult
 * @property {boolean} ok
 * @property {string} text         the final text (ok)
 * @property {string} error        a short reason (not ok)
 * @property {string | null} sessionId
 *
 * @typedef {object} RunHandle
 * @property {() => Promise<void>} interrupt
 * @property {Promise<RunResult>} done
 *
 * @typedef {object} RunParams
 * @property {string} prompt
 * @property {string} cwd
 * @property {string} [resume]
 * @property {string} [model]
 * @property {string} permissionMode
 * @property {(tool: string, input: Record<string, unknown>, opts: { signal?: AbortSignal }) => Promise<Decision>} canUseTool
 * @property {(ev: RunEvent) => void} onEvent
 *
 * @typedef {{ run(params: RunParams): RunHandle }} Runner
 */

/** The key of a Claude conversation: one per Dialog session (or per conversation without sessions). */
export const sessionKey = (conversationId, sessionId) => `${conversationId}/${sessionId ?? ""}`;

export class Bridge {
  #chat;
  #runner;
  #config;
  #state;
  #log;
  #s;
  /** @type {Map<string, { queue: any[], turn: any }>} */
  #rt = new Map();
  #announced = new Set();
  #model = null;
  #closing = false;
  #idle = new Set();

  /**
   * @param {{ chat: Chat, runner: Runner, config: import("./config.js").Config, state: import("./state.js").State,
   *           log?: (level: string, message: string) => void }} deps
   */
  constructor({ chat, runner, config, state, log }) {
    this.#chat = chat;
    this.#runner = runner;
    this.#config = config;
    this.#state = state;
    this.#log = log ?? (() => {});
    this.#s = strings(config.lang);
  }

  start() {
    this.#chat.on("message", (m) => this.handleMessage(m).catch((e) => this.#log("error", `message: ${e.message}`)));
    this.#chat.on("stop", (e) => this.handleStop(e).catch((err) => this.#log("error", `stop: ${err.message}`)));
    return this;
  }

  /** Resolves once nothing is running (tests). */
  whenIdle() {
    if (![...this.#rt.values()].some((r) => r.turn || r.queue.length)) return Promise.resolve();
    return new Promise((resolve) => this.#idle.add(resolve));
  }

  async handleMessage(m) {
    if (this.#closing || !m || !m.conversation_id) return;
    const allowed = this.#chat.allowedIds;
    if (Array.isArray(allowed) && allowed.length && !allowed.includes(m.from)) {
      this.#log("info", "ignored a message from an account outside the allow list");
      return;
    }
    const conv = m.conversation_id;
    const sid = m.session_id ?? null;
    const key = sessionKey(conv, sid);
    this.#log("info", `message in ${short(conv)}${sid ? ` session ${short(sid)}` : ""}${m.attachments?.length ? ` with ${m.attachments.length} attachment(s)` : ""}`);
    await this.#announce(conv);
    if (m.session_new && sid && !this.#rt.get(key)?.turn) this.#state.reset(key);

    const text = typeof m.text === "string" ? m.text.trim() : "";
    const command = /^\/([a-z_]+)(?:@\S+)?(?:\s|$)/.exec(text)?.[1];
    if (command === "stop") return this.#stop(conv, sid, true);
    if (command === "status") return this.#say(conv, sid, this.#status(key));
    if (command === "cwd") return this.#say(conv, sid, this.#s.cwd(this.#config.workdir));
    if (command === "new") {
      if (sid) return this.#say(conv, sid, this.#s.newHint);
      await this.#stop(conv, sid, false);
      this.#state.reset(key);
      return this.#say(conv, sid, this.#s.newReset);
    }

    const attachments = Array.isArray(m.attachments) ? m.attachments : [];
    if (!text && !attachments.length) return;
    const job = { m, conv, sid, key, prompt: this.#buildPrompt(m, text, attachments) };
    job.prompt.catch(() => {});
    const rt = this.#runtime(key);
    if (rt.turn) {
      rt.queue.push(job);
      await this.#say(conv, sid, this.#s.queued);
      return;
    }
    this.#runTurn(job);
  }

  async handleStop(e) {
    if (!e?.conversation_id) return;
    const allowed = this.#chat.allowedIds;
    if (Array.isArray(allowed) && allowed.length && e.from && !allowed.includes(e.from)) return;
    await this.#stop(e.conversation_id, e.session_id ?? undefined, true);
  }

  /** Stops every turn (shutdown); no messages to the person. */
  async close() {
    this.#closing = true;
    const convs = new Set([...this.#rt.keys()].map((k) => k.slice(0, k.lastIndexOf("/"))));
    for (const c of convs) await this.#stop(c, undefined, false);
    await Promise.race([this.whenIdle(), new Promise((r) => setTimeout(r, 15000).unref?.())]);
  }

  // --- commands -------------------------------------------------------------------------

  async #announce(conv) {
    if (this.#announced.has(conv)) return;
    this.#announced.add(conv);
    const c = this.#s.commands;
    try {
      await this.#chat.setCommands(conv, [
        { command: "stop", description: c.stop },
        { command: "new", description: c.new },
        { command: "status", description: c.status },
        { command: "cwd", description: c.cwd },
      ]);
    } catch (e) {
      this.#log("warn", `set_commands failed: ${e.code ?? e.message}`);
    }
  }

  #status(key) {
    const rt = this.#rt.get(key);
    const entry = this.#state.get(key);
    return this.#s.status({
      cwd: this.#config.workdir,
      model: this.#config.model ?? this.#model ?? this.#s.defaultModel,
      mode: this.#config.permissionMode,
      session: entry.claude ?? this.#s.none,
      running: Boolean(rt?.turn),
      queued: rt?.queue.length ?? 0,
    });
  }

  /** Stops the turn of one session (sessionId given, null meaning "no sessions") or of all
   * sessions of the conversation (undefined), drops what was queued, withdraws open questions. */
  async #stop(conv, sessionId, reply) {
    const keys =
      sessionId !== undefined ? [sessionKey(conv, sessionId)] : [...this.#rt.keys()].filter((k) => k.startsWith(`${conv}/`));
    let any = false;
    for (const key of keys) {
      const rt = this.#rt.get(key);
      if (!rt) continue;
      if (rt.queue.length) any = true;
      rt.queue = [];
      const turn = rt.turn;
      if (!turn || turn.stopped) continue;
      any = true;
      turn.stopped = true;
      for (const id of turn.requests) this.#chat.cancel(id).catch(() => {});
      if (turn.handle) turn.handle.interrupt().catch((e) => this.#log("warn", `interrupt failed: ${e.message}`));
    }
    this.#log("info", `stop in ${short(conv)}: ${any ? "stopped" : "nothing running"}`);
    if (reply) await this.#say(conv, sessionId ?? null, any ? this.#s.stopped : this.#s.nothingToStop);
  }

  // --- turns ----------------------------------------------------------------------------

  #runtime(key) {
    let rt = this.#rt.get(key);
    if (!rt) {
      rt = { queue: [], turn: null };
      this.#rt.set(key, rt);
    }
    return rt;
  }

  async #runTurn(job) {
    const { conv, sid, key } = job;
    const rt = this.#runtime(key);
    const s = this.#s;
    const turn = { stopped: false, handle: null, requests: new Set(), status: s.thinking, out: Promise.resolve() };
    rt.turn = turn;
    const beat = () => {
      if (!turn.stopped) this.#chat.working(conv, oneLine(turn.status)).catch(() => {});
    };
    const send = (text) => {
      turn.out = turn.out.then(() => this.#sendText(conv, sid, text));
      return turn.out;
    };
    beat();
    const timer = setInterval(beat, this.#config.heartbeatMs);
    let pending = null;
    this.#log("info", `turn started in ${short(conv)}${sid ? ` session ${short(sid)}` : ""}`);
    try {
      const prompt = await job.prompt;
      if (turn.stopped) return;
      const entry = this.#state.get(key);
      turn.handle = this.#runner.run({
        prompt,
        cwd: this.#config.workdir,
        resume: entry.claude ?? undefined,
        model: this.#config.model,
        permissionMode: this.#config.permissionMode,
        canUseTool: (tool, input, opts) => this.#permission(job, turn, tool, input, opts ?? {}),
        onEvent: (ev) => {
          if (ev.type === "init") {
            if (ev.sessionId) this.#state.setClaude(key, ev.sessionId);
            if (ev.model) this.#model = ev.model;
          } else if (ev.type === "text" && ev.text?.trim()) {
            if (pending) send(pending);
            pending = ev.text;
          } else if (ev.type === "tool" && ev.status) {
            turn.status = ev.status;
            this.#log("debug", `tool: ${ev.status.split(":")[0]}`);
            beat();
          } else if (ev.type === "thinking") {
            if (turn.status !== s.thinking) {
              turn.status = s.thinking;
              beat();
            }
          }
        },
      });
      if (turn.stopped) turn.handle.interrupt().catch(() => {});
      const r = await turn.handle.done;
      if (r.sessionId) this.#state.setClaude(key, r.sessionId);
      if (turn.stopped) return;
      if (r.ok) {
        const final = r.text?.trim() ? r.text : pending;
        if (pending && pending.trim() !== final?.trim()) send(pending);
        if (final?.trim()) send(final);
      } else {
        if (pending) send(pending);
        send(s.error(oneLine(r.error || "unknown", 300)));
      }
    } catch (e) {
      this.#log("error", `turn failed: ${e.message}`);
      if (!turn.stopped) send(s.error(oneLine(e.message, 300)));
    } finally {
      clearInterval(timer);
      await turn.out.catch(() => {});
      rt.turn = null;
      this.#log("info", `turn ended in ${short(conv)}`);
      const next = rt.queue.shift();
      if (next && !this.#closing) {
        this.#runTurn(next);
      } else {
        if (![...this.#rt.entries()].some(([k, r]) => k.startsWith(`${conv}/`) && r.turn)) {
          await this.#chat.idle(conv).catch(() => {});
        }
        if (![...this.#rt.values()].some((r) => r.turn || r.queue.length)) {
          for (const f of this.#idle) f();
          this.#idle.clear();
        }
      }
    }
  }

  /** @returns {Promise<Decision>} */
  async #permission(job, turn, tool, input, opts) {
    const { conv, sid, key } = job;
    if (turn.stopped || opts.signal?.aborted) return { allow: false, message: TO_CLAUDE.cancelled, interrupt: true };
    if (this.#state.get(key).always.includes(tool)) {
      this.#log("info", `allowed ${tool} (always approved in this session)`);
      return { allow: true };
    }
    const head = this.#s.ask(tool);
    // The person approves only what they can read in full: in the question when it fits, else
    // in messages right before it, else not at all.
    const full = describeInput(tool, input);
    if (full.length > MAX_REVIEW) {
      this.#log("info", `refused ${tool}: its input is too long to review`);
      await this.#say(conv, sid, this.#s.tooLong(tool, full.length));
      return { allow: false, message: TO_CLAUDE.tooLong(full.length, MAX_REVIEW) };
    }
    let text = `${head}\n\n${full}`.trim();
    /** @type {string[]} */
    let parts = [];
    if (text.length > MAX_QUESTION) {
      parts = reviewParts(full);
      text = `${head}\n\n${this.#s.inputAbove(full.length, parts.length)}`;
    }
    // A long input is approved once, never for every later use.
    const always = parts.length === 0;
    const gone = () => turn.stopped || opts.signal?.aborted;
    const before = turn.status;
    turn.status = oneLine(`${this.#s.waiting}: ${tool}`);
    this.#chat.working(conv, turn.status).catch(() => {});
    let id;
    try {
      /** @type {Record<string, unknown>} */
      const request = { text, kind: "confirm", always, expiresIn: this.#config.requestTimeout };
      if (sid) request.sessionId = sid;
      // In the turn's order of sending, so that nothing of another tool call comes between the
      // input and its question. A part that cannot be sent means no question.
      const asked = turn.out.then(async () => {
        for (const [i, part] of parts.entries()) {
          if (gone()) return null;
          await this.#chat.send(conv, `${this.#s.fullInput(tool, i + 1, parts.length)}\n${part}`, sid ?? undefined);
        }
        return gone() ? null : this.#chat.ask(conv, request);
      });
      turn.out = asked.catch(() => {});
      id = await asked;
    } catch (e) {
      this.#log("warn", `ask failed: ${e.code ?? e.message}`);
      turn.status = before;
      return { allow: false, message: `The permission question could not be sent (${e.code ?? "error"}).` };
    }
    if (id === null || gone()) {
      // Stopped while the question was on its way.
      if (id !== null) this.#chat.cancel(id).catch(() => {});
      turn.status = before;
      return { allow: false, message: TO_CLAUDE.cancelled, interrupt: true };
    }
    turn.requests.add(id);
    const abort = () => this.#chat.cancel(id).catch(() => {});
    opts.signal?.addEventListener?.("abort", abort, { once: true });
    let outcome;
    try {
      // The request expires on its own; the extra minute only guards against a lost answer.
      outcome = await this.#chat.wait(id, this.#config.requestTimeout + 60);
      if (outcome.state === "open") {
        await this.#chat.cancel(id).catch(() => {});
        outcome = { ...outcome, state: "expired", options: [] };
      }
    } catch (e) {
      outcome = { state: "cancelled", options: [] };
      this.#log("warn", `wait failed: ${e.code ?? e.message}`);
    } finally {
      turn.requests.delete(id);
      opts.signal?.removeEventListener?.("abort", abort);
      turn.status = before;
    }
    const options = outcome.options ?? [];
    const answered = outcome.state === "answered";
    this.#log("info", `permission ${tool}: ${answered ? options.join(",") : outcome.state}`);
    if (always && answered && (outcome.always === true || options.includes("always"))) {
      this.#state.addAlways(key, tool);
      return { allow: true };
    }
    if (answered && (outcome.approved === true || options.includes("approve"))) return { allow: true };
    if (outcome.state === "expired") {
      if (!turn.stopped) await this.#say(conv, sid, this.#s.expired);
      return { allow: false, message: TO_CLAUDE.expired };
    }
    if (outcome.state === "cancelled" || turn.stopped) return { allow: false, message: TO_CLAUDE.cancelled, interrupt: true };
    return { allow: false, message: TO_CLAUDE.denied };
  }

  // --- attachments ----------------------------------------------------------------------

  async #buildPrompt(m, text, attachments) {
    if (!attachments.length) return text;
    const saved = [];
    let failed = false;
    for (const a of attachments) {
      try {
        const src = await this.#chat.download(m.message_id, a.id);
        saved.push(`- ${await this.#saveToInbox(src, a.file_name)}${a.mime ? ` (${a.mime})` : ""}`);
      } catch (e) {
        failed = true;
        this.#log("warn", `attachment download failed: ${e.code ?? e.message}`);
      }
    }
    if (failed) await this.#say(m.conversation_id, m.session_id ?? null, this.#s.attachmentFailed);
    if (!saved.length) return text;
    const list = `The user sent ${saved.length === 1 ? "this file" : "these files"}:\n${saved.join("\n")}`;
    return text ? `${text}\n\n${list}` : list;
  }

  /** Copies a downloaded file into <workdir>/.dialog-inbox/ under a sanitized, unique name. */
  async #saveToInbox(src, fileName) {
    const inbox = path.join(this.#config.workdir, INBOX);
    await fs.mkdir(inbox, { recursive: true, mode: 0o700 });
    const safe = sanitizeFileName(fileName);
    const ext = path.extname(safe);
    const stem = safe.slice(0, safe.length - ext.length) || "file";
    for (let n = 1; n < 1000; n++) {
      const dest = path.join(inbox, n === 1 ? safe : `${stem}-${n}${ext}`);
      if (path.dirname(dest) !== inbox) throw new Error("unsafe file name");
      try {
        await fs.copyFile(src, dest, FS.COPYFILE_EXCL);
        return dest;
      } catch (e) {
        if (e.code !== "EEXIST") throw e;
      }
    }
    throw new Error("too many files with the same name");
  }

  // --- sending --------------------------------------------------------------------------

  async #sendText(conv, sid, text) {
    for (const part of splitText(text)) {
      try {
        await this.#chat.send(conv, part, sid ?? undefined);
      } catch (e) {
        this.#log("warn", `send failed: ${e.code ?? e.message}`);
      }
    }
  }

  #say(conv, sid, text) {
    return this.#sendText(conv, sid, text);
  }
}

const short = (id) => String(id).slice(0, 8);
