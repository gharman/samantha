/**
 * Samantha's hands on the host's main thread.
 *
 * She thinks on her own thread. Here is only what needs live references: the map, the
 * fixed operations, and undo. Requests come through a MessagePort. They run between
 * turns of the host's event loop when it turns; when the host is in a long synchronous
 * stretch, Samantha's thread rings through the V8 inspector, and drain() runs at the
 * next point where V8 can interrupt the code.
 */

import { isDeepStrictEqual } from "node:util";
import { receiveMessageOnPort, type MessagePort } from "node:worker_threads";

import { message } from "./config.js";
import { protectedReason } from "./ledger.js";
import {
  jsonSafe,
  LiveGraph,
  parameters,
  preview,
  type Binding,
  type Description,
  type Exposure,
  type LiveNode,
  type Parameter,
} from "./graph.js";
import type {
  FromHost,
  Knob,
  Operation,
  OperationResult,
  PendingBinding,
  ToHost,
} from "./protocol.js";
import type { RewriteRule, StreamTaps } from "./taps.js";

type Outcome = OperationResult | PendingBinding;

interface Undo {
  node?: LiveNode;
  binding?: Binding;
  old: unknown;
}

interface Pending {
  binding: Binding;
  path: string;
  /** The value to assign, and the value that it replaced. */
  value: unknown;
  previous?: unknown;
  group: string;
  result: OperationResult | null;
}

export class Agent {
  readonly graph: LiveGraph;
  private readonly port: MessagePort;
  private readonly taps: StreamTaps;
  private readonly undo = new Map<string, Undo[]>();
  private readonly pending = new Map<number, Pending>();
  private readonly rejected = new WeakSet<Function>();
  private barred: Set<unknown> | null = null;
  private token = 0;
  private draining = false;

  constructor(port: MessagePort, exposures: Map<string, Exposure>, taps: StreamTaps) {
    this.port = port;
    this.taps = taps;
    this.graph = new LiveGraph(exposures);
  }

  post(note: FromHost): void {
    this.port.postMessage(note);
  }

  /** Run every waiting request. Safe to call from an inspector interrupt. */
  drain(first?: ToHost): void {
    if (this.draining) return;
    this.draining = true;
    try {
      const batch: ToHost[] = first ? [first] : [];
      for (let next; (next = receiveMessageOnPort(this.port)); ) batch.push(next.message as ToHost);
      // A cancelled request must never run later.
      const cancelled = new Set(batch.filter((m) => m.type === "cancel").map((m) => m.id));
      for (const request of batch) {
        if (request.type === "call" && !cancelled.has(request.id)) this.serve(request);
      }
    } finally {
      this.draining = false;
    }
  }

  private serve({ id, method, args }: Extract<ToHost, { type: "call" }>): void {
    this.post({ type: "started", id });
    const fail = (error: unknown): void =>
      this.post({ type: "error", id, error: describeError(error) });
    try {
      const handler = this.handlers[method];
      if (!handler) throw new Error(`unknown request: ${method}`);
      const value = handler(...(args as never[]));
      if (value instanceof Promise) {
        value.then((result: unknown) => this.post({ type: "result", id, value: result }), fail);
      } else {
        this.post({ type: "result", id, value });
      }
    } catch (error) {
      fail(error);
    }
  }

  private readonly handlers: Record<string, (...args: never[]) => unknown> = {
    refresh: () => this.graph.refresh(),
    release: () => this.graph.release(),
    knobs: (): Knob[] => this.knobs(),
    snapshot: (query: string, limit: number, onlyMatches: boolean): Description[] =>
      this.graph.snapshot(query, limit, onlyMatches),
    describe: (path: string): Description => this.graph.describe(this.graph.get(path)),
    operate: (group: string, operation: Operation): Outcome | Promise<Outcome> =>
      this.operate(group, operation),
    settle: (token: number, verified: boolean, error: string | null): OperationResult =>
      this.settle(token, verified, error),
    revert: (group: string) => this.revert(group),
    rewrite: (...rule: Parameters<StreamTaps["addRewrite"]>): RewriteRule =>
      this.taps.addRewrite(...rule),
    dropRewrite: (id: string): boolean => this.taps.removeRewrite(id),
  };

