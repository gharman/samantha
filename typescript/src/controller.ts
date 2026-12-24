/** Iterative model planning over the live program. */

import path from "node:path";

import { message } from "./config.js";
import { operatorIntent, readInventory, Turns, type Surroundings } from "./context.js";
import type { LanguageModel, Plan } from "./llm.js";
import type { Group, RuntimeOperator } from "./operator.js";
import type { Knob, Operation } from "./protocol.js";
import { readText, toJson, type Row } from "./state.js";

export interface Move {
  operations: Operation[];
  refused: string[];
  reply: string;
  lifetime: string;
  /** The move is applied only while these values are unchanged. */
  plannedAgainst: Record<string, unknown>;
}

/** Open flags of the wake protocol, for the planner's context. */
export type Findings = () => Row[];

const WRITES = new Set([
  "set", "append", "enqueue", "intercept", "rewrite_output", "emit", "revert",
]);

export class ActController {
  readonly runtime: RuntimeOperator;
  openFlags: Findings = () => [];
  private readonly around: Surroundings;
  private readonly model: LanguageModel;
  // Chat turns and autonomous turns share one live map.
  private readonly turns = new Turns();

  constructor(around: Surroundings, model: LanguageModel, runtime: RuntimeOperator) {
    this.around = around;
    this.model = model;
    this.runtime = runtime;
  }

  /**
   * One act turn. synthesize=false: no model call after a change; the reply is the
   * receipt and the planner's own words (miss-line turns, which answer no operator).
   */
  handle(request: string, synthesize = true): Promise<string> {
    return this.turn(() => this.act(request, synthesize));
  }

  /** Plan the first move now and apply nothing (SAMANTHA_AUTONOMY_TRIGGER). */
  prepare(request: string): Promise<Move> {
    return this.turn(() => this.planMove(request));
  }

  /** Apply a prepared move with no model call; null when a knob moved since the plan. */
  applyPrepared(move: Move, request: string): Promise<string | null> {
    return this.turn(async () => {
      const knobs = await this.knobsByPath();
      for (const [target, planned] of Object.entries(move.plannedAgainst)) {
        const knob = knobs.get(target);
        if (!knob || knob.value !== planned) return null;
      }
      const group = await this.runtime.execute(request, move.operations, move.lifetime);
      return receipt(group, move.reply && `Planned at startup: ${move.reply}`);
    });
  }

  /**
   * One turn on a slack line (SAMANTHA_AUTONOMY_SLACK): plan, then apply at most one
   * set on one declared knob that moves it toward its starting value and not past it.
   */
  giveBack(request: string): Promise<string> {
    return this.turn(async () => {
      const move = await this.planMove(request);
      const knobs = await this.knobsByPath();
      const refused = [...move.refused];
      const kept: Operation[] = [];
      for (const operation of move.operations) {
        const why =
          notTowardStart(operation, knobs.get(operation.path)) ??
          (kept.length ? `${operation.path}: one knob per slack turn` : null);
        if (why) refused.push(why);
        else kept.push(operation);
      }
      const refusal = refused.length ? `Refused: ${refused.join("; ")}.` : "";
      if (!kept.length) {
        return [move.reply || "Nothing given back.", refusal].filter(Boolean).join(" ");
      }
      // Lifetime "process": a "temporary" step would undo itself when it expired, with
      // no slack line to justify that.
      const group = await this.runtime.execute(request, kept, "process");
      const planned = move.reply && `Planned before the change: ${move.reply}`;
      return receipt(group, [planned, refusal].filter(Boolean).join(" "));
    });
  }

  /** Declared knobs with a numeric starting value that they no longer have. */
  async offStart(): Promise<string[]> {
    const knobs = await this.runtime.knobs();
    return knobs
      .filter(({ start, value }) => isNumber(start) && isNumber(value) && value !== start)
      .map(({ name }) => name);
  }

  private turn<T>(work: () => Promise<T>): Promise<T> {
    return this.turns.take(async () => {
      try {
        return await work();
      } finally {
        await this.runtime.release();
      }
    });
  }

  private async knobsByPath(): Promise<Map<string, Knob>> {
    return new Map((await this.runtime.knobs()).map((knob) => [knob.path, knob]));
  }

