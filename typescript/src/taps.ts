/** Transparent stdout and stderr taps on the host's main thread. */

import { randomUUID } from "node:crypto";

export interface RewriteRule {
  id: string;
  match: string;
  replace: string;
  source: "stdout" | "stderr" | null;
  lifetime: string;
  applications: number;
}

type Write = typeof process.stdout.write;

export class StreamTaps {
  private readonly emit: (source: string, line: string) => void;
  private readonly rules: RewriteRule[] = [];
  private readonly restores: (() => void)[] = [];
  private active = true;

  constructor(emit: (source: string, line: string) => void) {
    this.emit = emit;
  }

  start(): void {
    this.tap(process.stdout, "stdout");
    this.tap(process.stderr, "stderr");
  }

  stop(): void {
    this.active = false;
    for (const restore of this.restores.splice(0)) restore();
  }

  addRewrite(
    match: string,
    replace: string,
    source: unknown = null,
    lifetime = "process",
  ): RewriteRule {
    if (source !== null && source !== "stdout" && source !== "stderr") {
      throw new Error("output source must be stdout, stderr, or null");
    }
    if (!["one_shot", "process", "contextual", "temporary"].includes(lifetime)) {
      throw new Error("unsupported output rewrite lifetime");
    }
    const id = randomUUID().slice(0, 8);
    const rule: RewriteRule = { id, match, replace, source, lifetime, applications: 0 };
    this.rules.push(rule);
    return { ...rule };
  }

  removeRewrite(id: string): boolean {
    const index = this.rules.findIndex((rule) => rule.id === id);
    if (index >= 0) this.rules.splice(index, 1);
    return index >= 0;
  }

  /**
   * Only `write` is replaced, on the stream object itself: isTTY, columns, fd and the
   * rest stay as they are, so terminal-aware libraries see the same stream.
   */
  private tap(stream: NodeJS.WriteStream, source: "stdout" | "stderr"): void {
    const own = Object.getOwnPropertyDescriptor(stream, "write");
    const original = stream.write as Write;
    const lines = new LineBuffer((line) => this.emit(source, line));
    const decoder = new TextDecoder();
    const taps = this;
    const tapped = function (this: NodeJS.WriteStream, chunk: unknown, ...rest: unknown[]) {
      if (!taps.active) return Reflect.apply(original, this, [chunk, ...rest]) as boolean;
      const rendered = typeof chunk === "string" ? taps.rewrite(chunk, source) : chunk;
      const result = Reflect.apply(original, this, [rendered, ...rest]) as boolean;
      try {
        if (typeof rendered === "string") lines.push(rendered);
        else if (rendered instanceof Uint8Array) {
          lines.push(decoder.decode(rendered, { stream: true }));
        }
      } catch {
        // Watching must never break the host's own output.
      }
      return result;
    } as Write;
    stream.write = tapped;
    this.restores.push(() => {
      // Something else may have wrapped the stream after us; then stay, inert.
      if (stream.write !== tapped) return;
      if (own) Object.defineProperty(stream, "write", own);
      else delete (stream as { write?: Write }).write;
    });
  }

  private rewrite(text: string, source: string): string {
    for (const rule of [...this.rules]) {
      if (rule.source !== null && rule.source !== source) continue;
      if (!text.includes(rule.match)) continue;
      text = text.replaceAll(rule.match, () => rule.replace);
      rule.applications += 1;
      if (rule.lifetime === "one_shot") this.removeRewrite(rule.id);
    }
    return text;
  }
}

export class LineBuffer {
  private buffer = "";
  private lastFrame = -Infinity;
  private readonly emit: (line: string) => void;

  constructor(emit: (line: string) => void) {
    this.emit = emit;
  }

  push(text: string): void {
    const pieces = (this.buffer + text).split("\n");
    // Program output without a newline must not grow without bound.
    this.buffer = pieces.pop()!.slice(-20_000);
    for (const line of pieces) this.emit(line.replace(/\r$/, "").slice(0, 20_000));
    // A progress bar redraws one line with \r: sample it at most once per second.
    if (this.buffer.includes("\r") && performance.now() - this.lastFrame >= 1_000) {
      this.emit(this.buffer.slice(this.buffer.lastIndexOf("\r") + 1));
      this.lastFrame = performance.now();
    }
  }
}
