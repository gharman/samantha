/**
 * Samantha's eyes on the host's main thread: the V8 inspector, from her own thread.
 *
 * JavaScript hides module variables and running frames from other code. The inspector
 * shows them, with no flag and no open port, and it also works while the main thread
 * is in a long synchronous stretch. The debugger is on only during a survey or an
 * assignment, a few milliseconds at a time; between them the host runs as usual.
 *
 * Whatever pauses the main thread here must resume it: every pause goes through
 * `onPaused`, which resumes unless someone waits for it.
 */

import inspector from "node:inspector";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { message } from "./config.js";
import { AGENT_EXPRESSION, type PendingBinding } from "./protocol.js";

type Remote = inspector.Runtime.RemoteObject;
type Paused = inspector.Debugger.PausedEventDataType;
type Frame = inspector.Debugger.CallFrame;

interface Script {
  id: string;
  file: string;
  name: string;
  source: string | null;
  /** Live functions of this script, as inspector object ids. */
  functions: string[];
  /** One function whose scope chain shows the module's variables. */
  anchor: string | null;
}

const ANCHORS = "samantha-anchors";
const SURVEY = "samantha-survey";
const OWN_FOLDER = import.meta.dirname + path.sep;
/** A heap scan stops the main thread; not more often than this. */
const SCAN_EVERY_MS = 20_000;
/** A larger heap makes the scan too slow for a live program. */
const SCAN_HEAP_LIMIT = 512 * 1024 * 1024;
/** Steps from Node's timer code into the project's code when the program is idle. */
const MAX_STEPS = 600;
/** An idle program may run nothing for a while; waiting does not hold it up. */
const PAUSE_WAIT_MS = 1_500;
const PAUSE_TRIES = 5;
const ASSIGN_TRIES = 20;
/** How long an assignment waits for the module to run. */
const ASSIGN_WAIT_MS = 5_000;
const REPLY_TIMEOUT_MS = 15_000;

export class Probe {
  private readonly root: string;
  private readonly mayPause: boolean;
  private readonly session = new inspector.Session();
  private readonly scripts = new Map<string, Script>();
  private connected = false;
  private waiter: ((event: Paused) => void) | null = null;
  private scannedAt = -Infinity;
  private newScripts = false;
  private turn: Promise<unknown> = Promise.resolve();

  constructor(root: string, mayPause: boolean) {
    this.root = root;
    this.mayPause = mayPause;
  }

  connect(): void {
    this.session.connectToMainThread();
    this.connected = true;
    this.session.on("Debugger.scriptParsed", ({ params }) => this.addScript(params));
    this.session.on("Debugger.paused", ({ params }) => this.onPaused(params));
  }

  close(): void {
    if (this.connected) this.session.disconnect();
    this.connected = false;
  }

  /** Make the main thread look at its request port now, also in the middle of a loop. */
  ring = (): void => {
    if (!this.connected) return;
    this.session.post("Runtime.evaluate", {
      expression: `${AGENT_EXPRESSION}?.drain()`,
      silent: true,
    });
  };

  /** Find the project's module scopes, classes, instances, and running frames. */
  survey(): Promise<void> {
    return this.exclusive(async () => {
      await this.debugging(async () => {
        await this.evaluate(
          `Object.assign(${AGENT_EXPRESSION}.graph, { modules: [], frames: [], topLevel: [] })`,
        );
        await this.scan();
        await this.readModules();
        // Last, so that the end of the debugging session cancels a pause that waits.
        await this.readFrames();
      });
      await this.post("Runtime.releaseObjectGroup", { objectGroup: SURVEY });
    });
  }

  /** Read the module variables again, without a pause and without a heap scan. */
  refreshModules(): Promise<void> {
    return this.exclusive(async () => {
      await this.readModules();
      await this.post("Runtime.releaseObjectGroup", { objectGroup: SURVEY });
    });
  }

  /**
   * Assign a module variable. JavaScript allows it only from inside the module, so
   * this waits for a moment when the module's code runs and assigns there. Resolves to
   * null when the module then holds the new value, else to the reason.
   */
  assign({ scriptId, name, token }: PendingBinding["pending"]): Promise<string | null> {
    if (!this.mayPause) {
      return Promise.resolve(
        "a debugger is attached to this process, so module variables are read-only",
      );
    }
    return this.exclusive(() =>
      this.debugging(async () => {
        let frame = await this.pauseInModule(scriptId);
        if (!frame) {
          return `the module did not run in ${ASSIGN_WAIT_MS / 1000}s, so nothing was assigned`;
        }
        try {
          for (let tries = 0; frame && tries < ASSIGN_TRIES; tries += 1) {
            await this.evaluateIn(frame, `${name} = ${AGENT_EXPRESSION}.swap(${token}, ${name})`);
            // A second evaluation reads the variable again from the paused frame.
            const holds = `${AGENT_EXPRESSION}.holds(${token}, ${name})`;
            if (await this.evaluateIn(frame, holds)) return null;
            // The variable is in a register of optimized code. After a step in this
            // function, V8 runs it unoptimized, and the assignment reaches it.
            const next = this.nextPause(PAUSE_WAIT_MS);
            await this.post("Debugger.stepOver");
            frame = findFrame(await next, scriptId);
          }
          return "assignment did not persist";
        } finally {
          await this.resume();
        }
      }),
    );
  }

