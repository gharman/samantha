/**
 * The map of the live program. Runs on the host's main thread, because a reference to
 * a live object cannot leave the thread that owns it.
 *
 * The probe (probe.ts, on Samantha's thread) finds the roots with the V8 inspector:
 * module scopes, running frames, and instances of the project's classes. This file
 * names what is reachable from them. It never calls host code while it maps: getters
 * are listed and not read, and proxies are not opened.
 */

import { types } from "node:util";

import { balanced, splitParameters } from "./source.js";
import type { Bounds } from "./ledger.js";

export interface Exposure {
  name: string;
  get: (() => unknown) | null;
  set: (value: unknown) => void;
  bounds: Bounds | null;
  kind: string;
  /** The value when the knob was declared. Slack lines move a knob back toward it. */
  start: unknown;
}

/** A module variable. Only code inside the module can assign it (see probe.ts). */
export interface Binding {
  scriptId: string;
  name: string;
}

export interface ModuleRoot {
  path: string;
  scriptId: string;
  scope: Record<string, unknown>;
  assignable: ReadonlySet<string>;
}

export interface FrameRoot {
  prefix: string;
  scope: Record<string, unknown>;
}

type Access = "value" | "attr" | "map" | "exposure" | "binding";

export type Description = Record<string, unknown> & { path: string };

export class LiveNode {
  readonly path: string;
  readonly access: Access;
  readonly parent: unknown;
  readonly key: unknown;
  readonly mutable: boolean;
  /** A getter: listed, and read only when an operation asks for it. */
  readonly accessor: boolean;
  private readonly value: unknown;

  constructor(
    path: string,
    value: unknown,
    access: Access = "value",
    parent: unknown = null,
    key: unknown = null,
    mutable = false,
    accessor = false,
  ) {
    this.path = path;
    this.value = value;
    this.access = access;
    this.parent = parent;
    this.key = key;
    this.mutable = mutable;
    this.accessor = accessor;
  }

  read(): unknown {
    if (this.access === "exposure") return (this.parent as Exposure).get?.();
    if (this.access === "attr") return Reflect.get(this.parent as object, this.key as string);
    if (this.access === "map") return (this.parent as Map<unknown, unknown>).get(this.key);
    return this.value;
  }

  write(value: unknown): void {
    if (!this.mutable) throw new TypeError(`${this.path} is not assignable`);
    if (this.access === "exposure") {
      const exposure = this.parent as Exposure;
      const { bounds } = exposure;
      if (bounds && !(typeof value === "number" && value >= bounds[0] && value <= bounds[1])) {
        throw new RangeError(
          `${preview(value)} is outside declared bounds (${bounds[0]}, ${bounds[1]})`,
        );
      }
      exposure.set(value);
    } else if (this.access === "attr") {
      if (!Reflect.set(this.parent as object, this.key as string, value)) {
        throw new TypeError(`${this.path} rejected the assignment`);
      }
    } else if (this.access === "map") {
      (this.parent as Map<unknown, unknown>).set(this.key, value);
    } else {
      throw new TypeError(`${this.path} is not assignable`);
    }
  }
}

const MAX_DEPTH = 4;
const MAX_NODES = 4_000;
const MAX_CHILDREN = 100;

export class LiveGraph {
  readonly nodes = new Map<string, LiveNode>();
  readonly exposures: Map<string, Exposure>;
  modules: ModuleRoot[] = [];
  frames: FrameRoot[] = [];
  /** The same modules as their running top-level code sees them (see probe.ts). */
  topLevel: ModuleRoot[] = [];
  /** Classes that the project defines, from the probe. */
  readonly projectClasses = new Set<Function>();
  private instances: WeakRef<object>[] = [];
  private seen = new Map<object, string>();
  private aliases = new Map<string, string>();
  // Which object each path last named, kept across refreshes. A frame path can be gone
  // in the next refresh, so get() finds the same object under its present path.
  private named = new Map<string, WeakRef<object>>();

  constructor(exposures: Map<string, Exposure>) {
    this.exposures = exposures;
  }

  addInstances(values: object[]): void {
    const known = new Set(this.instances.map((ref) => ref.deref()));
    for (const value of values.slice(0, 200)) {
      if (!known.has(value)) this.instances.push(new WeakRef(value));
    }
  }

  /** Drop the frame scopes, which would keep the locals of finished calls alive. */
  release(): void {
    this.frames = [];
    this.topLevel = [];
    this.nodes.clear();
    this.seen.clear();
    this.aliases.clear();
  }