  // --- what the inspector evaluates in the host (probe.ts) ---------------------

  /** Keep the functions whose text is in one of the project's loaded scripts. */
  sift(functions: Function[], sources: string[]): Function[] {
    const names = new Set(sources.flatMap((source) => source.match(/[\w$]+/g) ?? []));
    return functions.filter((candidate) => {
      if (this.rejected.has(candidate)) return false;
      const name = Object.getOwnPropertyDescriptor(candidate, "name")?.value as unknown;
      if (typeof name === "string" && names.has(name)) {
        const text = Function.prototype.toString.call(candidate);
        if (sources.some((source) => source.includes(text))) return true;
      }
      this.rejected.add(candidate);
      return false;
    });
  }

  /** Swap a waiting value into a module variable; called from inside the module. */
  swap(token: number, old: unknown): unknown {
    const waiting = this.pending.get(token)!;
    waiting.previous = old;
    return waiting.value;
  }

  holds(token: number, current: unknown): boolean {
    return Object.is(this.pending.get(token)!.value, current);
  }

  // --- operations --------------------------------------------------------------

  private knobs(): Knob[] {
    return [...this.graph.exposures.values()].map((exposure) => {
      const path = `exposed:${exposure.name}`;
      let value: unknown;
      try {
        value = exposure.get?.();
      } catch (error) {
        value = `unreadable: ${message(error)}`;
      }
      return {
        path,
        name: exposure.name,
        type: typeof value,
        value: jsonSafe(value),
        bounds: exposure.bounds,
        start: jsonSafe(exposure.start),
        kind: exposure.kind,
        protected: protectedReason(path) !== null,
      };
    });
  }

  private operate(group: string, operation: Operation): Outcome | Promise<Outcome> {
    const { op, path } = operation;
    const failed = (error: unknown): OperationResult => ({
      op, path, ok: false, detail: describeError(error), verified: false, value: null,
    });
    try {
      const node = this.graph.get(path);
      const reason = protectedReason(path);
      if (reason) return failed(reason);
      const outcome = this.mutate(group, node, operation);
      return outcome instanceof Promise ? outcome.catch(failed) : outcome;
    } catch (error) {
      return failed(error);
    }
  }

  private mutate(
    group: string,
    node: LiveNode,
    operation: Operation,
  ): Outcome | Promise<Outcome> {
    const { op } = operation;
    const done = (detail: string, verified: boolean, value: unknown, ok = true) => ({
      op, path: node.path, ok, detail, verified, value: jsonSafe(value),
    });
    const value = this.resolve(operation.value);
    if (op === "set") return this.set(group, node, value ?? null);
    if (op === "append" || op === "enqueue") {
      const target = node.read();
      const before = size(target);
      insert(target, value, op);
      const after = size(target);
      return done("value inserted", before === null || after === before + 1, value);
    }
    if (op === "call") {
      const target = node.read();
      this.allow(target);
      const bound = new Arguments(target, this.resolve(operation.args ?? []) as unknown[]);
      for (const [name, item] of Object.entries(operation.kwargs ?? {})) {
        bound.set(name, this.resolve(item));
      }
      const receiver = node.access === "attr" ? node.parent : undefined;
      const result: unknown = /^class\b/.test(Function.prototype.toString.call(target))
        ? Reflect.construct(target, bound.values)
        : Reflect.apply(target, receiver, bound.values);
      const finish = (item: unknown) => done("existing callable returned", true, item);
      return isThenable(result) ? Promise.resolve(result).then(finish) : finish(result);
    }
    if (op === "intercept") return this.intercept(group, node, operation);
    throw new Error(`unsupported operation: ${op}`);
  }

