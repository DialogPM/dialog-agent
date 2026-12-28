// Small pure helpers: splitting long text, file names, describing tool calls.

import path from "node:path";

export const MAX_MESSAGE = 60000;
export const MAX_QUESTION = 2000;
/** Longest description of a tool call sent for approval; a longer call is refused unasked. */
export const MAX_REVIEW = 30000;
/** One message of a description too long for the question. */
export const MAX_REVIEW_PART = 15000;
const REVIEW_COLUMNS = 64;
export const MAX_STATUS = 120;

/** Splits text into pieces of at most `max` characters, preferring line breaks. */
export function splitText(text, max = MAX_MESSAGE) {
  const out = [];
  let rest = text;
  while (rest.length > max) {
    let cut = rest.lastIndexOf("\n", max);
    if (cut < max / 2) cut = max;
    out.push(rest.slice(0, cut));
    rest = rest.slice(cut).replace(/^\n/, "");
  }
  if (rest.length) out.push(rest);
  return out;
}

/** Shortens to `max` characters with an ellipsis. */
export function shorten(text, max) {
  const s = String(text ?? "");
  return s.length <= max ? s : `${s.slice(0, Math.max(0, max - 1))}…`;
}

/**
 * Characters that are invisible or change how the text around them is shown: controls (except
 * the line break), bidi and other format characters, blank-looking letters, private use, lone
 * surrogates. ZWNJ and ZWJ stay: emoji and several scripts need them.
 */
const HIDDEN =
  /(?![\n\u200c\u200d])[\p{Cc}\p{Cf}\p{Cs}\p{Co}\u034f\u115f\u1160\u17b4\u17b5\u2028\u2029\u2800\u3164\ufe00-\ufe0e\uffa0\u{e0100}-\u{e01ef}]/gu;

/** The text with its hidden characters written out ("\u{202e}"), for display only. */
export function showHidden(text) {
  return String(text ?? "")
    .replace(/\r\n/g, "\n")
    .replace(/\t/g, "    ")
    .replace(HIDDEN, (c) => `\\u{${c.codePointAt(0).toString(16)}}`);
}

/** One line, control and hidden characters removed, at most `max` characters. */
export function oneLine(text, max = MAX_STATUS) {
  return shorten(String(text ?? "").replace(HIDDEN, " ").replace(/\s+/g, " ").trim(), max);
}

/**
 * A long description as chat messages, each one code block: outside one the app would format
 * it (and hide a "||spoiler||"). The app does not wrap code, so long lines are broken here,
 * marked with "↩": nothing waits unseen past the right edge.
 */
export function reviewParts(text) {
  const lines = [];
  for (const line of text.split("\n")) {
    const chars = [...line];
    while (chars.length > REVIEW_COLUMNS) lines.push(`${chars.splice(0, REVIEW_COLUMNS).join("")}↩`);
    lines.push(chars.join(""));
  }
  // A ``` of its own would end the block: its last mark becomes a look-alike.
  return splitText(lines.join("\n").replace(/```/g, "``\u02cb"), MAX_REVIEW_PART).map((p) => `\`\`\`\n${p}\n\`\`\``);
}

/**
 * A safe file name from a sender's name: no directories, no leading dots, only
 * [A-Za-z0-9._-], at most 100 characters. Never used as a path on its own.
 */
export function sanitizeFileName(name) {
  let base = String(name ?? "").split(/[\\/]/).pop() ?? "";
  base = base.normalize("NFKD").replace(/\p{M}+/gu, "").replace(/[^A-Za-z0-9._-]+/g, "_").replace(/^[._]+/, "").replace(/_+/g, "_");
  if (base.length > 100) {
    const ext = path.extname(base).slice(0, 16);
    base = base.slice(0, 100 - ext.length) + ext;
  }
  return base || "file";
}

/** The most telling argument of a tool call, for the status line and questions. */
export function mainArgument(input) {
  if (!input || typeof input !== "object") return "";
  for (const k of ["command", "file_path", "notebook_path", "path", "pattern", "url", "query", "description", "prompt"]) {
    if (typeof input[k] === "string" && input[k].trim()) return input[k];
  }
  return "";
}

/** "Bash: npm test", "Edit: src/auth.ts", or the tool name. */
export function toolStatus(name, input, cwd) {
  let arg = mainArgument(input);
  if (arg && cwd && path.isAbsolute(arg) && arg.startsWith(cwd + path.sep)) arg = arg.slice(cwd.length + 1);
  return oneLine(arg ? `${name}: ${arg}` : name);
}

/**
 * What a permission question shows: the tool's whole input, readable, never shortened. What
 * will be written comes before what it replaces; every field without a form of its own is
 * listed as JSON, so nothing that runs is left out.
 */
export function describeInput(name, input) {
  if (!input || typeof input !== "object") return "";
  const rest = { ...input };
  const parts = [];
  const take = (from, key, format = (v) => v) => {
    if (typeof from[key] !== "string") return;
    parts.push(format(from[key]));
    delete from[key];
  };
  const marked = (mark) => (v) => v.split("\n").map((l) => `${mark} ${l}`).join("\n");
  if (typeof input.command === "string") {
    take(rest, "command");
    take(rest, "description", (v) => `(${v})`);
  } else if (["Write", "Edit", "MultiEdit", "NotebookEdit"].includes(name)) {
    take(rest, "file_path");
    take(rest, "notebook_path");
    take(rest, "content");
    take(rest, "new_source");
    take(rest, "new_string", marked("+"));
    take(rest, "old_string", marked("-"));
    if (Array.isArray(rest.edits) && rest.edits.every((e) => e && typeof e === "object")) {
      for (const edit of rest.edits) {
        const more = { ...edit };
        take(more, "new_string", marked("+"));
        take(more, "old_string", marked("-"));
        if (Object.keys(more).length) parts.push(JSON.stringify(more, null, 1));
      }
      delete rest.edits;
    }
  }
  if (Object.keys(rest).length) parts.push(JSON.stringify(rest, null, 1));
  return showHidden(parts.join("\n"));
}
