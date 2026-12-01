// The "runner": one Claude turn through the Claude Agent SDK (@anthropic-ai/claude-agent-sdk),
// reduced to the few events the bridge needs. Streaming input mode (an async iterable
// prompt) so that interrupt() and the permission callback work; the input stays open until
// the turn's result arrives, then the Claude Code process ends.

import { toolStatus } from "./util.js";

/**
 * SDK messages → bridge events (see RunEvent in bridge.js). Exported for the smoke test.
 * @param {any} msg  an SDKMessage
 * @param {string} [cwd]
 * @returns {import("./bridge.js").RunEvent[]}
 */
export function normalize(msg, cwd) {
  if (!msg || typeof msg !== "object") return [];
  if (msg.type === "system" && msg.subtype === "init") {
    return [{ type: "init", sessionId: msg.session_id, model: msg.model }];
  }
  if (msg.type === "assistant" && Array.isArray(msg.message?.content)) {
    // A synthetic API-error message (msg.error set) is not Claude's text: the result reports it.
    const top = msg.parent_tool_use_id == null && !msg.error;
    const out = [];
    for (const block of msg.message.content) {
      if (block?.type === "text" && top && typeof block.text === "string") out.push({ type: "text", text: block.text });
      else if (block?.type === "tool_use") out.push({ type: "tool", status: toolStatus(block.name, block.input, cwd) });
      else if ((block?.type === "thinking" || block?.type === "redacted_thinking") && top) out.push({ type: "thinking" });
    }
    return out;
  }
  return [];
}

/** The result message → RunResult. */
export function summarize(result, sessionId) {
  if (!result) return { ok: false, text: "", error: "Claude Code ended without a result", sessionId };
  const ok = result.subtype === "success" && !result.is_error;
  const errors = Array.isArray(result.errors) ? result.errors.filter(Boolean) : [];
  return {
    ok,
    text: ok && typeof result.result === "string" ? result.result : "",
    error: ok ? "" : errors.join("; ") || (typeof result.result === "string" && result.result) || result.subtype || "error",
    sessionId: result.session_id ?? sessionId ?? null,
  };
}

/**
 * @param {{ query?: Function, env?: Record<string, string>, executable?: string,
 *           log?: (level: string, message: string) => void }} [options]
 * @returns {import("./bridge.js").Runner}
 */
export function createRunner({ query, env, executable, log } = {}) {
  const say = log ?? (() => {});
  return {
    run(params) {
      let finish;
      const finished = new Promise((resolve) => (finish = resolve));
      async function* input() {
        yield { type: "user", message: { role: "user", content: params.prompt }, parent_tool_use_id: null };
        await finished;
      }
      /** @type {Record<string, unknown>} */
      const options = {
        cwd: params.cwd,
        permissionMode: params.permissionMode,
        canUseTool: async (toolName, toolInput, o) => {
          const d = await params.canUseTool(toolName, toolInput, { signal: o?.signal });
          return d.allow
            ? { behavior: "allow", updatedInput: toolInput }
            : { behavior: "deny", message: d.message, ...(d.interrupt ? { interrupt: true } : {}) };
        },
        // Claude Code's own diagnostics may quote the conversation: only at debug level.
        stderr: (data) => say("debug", `claude: ${String(data).trimEnd().slice(0, 500)}`),
      };
      if (params.resume) options.resume = params.resume;
      if (params.model) options.model = params.model;
      if (env) options.env = env;
      if (executable) options.pathToClaudeCodeExecutable = executable;

      const queryFn = query ?? null;
      let q = null;
      let ended = false;
      let stopRequested = false;
      const done = (async () => {
        const sdkQuery = queryFn ?? (await import("@anthropic-ai/claude-agent-sdk")).query;
        if (stopRequested) {
          ended = true;
          finish();
          return { ok: false, text: "", error: "interrupted", sessionId: params.resume ?? null };
        }
        q = sdkQuery({ prompt: input(), options });
        let sessionId = null;
        let result = null;
        try {
          for await (const msg of q) {
            if (msg?.session_id) sessionId = msg.session_id;
            for (const ev of normalize(msg, params.cwd)) params.onEvent(ev);
            if (msg?.type === "result") {
              result = msg;
              break;
            }
          }
        } catch (e) {
          return { ok: false, text: "", error: e?.message ?? String(e), sessionId };
        } finally {
          ended = true;
          finish();
        }
        return summarize(result, sessionId);
      })();

      return {
        done,
        async interrupt() {
          if (ended) return;
          if (!q) {
            stopRequested = true; // not started yet: it will not start
            return;
          }
          const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms).unref?.());
          try {
            await Promise.race([q.interrupt(), wait(10000)]);
          } catch (e) {
            say("warn", `interrupt: ${e?.message ?? e}`);
          }
          // If the turn does not end soon after the interrupt, end the process.
          await Promise.race([done, wait(10000)]);
          if (!ended) q.close?.();
        },
      };
    },
  };
}
