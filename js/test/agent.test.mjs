import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { Agent, AgentError } from "../index.js";

const fake = ["python3", fileURLToPath(new URL("../../testing/fake_agent.py", import.meta.url))];
const start = (password = "correct horse", extra = {}) =>
  Agent.start({ binary: fake, password, number: "1234 5678 9012 3456", server: "http://127.0.0.1:1", dataDir: "unused", ...extra });

test("asks and reads outcomes", async () => {
  const agent = await start();
  const events = [];
  agent.on("message", (m) => events.push(["message", m.text]));
  agent.on("answer", (o) => events.push(["answer", o.state]));
  assert.equal(agent.account.number, "1234 5678 9012 3456");
  const yes = await agent.askAndWait("@ana", "Please approve");
  assert.ok(yes.approved && yes.answered);
  assert.equal(yes.choice, "approve");
  assert.equal((await agent.askAndWait("@ana", { text: "please deny" })).approved, false);
  const picked = await agent.askAndWait("@ana", { text: "Which?", options: [{ id: "eu", label: "Europe" }, "America"], allowText: true });
  assert.deepEqual([picked.choice, picked.text], ["eu", "because"]);
  const expired = await agent.askAndWait("@ana", { text: "this will expire", expiresIn: 1 });
  assert.deepEqual([expired.state, expired.approved, expired.choice], ["expired", false, null]);
  const id = await agent.ask("@ana", { text: "stays open", approve: "Pay", deny: "No" });
  assert.equal((await agent.wait(id, 0.1)).state, "open");
  assert.equal((await agent.cancel(id)).state, "cancelled");
  assert.equal((await agent.outcome(id)).state, "cancelled");
  assert.equal(await agent.send("c1", "abc"), "m3");
  // A slow wait does not hold up other calls.
  const slow = agent.wait(await agent.ask("@ana", "slow approve"));
  assert.equal((await agent.me()).number, "1234 5678 9012 3456");
  assert.ok((await slow).approved);
  await agent.close();
  assert.deepEqual(events[0], ["message", "hello"]);
  assert.ok(events.some(([e, s]) => e === "answer" && s === "answered"));
  await assert.rejects(agent.me(), (e) => e instanceof AgentError && e.code === "network");
});

test("errors carry a code", async () => {
  const agent = await start();
  await assert.rejects(agent.ask("@ana", "  "), (e) => e instanceof AgentError && e.code === "invalid_input");
  await assert.rejects(agent.outcome("nothing"), (e) => e.code === "not_found");
  await agent.close();
  await assert.rejects(start("wrong"), (e) => e instanceof AgentError && e.code === "invalid_password");
});

test("open line", async () => {
  for (const [extra, want] of [[{}, true], [{ openLine: false }, false], [{ openLine: true }, true]]) {
    const agent = await start("correct horse", extra);
    assert.equal(agent.openLine, want, JSON.stringify(extra));
    await agent.close();
  }
});

test("sessions", async () => {
  const agent = await start();
  const message = await new Promise((resolve) => agent.on("message", resolve));
  assert.deepEqual([message.session_id, message.session_title, message.session_new], ["s1", "Plan", true]);
  assert.equal(await agent.send("c1", "abc", "s1"), "m3@s1");
  assert.equal(await agent.send("c1", "abc"), "m3");
  const id = await agent.ask("c1", { text: "approve", sessionId: "s1" });
  assert.ok(id.endsWith("@s1"));
  assert.ok((await agent.wait(id)).approved);
  assert.equal(await agent.setSessionTitle("c1", "s1", "Release plan"), undefined);
  await assert.rejects(agent.setSessionTitle("c1", "s9", "x"), (e) => e.code === "not_found");
  await assert.rejects(agent.setSessionTitle("c1", "s1", "  "), (e) => e.code === "invalid_input");
  await agent.close();
});

test("controlling an agent", async () => {
  const agent = await start("correct horse", { allowed: ["@ana"] });
  assert.deepEqual(agent.allowed, ["u1"]);
  const seen = [];
  const stopped = new Promise((resolve) => agent.on("stop", resolve));
  agent.on("message", (m) => seen.push(m));
  const stop = await stopped;
  assert.deepEqual(stop, { conversation_id: "c1", from: "u1", session_id: "s1" });
  assert.deepEqual(seen.map((m) => m.from), ["u1"], "nothing from Bob");
  assert.equal(seen[0].attachments[0].file_name, "notes.txt");
  assert.ok((await agent.download("m0", "m0-0")).endsWith("notes.txt"));
  assert.equal(await agent.working("c1", "Running npm test"), undefined);
  assert.equal(await agent.idle("c1"), undefined);
  assert.equal(await agent.sendFile("c1", fake[1], "the fake", "s1"), "f-fake_agent.py@s1");
  await assert.rejects(agent.sendFile("c1", "/no/such/file"), (e) => e.code === "not_found");
  await agent.setCommands("c1", [{ command: "stop", description: "Stop the task" }, ["new", "Start clean"]]);
  await assert.rejects(agent.setCommands("c1", [["Bad Command", ""]]), (e) => e.code === "invalid_input");
  const always = await agent.askAndWait("c1", { text: "always allow Bash?", always: true });
  assert.ok(always.approved && always.always);
  const once = await agent.askAndWait("c1", "approve once");
  assert.ok(once.approved && !once.always);
  await agent.close();
  await assert.rejects(start("correct horse", { allowed: ["@nobody"] }), (e) => e.code === "not_found");
});

test("profile: name, status and photo", async () => {
  const { mkdtempSync, rmSync, writeFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const agent = await start();
  assert.deepEqual(await agent.profile(), { name: "Fake", status: "", photo: false });
  assert.equal((await agent.setName("Helper")).name, "Helper");
  assert.equal((await agent.setStatus("Answers within a minute")).status, "Answers within a minute");
  const dir = mkdtempSync(join(tmpdir(), "dialog-agent-"));
  const png = join(dir, "photo.png");
  writeFileSync(png, Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2]));
  assert.equal((await agent.setPhoto(png)).photo, true);
  const text = join(dir, "notes.txt");
  writeFileSync(text, "not a picture");
  await assert.rejects(agent.setProfile({ name: "Other", photo: text }), (e) => e instanceof AgentError && e.code === "invalid_input");
  assert.deepEqual(await agent.profile(), { name: "Helper", status: "Answers within a minute", photo: true }, "nothing changed");
  assert.equal((await agent.removePhoto()).photo, false);
  assert.equal((await agent.setPhoto(new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 7]))).photo, true);
  assert.equal((await agent.setPhoto(Buffer.from([0xff, 0xd8, 0xff]))).photo, true);
  await assert.rejects(agent.setName(" "), (e) => e.code === "invalid_input");
  await assert.rejects(agent.setStatus("x".repeat(141)), (e) => e.code === "invalid_input");
  await assert.rejects(agent.setPhoto("/no/such.png"), (e) => e.code === "not_found");
  await assert.rejects(agent.setProfile({ photo: png, removePhoto: true }), (e) => e.code === "invalid_input");
  assert.deepEqual(await agent.setProfile({ status: "", removePhoto: true }), { name: "Helper", status: "", photo: false });
  assert.equal((await agent.clearStatus()).status, "");
  await agent.close();
  rmSync(dir, { recursive: true, force: true });
});