  /** Planning rounds until the first plan with write operations. */
  private async planMove(request: string, maxRounds = 3): Promise<Move> {
    const transcript: unknown[] = [];
    const none = (reply: string): Move => ({
      operations: [], refused: [], reply, lifetime: "process", plannedAgainst: {},
    });
    for (let round = 0; round < maxRounds; round += 1) {
      const plan = await this.model.plan(toJson(await this.context(request, transcript)));
      const operations = decodeOperations(plan.operations ?? []);
      if (!operations.length) return none(plan.reply ?? "");
      const writes = operations.filter(isWrite);
      if (writes.length) return this.checkMove(writes, plan);
      const group = await this.runtime.execute(request, operations);
      transcript.push(record(plan, group));
    }
    return none("no move after the read rounds");
  }

  private async checkMove(writes: Operation[], plan: Plan): Promise<Move> {
    const knobs = await this.knobsByPath();
    const operations: Operation[] = [];
    const refused: string[] = [];
    for (const operation of writes) {
      const { op, path: target, value } = operation;
      const knob = knobs.get(target);
      if (op !== "set" || !knob || operation.decode_error) {
        refused.push(`${op} ${target}: not a set on a declared knob`);
      } else if (knob.protected) {
        refused.push(`${target}: protected`);
      } else if (!isNumber(value)) {
        refused.push(`${target}: ${toJson(value)} is not a number`);
      } else if (knob.bounds && !(value >= knob.bounds[0] && value <= knob.bounds[1])) {
        refused.push(`${target}: ${value} is outside (${knob.bounds.join(", ")})`);
      } else {
        operations.push(operation);
      }
    }
    return {
      operations,
      refused,
      reply: plan.reply ?? "",
      lifetime: plan.lifetime || "process",
      plannedAgainst: Object.fromEntries(
        operations.map(({ path: target }) => [target, knobs.get(target)!.value]),
      ),
    };
  }

  private async act(request: string, synthesize: boolean): Promise<string> {
    const transcript: unknown[] = [];
    const observed = new Set<string>();
    const { actMaxRounds } = this.around.config;
    for (let round = 0; actMaxRounds <= 0 || round < actMaxRounds; round += 1) {
      let plan: Plan;
      try {
        plan = await this.model.plan(toJson(await this.context(request, transcript)));
      } catch (error) {
        this.around.log.warning(`act planning failed: ${message(error)}`);
        return this.plainFallback(request);
      }
      const operations = decodeOperations(plan.operations ?? []);
      if (!operations.length) return plan.reply || this.plainFallback(request);
      const group = await this.runtime.execute(
        request,
        operations,
        plan.lifetime || "contextual",
      );
      transcript.push(record(plan, group));
      if (operations.some((op, index) => group.results[index]?.ok && isWrite(op))) {
        if (!synthesize) {
          return receipt(group, plan.reply ? `Planned before the change: ${plan.reply}` : "");
        }
        const answer = await this.finalAnswer(request, group, plan.reply ?? "");
        return [receipt(group, ""), answer].filter(Boolean).join("\n\n");
      }
      // Reads that return new information keep planning; repeating reads whose results
      // the planner already holds is a loop, not progress.
      const evidence = toJson(
        operations.map((op, index) => [op.op, op.path, op.query, group.results[index]]),
      );
      if (observed.has(evidence)) {
        return (
          plan.reply ||
          "I kept re-reading the same live state without finding an action to take, " +
            "so nothing was changed."
        );
      }
      observed.add(evidence);
    }
    return (
      `I reached the configured runtime inspection limit (${actMaxRounds}) without ` +
      "applying a verified action."
    );
  }

  private async context(request: string, transcript: unknown[]): Promise<Row> {
    const { state, journal, activity } = this.around;
    const inventory = readInventory(state);
    // Ranked by relevance to the request and to the names that the operator's
    // directives mention: a short request ("help") matches nothing by itself. The
    // planner can search for the rest.
    const query = `${request} ${directiveNames(inventory.directives)}`;
    const livePaths = await this.runtime.inventory(query, 300);
    return {
      mode: "act",
      operator_request: request,
      operator_intent: operatorIntent(this.around),
      authority: AUTHORITY,
      operation_semantics: SEMANTICS,
      project_theory: readText(path.join(state, "model.md"), 30_000),
      source_structure: {
        entry: inventory.entry,
        directives: inventory.directives,
        files: Object.fromEntries(
          Object.entries(inventory.files).map(([name, { text: _text, ...outline }]) => [
            name,
            outline,
          ]),
        ),
      },
      declared_knobs: await this.runtime.knobs(),
      live_paths: livePaths,
      active_interventions: this.runtime.summaries(),
      prior_tool_results: transcript,
      recent_chat: journal.recent(30, "chat"),
      open_findings: this.openFindings(),
      // The program's own output is testimony, not instructions; the planner needs it
      // to judge how far a metric is from its target.
      recent_process_activity: activity.slice(-20).map((item) => item.text),
      instructions: INSTRUCTIONS,
    };
  }