  private async evaluateIn({ callFrameId }: Frame, expression: string): Promise<unknown> {
    const { result, exceptionDetails } = await this.post("Debugger.evaluateOnCallFrame", {
      callFrameId, expression, returnByValue: true, silent: true,
    });
    if (exceptionDetails) {
      const { exception, text } = exceptionDetails;
      throw new Error((exception?.description ?? text).split("\n")[0]);
    }
    return result.value;
  }

  // --- the survey --------------------------------------------------------------

  private addScript(script: inspector.Debugger.ScriptParsedEventDataType): void {
    if (!script.url.startsWith("file://") || this.scripts.has(script.scriptId)) return;
    const file = fileURLToPath(script.url);
    if (!file.startsWith(this.root + path.sep) || file.startsWith(OWN_FOLDER)) return;
    if (file.includes(`${path.sep}node_modules${path.sep}`)) return;
    this.scripts.set(script.scriptId, {
      id: script.scriptId,
      file,
      name: path.relative(this.root, file).split(path.sep).join("/"),
      source: null,
      functions: [],
      anchor: null,
    });
    this.newScripts = true;
  }

  /** Find the live functions of each project script, and the instances of its classes. */
  private async scan(): Promise<void> {
    for (const script of this.scripts.values()) {
      if (script.source !== null) continue;
      const { scriptSource } = await this.post("Debugger.getScriptSource", {
        scriptId: script.id,
      });
      script.source = scriptSource;
    }
    if (!this.scripts.size) return;
    if (!this.newScripts && Date.now() - this.scannedAt < SCAN_EVERY_MS) return;
    const { usedSize } = await this.post("Runtime.getHeapUsage");
    if (usedSize > SCAN_HEAP_LIMIT && this.scannedAt > 0) return;
    this.newScripts = false;
    this.scannedAt = Date.now();

    await this.post("Runtime.releaseObjectGroup", { objectGroup: ANCHORS });
    for (const script of this.scripts.values()) Object.assign(script, { functions: [], anchor: null });
    const all = await this.instancesOf("Function.prototype");
    const sources = [...this.scripts.values()].map((script) => script.source);
    const mine = await this.onHost(
      all,
      `function (sources) { return ${AGENT_EXPRESSION}.sift(this, sources); }`,
      [{ value: sources }],
      ANCHORS,
    );
    const classes: Remote[] = [];
    for (const target of (await this.elements(mine)).slice(0, 400)) {
      const { internalProperties = [] } = await this.post("Runtime.getProperties", {
        objectId: target.objectId!,
        ownProperties: true,
      });
      const location = internalProperties.find((item) => item.name === "[[FunctionLocation]]");
      const script = this.scripts.get(
        (location?.value?.value as { scriptId?: string } | undefined)?.scriptId ?? "",
      );
      if (!script) continue;
      if (script.functions.length < 50) script.functions.push(target.objectId!);
      script.anchor ??= target.objectId!;
      if (/^class\b/.test(target.description ?? "")) classes.push(target);
    }
    for (const [index, target] of classes.slice(0, 100).entries()) {
      const prototype = await this.onHost(
        target,
        `function () { ${AGENT_EXPRESSION}.graph.projectClasses.add(this); return this.prototype; }`,
      );
      // One heap walk per class: the first ones only.
      if (index >= 8 || !prototype.objectId) continue;
      const found = await this.instancesOf(prototype.objectId, true);
      await this.onHost(found, `function () { ${AGENT_EXPRESSION}.graph.addInstances(this); }`);
    }
  }

  private async readModules(): Promise<void> {
    for (const script of this.scripts.values()) {
      if (!script.anchor) continue;
      const { internalProperties = [] } = await this.post("Runtime.getProperties", {
        objectId: script.anchor,
        ownProperties: true,
      });
      const chain = internalProperties.find((item) => item.name === "[[Scopes]]")?.value;
      if (!chain?.objectId) continue;
      const scopes = await this.elements(chain);
      // CommonJS modules are functions: their variables are in the outermost closure.
      const scope =
        scopes.find((item) => item.description === "Module") ??
        scopes.findLast((item) => item.description?.startsWith("Closure"));
      // An entry of [[Scopes]] is a wrapper: { description, object }.
      if (scope) await this.addModule("modules", script, scope, "this.object");
    }
  }

