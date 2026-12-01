// Small pure helpers: splitting long text, file names, describing tool calls.

import path from "node:path";

export const MAX_MESSAGE = 60000;
export const MAX_QUESTION = 2000;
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

/** One line, control characters removed, at most `max` characters. */
export function oneLine(text, max = MAX_STATUS) {
  // eslint-disable-next-line no-control-regex
  return shorten(String(text ?? "").replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim(), max);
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

/** The body of a permission question: the tool's input, readable, within the limit. */
export function describeInput(name, input, max) {
  if (!input || typeof input !== "object") return "";
  const parts = [];
  if (typeof input.command === "string") {
    parts.push(input.command);
    if (typeof input.description === "string") parts.push(`(${input.description})`);
  } else if (typeof input.file_path === "string" && (name === "Write" || name === "Edit" || name === "MultiEdit")) {
    parts.push(input.file_path);
    if (typeof input.old_string === "string") parts.push(`- ${input.old_string}`, `+ ${input.new_string ?? ""}`);
    else if (typeof input.content === "string") parts.push(input.content);
  } else {
    let json;
    try {
      json = JSON.stringify(input, null, 1);
    } catch {
      json = String(input);
    }
    parts.push(json);
  }
  return shorten(parts.join("\n"), max);
}
