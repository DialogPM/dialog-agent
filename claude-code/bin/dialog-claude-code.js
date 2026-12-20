#!/usr/bin/env node
// dialog-claude-code: control Claude Code from a Dialog chat. Wires the real Dialog agent
// client (dialogpm-agent) and the real Claude Agent SDK into the bridge (src/bridge.js).

import { Agent } from "dialogpm-agent";
import { Bridge } from "../src/bridge.js";
import { ConfigError, claudeEnv, loadConfig } from "../src/config.js";
import { createRunner } from "../src/runner.js";
import { State } from "../src/state.js";

let config;
try {
  config = loadConfig(process.env);
} catch (e) {
  if (!(e instanceof ConfigError)) throw e;
  process.stderr.write(`dialog-claude-code: ${e.message}\n`);
  process.exit(2);
}

const LEVELS = { quiet: 0, info: 1, debug: 2 };
const log = (level, message) => {
  const need = level === "debug" ? 2 : level === "info" ? 1 : 0;
  if (need > LEVELS[config.logLevel] && level !== "error" && level !== "warn") return;
  process.stderr.write(`${new Date().toISOString()} ${level} ${message}\n`);
};

/** The Dialog client as the bridge sees it; calls the contract's stdio methods directly
 * where this version of the Node client has no method for them yet. */
function chatOf(agent) {
  const has = (name) => typeof agent[name] === "function";
  return {
    on: (event, fn) => agent.on(event, fn),
    send: (to, text, sessionId) => agent.send(to, text, sessionId),
    ask: (to, request) => agent.ask(to, request),
    wait: (id, timeout) => agent.wait(id, timeout),
    cancel: (id) => agent.cancel(id),
    working: (to, status) => (has("working") ? agent.working(to, status) : agent.call("working", { to, status })),
    idle: (to) => (has("idle") ? agent.idle(to) : agent.call("idle", { to })),
    setCommands: (to, commands) =>
      has("setCommands") ? agent.setCommands(to, commands) : agent.call("set_commands", { to, commands }),
    download: async (messageId, attachmentId) => {
      if (has("download")) return agent.download(messageId, attachmentId);
      const r = await agent.call("download", { message_id: messageId, attachment_id: attachmentId });
      return typeof r === "string" ? r : r.path;
    },
    get allowedIds() {
      return Array.isArray(agent.allowed) ? agent.allowed : null;
    },
  };
}

// Claude Code gets our environment without DIALOG_AGENT_* / DIALOG_CLAUDE_* (the password).
const env = claudeEnv(process.env);
// Claude takes no calls: nobody outside the allow list should ring this account endlessly
// (dialog-agent's open line; strangers' calls then follow the apps' rule).
const agent = await Agent.start({ allowed: config.allowed, openLine: false }).catch((e) => {
  process.stderr.write(`dialog-claude-code: cannot start dialog-agent: ${e.code ?? ""} ${e.message}\n`);
  process.exit(1);
});
// The child already has it; nothing in this process needs the password any more.
delete process.env.DIALOG_AGENT_PASSWORD;
// dialog-agent reports the resolved allow list when it is ready; empty means it would let
// everyone in (an older dialog-agent, or names that did not resolve): refuse.
if (!Array.isArray(agent.allowed) || agent.allowed.length === 0) {
  process.stderr.write(
    "dialog-claude-code: dialog-agent did not confirm an allow list (an older dialog-agent, or DIALOG_AGENT_ALLOWED named no existing account); not starting open to everyone.\n",
  );
  await agent.close().catch(() => {});
  process.exit(2);
}

const bridge = new Bridge({
  chat: chatOf(agent),
  runner: createRunner({ env, executable: config.executable, log }),
  config,
  state: new State(config.stateDir),
  log,
}).start();
log("info", `ready as ${agent.account?.username ? `@${agent.account.username}` : "the agent's account"}; working directory ${config.workdir}`);

let closing = false;
async function shutdown(code) {
  if (closing) return;
  closing = true;
  log("info", "shutting down");
  await bridge.close().catch(() => {});
  await agent.close().catch(() => {});
  process.exit(code);
}
process.on("SIGINT", () => shutdown(0));
process.on("SIGTERM", () => shutdown(0));
agent.on("close", () => {
  if (!closing) {
    log("error", "dialog-agent stopped");
    shutdown(1);
  }
});
agent.on("signed_out", () => {
  log("error", "the agent's account was signed out");
  shutdown(1);
});