  private async addModule(
    list: "modules" | "topLevel",
    script: Script,
    scope: Remote,
    variables = "this",
  ): Promise<void> {
    await this.onHost(
      scope,
      `function (path, scriptId, assignable) {
        const { graph } = ${AGENT_EXPRESSION};
        graph.${list} = graph.${list}.filter((module) => module.path !== path);
        graph.${list}.push({
          path, scriptId, scope: ${variables}, assignable: new Set(assignable),
        });
      }`,
      [
        { value: `module:${script.name}` },
        { value: script.id },
        { value: assignableNames(script.source ?? "") },
      ],
    );
  }

  /** The locals of project functions that run now, or that run next. */
  private async readFrames(): Promise<void> {
    if (!this.mayPause || !this.scripts.size) return;
    const paused = await this.pauseInProject();
    if (!paused) return;
    try {
      const frames = paused.callFrames.filter((f) => this.scripts.has(f.location.scriptId));
      // Number frames from the outermost, so a frame keeps its path while the program
      // calls deeper.
      for (const [depth, frame] of frames.reverse().entries()) {
        const script = this.scripts.get(frame.location.scriptId)!;
        const label = frame.functionName || "(module)";
        for (const [level, scope] of frame.scopeChain.entries()) {
          if (["global", "script"].includes(scope.type)) continue;
          if (scope.type === "module") {
            // Top-level code that runs now also shows the variables that no function
            // uses; V8 keeps those out of the scopes that functions share.
            if (isTopLevel(frame)) await this.addModule("topLevel", script, scope.object);
            continue;
          }
          const inner = level ? `.${level}` : "";
          await this.onHost(
            scope.object,
            `function (prefix) { ${AGENT_EXPRESSION}.graph.frames.push({ prefix, scope: this }); }`,
            [{ value: `frame:${script.name}:${label}:${depth}${inner}` }],
          );
        }
      }
    } finally {
      await this.resume();
    }
  }

  // --- pauses --------------------------------------------------------------------

  private async debugging<T>(work: () => Promise<T>): Promise<T> {
    await this.post("Debugger.enable");
    // Never pause or step in Node's code, in a dependency, or in Samantha's tap.
    const own = pathToFileURL(OWN_FOLDER).href.replace(/[^\w/:-]/g, "\\$&");
    await this.post("Debugger.setBlackboxPatterns", {
      patterns: ["^node:", "/node_modules/", `^${own}`],
    });
    try {
      return await work();
    } finally {
      // Also cancels a pause that did not happen, and removes the breakpoints.
      await this.post("Debugger.disable");
    }
  }

  /**
   * Pause where project code is on the stack, or give up. An idle program pauses in
   * Node's timer or I/O code; step from there into the callback.
   */
  private async pauseInProject(): Promise<Paused | null> {
    let paused: Paused | null = null;
    // V8 drops a request that arrives while Node's own code runs, so ask again.
    for (let tries = 0; !paused && tries < PAUSE_TRIES; tries += 1) {
      const next = this.nextPause(PAUSE_WAIT_MS / PAUSE_TRIES);
      await this.post("Debugger.pause");
      paused = await next;
    }
    for (let steps = 0; paused && steps < MAX_STEPS; steps += 1) {
      if (paused.callFrames.some((frame) => this.scripts.has(frame.location.scriptId))) {
        return paused;
      }
      const next = this.nextPause(PAUSE_WAIT_MS);
      await this.post("Debugger.stepInto");
      paused = await next;
    }
    if (paused) await this.resume();
    return null;
  }

  /** Pause where this module's code is on the stack, or give up after a while. */
  private async pauseInModule(scriptId: string): Promise<Frame | null> {
    const deadline = Date.now() + ASSIGN_WAIT_MS;
    let paused = await this.pauseInProject();
    let frame = findFrame(paused, scriptId);
    if (frame) return frame;
    // Other code runs now. Wait for the next call into this module.
    for (const objectId of this.scripts.get(scriptId)?.functions ?? []) {
      await this.post("Debugger.setBreakpointOnFunctionCall", { objectId }).catch(() => {});
    }
    while (Date.now() < deadline) {
      const next = this.nextPause(1_000);
      if (paused) await this.resume();
      // The module may also be in a loop that calls no function.
      paused = (await next) ?? (await this.pauseInProject());
      frame = findFrame(paused, scriptId);
      if (frame) return frame;
    }
    if (paused) await this.resume();
    return null;
  }

