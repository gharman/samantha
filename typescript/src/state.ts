/** Human-readable, home-directory resident state. */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const REDACTIONS: RegExp[] = [
  /(api[_-]?key|token|secret|passw(?:or)?d)\s*[:=]\s*\S+/gi,
  /sk-[A-Za-z0-9]{8,}/g,
  /AKIA[0-9A-Z]{16}/g,
  /Bearer\s+\S+/gi,
];

export type Row = Record<string, unknown>;

export function redact<T>(value: T): T {
  if (typeof value === "string") {
    let text: string = value;
    for (const pattern of REDACTIONS) {
      text = text.replace(pattern, (_all, name: unknown) =>
        typeof name === "string" ? `${name}=[REDACTED]` : "[REDACTED]",
      );
    }
    return text as T;
  }
  if (Array.isArray(value)) return value.map((item) => redact(item)) as T;
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, redact(item)]),
    ) as T;
  }
  return value;
}

/** JSON.stringify writes NaN and Infinity as null, which would hide the evidence. */
export function toJson(value: unknown, indent?: number): string {
  return JSON.stringify(
    value,
    (_key, item: unknown) => {
      if (typeof item === "number" && !Number.isFinite(item)) return String(item);
      if (typeof item === "bigint") return item.toString();
      return item;
    },
    indent,
  );
}

export function stateRoot(key: string, override?: string | null): string {
  const chosen = override || process.env.SAMANTHA_STATE_DIR;
  const base = chosen || path.join(os.homedir(), ".samantha");
  const folder = path.join(base, key);
  fs.mkdirSync(folder, { recursive: true });
  if (!chosen) {
    try {
      fs.chmodSync(base, 0o700);
      fs.chmodSync(folder, 0o700);
    } catch {
      // Not the owner, or a file system without modes.
    }
  }
  return folder;
}

export function runStamp(now: Date = new Date()): string {
  return now.toISOString().replace(/[-:]/g, "").replace(/\.\d+Z$/, "Z");
}

export class Journal {
  readonly runId: string;
  readonly path: string;
  private seq = 0;
  private fd: number | null = null;
  // Chat keeps its own buffer so bursts of metric rows cannot evict the conversation.
  private readonly recentRows: Row[] = [];
  private readonly chatRows: Row[] = [];

  constructor(root: string, runId?: string) {
    this.runId = runId ?? `${runStamp()}-${process.pid}`;
    this.path = path.join(root, `journal-${this.runId}.jsonl`);
  }

  write(type: string, fields: Row): Row {
    this.seq += 1;
    const row = redact({
      ts: new Date().toISOString(),
      run_id: this.runId,
      seq: this.seq,
      type,
      ...fields,
    }) as Row;
    this.fd ??= fs.openSync(this.path, "a", 0o600);
    fs.writeSync(this.fd, toJson(row) + "\n");
    push(this.recentRows, row, 200);
    if (type === "chat") push(this.chatRows, row, 100);
    return row;
  }

  recent(limit = 50, type?: string): Row[] {
    const rows =
      type === "chat"
        ? this.chatRows
        : this.recentRows.filter((row) => type === undefined || row.type === type);
    return rows.slice(-limit);
  }

  close(): void {
    if (this.fd !== null) fs.closeSync(this.fd);
    this.fd = null;
  }
}

/** Append to a bounded list. */
export function push<T>(list: T[], item: T, limit: number): void {
  list.push(item);
  if (list.length > limit) list.splice(0, list.length - limit);
}

export function loadJson<T>(file: string, fallback: T): T {
  try {
    return JSON.parse(fs.readFileSync(file, "utf8")) as T;
  } catch {
    return fallback;
  }
}

export function saveJson(file: string, value: unknown): void {
  const temporary = `${file}.tmp`;
  fs.writeFileSync(temporary, toJson(redact(value), 2) + "\n");
  fs.renameSync(temporary, file);
}

export function readText(file: string, limit = Infinity): string {
  try {
    return fs.readFileSync(file, "utf8").slice(0, limit);
  } catch {
    return "";
  }
}
