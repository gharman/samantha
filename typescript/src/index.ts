/**
 * Samantha lives inside your Node program.
 *
 *     import * as samantha from "samantha"; // she starts here
 */

import {
  isMainThread,
  MessageChannel,
  Worker,
  type MessagePort,
} from "node:worker_threads";
import inspector from "node:inspector";
import type { Cluster } from "node:cluster";

import { Agent, describeError } from "./agent.js";
import { resolveConfig, truthy } from "./config.js";
import type { Exposure } from "./graph.js";
import { discoverProject, isFile } from "./identity.js";
import type { Bounds } from "./ledger.js";
import {
  AGENT,
  BACKLOG,
  BACKLOG_LIMIT,
  FINISHED,
  type FromHost,
  type ResidentData,
  type SamanthaMessage,
} from "./protocol.js";
import { redact, stateRoot } from "./state.js";
import { StreamTaps } from "./taps.js";

export type { SamanthaMessage } from "./protocol.js";

export interface KnobOptions {
  /** The lowest and highest value that Samantha may set. */
  bounds?: Bounds;
  kind?: string;
}

export interface KnobAccess<T> extends KnobOptions {
  get?: () => T;
  set: (value: T) => void;
}

/** How long the host waits at exit for Samantha to write her last journal rows. */
const EXIT_WAIT_MS = 1_000;

const exposures = new Map<string, Exposure>();
const listeners = new Set<(message: SamanthaMessage) => void>();
let post: ((note: FromHost) => void) | null = null;

/**
 * Declare a knob that Samantha prefers in act mode, with optional hard bounds. Its
 * value now is its starting value.
 *
 *     samantha.expose("learning_rate", config, "lr", { bounds: [1e-5, 0.1] });
 *     samantha.expose("speed", { get: () => speed, set: (v: number) => { speed = v; } });
 */
export function expose<T extends object, K extends keyof T & string>(
  name: string,
  object: T,
  key: K,
  options?: KnobOptions,
): void;
export function expose<T>(name: string, access: KnobAccess<T>): void;
export function expose(
  name: string,
  target: object,
  key?: string,
  options: KnobOptions = {},
): void {
  const access: KnobAccess<unknown> =
    key === undefined
      ? (target as KnobAccess<unknown>)
      : {
          ...options,
          get: () => Reflect.get(target, key) as unknown,
          set: (value) => {
            if (!Reflect.set(target, key, value)) throw new TypeError(`${key} is read-only`);
          },
        };
  if (typeof access.set !== "function") {
    throw new TypeError("expose needs an object and a key, or a set function");
  }
  const bounds = access.bounds ?? null;
  let start: unknown;
  try {
    start = access.get?.();
  } catch {
    // A broken getter must not stop the declaration.
  }
  exposures.set(name, {
    name,
    get: access.get ?? null,
    set: access.set,
    bounds,
    kind: access.kind ?? "value",
    start,
  });
  post?.({ type: "expose", name, bounds });
}

/** State the operator goal. */
export function goal(text: string): void {
  post?.({ type: "goal", text });
}

/** Write a note to the journal. */
export function event(text: string): void {
  post?.({ type: "event", text });
}

/** Pause the wakes and their findings; the chat keeps working. */
export function silence(minutes = 30): void {
  post?.({ type: "silence", until: Date.now() / 1000 + minutes * 60 });
}

/** Show Samantha's messages in your own UI. Returns a function that unsubscribes. */
export function onMessage(listener: (message: SamanthaMessage) => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

function shouldArm(): boolean {
  // The inspector reaches the main thread only, so a worker has no resident.
  if (!isMainThread || process.env.SAMANTHA === "off" || AGENT in globalThis) return false;
  // Cluster workers run the main script again, as Python's multiprocessing does.
  const child =
    process.channel !== undefined &&
    (process.getBuiltinModule("node:cluster") as unknown as Cluster).isWorker;
  return !child || truthy(process.env.SAMANTHA_ARM_CHILDREN);
}

function arm(): void {
  const script = process.argv[1];
  const entry = script && isFile(script) ? script : null;
  const { root, key } = discoverProject(entry);
  const config = resolveConfig(root);
  if (config.mode === "off") return;
  const state = stateRoot(key, config.stateDir);
  const shared = new SharedArrayBuffer(8);
  const slots = new Int32Array(shared);
  const requests = new MessageChannel();
  const events = new MessageChannel();

  const taps = new StreamTaps((source, text) => {
    if (Atomics.load(slots, BACKLOG) >= BACKLOG_LIMIT) return;
    Atomics.add(slots, BACKLOG, 1);
    requests.port1.postMessage({ type: "line", source, text } satisfies FromHost);
  });
  const agent = new Agent(requests.port1, exposures, taps);
  const worker = startWorker(
    { config, root, key, state, entry, shared, debuggerAttached: inspector.url() !== undefined },
    requests.port2,
    events.port2,
  );
  Object.defineProperty(globalThis, AGENT, { value: agent, configurable: true });

  let running = true;
  const disarm = (reason?: unknown): void => {
    if (!running) return;
    running = false;
    post = null;
    taps.stop();
    requests.port1.close();
    events.port1.close();
    if (reason !== undefined) reportDisabled(reason);
  };
  worker.on("error", disarm);
  worker.on("exit", () => disarm());
  worker.unref();

  requests.port1.on("message", (request) => agent.drain(request));
  requests.port1.unref();
  events.port1.on("message", (note: SamanthaMessage) => {
    for (const listener of listeners) listener(note);
  });
  events.port1.unref();

  taps.start();
  post = (note) => agent.post(note);
  process.on("uncaughtExceptionMonitor", (error) => {
    // Node prints the error past process.stderr, so the tap does not see it.
    const text = error instanceof Error ? (error.stack ?? String(error)) : String(error);
    for (const line of `ERROR Uncaught ${text}`.split("\n").slice(0, 40)) {
      post?.({ type: "line", source: "exception", text: line });
    }
  });
  process.on("exit", () => {
    if (!running) return;
    post?.({ type: "exit" });
    Atomics.wait(slots, FINISHED, 0, EXIT_WAIT_MS);
  });
}

function startWorker(
  data: Omit<ResidentData, "port" | "events">,
  port: MessagePort,
  events: MessagePort,
): Worker {
  return new Worker(new URL("./resident.js", import.meta.url), {
    name: "samantha",
    workerData: { ...data, port, events } satisfies ResidentData,
    transferList: [port, events],
    // The host's loader flags (--import, --require) are for the host's code.
    execArgv: [],
  });
}

/** Say once why the resident is missing, without touching the host. */
function reportDisabled(error: unknown): void {
  if (truthy(process.env.SAMANTHA_QUIET)) return;
  try {
    process.stderr.write(`[samantha] disabled: ${redact(describeError(error))}\n`);
  } catch {
    // No stderr.
  }
}

if (shouldArm()) {
  try {
    arm();
  } catch (error) {
    // Importing samantha must never break the host.
    reportDisabled(error);
  }
}
