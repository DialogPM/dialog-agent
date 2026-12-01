// Configuration from the environment. Refuses to start open to everyone or without a
// working directory. Never returns or prints the password.

import fs from "node:fs";
import path from "node:path";

export class ConfigError extends Error {
  constructor(message) {
    super(message);
    this.name = "ConfigError";
  }
}

const MODES = ["default", "acceptEdits", "plan", "dontAsk", "auto"];

/**
 * @typedef {object} Config
 * @property {string[]} allowed       accounts that may command the agent (never empty)
 * @property {string} workdir         absolute, existing directory Claude works in
 * @property {string | undefined} model
 * @property {string} permissionMode
 * @property {number} requestTimeout  seconds a permission question stays open
 * @property {string} stateDir
 * @property {"en" | "ro"} lang
 * @property {"info" | "debug" | "quiet"} logLevel
 * @property {string | undefined} executable  path to a Claude Code executable (optional)
 * @property {number} heartbeatMs
 */

/** @param {Record<string, string | undefined>} env @returns {Config} */
export function loadConfig(env = process.env) {
  const allowed = (env.DIALOG_AGENT_ALLOWED ?? "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  if (!allowed.length) {
    throw new ConfigError(
      "DIALOG_AGENT_ALLOWED is empty: set it to the account numbers, @usernames or account ids that may command Claude (comma separated). The bridge never runs open to everyone.",
    );
  }
  const rawWorkdir = (env.DIALOG_CLAUDE_WORKDIR ?? "").trim();
  if (!rawWorkdir) throw new ConfigError("DIALOG_CLAUDE_WORKDIR is not set: the directory Claude works in.");
  const workdir = path.resolve(rawWorkdir);
  let st;
  try {
    st = fs.statSync(workdir);
  } catch {
    throw new ConfigError(`DIALOG_CLAUDE_WORKDIR does not exist: ${workdir}`);
  }
  if (!st.isDirectory()) throw new ConfigError(`DIALOG_CLAUDE_WORKDIR is not a directory: ${workdir}`);

  const permissionMode = (env.DIALOG_CLAUDE_PERMISSION_MODE ?? "").trim() || "default";
  if (permissionMode === "bypassPermissions") {
    throw new ConfigError("DIALOG_CLAUDE_PERMISSION_MODE=bypassPermissions is refused: a chat-controlled Claude asks before acting.");
  }
  if (!MODES.includes(permissionMode)) {
    throw new ConfigError(`DIALOG_CLAUDE_PERMISSION_MODE must be one of ${MODES.join(", ")}`);
  }

  const timeoutRaw = (env.DIALOG_CLAUDE_REQUEST_TIMEOUT ?? "").trim();
  const requestTimeout = timeoutRaw ? Number(timeoutRaw) : 900;
  if (!Number.isFinite(requestTimeout) || requestTimeout < 10 || requestTimeout > 30 * 24 * 3600) {
    throw new ConfigError("DIALOG_CLAUDE_REQUEST_TIMEOUT is in seconds, from 10 to 2592000.");
  }

  let stateDir = (env.DIALOG_CLAUDE_STATE ?? "").trim();
  if (!stateDir) {
    const data = (env.DIALOG_AGENT_DATA ?? "").trim();
    if (!data) throw new ConfigError("Set DIALOG_AGENT_DATA (the agent's data directory) or DIALOG_CLAUDE_STATE.");
    stateDir = path.join(data, "claude-code");
  }

  const lang = (env.DIALOG_CLAUDE_LANG ?? "").trim().toLowerCase() === "ro" ? "ro" : "en";
  const lv = (env.DIALOG_CLAUDE_LOG ?? "").trim().toLowerCase();
  const logLevel = lv === "debug" || lv === "quiet" ? lv : "info";

  return {
    allowed,
    workdir,
    model: (env.DIALOG_CLAUDE_MODEL ?? "").trim() || undefined,
    permissionMode,
    requestTimeout: Math.floor(requestTimeout),
    stateDir: path.resolve(stateDir),
    lang,
    logLevel,
    executable: (env.DIALOG_CLAUDE_EXECUTABLE ?? "").trim() || undefined,
    heartbeatMs: 5000,
  };
}

/**
 * The environment Claude Code runs with: ours without the agent's settings (the password
 * above all) and the bridge's own. Claude's Bash tool sees this environment.
 */
export function claudeEnv(env = process.env) {
  /** @type {Record<string, string>} */
  const out = {};
  for (const [k, v] of Object.entries(env)) {
    if (v === undefined) continue;
    if (k.startsWith("DIALOG_AGENT_") || k.startsWith("DIALOG_CLAUDE_")) continue;
    out[k] = v;
  }
  out.CLAUDE_AGENT_SDK_CLIENT_APP = "dialogpm-claude-code/0.1.0";
  return out;
}
