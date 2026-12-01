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
  /** The person pressed Approve on a "confirm" request. */
  approved: boolean;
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
}

export class Agent extends EventEmitter {
  static start(options?: AgentOptions): Promise<Agent>;
  account: Account;
  call(method: string, params?: Record<string, unknown>): Promise<unknown>;
  me(): Promise<Account>;
  /** `to`: a conversation id, an account id, an account number or an @username. */
  send(to: string, text: string): Promise<string>;
  ask(to: string, request: Request | string): Promise<string>;
  wait(requestId: string, timeoutSeconds?: number): Promise<Outcome>;
  askAndWait(to: string, request: Request | string): Promise<Outcome>;
  outcome(requestId: string): Promise<Outcome>;
  cancel(requestId: string): Promise<Outcome>;
  close(): Promise<void>;
  on(event: "message", listener: (message: IncomingMessage) => void): this;
  on(event: "answer", listener: (outcome: Outcome) => void): this;
  on(event: "signed_out" | "close", listener: () => void): this;
}
