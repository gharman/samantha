#!/usr/bin/env node
/** Attach a terminal to a Samantha resident in a running process. */

import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { parseArgs } from "node:util";

import { message, resolveConfig } from "./config.js";
import { OpenAIModel } from "./llm.js";
import { runtimeDir } from "./runtime-dir.js";
import { Journal, readText, stateRoot, toJson, type Row } from "./state.js";

const USAGE = `usage: samantha [--list] [--pid PID]

Attach a terminal to the Samantha resident in a running program.

  --list     list the process ids of running residents
  --pid PID  connect to this process
  --help     show this text`;

const LEAVE = new Set(["bye", "quit", "exit"]);

interface Resident {
  pid: number;
  socket: string;
}

export function residents(): Resident[] {
  const folder = runtimeDir();
  let names: string[];
  try {
    names = fs.readdirSync(folder);
  } catch {
    return [];
  }
  const found: Resident[] = [];
  for (const name of names) {
    const pid = Number(/^(\d+)\.sock$/.exec(name)?.[1] ?? NaN);
    if (Number.isNaN(pid)) continue;
    const socket = path.join(folder, name);
    if (alive(pid)) found.push({ pid, socket });
    else removeStale(socket);
  }
  return found.sort((a, b) => a.pid - b.pid);
}

function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "EPERM";
  }
}

/** Remove files left by a resident that ended without orderly shutdown. */
function removeStale(socket: string): void {
  fs.rmSync(socket, { force: true });
  fs.rmSync(socket.replace(/\.sock$/, ".pid"), { force: true });
}

/** Lines of the socket, one at a time; null when the resident is gone. */
class Lines {
  private readonly ready: string[] = [];
  private waiting: ((line: string | null) => void) | null = null;
  private buffer = "";
  private ended = false;

  constructor(socket: net.Socket) {
    socket.setEncoding("utf8");
    socket.on("data", (chunk: string) => {
      const lines = (this.buffer + chunk).split("\n");
      this.buffer = lines.pop()!;
      this.ready.push(...lines);
      this.settle();
    });
    socket.on("close", () => {
      this.ended = true;
      this.settle();
    });
    socket.on("error", () => {});
  }

  next(): Promise<string | null> {
    return new Promise((resolve) => {
      this.waiting = resolve;
      this.settle();
    });
  }

  private settle(): void {
    if (!this.waiting || (!this.ready.length && !this.ended)) return;
    const resolve = this.waiting;
    this.waiting = null;
    resolve(this.ready.shift() ?? null);
  }
}

/** Prompts with arrow-key history, kept between sessions. */
class Prompt {
  private readonly file = path.join(os.homedir(), ".samantha", "cli-history-node");
  private readonly terminal: readline.Interface;
  private readonly lines: string[] = [];
  private waiting: ((line: string | null) => void) | null = null;
  private closed = false;

  constructor() {
    const history = readText(this.file).split("\n").filter(Boolean).reverse();
    this.terminal = readline.createInterface({
      input: process.stdin,
      output: process.stdout,
      history,
      historySize: 1_000,
    });
    this.terminal.on("line", (line) => {
      this.lines.push(line);
      this.settle();
    });
    this.terminal.on("close", () => {
      this.closed = true;
      this.settle();
    });
  }

  /** The next line; null at the end of the input or after Ctrl-C. */
  ask(prompt: string): Promise<string | null> {
    if (!this.closed) {
      this.terminal.setPrompt(prompt);
      this.terminal.prompt();
    }
    return new Promise((resolve) => {
      this.waiting = resolve;
      this.settle();
    });
  }

  private settle(): void {
    if (!this.waiting || (!this.lines.length && !this.closed)) return;
    const line = this.lines.shift() ?? null;
    const resolve = this.waiting;
    this.waiting = null;
    if (line?.trim()) this.remember(line);
    resolve(line);
  }

  private remember(line: string): void {
    try {
      fs.mkdirSync(path.dirname(this.file), { recursive: true, mode: 0o700 });
      const lines = [...readText(this.file).split("\n").filter(Boolean), line].slice(-1_000);
      fs.writeFileSync(this.file, `${lines.join("\n")}\n`, { mode: 0o600 });
    } catch {
      // History is a convenience.
    }
  }

  close(): void {
    this.terminal.close();
  }
}