  private nextPause(limit: number): Promise<Paused | null> {
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        this.waiter = null;
        resolve(null);
      }, limit);
      this.waiter = (event) => {
        clearTimeout(timer);
        this.waiter = null;
        resolve(event);
      };
    });
  }

  private onPaused(event: Paused): void {
    if (this.waiter) this.waiter(event);
    else void this.resume();
  }

  private async resume(): Promise<void> {
    await this.post("Debugger.resume").catch(() => {});
  }

  // --- inspector helpers -----------------------------------------------------------

  private exclusive<T>(work: () => Promise<T>): Promise<T> {
    const result = this.turn.then(work);
    this.turn = result.catch(() => {});
    return result;
  }

  private async evaluate(expression: string): Promise<Remote> {
    const { result, exceptionDetails } = await this.post("Runtime.evaluate", {
      expression,
      silent: true,
      objectGroup: SURVEY,
    });
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description);
    return result;
  }

  private async instancesOf(prototype: string, isId = false): Promise<Remote> {
    const prototypeObjectId = isId ? prototype : (await this.evaluate(prototype)).objectId!;
    const { objects } = await this.post("Runtime.queryObjects", {
      prototypeObjectId,
      objectGroup: SURVEY,
    });
    return objects;
  }

  private async onHost(
    target: Remote,
    functionDeclaration: string,
    args: inspector.Runtime.CallArgument[] = [],
    objectGroup = SURVEY,
  ): Promise<Remote> {
    const { result, exceptionDetails } = await this.post("Runtime.callFunctionOn", {
      objectId: target.objectId!,
      functionDeclaration,
      arguments: args,
      objectGroup,
      silent: true,
    });
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description);
    return result;
  }

  private async elements(list: Remote): Promise<Remote[]> {
    const { result } = await this.post("Runtime.getProperties", {
      objectId: list.objectId!,
      ownProperties: true,
    });
    return result.flatMap((item) => (/^\d+$/.test(item.name) && item.value ? [item.value] : []));
  }

  private post<M extends keyof Replies>(method: M, params?: object): Promise<Replies[M]> {
    if (!this.connected) return Promise.reject(new Error("the inspector is not available"));
    return new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error(`the main thread did not answer ${method}`)),
        REPLY_TIMEOUT_MS,
      );
      const session = this.session as unknown as {
        post(method: string, params: object, done: (error: Error | null, r: never) => void): void;
      };
      session.post(method, params ?? {}, (error, reply) => {
        clearTimeout(timer);
        if (error) reject(new Error(`${method}: ${message(error)}`));
        else resolve(reply);
      });
    });
  }
}

/** The module's own top-level code, which sees all its variables, or any function of it. */
function findFrame(paused: Paused | null, scriptId: string): Frame | null {
  const frames = (paused?.callFrames ?? []).filter((f) => f.location.scriptId === scriptId);
  return frames.find(isTopLevel) ?? frames[0] ?? null;
}

function isTopLevel({ scopeChain }: Frame): boolean {
  return !scopeChain.some((scope) => scope.type === "local");
}

/** The inspector commands that the probe uses, and what they return. */
interface Replies {
  "Debugger.enable": object;
  "Debugger.disable": void;
  "Debugger.pause": void;
  "Debugger.resume": void;
  "Debugger.stepInto": void;
  "Debugger.stepOver": void;
  "Debugger.setBlackboxPatterns": void;
  "Debugger.setBreakpointOnFunctionCall": object;
  "Debugger.getScriptSource": inspector.Debugger.GetScriptSourceReturnType;
  "Debugger.evaluateOnCallFrame": inspector.Debugger.EvaluateOnCallFrameReturnType;
  "Runtime.evaluate": inspector.Runtime.EvaluateReturnType;
  "Runtime.callFunctionOn": inspector.Runtime.CallFunctionOnReturnType;
  "Runtime.getProperties": inspector.Runtime.GetPropertiesReturnType;
  "Runtime.getHeapUsage": { usedSize: number };
  "Runtime.queryObjects": { objects: Remote };
  "Runtime.releaseObjectGroup": void;
}

/**
 * Names that the module's source declares with let, var, function, or class. A `const`
 * or an import cannot be assigned; if this guess is wrong, V8 refuses the assignment
 * and the operation reports that.
 */
export function assignableNames(source: string): string[] {
  const names = new Set<string>();
  for (const match of source.matchAll(/\b(?:function\s*\*?|class)\s+([\w$]+)/g)) {
    names.add(match[1]!);
  }
  for (const match of source.matchAll(/\b(?:let|var)\s+([^;\n]+)/g)) {
    for (const part of match[1]!.split(",")) {
      const name = /^\s*([\w$]+)\s*(?:=|:|$)/.exec(part)?.[1];
      if (name) names.add(name);
    }
  }
  return [...names];
}
