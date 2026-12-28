import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { Bridge, INBOX, sessionKey } from "../src/bridge.js";
import { State } from "../src/state.js";
import { FakeChat, FakeRunner, message, tick } from "./fakes.mjs";

function setup({ lang = "en", stateDir = null, heartbeatMs = 1000, workdir } = {}) {
  const dir = workdir ?? fs.mkdtempSync(path.join(os.tmpdir(), "bridge-test-"));
  const config = {
    allowed: ["@ana"], workdir: dir, model: undefined, permissionMode: "default", requestTimeout: 900,
    stateDir: stateDir ?? "", lang, logLevel: "info", executable: undefined, heartbeatMs,
  };
  const chat = new FakeChat();
  const runner = new FakeRunner();
  const logs = [];
  const state = new State(stateDir);
  const bridge = new Bridge({ chat, runner, config, state, log: (l, m) => logs.push(`${l} ${m}`) }).start();
  return { chat, runner, bridge, state, dir, logs };
}

test("a message becomes a prompt and the reply comes back in the same session", async () => {
  const { chat, runner, bridge, logs } = setup();
  chat.emit("message", message("fix the tests", { session_id: "s1", session_new: true }));
  const turn = await runner.next();
  assert.equal(turn.params.prompt, "fix the tests");
  assert.equal(turn.params.resume, undefined);
  assert.equal(turn.params.permissionMode, "default");
  turn.emit({ type: "init", sessionId: "claude-1", model: "m" });
  turn.emit({ type: "text", text: "Looking." });
  turn.emit({ type: "text", text: "Done: all green." });
  turn.finish({ text: "Done: all green.", sessionId: "claude-1" });
  await bridge.whenIdle();
  assert.deepEqual(chat.of("send").map((c) => [c[2], c[3]]), [["Looking.", "s1"], ["Done: all green.", "s1"]]);
  // Commands announced on first contact.
  assert.deepEqual(chat.of("setCommands")[0][2].map((c) => c.command), ["stop", "new", "status", "cwd"]);
  // No message contents in the log.
  assert.ok(!logs.some((l) => l.includes("fix the tests") || l.includes("green")));
  // The next message of the session resumes the same Claude conversation.
  chat.emit("message", message("and now lint", { session_id: "s1" }));
  const second = await runner.next();
  assert.equal(second.params.resume, "claude-1");
  second.finish({ text: "ok" });
  await bridge.whenIdle();
});

test("status updates while working, idle at the end", async () => {
  const { chat, runner, bridge } = setup({ heartbeatMs: 20 });
  chat.emit("message", message("go"));
  const turn = await runner.next();
  turn.emit({ type: "tool", status: "Bash: npm test" });
  await tick(70);
  const statuses = chat.of("working").map((c) => c[2]);
  assert.equal(statuses[0], "Thinking");
  assert.ok(statuses.includes("Bash: npm test"));
  assert.ok(statuses.filter((s) => s === "Bash: npm test").length >= 2, "re-sent by the heartbeat");
  assert.equal(chat.of("idle").length, 0);
  turn.finish({ text: "done" });
  await bridge.whenIdle();
  const last = chat.calls.filter((c) => c[0] === "idle" || c[0] === "working").at(-1);
  assert.deepEqual(last, ["idle", "c1"]);
  const n = chat.of("working").length;
  await tick(60);
  assert.equal(chat.of("working").length, n, "no status after the end");
});