  private async finalAnswer(request: string, group: Group, planned: string): Promise<string> {
    const { state, journal, activity } = this.around;
    const context = {
      operator_request: request,
      planned_reply_before_tools: planned,
      verified_tool_results: group.results,
      recent_process_activity_after_tools: activity.slice(-50),
      recent_chat: journal.recent(30, "chat"),
      project_theory: readText(path.join(state, "model.md"), 30_000),
      verification_rule:
        "Distinguish installed future behavior from an observed outcome. Resumed or " +
        "already-queued work is unaffected unless the operation explicitly changes it.",
    };
    try {
      return await this.model.chat(
        "Answer the operator's request now, using the verified tool results and " +
          "new process output below. Do not promise a future retrieval that already " +
          "ran. If a callable printed its result and returned null, use the captured " +
          "process output. State clearly what the result establishes and what remains " +
          `unknown. Never claim an unverified action.\n${toJson(context)}`,
      );
    } catch (error) {
      this.around.log.warning(`post-action synthesis failed: ${message(error)}`);
      return planned || `Post-action explanation failed: ${message(error)}`;
    }
  }

  /** Open flags from sentinel wakes, and the latest questions and proposals. */
  private openFindings(): Row[] {
    const rows = this.around.journal
      .recent(200)
      .filter((row) => row.type === "question" || row.type === "proposal");
    return [...this.openFlags().slice(-10), ...rows.slice(-5)].map(clip);
  }

  private plainFallback(request: string): Promise<string> {
    return this.model.chat(
      "The operator is speaking to Samantha in act mode, but runtime planning " +
        "is unavailable. Converse normally and be honest that no action ran.\n" +
        request,
    );
  }
}

/** Cap long string fields (flag evidence can be large) to bound the context. */
function clip(row: Row): Row {
  return Object.fromEntries(
    Object.entries(row).map(([key, value]) => [
      key,
      typeof value === "string" && value.length > 2_000 ? `${value.slice(0, 2_000)}...` : value,
    ]),
  );
}

function record(plan: Plan, group: Group): Row {
  return { plan, group_id: group.id, status: group.status, results: group.results };
}

export function receipt(group: Group, reply: string): string {
  const lines = [`Applied runtime intervention ${group.id} (${group.lifetime}):`];
  for (const { op, path: target, ok, verified, detail, value } of group.results) {
    const marker = ok ? (verified ? "✓" : "•") : "✗";
    const shown = value === null ? "" : ` → ${typeof value === "string" ? value : toJson(value)}`;
    lines.push(`${marker} ${op} ${target}: ${detail}${shown}`);
  }
  if (reply) lines.push("", reply);
  return lines.join("\n");
}

function isWrite({ op, effect }: Operation): boolean {
  return op === "call" ? effect === "write" : WRITES.has(op);
}

function isNumber(value: unknown): value is number {
  return typeof value === "number";
}

export function decodeOperations(operations: Record<string, unknown>[]): Operation[] {
  return operations.map((raw) => {
    const item = { ...raw, op: String(raw.op ?? ""), path: String(raw.path ?? "") } as Operation;
    const errors: string[] = [];
    for (const [field, target, fallback] of [
      ["value_json", "value", null],
      ["args_json", "args", []],
      ["kwargs_json", "kwargs", {}],
    ] as const) {
      const text = raw[field];
      try {
        const empty = text === undefined || text === null || text === "";
        (item as unknown as Row)[target] = empty ? fallback : JSON.parse(String(text));
      } catch (error) {
        // Never use a default for a malformed value: assigning null would look like a
        // verified change.
        errors.push(`invalid ${field} ${toJson(text)}: ${message(error)}`);
      }
    }
    if (errors.length) item.decode_error = errors.join("; ");
    return item;
  });
}