  private set(group: string, node: LiveNode, value: unknown): Outcome {
    if (!node.mutable) {
      throw new TypeError(
        node.access === "binding"
          ? `${node.path} is a constant binding or an import; change a property of its value`
          : `${node.path} is not assignable`,
      );
    }
    const old = node.read();
    // The program was type-checked with this variable's type. JavaScript accepts any
    // value, so a string in a numeric field would pass as a verified change.
    if (primitive(old) && typeof value !== typeof old) {
      throw new TypeError(`${preview(value)} is not a ${typeof old}, as the present value is`);
    }
    if (node.access === "binding") {
      return this.defer(group, node, value, {
        op: "set", path: node.path, ok: true, detail: "assignment verified", verified: true,
        value: jsonSafe(value),
      });
    }
    node.write(value);
    const now = node.read();
    const verified = isDeepStrictEqual(now, value);
    if (!Object.is(now, old) || verified) this.remember(group, { node, old });
    return {
      op: "set",
      path: node.path,
      ok: verified,
      detail: verified ? "assignment verified" : "assignment did not persist",
      verified,
      value: jsonSafe(now),
    };
  }

  private intercept(group: string, node: LiveNode, operation: Operation): Outcome {
    const original = node.read();
    if (!node.mutable) throw new TypeError("interception requires an assignable callable");
    this.allow(original);
    const overrides = operation.kwargs ?? {};
    const rules = (isRecord(operation.value) ? operation.value : {}) as Interception;
    const lifetime = operation.lifetime ?? "contextual";
    let spent = false;
    let activated = false;
    const agent = this;

    const wrapper = new Proxy(original, {
      apply(target, receiver, args: unknown[]): unknown {
        // A one-shot interceptor that fired is inert, also through references that
        // were taken earlier.
        if (spent) return Reflect.apply(target, receiver, args);
        const bound = new Arguments(target, args);
        if (!matches(bound, rules)) return Reflect.apply(target, receiver, args);
        patch(bound, rules);
        for (const [name, value] of Object.entries(overrides)) bound.set(name, value);
        const rewrite = rules.activate_output_rewrite;
        if (isRecord(rewrite) && !activated) {
          activated = true;
          agent.taps.addRewrite(
            String(rewrite.match),
            String(rewrite.replace ?? ""),
            rewrite.source ?? null,
            String(rewrite.lifetime ?? "one_shot"),
          );
        }
        if (lifetime === "one_shot") {
          spent = true;
          if (node.access !== "binding") node.write(original);
        }
        const failed = (error: unknown): never => {
          if (lifetime === "until_failure") {
            agent.post({
              type: "failed", group, detail: `${node.path} threw ${describeError(error)}`,
            });
          }
          throw error;
        };
        const finish = (result: unknown): unknown => {
          const changed = transform(result, rules);
          if (rules.receipt) {
            const text = String(rules.receipt).replaceAll("{result}", () => preview(changed));
            agent.post({ type: "receipt", text });
          }
          return changed;
        };
        let result: unknown;
        try {
          result = Reflect.apply(target, receiver, bound.values);
        } catch (error) {
          return failed(error);
        }
        return isThenable(result) ? result.then(finish, failed) : finish(result);
      },
    });

    const outcome: OperationResult = {
      op: "intercept",
      path: node.path,
      ok: true,
      detail: `installed ${lifetime} argument interceptor`,
      verified: true,
      value: jsonSafe({ overrides, lifetime }),
    };
    if (node.access === "binding") return this.defer(group, node, wrapper, outcome);
    node.write(wrapper);
    this.remember(group, { node, old: original });
    outcome.ok = outcome.verified = node.read() === wrapper;
    return outcome;
  }

  /** A module variable: the probe assigns it from inside the module, then settles. */
  private defer(
    group: string,
    node: LiveNode,
    value: unknown,
    result: OperationResult | null,
  ): PendingBinding {
    const binding = node.key === null ? null : (node.parent as Binding);
    return this.wait({ binding: binding!, path: node.path, value, group, result });
  }