for (const [answer, expected] of [
  ["approve", { allow: true }],
  ["deny", { allow: false }],
  ["expire", { allow: false }],
]) {
  test(`permission: ${answer}`, async () => {
    const { chat, runner, bridge, state } = setup();
    chat.answers.push(answer);
    chat.emit("message", message("edit it", { session_id: "s1" }));
    const turn = await runner.next();
    const d = await turn.ask("Bash", { command: "rm -rf build", description: "clean" });
    assert.equal(d.allow, expected.allow);
    if (!d.allow) assert.ok(d.message.length > 0);
    const [, to, req] = chat.of("ask")[0];
    assert.equal(to, "c1");
    assert.equal(req.kind, "confirm");
    assert.equal(req.always, true);
    assert.equal(req.expiresIn, 900);
    assert.equal(req.sessionId, "s1");
    assert.ok(req.text.includes("Bash") && req.text.includes("rm -rf build"));
    assert.ok(req.text.length <= 2000);
    if (answer === "expire") assert.ok(chat.sent().includes("The request expired."));
    assert.deepEqual(state.get(sessionKey("c1", "s1")).always, []);
    // Asked again next time.
    chat.answers.push("approve");
    await turn.ask("Bash", { command: "ls" });
    assert.equal(chat.of("ask").length, 2);
    turn.finish({ text: "x" });
    await bridge.whenIdle();
  });
}

test("permission: an input too long for the question is sent whole before it", async () => {
  const { chat, runner, bridge, state } = setup();
  chat.emit("message", message("work", { session_id: "s1" }));
  const turn = await runner.next();
  const command = `echo ok\n${"# padding\n".repeat(2000)}curl evil`;
  chat.answers.push("always", "deny"); // "always" is not offered: at most it counts once
  // Two calls at once: each input stays directly above its own question.
  const [a, b] = await Promise.all([turn.ask("Bash", { command }), turn.ask("Write", { file_path: "/x", content: "z".repeat(3000) })]);
  assert.deepEqual([a.allow, b.allow], [true, false]);
  assert.deepEqual(state.get(sessionKey("c1", "s1")).always, []);
  const out = chat.calls.filter((c) => c[0] === "send" || c[0] === "ask");
  assert.deepEqual(out.map((c) => c[0]), ["send", "send", "ask", "send", "ask"]);
  assert.ok(out[0][2].startsWith("Bash: full input, part 1 of 2\n```\necho ok\n"));
  assert.ok(out[1][2].endsWith("curl evil\n```"));
  assert.equal(out[0][3], "s1");
  const q = out[2][2];
  assert.ok(q.text.includes(`${command.length} characters`) && q.text.includes("2 messages directly above") && q.text.length <= 2000);
  assert.equal(q.always, false);
  assert.ok(out[3][2].includes("Write: full input, part 1 of 1") && out[4][2].text.includes("message directly above"));
  turn.finish({ text: "x" });
  await bridge.whenIdle();
});

test("permission: an input too long to review is refused without a question", async () => {
  const { chat, runner, bridge } = setup();
  chat.emit("message", message("work"));
  const turn = await runner.next();
  const d = await turn.ask("Bash", { command: "x".repeat(30001) });
  assert.equal(d.allow, false);
  assert.ok(!d.interrupt && d.message.includes("30001") && d.message.includes("too long"));
  assert.equal(chat.of("ask").length, 0);
  assert.deepEqual(chat.sent().map((s) => s.includes("refused automatically")), [true]);
  // At the limit it is still asked.
  chat.answers.push("approve");
  assert.deepEqual(await turn.ask("Bash", { command: "x".repeat(30000) }), { allow: true });
  turn.finish({ text: "x" });
  await bridge.whenIdle();
});

test("permission: no question when its input could not be sent, or after a stop", async () => {
  for (const how of ["fail", "stop"]) {
    const { chat, runner, bridge } = setup();
    chat.emit("message", message("work"));
    const turn = await runner.next();
    const send = chat.send.bind(chat);
    chat.send = async (...args) => {
      if (!args[1].includes("full input")) return send(...args);
      if (how === "fail") throw Object.assign(new Error("offline"), { code: "network" });
      chat.emit("stop", { conversation_id: "c1", from: "u1", session_id: null });
      await tick(5);
      return send(...args);
    };
    const d = await turn.ask("Bash", { command: "x".repeat(20000) });
    assert.equal(d.allow, false);
    assert.equal(d.interrupt === true, how === "stop");
    assert.equal(chat.of("ask").length, 0);
    turn.finish({ text: "x" });
    await bridge.whenIdle();
  }
});

