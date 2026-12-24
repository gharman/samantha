/** A scripted model behind a real HTTP server, and real host programs to run. */

import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import type { AddressInfo } from "node:net";
import os from "node:os";
import path from "node:path";
import type { TestContext } from "node:test";

import type { Plan } from "../dist/llm.js";

export type Row = Record<string, unknown>;

export interface Request {
  kind: "cold_start" | "wake" | "plan" | "chat";
  prompt: string;
  /** The JSON part of the prompt. */
  context: Row;
  body: Row;
}

export interface Script {
  wake?: (request: Request) => Row;
  plan?: (request: Request) => Plan | Promise<Plan>;
  chat?: (request: Request) => string;
  /** The status and message of the model check, to simulate a refused key. */
  refuse?: [number, string];
}

export const HEALTHY = { assessment: "healthy", actions: [] };
export const THEORY = {
  summary: "(scripted model) a test host",
  architecture: ["main loop"],
  goals: [],
  watching: ["the printed metrics"],
  knob_candidates: [],
  protected: [],
  ambiguities: [],
};

/** A model server that speaks the Responses API. */
export class ScriptedModel {
  readonly requests: Request[] = [];
  url = "";
  private readonly script: Script;
  private readonly server: http.Server;

  constructor(script: Script = {}) {
    this.script = script;
    this.server = http.createServer((request, response) => {
      const chunks: Buffer[] = [];
      request.on("data", (chunk: Buffer) => chunks.push(chunk));
      request.on("end", () => {
        const answer = (status: number, body: unknown): void => {
          response.writeHead(status, { "Content-Type": "application/json" });
          response.end(JSON.stringify(body));
        };
        if (this.script.refuse) {
          const [status, message] = this.script.refuse;
          answer(status, { error: { message } });
        } else if (request.method === "GET") {
          answer(200, { id: "scripted" });
        } else {
          this.reply(JSON.parse(Buffer.concat(chunks).toString()) as Row).then(
            (text) =>
              answer(200, {
                status: "completed",
                // A reasoning record first, as the real API sends it.
                output: [{ type: "reasoning" }, { type: "message", content: [{ text }] }],
              }),
            (error: unknown) => answer(500, { error: { message: String(error) } }),
          );
        }
      });
    });
  }

  async start(t: TestContext): Promise<this> {
    await new Promise<void>((resolve) => this.server.listen(0, "127.0.0.1", resolve));
    this.url = `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`;
    t.after(() => {
      this.server.closeAllConnections();
      this.server.close();
    });
    return this;
  }

  count(kind: Request["kind"]): number {
    return this.requests.filter((request) => request.kind === kind).length;
  }

  private async reply(body: Row): Promise<string> {
    const [input] = body.input as { content: string }[];
    const prompt = input!.content;
    const name = (body.text as { format?: { name?: string } } | undefined)?.format?.name;
    const kind =
      name === "samantha_cold_start_analysis"
        ? "cold_start"
        : name === "samantha_wake"
          ? "wake"
          : name === "samantha_runtime_plan"
            ? "plan"
            : "chat";
    let context: Row = {};
    try {
      context = JSON.parse(prompt.slice(prompt.indexOf('{"'))) as Row;
    } catch {
      // A prompt with no JSON part, or with more text after it.
    }
    const request: Request = { kind, prompt, context, body };
    this.requests.push(request);
    if (kind === "cold_start") return JSON.stringify(THEORY);
    if (kind === "wake") return JSON.stringify(this.script.wake?.(request) ?? HEALTHY);
    if (kind === "plan") {
      return JSON.stringify((await this.script.plan?.(request)) ?? { reply: "Nothing to do." });
    }
    return this.script.chat?.(request) ?? "(scripted model) hello";
  }
}

/** One operation, with every field that the strict schema requires. */
export function operation(op: string, target: string | null, more: Row = {}): Row {
  const { value, args, kwargs, ...rest } = more;
  const encode = (item: unknown): string | null =>
    item === undefined ? null : JSON.stringify(item);
  return {
    op,
    effect: ["search", "inspect"].includes(op) ? "read" : "write",
    path: target,
    query: null,
    value_json: encode(value),
    args_json: encode(args),
    kwargs_json: encode(kwargs),
    lifetime: "process",
    duration_s: null,
    reason: "(scripted model)",
    ...rest,
  };
}

