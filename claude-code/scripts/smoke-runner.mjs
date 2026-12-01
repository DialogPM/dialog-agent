// One real Claude turn through the runner, without Dialog: proves the wrapper matches the
// installed Agent SDK's message shapes. Not part of `npm test` (it calls Claude).
//   node scripts/smoke-runner.mjs
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createRunner } from "../src/runner.js";
import { claudeEnv } from "../src/config.js";

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "dialog-claude-smoke-"));
const events = [];
const asked = [];
const runner = createRunner({
  env: claudeEnv(process.env),
  executable: process.env.DIALOG_CLAUDE_EXECUTABLE || undefined,
  log: (level, m) => level !== "debug" && console.error(`[${level}] ${m}`),
});
const handle = runner.run({
  prompt: "Reply with exactly: ok",
  cwd: dir,
  permissionMode: "default",
  canUseTool: async (tool) => {
    asked.push(tool);
    return { allow: false, message: "Denied by the smoke test." };
  },
  onEvent: (ev) => events.push(ev),
});
const result = await handle.done;
console.log("events:", JSON.stringify(events));
console.log("permission requests:", JSON.stringify(asked));
console.log("ok:", result.ok);
console.log("text:", JSON.stringify(result.text));
console.log("error:", JSON.stringify(result.error));
console.log("session id:", result.sessionId);
fs.rmSync(dir, { recursive: true, force: true });
process.exit(result.ok ? 0 : 1);