async function connect({ pid, socket }: Resident): Promise<number> {
  const client = net.createConnection(socket);
  const connected = await new Promise<boolean>((resolve) => {
    client.once("connect", () => resolve(true));
    client.once("error", () => resolve(false));
  });
  if (!connected) {
    // A reused PID can look alive while nothing listens on the socket.
    removeStale(socket);
    console.log(`Samantha in process ${pid} is no longer running.`);
    return 1;
  }
  const incoming = new Lines(client);
  const hello = decode(await incoming.next());
  const show = (name: string): string => String(hello[name] ?? "unknown");
  console.log(`Connected to Samantha in process ${pid}`);
  console.log(`Project: ${show("root")} (${show("project")})`);
  console.log(`Mode: ${show("mode")} · Model: ${show("model")}\n`);
  const prompt = new Prompt();
  try {
    for (let line; (line = await prompt.ask("samantha> ")); ) {
      const kind = LEAVE.has(line.trim()) ? "bye" : "command";
      if (!client.writable) return await detached(prompt, hello, line, false);
      client.write(`${toJson({ type: kind, text: line })}\n`);
      console.log("Samantha is working…");
      const payload = await incoming.next();
      if (payload === null) return await detached(prompt, hello, line, true);
      const response = decode(payload);
      for (const notice of (response.notices as string[] | undefined) ?? []) {
        console.log(`⚑ ${notice}`);
      }
      console.log(`${String(response.reply || response.error || "No response.")}\n`);
      if (kind === "bye") break;
    }
    return 0;
  } finally {
    prompt.close();
    client.destroy();
  }
}

/** Continue a memory-backed conversation after the resident's process exits. */
async function detached(
  prompt: Prompt,
  hello: Row,
  pending: string,
  delivered: boolean,
): Promise<number> {
  console.log(`\nThe host process ${String(hello.pid ?? "unknown")} is no longer active.`);
  console.log(
    "Continuing in detached chat mode; live inspection and actions are unavailable.\n",
  );
  const note = delivered
    ? "The last message was sent, but the process ended before returning a response; its " +
      "effects are unknown and must not be claimed."
    : "The last message was not delivered to the resident process.";
  const root = String(hello.root ?? process.cwd());
  const config = resolveConfig(root);
  if (!config.apiKey) {
    console.log("Detached chat is unavailable because no model credentials were found.");
    return 0;
  }
  const model = new OpenAIModel(
    config.apiKey, String(hello.model ?? config.model), config.baseUrl, config.llmTimeout,
  );
  const state = stateRoot(String(hello.project ?? "unknown"), config.stateDir);
  const journal = new Journal(state, `detached-${Math.floor(Date.now() / 1000)}-${process.pid}`);
  const theory =
    readText(path.join(state, "model.md"), 30_000) || "No persisted project theory is available.";
  let history = detachedHistory(state);
  for (let line: string | null = pending; line && !LEAVE.has(line.trim()); ) {
    console.log("Samantha is working…");
    try {
      const reply = await model.chat(
        "The observed program has ended. Continue Samantha's conversation using persisted " +
          "project memory, but do not claim live inspection, runtime state, or actions. " +
          `${note} If this message requested an action, discuss what could be done after a ` +
          `new resident starts.\n\nProject root: ${root}\nPersisted theory:\n${theory}\n\n` +
          `Recent conversation:\n${toJson(history)}\n\nOperator: ${line}`,
      );
      console.log(`${reply}\n`);
      journal.write("chat", { direction: "in", text: line, detached: true });
      journal.write("chat", { direction: "out", text: reply, detached: true });
      history = [
        ...history, { direction: "in", text: line }, { direction: "out", text: reply },
      ].slice(-40);
    } catch (error) {
      console.log(`Detached model request failed: ${message(error)}\n`);
    }
    line = await prompt.ask("samantha (detached)> ");
  }
  journal.close();
  return 0;
}

export function detachedHistory(state: string, limit = 40): Row[] {
  const files = fs.readdirSync(state).filter((name) => /^journal-.*\.jsonl$/.test(name));
  const rows = files
    .sort()
    .slice(-5)
    .flatMap((name) => readText(path.join(state, name)).split("\n"))
    .map(decode)
    .filter((row) => row.type === "chat")
    .map(({ direction, text }) => ({ direction, text }));
  return rows.slice(-limit);
}

function decode(line: string | null): Row {
  try {
    return JSON.parse(line ?? "") as Row;
  } catch {
    return { error: "The resident sent an unreadable response." };
  }
}

function fail(text: string): number {
  console.error(`${USAGE}\nsamantha: error: ${text}`);
  return 2;
}

async function main(): Promise<number> {
  let options: { pid?: string; list?: boolean; help?: boolean };
  try {
    options = parseArgs({
      options: {
        pid: { type: "string" },
        list: { type: "boolean" },
        help: { type: "boolean", short: "h" },
      },
    }).values;
  } catch (error) {
    return fail(message(error));
  }
  if (options.help) {
    console.log(USAGE);
    return 0;
  }
  const found = residents();
  if (options.list) {
    for (const { pid } of found) console.log(pid);
    return 0;
  }
  if (options.pid !== undefined) {
    const chosen = found.find(({ pid }) => String(pid) === options.pid);
    return chosen ? connect(chosen) : fail("no running Samantha resident found");
  }
  if (found.length > 1) return fail("multiple residents are running; choose one with --pid");
  return found[0] ? connect(found[0]) : fail("no running Samantha resident found");
}

process.exitCode = await main();
