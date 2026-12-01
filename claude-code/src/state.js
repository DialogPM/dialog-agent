// Which Claude conversation belongs to which Dialog session, and the tools the person
// chose "Always approve" for in it. A JSON file in the state directory, written
// atomically (temporary file + rename), readable only by its owner.

import fs from "node:fs";
import path from "node:path";

/** @typedef {{ claude: string | null, always: string[], updated: number }} Entry */

export class State {
  /** @type {Record<string, Entry>} */
  #sessions = {};
  #file;

  /** @param {string | null} dir  null keeps the state in memory only (tests). */
  constructor(dir) {
    this.#file = dir ? path.join(dir, "sessions.json") : null;
    if (!this.#file) return;
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
    try {
      const v = JSON.parse(fs.readFileSync(this.#file, "utf8"));
      if (v && typeof v.sessions === "object") this.#sessions = v.sessions;
    } catch (e) {
      if (e.code !== "ENOENT") throw new Error(`cannot read ${this.#file}: ${e.message}`);
    }
  }

  get file() {
    return this.#file;
  }

  /** @returns {Entry} */
  get(key) {
    const e = this.#sessions[key];
    return { claude: e?.claude ?? null, always: [...(e?.always ?? [])], updated: e?.updated ?? 0 };
  }

  setClaude(key, claudeSessionId) {
    const e = this.get(key);
    if (e.claude === claudeSessionId) return;
    this.#sessions[key] = { ...e, claude: claudeSessionId, updated: Date.now() };
    this.#save();
  }

  addAlways(key, tool) {
    const e = this.get(key);
    if (e.always.includes(tool)) return;
    this.#sessions[key] = { ...e, always: [...e.always, tool], updated: Date.now() };
    this.#save();
  }

  /** Forgets the Claude conversation and the remembered approvals of a Dialog session. */
  reset(key) {
    if (!(key in this.#sessions)) return;
    delete this.#sessions[key];
    this.#save();
  }

  #save() {
    if (!this.#file) return;
    const tmp = `${this.#file}.${process.pid}.tmp`;
    fs.writeFileSync(tmp, JSON.stringify({ version: 1, sessions: this.#sessions }, null, 1), { mode: 0o600 });
    fs.renameSync(tmp, this.#file);
  }
}
