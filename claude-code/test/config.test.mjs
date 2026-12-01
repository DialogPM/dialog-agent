import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { ConfigError, claudeEnv, loadConfig } from "../src/config.js";
import { normalize, summarize } from "../src/runner.js";
import { STRINGS } from "../src/strings.js";
import { describeInput, sanitizeFileName, splitText, toolStatus } from "../src/util.js";

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "cfg-"));
const base = { DIALOG_AGENT_ALLOWED: "@ana, 1234567890123456", DIALOG_CLAUDE_WORKDIR: dir, DIALOG_AGENT_DATA: "/tmp/agent-data" };

test("refuses to start without DIALOG_AGENT_ALLOWED or DIALOG_CLAUDE_WORKDIR", () => {
  assert.throws(() => loadConfig({ ...base, DIALOG_AGENT_ALLOWED: "" }), (e) => e instanceof ConfigError && /ALLOWED/.test(e.message));
  assert.throws(() => loadConfig({ ...base, DIALOG_AGENT_ALLOWED: " , " }), ConfigError);
  assert.throws(() => loadConfig({ ...base, DIALOG_AGENT_ALLOWED: undefined }), ConfigError);
  assert.throws(() => loadConfig({ ...base, DIALOG_CLAUDE_WORKDIR: "" }), (e) => /WORKDIR/.test(e.message));
  assert.throws(() => loadConfig({ ...base, DIALOG_CLAUDE_WORKDIR: path.join(dir, "nope") }), ConfigError);
  assert.throws(() => loadConfig({ ...base, DIALOG_CLAUDE_PERMISSION_MODE: "bypassPermissions" }), ConfigError);
  assert.throws(() => loadConfig({ ...base, DIALOG_CLAUDE_REQUEST_TIMEOUT: "abc" }), ConfigError);
});

test("defaults", () => {
  const c = loadConfig(base);
  assert.deepEqual(c.allowed, ["@ana", "1234567890123456"]);
  assert.equal(c.workdir, dir);
  assert.equal(c.permissionMode, "default");
  assert.equal(c.requestTimeout, 900);
  assert.equal(c.stateDir, path.resolve("/tmp/agent-data/claude-code"));
  assert.equal(c.lang, "en");
  assert.equal(c.model, undefined);
  assert.equal(loadConfig({ ...base, DIALOG_CLAUDE_LANG: "ro", DIALOG_CLAUDE_MODEL: "x", DIALOG_CLAUDE_REQUEST_TIMEOUT: "60" }).lang, "ro");
});

test("Claude's environment has no DIALOG_AGENT_* or DIALOG_CLAUDE_* variable", () => {
  const env = claudeEnv({ PATH: "/bin", HOME: "/h", DIALOG_AGENT_PASSWORD: "secret", DIALOG_AGENT_NUMBER: "1", DIALOG_CLAUDE_WORKDIR: "/w" });
  assert.equal(env.PATH, "/bin");
  assert.ok(!Object.keys(env).some((k) => k.startsWith("DIALOG_")));
  assert.ok(!JSON.stringify(env).includes("secret"));
});

test("both string tables have the same keys", () => {
  const keys = (o) => Object.keys(o).sort();
  assert.deepEqual(keys(STRINGS.ro), keys(STRINGS.en));
  assert.deepEqual(keys(STRINGS.ro.commands), keys(STRINGS.en.commands));
});

test("file names from senders never become paths", () => {
  assert.equal(sanitizeFileName("../../etc/passwd"), "passwd");
  assert.equal(sanitizeFileName("..\\..\\win.ini"), "win.ini");
  assert.equal(sanitizeFileName(".bashrc"), "bashrc");
  assert.equal(sanitizeFileName(".."), "file");
  assert.equal(sanitizeFileName(""), "file");
  assert.equal(sanitizeFileName("a b;rm -rf$(x).txt"), "a_b_rm_-rf_x_.txt");
  assert.equal(sanitizeFileName("Ședință.pdf"), "Sedinta.pdf");
  assert.ok(sanitizeFileName(`${"x".repeat(300)}.tar.gz`).length <= 100);
  assert.ok(sanitizeFileName(`${"x".repeat(300)}.tar.gz`).endsWith(".gz"));
});

test("splitting and describing", () => {
  assert.deepEqual(splitText("abc", 10), ["abc"]);
  assert.deepEqual(splitText("aaaa\nbbbb\ncc", 10), ["aaaa\nbbbb", "cc"]);
  assert.deepEqual(splitText("x".repeat(25), 10), ["x".repeat(10), "x".repeat(10), "x".repeat(5)]);
  assert.equal(toolStatus("Bash", { command: "npm test" }), "Bash: npm test");
  assert.equal(toolStatus("Edit", { file_path: "/w/src/auth.ts" }, "/w"), "Edit: src/auth.ts");
  assert.ok(toolStatus("Bash", { command: "x".repeat(500) }).length <= 120);
  assert.ok(describeInput("Write", { file_path: "a", content: "y".repeat(5000) }, 1900).length <= 1900);
});

test("runner: SDK messages become bridge events", () => {
  assert.deepEqual(normalize({ type: "system", subtype: "init", session_id: "s", model: "m" }), [{ type: "init", sessionId: "s", model: "m" }]);
  assert.deepEqual(
    normalize({ type: "assistant", parent_tool_use_id: null, message: { content: [
      { type: "thinking", thinking: "" }, { type: "text", text: "hi" }, { type: "tool_use", name: "Bash", input: { command: "ls" } },
    ] } }),
    [{ type: "thinking" }, { type: "text", text: "hi" }, { type: "tool", status: "Bash: ls" }],
  );
  // Subagent text is not sent; its tools still show as status.
  assert.deepEqual(
    normalize({ type: "assistant", parent_tool_use_id: "t1", message: { content: [{ type: "text", text: "inner" }, { type: "tool_use", name: "Grep", input: { pattern: "x" } }] } }),
    [{ type: "tool", status: "Grep: x" }],
  );
  // An API-error message is not Claude's text.
  assert.deepEqual(normalize({ type: "assistant", parent_tool_use_id: null, error: "authentication_failed", message: { content: [{ type: "text", text: "Failed" }] } }), []);
  assert.deepEqual(summarize({ type: "result", subtype: "success", is_error: false, result: "ok", session_id: "s" }), { ok: true, text: "ok", error: "", sessionId: "s" });
  assert.equal(summarize({ type: "result", subtype: "success", is_error: true, result: "auth failed", session_id: "s" }).error, "auth failed");
  assert.equal(summarize({ type: "result", subtype: "error_max_turns", is_error: true, errors: [] }).error, "error_max_turns");
  assert.equal(summarize(null, "s").ok, false);
});
