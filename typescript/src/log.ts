/** Samantha's terminal lines and the messages for the host's own UI. */

import fs from "node:fs";

import type { SamanthaMessage } from "./protocol.js";

const LEVELS: Record<string, number> = {
  DEBUG: 10, INFO: 20, WARNING: 30, ERROR: 40, CRITICAL: 50, OFF: Infinity,
};
const KINDS = ["flag", "question", "proposal", "acted"] as const;

export class Log {
  private readonly threshold: number;
  private readonly deliver: (message: SamanthaMessage) => void;

  constructor(level: string, deliver: (message: SamanthaMessage) => void) {
    this.threshold = LEVELS[level] ?? LEVELS.INFO!;
    this.deliver = deliver;
  }

  info(text: string): void {
    if (this.threshold > LEVELS.INFO!) return;
    const kind = KINDS.find((name) => text.startsWith(`${name}: `));
    this.print(text);
    this.deliver({ kind: kind ?? "info", text: kind ? text.slice(kind.length + 2) : text });
  }

  warning(text: string): void {
    if (this.threshold > LEVELS.WARNING!) return;
    this.print(text);
    this.deliver({ kind: "warning", text });
  }

  /** Straight to the file descriptor: the host's tap never sees Samantha's own lines. */
  private print(text: string): void {
    const line = Buffer.from(`[samantha] ${text}\n`);
    for (let offset = 0, tries = 0; offset < line.length && tries < 50; ) {
      try {
        offset += fs.writeSync(2, line, offset);
      } catch (error) {
        // A non-blocking terminal or pipe can be full for a moment.
        if ((error as NodeJS.ErrnoException).code !== "EAGAIN") return;
        tries += 1;
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5);
      }
    }
  }
}
