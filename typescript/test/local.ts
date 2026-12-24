/** Samantha's parts in one thread, for tests that need no host process. */

import type { TestContext } from "node:test";
import { MessageChannel, receiveMessageOnPort } from "node:worker_threads";

import { Agent } from "../dist/agent.js";
import { resolveConfig, type Config } from "../dist/config.js";
import type { Surroundings } from "../dist/context.js";
import { ActController } from "../dist/controller.js";
import type { Exposure } from "../dist/graph.js";
import type { Bounds } from "../dist/ledger.js";
import type { Completion, LanguageModel, Plan } from "../dist/llm.js";
import { Log } from "../dist/log.js";
import { RuntimeOperator, type Eyes, type Host } from "../dist/operator.js";
import type { FromHost, SamanthaMessage } from "../dist/protocol.js";
import { Journal } from "../dist/state.js";
import { StreamTaps } from "../dist/taps.js";
import { temporaryFolder, type Row } from "./helpers.ts";

/** The real agent behind its real port; the "main thread" is this one. */
export class LocalHost implements Host {
  readonly exposures = new Map<string, Exposure>();
  readonly taps = new StreamTaps(() => {});
  readonly notes: FromHost[] = [];
  readonly agent: Agent;
  private readonly port;
  private id = 0;

  constructor(t: TestContext) {
    const { port1, port2 } = new MessageChannel();
    this.port = port2;
    this.agent = new Agent(port1, this.exposures, this.taps);
    t.after(() => port1.close());
  }

  async call<T>(method: string, ...args: unknown[]): Promise<T> {
    const id = ++this.id;
    this.port.postMessage({ type: "call", id, method, args });
    this.agent.drain();
    for (;;) {
      const note = this.take();
      if (!note) {
        await new Promise((resolve) => setTimeout(resolve, 5));
      } else if (note.type === "result" && note.id === id) {
        return note.value as T;
      } else if (note.type === "error" && note.id === id) {
        throw new Error(note.error);
      } else if (note.type !== "started") {
        this.notes.push(note);
      }
    }
  }

  /** Messages that answer no request. */
  drainNotes(): FromHost[] {
    for (let note; (note = this.take()); ) this.notes.push(note);
    return this.notes;
  }

  expose(name: string, object: Row, key: string, bounds: Bounds | null = null): void {
    this.exposures.set(name, {
      name,
      get: () => object[key],
      set: (value) => {
        object[key] = value;
      },
      bounds,
      kind: "value",
      start: object[key],
    });
  }

  /** What the probe does for a module: its variables, here the fields of an object. */
  module(name: string, scope: Row, classes: Function[] = []): void {
    const { graph } = this.agent;
    graph.modules.push({ path: `module:${name}`, scriptId: name, scope, assignable: new Set(Object.keys(scope)) });
    for (const found of classes) graph.projectClasses.add(found);
  }

  private take(): FromHost | undefined {
    return (receiveMessageOnPort(this.port) as { message: FromHost } | undefined)?.message;
  }
}

/** Assigns a module variable of LocalHost.module as the probe does. */
export function localEyes(host: LocalHost): Eyes {
  return {
    survey: () => Promise.resolve(),
    refreshModules: () => Promise.resolve(),
    assign: ({ scriptId, name, token }) => {
      const { scope } = host.agent.graph.modules.find((module) => module.scriptId === scriptId)!;
      scope[name] = host.agent.swap(token, scope[name]);
      return Promise.resolve(host.agent.holds(token, scope[name]) ? null : "did not persist");
    },
  };
}

type Answer<T> = T | ((prompt: string) => T | Promise<T>);

/** Answers from a list; the last one repeats. An Error is thrown. */
export class FakeModel implements LanguageModel {
  readonly prompts: { kind: string; prompt: string }[] = [];
  plans: Answer<Plan | Error>[] = [{ reply: "Nothing to do.", operations: [] }];
  completions: Answer<Completion | Error>[] = [{ assessment: "healthy", actions: [] }];
  replies: Answer<string | Error>[] = ["fake reply"];
  refusal: Error | null = null;

  check(): Promise<void> {
    return this.refusal ? Promise.reject(this.refusal) : Promise.resolve();
  }

  complete(prompt: string, signature: string): Promise<Completion> {
    return this.answer(signature, prompt, this.completions);
  }

  chat(prompt: string): Promise<string> {
    return this.answer("chat", prompt, this.replies);
  }

  plan(prompt: string): Promise<Plan> {
    return this.answer("plan", prompt, this.plans);
  }

  count(kind: string): number {
    return this.prompts.filter((item) => item.kind === kind).length;
  }

  contexts(): Row[] {
    return this.prompts.filter((p) => p.kind === "plan").map((p) => JSON.parse(p.prompt) as Row);
  }

  private async answer<T>(kind: string, prompt: string, list: Answer<T | Error>[]): Promise<T> {
    this.prompts.push({ kind, prompt });
    const next = list.length > 1 ? list.shift()! : list[0]!;
    const value = typeof next === "function" ? await (next as (p: string) => T | Error)(prompt) : next;
    if (value instanceof Error) throw value;
    return value;
  }
}

export interface Parts {
  host: LocalHost;
  model: FakeModel;
  around: Surroundings;
  runtime: RuntimeOperator;
  controller: ActController;
  /** Samantha's log lines, as a host's own UI gets them. */
  messages: SamanthaMessage[];
}

export function parts(t: TestContext, settings: Partial<Config> = {}): Parts {
  const state = temporaryFolder(t);
  const config = { ...resolveConfig(state, {}, state), mode: "act" as const, ...settings };
  const messages: SamanthaMessage[] = [];
  const log = new Log("INFO", (note) => messages.push(note));
  // The tests read the messages; the terminal line is tested with real hosts.
  Object.assign(log, { print: () => {} });
  const journal = new Journal(state);
  t.after(() => journal.close());
  const host = new LocalHost(t);
  const around: Surroundings = {
    config, root: state, state, journal, log, host, activity: [], quietUntil: 0,
  };
  const model = new FakeModel();
  const runtime = new RuntimeOperator(host, localEyes(host), journal, log);
  return { host, model, around, runtime, controller: new ActController(around, model, runtime), messages };
}