  refresh(): void {
    this.nodes.clear();
    this.seen.clear();
    this.aliases.clear();
    for (const [path, ref] of this.named) {
      if (ref.deref() === undefined || this.named.size > 50_000) this.named.delete(path);
    }
    // Declared knobs first, then what runs now, then the modules, so that the bounded
    // map keeps them. Modules come before loose instances: a shared object gets its
    // children under the durable path.
    for (const [name, exposure] of this.exposures) {
      const path = `exposed:${name}`;
      this.add(new LiveNode(path, attempt(exposure.get), "exposure", exposure, name, true), 0);
    }
    for (const { prefix, scope } of this.frames) {
      for (const [name, value] of variables(scope)) {
        if (name === "this" && value === undefined) continue;
        this.add(new LiveNode(`${prefix}::${name}`, value), 0);
      }
    }
    for (const module of [...this.modules, ...this.topLevel]) {
      for (const [name, value] of variables(module.scope)) {
        const binding: Binding = { scriptId: module.scriptId, name };
        const mutable = module.assignable.has(name);
        this.add(
          new LiveNode(`${module.path}::${name}`, value, "binding", binding, name, mutable), 0,
        );
      }
    }
    this.instances = this.instances.filter((ref) => ref.deref() !== undefined);
    for (const [index, ref] of this.instances.entries()) {
      const value = ref.deref();
      if (value) this.add(new LiveNode(`object:${className(value)}:${index}`, value), 0);
    }
  }

  get(path: string): LiveNode {
    const direct = this.nodes.get(path);
    if (direct) return direct;
    // The children of a shared object are listed once, under the first path that
    // reached it; resolve paths written through any other name of that object.
    for (const [prefix, target] of [...this.aliases].sort((a, b) => b[0].length - a[0].length)) {
      if (!path.startsWith(`${prefix}/`)) continue;
      const node = this.nodes.get(target + path.slice(prefix.length));
      if (node) return node;
    }
    for (let cut = path.length; cut > 0; cut = path.lastIndexOf("/", cut - 1)) {
      const target = this.named.get(path.slice(0, cut))?.deref();
      const current = target && this.seen.get(target);
      const node = current && this.nodes.get(current + path.slice(cut));
      if (node) return node;
    }
    throw new Error(`live path not found: ${path}`);
  }

  /** Describe live nodes, most relevant to the query first. */
  snapshot(query: string, limit: number, onlyMatches = false): Description[] {
    const items = [...this.nodes.values()].map((node) => this.describe(node));
    const words = queryWords(query);
    if (!words.size) return onlyMatches ? [] : items.slice(0, limit);
    return items
      .map((item, index) => ({ item, index, score: relevance(item, words) }))
      .filter(({ score }) => !onlyMatches || score > 0)
      .sort((a, b) => b.score - a.score || a.index - b.index)
      .slice(0, limit)
      .map(({ item }) => item);
  }

  describe(node: LiveNode): Description {
    const result: Description = { path: node.path, type: "getter", mutable: node.mutable };
    if (!node.accessor) {
      let value: unknown;
      try {
        value = node.read();
      } catch (error) {
        return { path: node.path, type: "unavailable", preview: String(error) };
      }
      result.type = typeName(value);
      result.preview = preview(value);
      result.callable = typeof value === "function";
      if (typeof value === "function") result.signature = signature(value);
    }
    const alias = this.aliases.get(node.path);
    if (alias) result.same_object_as = alias;
    if (node.access === "attr" && this.projectClasses.has(node.parent as Function)) {
      result.scope = "class";
    }
    if (node.access === "binding" && !node.mutable) {
      result.note = "constant binding or import: change a property of its value";
    }
    return result;
  }

  private add(node: LiveNode, depth: number): void {
    if (this.nodes.size >= MAX_NODES || this.nodes.has(node.path)) return;
    this.nodes.set(node.path, node);
    if (node.accessor || depth >= MAX_DEPTH) return;
    let value: unknown;
    try {
      value = node.read();
      if (!expandable(value)) return;
      this.named.set(node.path, new WeakRef(value));
      const known = this.seen.get(value);
      if (known !== undefined) {
        this.aliases.set(node.path, known);
        return;
      }
      this.seen.set(value, node.path);
      this.children(node.path, value, depth + 1);
    } catch {
      // One host object with broken behaviour must not stop the whole map.
    }
  }

