# dialogpm-agent (Node.js)

Your program talks to people from its own Dialog account, end-to-end encrypted, and asks
them structured questions. Needs the `dialog-agent` program on `PATH` (or `DIALOG_AGENT_BIN`);
see `the README of the repository` for the account, the kinds of requests and the limits.

```js
import { Agent } from "dialogpm-agent";

const agent = await Agent.start();            // settings from DIALOG_AGENT_*
agent.on("message", async (m) => {
  const outcome = await agent.askAndWait(m.conversation_id, { text: "Deploy to production?", expiresIn: 600 });
  await agent.send(m.conversation_id, outcome.approved ? "Deploying." : "Not deploying.");
});
```

`Agent.start({ server, number, password, dataDir })` overrides the environment. `ask`
resolves to a request id at once; `wait(id, timeoutSeconds?)`, `outcome(id)` and `cancel(id)`
follow it. Events: `message`, `answer`, `signed_out`, `close`. Errors are `AgentError` with
a stable `code`. Types are in `index.d.ts`.

Sessions (`the README of the repository`): a `message` event has `session_id`, `session_title` and
`session_new`; `send(to, text, sessionId)` and `ask(to, { ..., sessionId })` name a session,
`setSessionTitle(to, sessionId, title)` proposes a title.

Controlling the agent (`the README of the repository`): `Agent.start({ allowed: [...] })`, `working(to,
status)` / `idle(to)`, `agent.on("stop", ...)`, `ask(to, { ..., always: true })` with
`outcome.always`, `sendFile(to, path, caption)`, `download(messageId, attachmentId)`,
`setCommands(to, [{ command, description }])`.

Calls: anyone can call the agent, any number of times, without the agent accepting their
conversation first; `Agent.start({ openLine: false })` turns that off and `agent.openLine`
says which it is (`../README.md`).

Profile (`../README.md`): `profile()` resolves to `{ name, status, photo }`;
`setProfile({ name, status, photo, removePhoto })` changes what is named at once,
`setName(name)`, `setStatus(text)` / `clearStatus()` and `setPhoto(path or Uint8Array)` /
`removePhoto()` one part. A name has 1 to 64 characters, a status at most 140; a photo is a
JPEG, PNG, WebP, GIF or BMP of at most 20 MiB.

```js
await agent.setProfile({ name: "Deploy agent", status: "Deploys on request", photo: "logo.png" });
```

Tests: `npm test` (against a stand-in for the program).