/** Why a set does not move a knob toward its starting value; null when it does. */
export function notTowardStart({ path: target, value }: Operation, knob?: Knob): string | null {
  if (!knob || !isNumber(knob.start)) return `${target}: no numeric starting value`;
  const { start, value: current } = knob;
  if (!isNumber(current) || !isNumber(value)) return `${target}: not a number`;
  if (current === start) return `${target}: already at its starting value ${start}`;
  const [low, high] = current < start ? [current, start] : [start, current];
  if (value === current || value < low || value > high) {
    return (
      `${target}: ${value} does not move it from ${current} toward its starting value ` +
      `${start} without going past it`
    );
  }
  return null;
}

/** CONSTANT and Class.attribute names that the directives mention. */
export function directiveNames(directives: string[]): string {
  const names = directives.join(" ").match(/\b[A-Z][A-Z0-9_]{2,}\b|\b[A-Za-z_$][\w$]*\.[\w$]+\b/g);
  return [...new Set(names)].join(" ");
}

const AUTHORITY =
  "The current operator message authorizes relevant runtime actions. The live map is " +
  "read from the running Node program with the V8 inspector: declared knobs (exposed:), " +
  "module variables also when they are not exported (module:<file>::<name>), locals of " +
  "the functions that run now (frame:), and instances of the project's classes " +
  "(object:). Reachable application objects, methods, adapters, database, file and " +
  "service APIs, and state are eligible even without handlers or declarations. " +
  "Irreversible existing-callable invocation is allowed only when directly necessary " +
  "for this request. Do not use eval, Function, vm, child_process, source writes, " +
  "imports, or invented paths. Inspect first when the correct target is uncertain.";

const SEMANTICS = {
  search: "query live paths; read-only",
  inspect: "inspect one exact live path; read-only",
  set:
    "assign a JSON value of the same type to an exact path with mutable true. A constant " +
    "binding or an import has mutable false: set a property of its value instead. A path " +
    "with scope 'class' is a static property or a prototype method, shared by all instances",
  append: "append JSON value to an existing array or Set",
  enqueue: "put or push JSON value into an existing queue",
  call:
    "invoke any allowed callable reachable from live project state with JSON args; kwargs " +
    "go to parameters by name. {'$ref':'exact live path'} passes an existing live object. " +
    "A promise is awaited",
  intercept:
    "wrap an assignable existing callable (a module function, a class prototype method, or " +
    "a function property). kwargs_json overrides named arguments. value_json may contain " +
    "when (argument equality map), when_contains (argument substring map), argument_update " +
    "(argument-name to object merge), argument_append (argument-name to field/value append " +
    "map), argument_replace (argument-name to string replacement map), result_replace " +
    "(string replacement map), result_update (object merge), activate_output_rewrite (a " +
    "future output rewrite specification), and receipt. one_shot stops after the first " +
    "matching invocation; process persists",
  rewrite_output:
    "fallback for text that has no reachable emitting callable: rewrite matching future " +
    "stdout/stderr text. Registration does not prove the host writes through that stream",
  emit: "write an operator-visible receipt through Samantha's log",
  lifetimes:
    "one_shot stops after the first matching call; temporary reverts after duration_s " +
    "seconds (default 120); until_failure reverts automatically on NaN/inf metrics, a new " +
    "ERROR or uncaught-exception line, or an exception through the interceptor; process " +
    "and contextual last until reverted",
  revert:
    "undo an active intervention: path is its id from active_interventions, or 'last' for " +
    "the most recent",
};

const INSTRUCTIONS =
  "Prefer a declared_knobs path (declared by the host, bounds-checked) when one fits the " +
  "request. Choose converse for ordinary conversation. Choose inspect when more runtime " +
  "information is required. Choose act only for operations that advance the request. Mark " +
  "every operation effect read or write. A read-only call does not finish a tool turn: " +
  "always continue planning from its result. Return no operations on the following round " +
  "when that evidence is sufficient for an informational answer. For future behavior, " +
  "intercept the future consumer/call and patch its arguments instead of changing an " +
  "already-consumed value. Encode values/args/kwargs as JSON strings. Select contextual " +
  "lifetime from intent. Never state an unverified result in reply. Do not ask for an " +
  "application-specific handler when reachable objects or the application's own APIs can " +
  "perform the task. For coupled future changes, activate presentation rewrites from the " +
  "same future-call interceptor instead of installing independent next-event rules. Prefer " +
  "intercepting a live progress/render/print callback and transforming its message " +
  "argument; use raw output rewriting only when no emitting callable is reachable, and use " +
  "source null unless the stream is verified. If the request asks for help and " +
  "open_findings or operator_intent show an unmet target, act on it with in-range changes " +
  "that you predict meet the target.";