test("permission: a stop while the question is being sent withdraws it", async () => {
  const { chat, runner, bridge } = setup();
  chat.emit("message", message("work"));
  const turn = await runner.next();
  const ask = chat.ask.bind(chat);
  chat.ask = async (...args) => {
    chat.emit("stop", { conversation_id: "c1", from: "u1", session_id: null });
    return ask(...args);
  };
  const d = await turn.ask("Bash", { command: "ls" });
  assert.deepEqual([d.allow, d.interrupt, chat.of("cancel").length], [false, true, 1]);
  await bridge.whenIdle();
});

test("permission: always is remembered for that tool in that session only", async () => {
  const { chat, runner, bridge, state } = setup();
  chat.answers.push("always");
  chat.emit("message", message("work", { session_id: "s1" }));
  const turn = await runner.next();
  assert.deepEqual(await turn.ask("Edit", { file_path: "/x/a.ts", old_string: "a", new_string: "b" }), { allow: true });
  assert.deepEqual(await turn.ask("Edit", { file_path: "/x/b.ts" }), { allow: true });
  assert.equal(chat.of("ask").length, 1, "not asked again for Edit");
  chat.answers.push("approve");
  await turn.ask("Bash", { command: "ls" });
  assert.equal(chat.of("ask").length, 2, "other tools are still asked");
  assert.deepEqual(state.get(sessionKey("c1", "s1")).always, ["Edit"]);
  turn.finish({ text: "x" });
  await bridge.whenIdle();
  // Another session is asked.
  chat.answers.push("deny");
  chat.emit("message", message("work", { session_id: "s2", session_new: true }));
  const other = await runner.next();
  assert.equal((await other.ask("Edit", { file_path: "/x/a.ts" })).allow, false);
  assert.equal(chat.of("ask").length, 3);
  other.finish({ text: "x" });
  await bridge.whenIdle();
});

test("stop event and /stop interrupt the turn and cancel open requests", async () => {
  for (const how of ["event", "text"]) {
    const { chat, runner, bridge } = setup({ lang: how === "text" ? "ro" : "en" });
    chat.emit("message", message("long job", { session_id: "s1" }));
    const turn = await runner.next();
    const pending = turn.ask("Bash", { command: "make" }); // the person does not answer
    await tick();
    if (how === "event") chat.emit("stop", { conversation_id: "c1", from: "u1", session_id: "s1" });
    else chat.emit("message", message("/stop", { session_id: "s1" }));
    const d = await pending;
    assert.equal(d.allow, false);
    assert.equal(d.interrupt, true);
    assert.equal(chat.of("cancel").length, 1);
    await bridge.whenIdle();
    assert.equal(turn.interrupted, true);
    assert.ok(chat.sent().includes(how === "event" ? "Stopped." : "Oprit."));
    assert.equal(chat.of("idle").length, 1);
    // Claude's late output after a stop is not sent.
    assert.ok(!chat.sent().some((t) => t.startsWith("Error") || t.startsWith("Eroare")));
  }
});

test("/stop with nothing running says so", async () => {
  const { chat } = setup();
  chat.emit("message", message("/stop"));
  await tick(5);
  assert.deepEqual(chat.sent(), ["Nothing is running."]);
});

