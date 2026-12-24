/** What the host's main thread and Samantha's thread say to each other. */

import type { MessagePort } from "node:worker_threads";

import type { Config } from "./config.js";
import type { Bounds } from "./ledger.js";

export const AGENT = Symbol.for("samantha.agent");
/** The same symbol, for code that the inspector evaluates in the host. */
export const AGENT_EXPRESSION = 'globalThis[Symbol.for("samantha.agent")]';

/** Slots of the shared Int32Array. */
export const FINISHED = 0;
export const BACKLOG = 1;
/** Lines that may wait for Samantha's thread; more are dropped, not queued. */
export const BACKLOG_LIMIT = 20_000;

export interface ResidentData {
  config: Config;
  root: string;
  key: string;
  state: string;
  entry: string | null;
  port: MessagePort;
  events: MessagePort;
  shared: SharedArrayBuffer;
  /** A person may be debugging this process: Samantha must not pause it. */
  debuggerAttached: boolean;
}

export type FromHost =
  | { type: "line"; source: string; text: string }
  | { type: "started"; id: number }
  | { type: "result"; id: number; value: unknown }
  | { type: "error"; id: number; error: string }
  | { type: "expose"; name: string; bounds: Bounds | null }
  | { type: "goal"; text: string }
  | { type: "event"; text: string }
  | { type: "silence"; until: number }
  | { type: "receipt"; text: string }
  | { type: "failed"; group: string; detail: string }
  | { type: "exit" };

export type ToHost =
  | { type: "call"; id: number; method: string; args: unknown[] }
  | { type: "cancel"; id: number };

/** One message of Samantha, as the host's own UI can show it. */
export interface SamanthaMessage {
  kind: "flag" | "question" | "proposal" | "acted" | "info" | "warning";
  text: string;
}

export interface Operation {
  op: string;
  path: string;
  effect?: string;
  query?: string | null;
  value?: unknown;
  args?: unknown[];
  kwargs?: Record<string, unknown>;
  lifetime?: string | null;
  duration_s?: number | null;
  reason?: string;
  decode_error?: string;
}

export interface OperationResult {
  op: string;
  path: string;
  ok: boolean;
  detail: string;
  verified: boolean;
  value: unknown;
}

/** A module variable that only the probe can assign: the new value waits under token. */
export interface PendingBinding {
  pending: { scriptId: string; name: string; token: number };
}

export interface Knob {
  path: string;
  name: string;
  value: unknown;
  bounds: Bounds | null;
  start: unknown;
  kind: string;
  protected: boolean;
  [key: string]: unknown;
}
