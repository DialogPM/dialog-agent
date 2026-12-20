import { EventEmitter } from "node:events";

export class AgentError extends Error {
  /** Stable: "invalid_input", "not_found", "invalid_password", "network"... */
  code: string;
}

export interface AgentOptions {
  /** Default: DIALOG_AGENT_SERVER, or https://chat.dialog.pm. */
  server?: string;
  /** The agent's 16-digit account number (needed for the first sign-in). */
  number?: string;
  password?: string;
  /** Where the agent keeps its keys and messages, locked with the password. */
  dataDir?: string;
  /** The `dialog-agent` program; default DIALOG_AGENT_BIN, or "dialog-agent" on PATH. */
  binary?: string | string[];
  /** Who may command the agent: account numbers, @usernames or account ids. Messages and
   * stops from anyone else never arrive. Default: DIALOG_AGENT_ALLOWED, else anyone. */
  allowed?: string[];
  /** Anyone may call the agent, any number of times, without the agent accepting their
   * conversation first. Default: DIALOG_AGENT_OPEN_LINE, else on. */
  openLine?: boolean;
}

export interface Account {
  account_id: string;
  number: string;
  username: string | null;
  name: string;
}

export interface RequestOption {
  /** What comes back in the outcome; left out, the options are numbered "1", "2"... */
  id?: string;
  label: string;
}

export interface Request {
  /** The question. */
  text: string;
  /** Default: "single" with options, "confirm" (Approve / Deny) without. */
  kind?: "confirm" | "single" | "multi" | "text";
  options?: (RequestOption | string)[];
  /** Your own words on the two buttons of a "confirm" request. */
  approve?: string;
  deny?: string;
  /** The person may add (or answer only with) free text. */
  allowText?: boolean;
  /** Seconds until the request closes by itself (at most 30 days). */
  expiresIn?: number;
  /** Ask in this session of the person's (default: the session of their latest message). */
  sessionId?: string;
  /** A "confirm" request also offers "Always approve" (`outcome.always`). */
  always?: boolean;
}

export interface Outcome {
  requestId: string;
  conversationId: string;
  state: "open" | "answered" | "cancelled" | "expired";
  /** Ids of the chosen options. */
  options: string[];
  text: string | null;
  answeredAt: number | null;
  answered: boolean;
  /** The person pressed Approve (or Always approve) on a "confirm" request. */
  approved: boolean;
  /** The person pressed Always approve. */
  always: boolean;
  /** The single chosen option, if exactly one was chosen. */
  choice: string | null;
}

export interface IncomingMessage {
  message_id: string;
  /** Pass it as `to` to answer in the same conversation. */
  conversation_id: string;
  from: string;
  from_name: string;
  text: string | null;
  kind: string;
  sent_at: number;
  /** The person's session this message belongs to, when they use sessions. */
  session_id?: string | null;
  /** That session's title (null while untitled). */
  session_title?: string | null;
  /** The first message of that session the agent sees: start from scratch. */
  session_new?: boolean;
  /** Files, pictures, videos, voice messages: fetch one with `download`. */
  attachments?: IncomingAttachment[];
}

export interface IncomingAttachment {
  id: string;
  file_name: string;
  mime: string;
  size: number;
  kind: "image" | "video" | "voice" | "file";
}

export interface StopRequest {
  conversation_id: string;
  /** Account id of the person who pressed Stop. */
  from: string;
  /** Their session, when they use sessions. */
  session_id: string | null;
}

export interface Command {
  /** Without the "/": 1-32 characters a-z, 0-9 and _, starting with a letter. */
  command: string;
  description?: string;
}

export class Agent extends EventEmitter {
  static start(options?: AgentOptions): Promise<Agent>;
  account: Account;
  /** The account ids that may command the agent (empty: anyone). */
  allowed: string[];
  /** Anyone may call the agent, any number of times (the `openLine` option). */
  openLine: boolean;
  call(method: string, params?: Record<string, unknown>): Promise<unknown>;
  me(): Promise<Account>;
  /** `to`: a conversation id, an account id, an account number or an @username. */
  send(to: string, text: string, sessionId?: string): Promise<string>;
  /** Shows what the agent is doing; re-send about every 5 s while working. */
  working(to: string, status: string): Promise<void>;
  idle(to: string): Promise<void>;
  sendFile(to: string, path: string, caption?: string, sessionId?: string): Promise<string>;
  /** Resolves to the local path of the downloaded file. */
  download(messageId: string, attachmentId: string): Promise<string>;
  setCommands(to: string, commands: (Command | [string, string])[]): Promise<void>;
  /** Proposes a title for a session of the person's; a title they typed is never replaced. */
  setSessionTitle(to: string, sessionId: string, title: string): Promise<void>;
  ask(to: string, request: Request | string): Promise<string>;
  wait(requestId: string, timeoutSeconds?: number): Promise<Outcome>;
  askAndWait(to: string, request: Request | string): Promise<Outcome>;
  outcome(requestId: string): Promise<Outcome>;
  cancel(requestId: string): Promise<Outcome>;
  close(): Promise<void>;
  on(event: "message", listener: (message: IncomingMessage) => void): this;
  on(event: "answer", listener: (outcome: Outcome) => void): this;
  on(event: "stop", listener: (stop: StopRequest) => void): this;
  on(event: "signed_out" | "close", listener: () => void): this;
}