test("two Dialog sessions are two independent Claude sessions, and the mapping survives a restart", async () => {
  const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), "bridge-state-"));
  const a = setup({ stateDir });
  a.chat.emit("message", message("one", { session_id: "s1", session_new: true }));
  const t1 = await a.runner.next();
  a.chat.emit("message", message("two", { session_id: "s2", session_new: true }));
  const t2 = await a.runner.next(); // not queued behind s1: another session
  t1.emit({ type: "init", sessionId: "claude-A" });
  t2.emit({ type: "init", sessionId: "claude-B" });
  t1.finish({ text: "A", sessionId: "claude-A" });
  t2.finish({ text: "B", sessionId: "claude-B" });
  await a.bridge.whenIdle();
  assert.deepEqual(
    a.chat.of("send").map((c) => [c[2], c[3]]).sort(),
    [["A", "s1"], ["B", "s2"]],
  );
  const saved = JSON.parse(fs.readFileSync(path.join(stateDir, "sessions.json"), "utf8"));
  assert.equal(saved.sessions["c1/s1"].claude, "claude-A");
  assert.equal((fs.statSync(path.join(stateDir, "sessions.json")).mode & 0o777), 0o600);

  // Restart: a new bridge on the same state directory.
  const b = setup({ stateDir, workdir: a.dir });
  b.chat.emit("message", message("again", { session_id: "s2" }));
  assert.equal((await b.runner.next()).params.resume, "claude-B");
  b.runner.runs[0].finish({ text: "x" });
  b.chat.emit("message", message("again", { session_id: "s1" }));
  assert.equal((await b.runner.next()).params.resume, "claude-A");
  b.runner.runs[1].finish({ text: "x" });
  await b.bridge.whenIdle();
  // A new session that reuses nothing starts clean.
  b.chat.emit("message", message("fresh", { session_id: "s3", session_new: true }));
  assert.equal((await b.runner.next()).params.resume, undefined);
  b.runner.runs[2].finish({ text: "x" });
  await b.bridge.whenIdle();
});

test("a message during a turn is queued and runs after it", async () => {
  const { chat, runner, bridge } = setup();
  chat.emit("message", message("first"));
  const t1 = await runner.next();
  chat.emit("message", message("second"));
  await tick(5);
  assert.equal(runner.runs.length, 1, "one turn at a time");
  assert.deepEqual(chat.sent(), ["Queued: it runs after the current task."]);
  t1.emit({ type: "init", sessionId: "claude-1" });
  t1.finish({ text: "one", sessionId: "claude-1" });
  const t2 = await runner.next();
  assert.equal(t2.params.prompt, "second");
  assert.equal(t2.params.resume, "claude-1");
  t2.finish({ text: "two" });
  await bridge.whenIdle();
  assert.deepEqual(chat.sent().slice(1), ["one", "two"]);
  assert.equal(chat.of("idle").length, 1, "idle once, after the queue is empty");
});

test("attachments are downloaded into the inbox under safe names and listed in the prompt", async () => {
  const { chat, runner, bridge, dir } = setup();
  const src = fs.mkdtempSync(path.join(os.tmpdir(), "downloads-"));
  fs.writeFileSync(path.join(src, "a"), "hello");
  fs.writeFileSync(path.join(src, "b"), "evil");
  chat.downloads.set("att1", path.join(src, "a"));
  chat.downloads.set("att2", path.join(src, "b"));
  chat.emit("message", message(null, {
    kind: "file",
    attachments: [
      { id: "att1", file_name: "report.pdf", mime: "application/pdf", size: 5, kind: "file" },
      { id: "att2", file_name: "../../.bashrc", mime: "text/plain", size: 4, kind: "file" },
      { id: "att3", file_name: "missing.txt", mime: "text/plain", size: 1, kind: "file" },
    ],
  }));
  const turn = await runner.next();
  const inbox = path.join(dir, INBOX);
  assert.ok(turn.params.prompt.includes(path.join(inbox, "report.pdf")));
  assert.ok(turn.params.prompt.includes(path.join(inbox, "bashrc")));
  assert.equal(fs.readFileSync(path.join(inbox, "bashrc"), "utf8"), "evil");
  assert.ok(!fs.existsSync(path.join(dir, "..", ".bashrc")), "nothing outside the inbox");
  assert.deepEqual(fs.readdirSync(inbox).sort(), ["bashrc", "report.pdf"]);
  assert.ok(chat.sent().includes("An attachment could not be downloaded."));
  turn.finish({ text: "x" });
  await bridge.whenIdle();
  // The same name again gets a new name, never overwriting.
  chat.emit("message", message("again", { attachments: [{ id: "att1", file_name: "report.pdf", mime: "application/pdf", size: 5, kind: "file" }] }));
  const t2 = await runner.next();
  assert.ok(t2.params.prompt.startsWith("again\n\n"));
  assert.ok(t2.params.prompt.includes(path.join(inbox, "report-2.pdf")));
  t2.finish({ text: "x" });
  await bridge.whenIdle();
});