  private children(path: string, value: object, depth: number): void {
    if (Array.isArray(value)) {
      for (let index = 0; index < Math.min(value.length, MAX_CHILDREN); index += 1) {
        this.add(
          new LiveNode(
            `${path}/[${index}]`, value[index], "attr", value, String(index), !Object.isFrozen(value),
          ),
          depth,
        );
      }
      return;
    }
    if (value instanceof Map) {
      for (const [key, item] of [...value].slice(0, MAX_CHILDREN)) {
        if (!["string", "number", "boolean"].includes(typeof key)) continue;
        this.add(
          new LiveNode(`${path}/${JSON.stringify(key)}`, item, "map", value, key, true),
          depth,
        );
      }
      return;
    }
    if (value instanceof Set) {
      for (const [index, item] of [...value].slice(0, MAX_CHILDREN).entries()) {
        this.add(new LiveNode(`${path}/[${index}]`, item), depth);
      }
      return;
    }
    if (typeof value === "function") {
      if (!this.projectClasses.has(value)) return;
      this.properties(path, value, depth, (name) => !["length", "name", "prototype"].includes(name));
      this.properties(`${path}/prototype`, value.prototype as object, depth, (name) =>
        name !== "constructor" && !name.startsWith("_"),
      );
      return;
    }
    const prototype = Object.getPrototypeOf(value) as object | null;
    const plain = prototype === null || prototype === Object.prototype;
    const project = !plain && this.isProjectInstance(value);
    // Library objects keep internals under underscore names.
    this.properties(path, value, depth, (name) => plain || project || !name.startsWith("_"));
    if (project) this.inherited(path, value, depth);
  }

  private properties(
    path: string,
    owner: object,
    depth: number,
    wanted: (name: string) => boolean,
  ): void {
    for (const name of Object.getOwnPropertyNames(owner).filter(wanted).slice(0, MAX_CHILDREN)) {
      const found = Object.getOwnPropertyDescriptor(owner, name);
      if (!found) continue;
      const accessor = !("value" in found);
      if (accessor && !found.get) continue;
      const mutable = accessor ? found.set !== undefined : found.writable === true;
      this.add(
        new LiveNode(`${path}/${segment(name)}`, found.value, "attr", owner, name, mutable, accessor),
        depth,
      );
    }
  }

  /** Public methods and accessors that a project instance gets from its classes. */
  private inherited(path: string, value: object, depth: number): void {
    const own = new Set(Object.getOwnPropertyNames(value));
    let prototype = Object.getPrototypeOf(value) as object | null;
    while (prototype && this.projectClasses.has(prototype.constructor)) {
      for (const name of Object.getOwnPropertyNames(prototype)) {
        if (name === "constructor" || name.startsWith("_") || own.has(name)) continue;
        own.add(name);
        const found = Object.getOwnPropertyDescriptor(prototype, name)!;
        const accessor = found.get !== undefined;
        if (!accessor && typeof found.value !== "function") continue;
        // A method is replaced through the class path, for all instances.
        const mutable = accessor && found.set !== undefined;
        this.add(
          new LiveNode(`${path}/${segment(name)}`, found.value, "attr", value, name, mutable, accessor),
          depth,
        );
      }
      prototype = Object.getPrototypeOf(prototype) as object | null;
    }
  }

  private isProjectInstance(value: object): boolean {
    const constructor = (Object.getPrototypeOf(value) as { constructor?: Function } | null)
      ?.constructor;
    return constructor !== undefined && this.projectClasses.has(constructor);
  }
}

/** The variables of a scope. One that is not initialized yet throws when it is read. */
function* variables(scope: Record<string, unknown>): Generator<[string, unknown]> {
  for (const name of Object.getOwnPropertyNames(scope)) {
    let value: unknown;
    try {
      value = scope[name];
    } catch {
      continue;
    }
    yield [name, value];
  }
}

function expandable(value: unknown): value is object {
  if (value === null || (typeof value !== "object" && typeof value !== "function")) return false;
  return !(
    types.isProxy(value) ||
    types.isModuleNamespaceObject(value) ||
    types.isPromise(value) ||
    types.isDate(value) ||
    types.isRegExp(value) ||
    types.isWeakMap(value) ||
    types.isWeakSet(value) ||
    types.isExternal(value) ||
    types.isAnyArrayBuffer(value) ||
    ArrayBuffer.isView(value)
  );
}

function attempt(get: (() => unknown) | null): unknown {
  try {
    return get?.();
  } catch {
    return undefined;
  }
}

function segment(name: string): string {
  return /^[\w$]+$/.test(name) ? name : JSON.stringify(name);
}