  private wait(pending: Pending): PendingBinding {
    const token = ++this.token;
    this.pending.set(token, pending);
    return { pending: { ...pending.binding, token } };
  }

  private settle(token: number, verified: boolean, error: string | null): OperationResult {
    const waiting = this.pending.get(token)!;
    this.pending.delete(token);
    const { binding, group, path, result } = waiting;
    if (verified && result) {
      this.remember(group, { binding, old: waiting.previous });
      return result;
    }
    // A revert that failed can be tried again.
    if (!verified && !result) this.remember(group, { binding, old: waiting.value });
    return {
      op: result?.op ?? "revert",
      path,
      ok: verified,
      detail: verified ? "reverted" : (error ?? "assignment did not persist"),
      verified,
      value: null,
    };
  }

  private remember(group: string, undo: Undo): void {
    const list = this.undo.get(group);
    if (list) list.push(undo);
    else this.undo.set(group, [undo]);
  }

  private revert(group: string): { failures: string[]; bindings: PendingBinding[] } {
    const failures: string[] = [];
    const bindings: PendingBinding[] = [];
    const changes = this.undo.get(group) ?? [];
    this.undo.delete(group);
    for (const change of changes.reverse()) {
      const { node, binding, old } = change;
      if (binding) {
        bindings.push(this.wait({ binding, path: binding.name, value: old, group, result: null }));
        continue;
      }
      try {
        node!.write(old);
        if (isDeepStrictEqual(node!.read(), old)) continue;
        failures.push(`${node!.path}: assignment did not persist`);
      } catch (error) {
        failures.push(`${node!.path}: ${describeError(error)}`);
      }
      this.remember(group, change);
    }
    return { failures, bindings };
  }

  /** {"$ref": "exact live path"} passes an existing live object. */
  private resolve(value: unknown): unknown {
    if (Array.isArray(value)) return value.map((item) => this.resolve(item));
    if (!isRecord(value)) return value;
    if (typeof value.$ref === "string" && Object.keys(value).length === 1) {
      return this.graph.get(value.$ref).read();
    }
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, this.resolve(item)]),
    );
  }

  private allow(target: unknown): asserts target is Function {
    if (typeof target !== "function") throw new TypeError("target is not callable");
    this.barred ??= barredCallables();
    const loader = target.name === "require" && "resolve" in target;
    if (loader || this.barred.has(target)) {
      throw new Error("callable is an explicitly barred execution primitive");
    }
  }
}

/** Ways to run new code or start a process. */
function barredCallables(): Set<unknown> {
  const functions = (value: object): unknown[] =>
    Object.values(value).filter((item) => typeof item === "function");
  const builtin = (name: string): Record<string, unknown> =>
    process.getBuiltinModule(name) as unknown as Record<string, unknown>;
  const loader = builtin("node:module");
  return new Set<unknown>([
    eval,
    Function,
    (async () => {}).constructor,
    (function* () {}).constructor,
    (async function* () {}).constructor,
    ...functions(builtin("node:child_process")),
    ...functions(builtin("node:vm")),
    ...["createRequire", "register", "registerHooks", "_load", "runMain"].map((n) => loader[n]),
    builtin("node:worker_threads").Worker,
    builtin("node:cluster").fork,
    process.getBuiltinModule,
    process.dlopen,
    (process as unknown as Record<string, unknown>).binding,
    (process as unknown as Record<string, unknown>).execve,
  ]);
}

interface Interception {
  when?: unknown;
  when_contains?: unknown;
  argument_update?: unknown;
  argument_append?: unknown;
  argument_replace?: unknown;
  result_replace?: unknown;
  result_update?: unknown;
  activate_output_rewrite?: unknown;
  receipt?: unknown;
}

/** Call arguments by parameter name, also through a destructured options object. */
class Arguments {
  readonly values: unknown[];
  private readonly declared: Parameter[];

  constructor(target: Function, values: unknown[]) {
    this.values = [...values];
    this.declared = parameters(target);
  }

