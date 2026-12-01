import assert from "node:assert/strict";
import test from "node:test";
import { createRunner } from "../src/runner.js";

// A stand-in for the Agent SDK's query(): reads the streamed prompt, asks for one permission.
function fakeQuery(log) {
  return ({ prompt, options }) => {
    let stop;
    const stopped = new Promise((r) => (stop = r));
    async function* gen() {
      const it = prompt[Symbol.asyncIterator]();
      const first = (await it.next()).value;
      log.push(["prompt", first.message.content, options.resume ?? null, options.permissionMode, options.cwd]);
      yield { type: "system", subtype: "init", session_id: "S1", model: "m" };
      const decision = await options.canUseTool("Bash", { command: "ls" }, { signal: new AbortController().signal, suggestions: [] });
      log.push(["decision", decision]);
      yield { type: "assistant", parent_tool_use_id: null, session_id: "S1", message: { content: [{ type: "text", text: "partial" }] } };
      if (options.cwd === "/slow") await stopped;
      yield { type: "result", subtype: options.cwd === "/slow" ? "error_during_execution" : "success", is_error: options.cwd === "/slow", result: "final", errors: [], session_id: "S1" };
    }
    const g = gen();
    g.interrupt = async () => { log.push(["interrupt"]); stop(); };
    g.close = () => log.push(["close"]);
    return g;
  };
}

test("runner maps decisions to the SDK's permission results and reads the result", async () => {
  const log = [];
  const events = [];
  const runner = createRunner({ query: fakeQuery(log) });
  const h = runner.run({
    prompt: "hi", cwd: "/w", resume: "OLD", permissionMode: "default",
    canUseTool: async () => ({ allow: true }), onEvent: (e) => events.push(e),
  });
  const r = await h.done;
  assert.deepEqual(r, { ok: true, text: "final", error: "", sessionId: "S1" });
  assert.deepEqual(log[0], ["prompt", "hi", "OLD", "default", "/w"]);
  assert.deepEqual(log[1], ["decision", { behavior: "allow", updatedInput: { command: "ls" } }]);
  assert.deepEqual(events.map((e) => e.type), ["init", "text"]);

  const log2 = [];
  const denied = createRunner({ query: fakeQuery(log2) }).run({
    prompt: "hi", cwd: "/w", permissionMode: "default",
    canUseTool: async () => ({ allow: false, message: "no", interrupt: true }), onEvent: () => {},
  });
  await denied.done;
  assert.deepEqual(log2[1], ["decision", { behavior: "deny", message: "no", interrupt: true }]);
});

test("runner interrupt ends the turn", async () => {
  const log = [];
  const h = createRunner({ query: fakeQuery(log) }).run({
    prompt: "hi", cwd: "/slow", permissionMode: "default", canUseTool: async () => ({ allow: true }), onEvent: () => {},
  });
  await new Promise((r) => setTimeout(r, 10));
  await h.interrupt();
  const r = await h.done;
  assert.equal(r.ok, false);
  assert.ok(log.some((l) => l[0] === "interrupt"));
  assert.ok(!log.some((l) => l[0] === "close"), "no forced close when the turn ends");
});
