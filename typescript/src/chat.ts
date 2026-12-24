/** The operator's chat over a Unix socket: one JSON object per line. */

import fs from "node:fs";
import net from "node:net";
import path from "node:path";

import type { Cognition } from "./cognition.js";
import { message } from "./config.js";
import { Turns, type Surroundings } from "./context.js";
import { toJson, type Row } from "./state.js";

const KINDS = new Set([
  "hello", "status", "ask", "answer", "flag", "ack", "intent", "command", "bye",
]);

export class ChatServer {
  private readonly around: Surroundings;
  private readonly key: string;
  private readonly cognition: Cognition | null;
  private readonly folder: string;
  private readonly socket: string;
  private readonly server: net.Server;
  private stopped = false;
  // Several terminals may attach at once; their requests take turns.
  private readonly turns = new Turns();

  constructor(around: Surroundings, key: string, cognition: Cognition | null, folder: string) {
    this.around = around;
    this.key = key;
    this.cognition = cognition;
    this.folder = folder;
    this.socket = path.join(folder, `${process.pid}.sock`);
    this.server = net.createServer((client) => this.session(client));
  }

  async start(): Promise<void> {
    fs.mkdirSync(this.folder, { recursive: true, mode: 0o700 });
    if (fs.statSync(this.folder).mode & 0o077) {
      throw new Error("unsafe runtime directory permissions");
    }
    // A crashed earlier process with this reused PID may have left its socket.
    fs.rmSync(this.socket, { force: true });
    await new Promise<void>((resolve, reject) => {
      this.server.once("error", reject);
      this.server.listen(this.socket, resolve);
    });
    this.server.on("error", (error) => this.around.log.warning(`chat disabled: ${error.message}`));
    // A short program can end while the server starts.
    if (this.stopped) return this.stop();
    fs.chmodSync(this.socket, 0o600);
    fs.writeFileSync(this.pidFile(), toJson({ pid: process.pid, project: this.key }));
  }

  stop(): void {
    this.stopped = true;
    this.server.close();
    fs.rmSync(this.socket, { force: true });
    fs.rmSync(this.pidFile(), { force: true });
  }

  private pidFile(): string {
    return path.join(this.folder, `${process.pid}.pid`);
  }

  private session(client: net.Socket): void {
    const { config, root } = this.around;
    client.setEncoding("utf8");
    // One operator's disconnect must never end the chat.
    client.on("error", () => client.destroy());
    send(client, "hello", {
      mode: config.mode, project: this.key, pid: process.pid, root, model: config.model,
    });
    let buffer = "";
    client.on("data", (chunk: string) => {
      const lines = (buffer + chunk).split("\n");
      buffer = lines.pop()!;
      for (const line of lines) void this.request(client, line);
    });
  }

  private async request(client: net.Socket, line: string): Promise<void> {
    const { config, journal, log } = this.around;
    let request: Row;
    try {
      request = JSON.parse(line) as Row;
      if (!KINDS.has(String(request.type))) return;
    } catch {
      return;
    }
    journal.write("chat", { direction: "in", text: toJson(request) });
    let response: Row;
    try {
      response = await this.turns.take(() => this.handle(request));
    } catch (error) {
      log.warning(`chat request failed: ${message(error)}`);
      response = { ok: false, mode: config.mode, error: `Samantha could not answer: ${message(error)}` };
    }
    journal.write("chat", { direction: "out", text: toJson(response) });
    send(client, "status", response);
    if (request.type === "bye") client.end();
  }

  private async handle(request: Row): Promise<Row> {
    const { config, state } = this.around;
    const text = String(request.text ?? "");
    const reply = (words: string, extra: Row = {}): Row => ({
      ok: true, mode: config.mode, reply: words, ...extra,
    });
    // An explicit command, so questions like "goal of this app?" reach the model.
    const goal = /^\/goal(?:\s+([\s\S]*))?$/.exec(text);
    if (goal) {
      const wanted = goal[1]?.trim();
      if (!wanted) return reply(`Current goal: ${config.goal ?? "not set"}`);
      config.goal = wanted;
      if (request.persist) fs.appendFileSync(path.join(state, "goals.md"), `${wanted}\n`);
      return reply(`Goal updated: ${wanted}`);
    }
    const resolve = /^\/resolve(?:\s+([\s\S]*))?$/.exec(text);
    if (resolve) return reply(this.resolve(resolve[1]?.trim() ?? ""));
    if (request.type === "bye") return reply("Bye.");
    if (text && this.cognition) {
      const answer = await this.cognition.chat(text);
      return reply(answer, { notices: this.cognition.drainNotices() });
    }
    if (config.mode === "observe") {
      return reply(
        "Samantha is in observe mode, which has no conversation; set SAMANTHA=advise " +
          "(or act) and restart the host.",
      );
    }
    return reply("Cognition is dormant; configure OPENAI_API_KEY in .env.");
  }

  /** The operator closes open flags: '/resolve <id>' or '/resolve all'. */
  private resolve(target: string): string {
    const flags = this.cognition?.openFlags ?? new Map<string, { summary?: string }>();
    if (!target) {
      const list = [...flags].map(([id, flag]) => `${id}: ${flag.summary ?? ""}`);
      return list.join("\n") || "No open flags.";
    }
    const ids = target === "all" ? [...flags.keys()] : target.split(/\s+/);
    const closed = ids.filter((id) => this.cognition?.resolveFlag(id, "operator"));
    return closed.length ? `Resolved: ${closed.join(", ")}` : "No such open flag.";
  }
}

function send(client: net.Socket, type: string, fields: Row): void {
  if (client.writable) client.write(`${toJson({ type, ...fields })}\n`);
}