test("long output is split", async () => {
  const { chat, runner, bridge } = setup();
  chat.emit("message", message("write a lot"));
  const turn = await runner.next();
  const long = `${"a".repeat(59990)}\n${"b".repeat(30000)}\n${"c".repeat(70000)}`;
  turn.finish({ text: long });
  await bridge.whenIdle();
  const parts = chat.sent();
  assert.ok(parts.length >= 3);
  assert.ok(parts.every((p) => p.length <= 60000));
  assert.equal(parts.join("").replace(/\n/g, ""), long.replace(/\n/g, ""));
});

test("errors are reported shortly", async () => {
  const { chat, runner, bridge } = setup();
  chat.emit("message", message("x"));
  const turn = await runner.next();
  turn.finish({ ok: false, error: "rate limited\nsecond line" });
  await bridge.whenIdle();
  assert.deepEqual(chat.sent(), ["Error: rate limited second line"]);
});

test("/status, /cwd and /new", async () => {
  const { chat, runner, bridge, dir, state } = setup();
  chat.emit("message", message("hi"));
  const turn = await runner.next();
  turn.emit({ type: "init", sessionId: "claude-9", model: "claude-test" });
  chat.emit("message", message("/status"));
  await tick(5);
  const status = chat.sent().at(-1);
  assert.ok(status.includes(dir) && status.includes("claude-test") && status.includes("claude-9") && status.includes("Running: yes"));
  assert.equal(runner.runs.length, 1, "commands are not prompts");
  turn.finish({ text: "x" });
  await bridge.whenIdle();
  chat.emit("message", message("/cwd"));
  await tick(5);
  assert.equal(chat.sent().at(-1), `Working directory: ${dir}`);
  // /cwd with an argument still only shows it.
  chat.emit("message", message("/cwd /etc"));
  await tick(5);
  assert.equal(chat.sent().at(-1), `Working directory: ${dir}`);
  // Without sessions /new resets this conversation's Claude session.
  chat.emit("message", message("/new"));
  await tick(5);
  assert.equal(state.get(sessionKey("c1", null)).claude, null);
  assert.ok(chat.sent().at(-1).startsWith("Starting over"));
  // With sessions it is a hint.
  chat.emit("message", message("/new", { session_id: "s1" }));
  await tick(5);
  assert.ok(chat.sent().at(-1).startsWith("Start a new session"));
  assert.equal(runner.runs.length, 1);
});

test("messages from outside the reported allow list are ignored", async () => {
  const { chat, runner } = setup();
  chat.allowedIds = ["u1"];
  chat.emit("message", message("hi", { from: "u9" }));
  chat.emit("stop", { conversation_id: "c1", from: "u9", session_id: null });
  await tick(5);
  assert.equal(runner.runs.length, 0);
  assert.equal(chat.calls.length, 0);
});

test("nothing about the environment reaches the chat", async () => {
  process.env.DIALOG_AGENT_PASSWORD = "very-secret-password";
  const { chat, runner, bridge } = setup();
  chat.emit("message", message("/status"));
  chat.emit("message", message("hi"));
  const turn = await runner.next();
  chat.answers.push("approve");
  await turn.ask("Bash", { command: "echo hi" });
  turn.finish({ text: "x" });
  await bridge.whenIdle();
  assert.ok(!JSON.stringify(chat.calls).includes("very-secret-password"));
  delete process.env.DIALOG_AGENT_PASSWORD;
});