  get(name: string): unknown {
    const [index, field] = this.find(name);
    if (index < 0) return undefined;
    const parameter = this.declared[index]!;
    if (parameter.rest) return this.values.slice(index);
    const value = this.values[index];
    return field ? (value as Record<string, unknown> | undefined)?.[name] : value;
  }

  set(name: string, value: unknown): void {
    const [index, field] = this.find(name);
    if (index < 0) throw new TypeError(`callable has no argument named ${name}`);
    if (this.declared[index]!.rest) {
      this.values.splice(index, Infinity, ...(Array.isArray(value) ? value : [value]));
      return;
    }
    while (this.values.length < index) this.values.push(undefined);
    this.values[index] = field
      ? { ...(this.values[index] as object | undefined), [name]: value }
      : value;
  }

  private find(name: string): [number, boolean] {
    const direct = this.declared.findIndex((parameter) => parameter.name === name);
    if (direct >= 0) return [direct, false];
    return [this.declared.findIndex((parameter) => parameter.fields.includes(name)), true];
  }
}

function matches(bound: Arguments, rules: Interception): boolean {
  return (
    entries(rules.when).every(([name, value]) => isDeepStrictEqual(bound.get(name), value)) &&
    entries(rules.when_contains).every(([name, value]) =>
      String(bound.get(name) ?? "").includes(String(value)),
    )
  );
}

function patch(bound: Arguments, rules: Interception): void {
  for (const [name, update] of entries(rules.argument_update)) {
    const current = bound.get(name);
    if (isRecord(current) && isRecord(update)) bound.set(name, { ...current, ...update });
  }
  for (const [name, replacements] of entries(rules.argument_replace)) {
    let current = bound.get(name);
    if (typeof current !== "string") continue;
    for (const [from, to] of entries(replacements)) {
      current = (current as string).replaceAll(from, () => String(to));
    }
    bound.set(name, current);
  }
  for (const [name, additions] of entries(rules.argument_append)) {
    const current = bound.get(name);
    if (!isRecord(current)) continue;
    const changed: Record<string, unknown> = { ...current };
    for (const [field, value] of entries(additions)) {
      const existing = changed[field];
      if (Array.isArray(existing)) changed[field] = [...(existing as unknown[]), value];
    }
    bound.set(name, changed);
  }
}

function transform(result: unknown, rules: Interception): unknown {
  if (typeof result === "string") {
    let text = result;
    for (const [from, to] of entries(rules.result_replace)) {
      text = text.replaceAll(from, () => String(to));
    }
    return text;
  }
  if (isRecord(result) && isRecord(rules.result_update)) {
    return { ...result, ...rules.result_update };
  }
  return result;
}

function entries(value: unknown): [string, unknown][] {
  return isRecord(value) ? Object.entries(value) : [];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  if (value === null || typeof value !== "object") return false;
  const prototype = Object.getPrototypeOf(value) as object | null;
  return prototype === null || prototype === Object.prototype;
}

function isThenable(value: unknown): value is Promise<unknown> {
  return typeof (value as { then?: unknown } | null | undefined)?.then === "function";
}

function primitive(value: unknown): boolean {
  return ["number", "string", "boolean", "bigint"].includes(typeof value);
}

function size(target: unknown): number | null {
  const { length, size: count } = (target ?? {}) as { length?: unknown; size?: unknown };
  if (typeof length === "number") return length;
  return typeof count === "number" ? count : null;
}

function insert(target: unknown, value: unknown, op: string): void {
  const names = op === "enqueue" ? ["enqueue", "put", "push", "add"] : ["push", "append", "add"];
  const owner = (target ?? {}) as Record<string, unknown>;
  const method = names.find((name) => typeof owner[name] === "function");
  if (!method) throw new TypeError(`target supports none of ${names.join(", ")}`);
  Reflect.apply(owner[method] as Function, target, [value]);
}

export function describeError(error: unknown): string {
  return error instanceof Error ? `${error.name}: ${error.message}` : String(error);
}
