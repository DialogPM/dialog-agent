import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { Agent, AgentError } from "../index.js";

const fake = ["python3", fileURLToPath(new URL("../../testing/fake_agent.py", import.meta.url))];
const start = (password = "correct horse") =>
  Agent.start({ binary: fake, password, number: "1234 5678 9012 3456", server: "http://127.0.0.1:1", dataDir: "unused" });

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