export function plan(reply: string, ...operations: Row[]): Plan {
  return { intent: "act", reply, done: true, lifetime: "process", operations };
}

export function temporaryFolder(t: TestContext): string {
  const folder = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "samantha-test-"));
  t.after(() => fs.rmSync(folder, { recursive: true, force: true }));
  return folder;
}

export class Host {
  readonly child: ChildProcess;
  readonly state: string;
  readonly runtime: string;
  stdout = "";
  stderr = "";
  private readonly exited: Promise<number | null>;

  constructor(t: TestContext, command: string[], environment: Row, cwd: string) {
    const folder = temporaryFolder(t);
    this.state = path.join(folder, "state");
    this.runtime = path.join(folder, "run");
    fs.mkdirSync(this.runtime, { mode: 0o700 });
    const { PATH, HOME } = process.env;
    this.child = spawn(process.execPath, command, {
      cwd,
      env: {
        PATH,
        HOME,
        SAMANTHA_STATE_DIR: this.state,
        XDG_RUNTIME_DIR: this.runtime,
        ...environment,
      } as NodeJS.ProcessEnv,
    });
    this.child.stdout!.on("data", (chunk: Buffer) => (this.stdout += chunk.toString()));
    this.child.stderr!.on("data", (chunk: Buffer) => (this.stderr += chunk.toString()));
    this.exited = new Promise((resolve) => this.child.on("close", resolve));
    t.after(() => {
      this.child.kill("SIGKILL");
      return this.exited;
    });
  }

  exit(): Promise<number | null> {
    return this.exited;
  }

  /** Wait until the output matches; the error shows everything that came instead. */
  async until(pattern: RegExp, seconds = 15): Promise<RegExpExecArray> {
    const deadline = Date.now() + seconds * 1000;
    for (;;) {
      const match = pattern.exec(this.stdout) ?? pattern.exec(this.stderr);
      if (match) return match;
      if (Date.now() > deadline || this.child.exitCode !== null) {
        throw new Error(
          `no ${pattern} in the output\n--- stdout\n${this.stdout}\n--- stderr\n${this.stderr}`,
        );
      }
      await sleep(20);
    }
  }

  stateFolder(): string {
    const [key] = fs.readdirSync(this.state);
    return path.join(this.state, key!);
  }

  journal(): Row[] {
    const folder = this.stateFolder();
    return fs
      .readdirSync(folder)
      .filter((name) => name.startsWith("journal-"))
      .flatMap((name) => fs.readFileSync(path.join(folder, name), "utf8").trim().split("\n"))
      .map((line) => JSON.parse(line) as Row);
  }

  socket(): string {
    return path.join(this.runtime, "samantha", `${this.child.pid}.sock`);
  }

  /** Send one chat line as the terminal client does, and wait for the reply. */
  async say(text: string, type = "command"): Promise<Row> {
    const client = net.createConnection(this.socket());
    try {
      const lines: string[] = [];
      let buffer = "";
      client.on("data", (chunk) => {
        const parts = (buffer + chunk.toString()).split("\n");
        buffer = parts.pop()!;
        lines.push(...parts);
      });
      await new Promise((resolve, reject) => {
        client.once("connect", resolve);
        client.once("error", reject);
      });
      client.write(`${JSON.stringify({ type, text })}\n`);
      for (let tries = 0; lines.length < 2 && tries < 1_500; tries += 1) await sleep(20);
      return JSON.parse(lines[1] ?? "{}") as Row;
    } finally {
      client.destroy();
    }
  }
}

export const HOSTS = path.join(import.meta.dirname, "hosts");

export function run(t: TestContext, script: string, environment: Row = {}, args: string[] = []): Host {
  const file = path.join(HOSTS, script);
  return new Host(t, [file, ...args], environment, path.dirname(file));
}

/** A host whose Samantha thinks with the scripted model, in act mode. */
export function act(t: TestContext, script: string, model: ScriptedModel, more: Row = {}): Host {
  return run(t, script, {
    SAMANTHA: "act",
    OPENAI_API_KEY: "test-key",
    SAMANTHA_BASE_URL: model.url,
    SAMANTHA_MODEL: "scripted",
    ...more,
  });
}

export function sleep(milliseconds: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, milliseconds));
}