function className(value: object): string {
  const constructor = Object.getOwnPropertyDescriptor(
    Object.getPrototypeOf(value) ?? {},
    "constructor",
  )?.value as { name?: unknown } | undefined;
  return typeof constructor?.name === "string" && constructor.name ? constructor.name : "Object";
}

export function typeName(value: unknown): string {
  if (value === null) return "null";
  if (typeof value !== "object") return typeof value;
  return types.isProxy(value) ? "Proxy" : className(value);
}

/** One short line about a value, without running host code. */
export function preview(value: unknown): string {
  if (typeof value === "string") return JSON.stringify(value).slice(0, 500);
  if (typeof value === "function") {
    const name = Object.getOwnPropertyDescriptor(value, "name")?.value as unknown;
    return typeof name === "string" && name ? name : "(anonymous function)";
  }
  if (value === null || typeof value !== "object") return String(value);
  if (types.isProxy(value)) return "Proxy";
  if (Array.isArray(value)) return `Array(length=${value.length})`;
  if (value instanceof Map || value instanceof Set) return `${className(value)}(size=${value.size})`;
  if (ArrayBuffer.isView(value)) {
    return `${className(value)}(length=${(value as Uint8Array).length ?? value.byteLength})`;
  }
  const names = Object.getOwnPropertyNames(value);
  return `${className(value)}(keys=${names.slice(0, 12).join(", ")}${names.length > 12 ? ", ..." : ""})`;
}

/** A bounded copy that structured clone and JSON accept. */
export function jsonSafe(value: unknown, depth = 0): unknown {
  if (value === undefined) return null;
  if (value === null || ["string", "boolean"].includes(typeof value)) return value;
  if (typeof value === "number") return Number.isFinite(value) ? value : String(value);
  if (typeof value !== "object" || types.isProxy(value) || depth >= 4) return preview(value);
  if (Array.isArray(value)) {
    return value.slice(0, 100).map((item) => jsonSafe(item, depth + 1));
  }
  const prototype = Object.getPrototypeOf(value) as object | null;
  if (prototype !== null && prototype !== Object.prototype) return preview(value);
  return Object.fromEntries(
    Object.entries(Object.getOwnPropertyDescriptors(value))
      .filter(([, found]) => "value" in found)
      .slice(0, 100)
      .map(([key, found]) => [key, jsonSafe(found.value, depth + 1)]),
  );
}

export interface Parameter {
  /** The parameter's name; null for a destructured one. */
  name: string | null;
  /** The property names that a destructured parameter takes. */
  fields: string[];
  rest: boolean;
}

/** The declared parameters of a function, read from its source text. */
export function parameters(target: Function): Parameter[] {
  let text: string;
  try {
    text = Function.prototype.toString.call(target);
  } catch {
    return [];
  }
  if (text.includes("[native code]")) return [];
  if (/^class\b/.test(text)) {
    const start = /\bconstructor\s*\(/.exec(text);
    if (!start) return [];
    text = text.slice(start.index);
  }
  const single = /^(?:async\s+)?([\w$]+)\s*=>/.exec(text);
  if (single) return [{ name: single[1]!, fields: [], rest: false }];
  const open = text.indexOf("(");
  if (open < 0) return [];
  return splitParameters(balanced(text, open)).map((part) => {
    const name = /^(?:\.\.\.)?\s*([\w$]+)/.exec(part)?.[1] ?? null;
    const fields = part.startsWith("{")
      ? splitParameters(balanced(part, 0)).flatMap((field) => /^[\w$]+/.exec(field)?.[0] ?? [])
      : [];
    return { name, fields, rest: part.startsWith("...") };
  });
}

function signature(target: Function): string {
  const names = parameters(target).map(({ name, fields, rest }) =>
    name ? `${rest ? "..." : ""}${name}` : `{ ${fields.join(", ")} }`,
  );
  return `(${names.join(", ")})`;
}

const STOPWORDS = new Set(
  ("a an and are be can change could do for how in is it make me my of on or please " +
    "set so that the this to what when with you").split(" "),
);

function queryWords(query: string): Set<string> {
  const words = query.toLowerCase().match(/[a-z0-9_]+/g) ?? [];
  return new Set(words.filter((word) => word.length > 1 && !STOPWORDS.has(word)));
}

function relevance(item: Description, words: Set<string>): number {
  const path = item.path.toLowerCase();
  const detail = `${String(item.type)} ${String(item.preview ?? "")}`.toLowerCase();
  let score = 0;
  for (const word of words) score += path.includes(word) ? 2 : detail.includes(word) ? 1 : 0;
  return score;
}
