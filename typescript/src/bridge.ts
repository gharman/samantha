/** Requests from Samantha's thread to the host's main thread. */

import type { MessagePort } from "node:worker_threads";

import type { FromHost, ToHost } from "./protocol.js";

/** The event loop gets this long to take a request before Samantha interrupts it. */
const GRACE_MS = 100;
/** The main thread must run JavaScript within this time, or the request is cancelled. */
const START_TIMEOUT_MS = 30_000;
/** A host function that returns a promise has this long to settle. */
const RESULT_TIMEOUT_MS = 120_000;

interface Waiting {
  resolve: (value: never) => void;
  reject: (error: Error) => void;
  bell: NodeJS.Timeout;
  limit: NodeJS.Timeout;
}

export class Bridge {
  private readonly port: MessagePort;
  private readonly ring: () => void;
  private readonly waiting = new Map<number, Waiting>();
  private id = 0;

  constructor(port: MessagePort, ring: () => void) {
    this.port = port;
    this.ring = ring;
  }

  call<T>(method: string, ...args: unknown[]): Promise<T> {
    const id = ++this.id;
    return new Promise<T>((resolve, reject) => {
      const bell = setInterval(this.ring, GRACE_MS);
      const limit = setTimeout(() => {
        this.finish(id)?.reject(
          new Error(
            `the main thread ran no JavaScript for ${START_TIMEOUT_MS / 1000}s ` +
              "(blocked in a native call?)",
          ),
        );
        this.port.postMessage({ type: "cancel", id } satisfies ToHost);
      }, START_TIMEOUT_MS);
      this.waiting.set(id, { resolve: resolve as (value: never) => void, reject, bell, limit });
      this.port.postMessage({ type: "call", id, method, args } satisfies ToHost);
    });
  }

  /** True when the note answered a request. */
  accept(note: FromHost): boolean {
    if (note.type === "started") {
      const waiting = this.waiting.get(note.id);
      if (!waiting) return true;
      clearInterval(waiting.bell);
      clearTimeout(waiting.limit);
      waiting.limit = setTimeout(() => {
        this.finish(note.id)?.reject(
          new Error(`the call did not settle in ${RESULT_TIMEOUT_MS / 1000}s`),
        );
      }, RESULT_TIMEOUT_MS);
      return true;
    }
    if (note.type === "result") {
      this.finish(note.id)?.resolve(note.value as never);
      return true;
    }
    if (note.type === "error") {
      this.finish(note.id)?.reject(new Error(note.error));
      return true;
    }
    return false;
  }

  private finish(id: number): Waiting | undefined {
    const waiting = this.waiting.get(id);
    this.waiting.delete(id);
    if (waiting) {
      clearInterval(waiting.bell);
      clearTimeout(waiting.limit);
    }
    return waiting;
  }
}
