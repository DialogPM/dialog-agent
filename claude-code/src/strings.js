// Everything the bridge itself writes to the person (not Claude's output), in one table.
// English by default; DIALOG_CLAUDE_LANG=ro switches to Romanian.

/** @typedef {{ cwd: string, model: string, session: string, running: boolean, queued: number, mode: string }} StatusInfo */

const en = {
  stopped: "Stopped.",
  nothingToStop: "Nothing is running.",
  queued: "Queued: it runs after the current task.",
  expired: "The request expired.",
  newHint: "Start a new session in the app: a new session starts clean.",
  newReset: "Starting over: Claude no longer remembers this conversation.",
  attachmentFailed: "An attachment could not be downloaded.",
  thinking: "Thinking",
  waiting: "Waiting for your approval",
  error: (/** @type {string} */ m) => `Error: ${m}`,
  cwd: (/** @type {string} */ d) => `Working directory: ${d}`,
  /** @param {StatusInfo} s */
  status: (s) =>
    [
      `Working directory: ${s.cwd}`,
      `Model: ${s.model}`,
      `Permission mode: ${s.mode}`,
      `Claude session: ${s.session}`,
      `Running: ${s.running ? "yes" : "no"}${s.queued ? ` (${s.queued} queued)` : ""}`,
    ].join("\n"),
  none: "none yet",
  defaultModel: "default",
  ask: (/** @type {string} */ tool) => `Claude wants to use ${tool}.`,
  fullInput: (/** @type {string} */ tool, /** @type {number} */ i, /** @type {number} */ n) => `${tool}: full input, part ${i} of ${n}`,
  inputAbove: (/** @type {number} */ chars, /** @type {number} */ n) =>
    `The full input is too long for this question (${chars} characters): it is in the ${n === 1 ? "message" : `${n} messages`} directly above. Read all of it before you approve.`,
  tooLong: (/** @type {string} */ tool, /** @type {number} */ chars) =>
    `Claude wanted to use ${tool} with an input too long to review here (${chars} characters). It was refused automatically.`,
  commands: {
    stop: "Stop the current task",
    new: "Start over with a clean Claude conversation",
    status: "Working directory, model, session, whether a task is running",
    cwd: "Show the working directory",
  },
};

/** @type {typeof en} */
const ro = {
  stopped: "Oprit.",
  nothingToStop: "Nu rulează nimic.",
  queued: "Pus în așteptare: rulează după sarcina curentă.",
  expired: "Cererea a expirat.",
  newHint: "Începe o sesiune nouă în aplicație: o sesiune nouă pornește de la zero.",
  newReset: "De la capăt: Claude nu mai ține minte această conversație.",
  attachmentFailed: "Un fișier atașat nu a putut fi descărcat.",
  thinking: "Se gândește",
  waiting: "Așteaptă aprobarea ta",
  error: (m) => `Eroare: ${m}`,
  cwd: (d) => `Directorul de lucru: ${d}`,
  status: (s) =>
    [
      `Directorul de lucru: ${s.cwd}`,
      `Model: ${s.model}`,
      `Mod de permisiuni: ${s.mode}`,
      `Sesiunea Claude: ${s.session}`,
      `Rulează: ${s.running ? "da" : "nu"}${s.queued ? ` (${s.queued} în așteptare)` : ""}`,
    ].join("\n"),
  none: "încă niciuna",
  defaultModel: "implicit",
  ask: (tool) => `Claude vrea să folosească ${tool}.`,
  fullInput: (tool, i, n) => `${tool}: conținutul complet, partea ${i} din ${n}`,
  inputAbove: (chars, n) =>
    `Conținutul complet nu încape în această întrebare (${chars} caractere): este în ${n === 1 ? "mesajul" : `cele ${n} mesaje`} de deasupra. Citește-l în întregime înainte să aprobi.`,
  tooLong: (tool, chars) =>
    `Claude a vrut să folosească ${tool} cu un conținut prea lung ca să poată fi verificat aici (${chars} caractere). A fost refuzat automat.`,
  commands: {
    stop: "Oprește sarcina curentă",
    new: "De la capăt, cu o conversație Claude nouă",
    status: "Director, model, sesiune, dacă rulează ceva",
    cwd: "Arată directorul de lucru",
  },
};

export const STRINGS = { en, ro };

/** @param {string | undefined} lang */
export function strings(lang) {
  return lang === "ro" ? ro : en;
}

// What Claude is told (not the person): always English.
export const TO_CLAUDE = {
  denied: "The user denied this action.",
  expired: "The user did not answer in time; the action was not approved.",
  tooLong: (/** @type {number} */ chars, /** @type {number} */ max) =>
    `The action was refused without asking the user: its input is too long for them to review (${chars} characters, at most ${max}). Split it into smaller steps.`,
  cancelled: "The request was withdrawn (the user stopped the task).",
};
